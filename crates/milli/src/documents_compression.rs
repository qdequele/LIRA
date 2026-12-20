//! Compression of the `documents` database with a zstd dictionary.
//!
//! An index whose `main` database holds a dictionary under
//! [`DOCUMENT_COMPRESSION_DICTIONARY_KEY`](crate::index::main_key::DOCUMENT_COMPRESSION_DICTIONARY_KEY)
//! stores every entry of its `documents` database as one zstd frame compressed with that
//! dictionary. An index without a dictionary stores the obkv of each document as is, which
//! is the format of Meilisearch. There is no index with both kinds of entries: the indexer
//! compresses or decompresses all the documents in the write transaction that writes or
//! deletes the dictionary.
//!
//! Readers ask the index for a [`DocumentDecompressor`] with the transaction they read
//! the documents with, so that the dictionary and the documents come from the same view.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::sync::{Arc, RwLock};

use bumpalo::Bump;
use obkv::KvReaderU16;
use zstd::dict::{DecoderDictionary, EncoderDictionary};
use zstd::zstd_safe;

/// The zstd level documents are compressed at.
pub const COMPRESSION_LEVEL: i32 = 3;
/// The number of documents a dictionary is trained on, at most.
pub const SAMPLE_DOCUMENTS: usize = 10_000;
/// The number of documents an index must reach before a dictionary is trained.
/// Below it, documents stay uncompressed, as zstd cannot train a dictionary on few samples.
pub const MIN_DOCUMENTS_FOR_DICTIONARY: usize = 1_000;
/// The maximum size of a dictionary, in bytes.
pub const DICTIONARY_MAX_SIZE: usize = 64 * 1024;

fn zstd_error(code: zstd_safe::ErrorCode) -> io::Error {
    io::Error::other(format!("zstd: {}", zstd_safe::get_error_name(code)))
}

thread_local! {
    static DCTX: RefCell<Option<zstd_safe::DCtx<'static>>> = const { RefCell::new(None) };
    static CCTX: RefCell<Option<zstd_safe::CCtx<'static>>> = const { RefCell::new(None) };
}

/// Trains a dictionary on the given documents, each one an obkv as stored.
///
/// Returns `None` when zstd cannot train one on these samples, for example when they are
/// too few or too small.
pub fn train_dictionary(samples: &[u8], sample_sizes: &[usize]) -> Option<Vec<u8>> {
    if sample_sizes.len() < 8 || samples.len() < 10 * 1024 {
        return None;
    }
    match zstd::dict::from_continuous(samples, sample_sizes, DICTIONARY_MAX_SIZE) {
        Ok(dictionary) => Some(dictionary),
        Err(error) => {
            tracing::warn!(%error, "could not train a document compression dictionary");
            None
        }
    }
}

/// Compresses documents with a dictionary. Shared by the indexing threads, each one with
/// its own zstd context.
pub struct DocumentCompressor {
    dictionary: EncoderDictionary<'static>,
}

impl DocumentCompressor {
    pub fn new(raw_dictionary: &[u8]) -> io::Result<Self> {
        Ok(Self { dictionary: EncoderDictionary::try_copy(raw_dictionary, COMPRESSION_LEVEL)? })
    }

    /// Compresses the obkv of a document into `output`, which is cleared first.
    pub fn compress_into(&self, document: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
        output.clear();
        output.reserve(zstd_safe::compress_bound(document.len()));
        CCTX.with_borrow_mut(|cctx| {
            let cctx = cctx.get_or_insert_with(zstd_safe::CCtx::create);
            cctx.compress_using_cdict(output, document, self.dictionary.as_cdict())
                .map_err(zstd_error)
        })?;
        Ok(())
    }

    pub fn compress(&self, document: &[u8]) -> io::Result<Vec<u8>> {
        let mut output = Vec::new();
        self.compress_into(document, &mut output)?;
        Ok(output)
    }
}

/// The prepared decoder dictionaries of an index, by dictionary id.
///
/// Preparing a dictionary costs more than decompressing a document, so it is done once per
/// dictionary and kept for the life of the index.
#[derive(Default)]
pub struct DecoderDictionaries {
    prepared: RwLock<HashMap<NonZeroU32, Arc<DecoderDictionary<'static>>>>,
}

impl DecoderDictionaries {
    pub(crate) fn get_or_prepare(
        &self,
        raw_dictionary: &[u8],
    ) -> io::Result<Arc<DecoderDictionary<'static>>> {
        let id = zstd_safe::get_dict_id_from_dict(raw_dictionary).ok_or_else(|| {
            io::Error::other("the document compression dictionary has no dictionary id")
        })?;
        if let Some(prepared) = self.prepared.read().unwrap().get(&id) {
            return Ok(prepared.clone());
        }
        let prepared = Arc::new(DecoderDictionary::try_copy(raw_dictionary)?);
        let mut cache = self.prepared.write().unwrap();
        // An index keeps one dictionary at a time; older ones only serve readers that
        // started before a dictionary change.
        if cache.len() >= 4 {
            cache.clear();
        }
        Ok(cache.entry(id).or_insert(prepared).clone())
    }
}

/// Turns the entries of the `documents` database into obkvs, decompressing them when the
/// index compresses its documents.
#[derive(Clone, Default)]
pub struct DocumentDecompressor {
    dictionary: Option<Arc<DecoderDictionary<'static>>>,
}

impl DocumentDecompressor {
    pub(crate) fn new(dictionary: Option<Arc<DecoderDictionary<'static>>>) -> Self {
        Self { dictionary }
    }

    /// Whether the entries are compressed.
    pub fn is_compressed(&self) -> bool {
        self.dictionary.is_some()
    }

    fn decompressed_size(entry: &[u8]) -> io::Result<usize> {
        match zstd_safe::get_frame_content_size(entry) {
            Ok(Some(size)) => usize::try_from(size).map_err(io::Error::other),
            Ok(None) => Err(io::Error::other("a compressed document has no content size")),
            Err(_) => Err(io::Error::other("a document entry is not a zstd frame")),
        }
    }

    fn decompress_to(
        dictionary: &DecoderDictionary<'static>,
        entry: &[u8],
        output: &mut [u8],
    ) -> io::Result<()> {
        let written = DCTX.with_borrow_mut(|dctx| {
            let dctx = dctx.get_or_insert_with(zstd_safe::DCtx::create);
            dctx.decompress_using_ddict(output, entry, dictionary.as_ddict()).map_err(zstd_error)
        })?;
        if written != output.len() {
            return Err(io::Error::other("a compressed document is shorter than announced"));
        }
        Ok(())
    }

    /// Returns the obkv of an entry, borrowed when it is not compressed.
    pub fn decompress<'a>(&self, entry: &'a [u8]) -> io::Result<Cow<'a, [u8]>> {
        match &self.dictionary {
            None => Ok(Cow::Borrowed(entry)),
            Some(dictionary) => {
                let mut output = vec![0; Self::decompressed_size(entry)?];
                Self::decompress_to(dictionary, entry, &mut output)?;
                Ok(Cow::Owned(output))
            }
        }
    }

    /// Returns the obkv of an entry, decompressed into `bump` when it is compressed.
    pub fn decompress_in<'a>(&self, entry: &'a [u8], bump: &'a Bump) -> io::Result<&'a [u8]> {
        match &self.dictionary {
            None => Ok(entry),
            Some(dictionary) => {
                let output = bump.alloc_slice_fill_copy(Self::decompressed_size(entry)?, 0);
                Self::decompress_to(dictionary, entry, output)?;
                Ok(output)
            }
        }
    }
}

/// A document read from the `documents` database: borrowed from the transaction, or
/// decompressed into a buffer of its own.
#[derive(Clone)]
pub struct StoredDocument<'t>(Cow<'t, [u8]>);

impl<'t> StoredDocument<'t> {
    pub(crate) fn new(obkv: Cow<'t, [u8]>) -> Self {
        Self(obkv)
    }

    pub fn as_obkv(&self) -> &KvReaderU16 {
        KvReaderU16::from_slice(&self.0)
    }

    /// Returns the bytes of the obkv, owned.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0.into_owned()
    }
}

impl Deref for StoredDocument<'_> {
    type Target = KvReaderU16;

    fn deref(&self) -> &KvReaderU16 {
        self.as_obkv()
    }
}

impl AsRef<KvReaderU16> for StoredDocument<'_> {
    fn as_ref(&self) -> &KvReaderU16 {
        self.as_obkv()
    }
}

impl std::fmt::Debug for StoredDocument<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_obkv().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use meili_snap::snapshot;
    use memmap2::Mmap;
    use zerodb_typed::types::Bytes;

    use crate::documents::mmap_from_objects;
    use crate::index::tests::TempIndex;
    use crate::update::IndexDocumentsMethod;
    use crate::{all_obkv_to_json, ThreadPoolNoAbortBuilder};

    const WORDS: &[&str] = &[
        "coronavirus",
        "infection",
        "patients",
        "clinical",
        "respiratory",
        "treatment",
        "viral",
        "protein",
        "vaccine",
        "antibody",
        "transmission",
        "hospital",
        "outbreak",
        "symptoms",
        "cells",
        "immune",
        "study",
        "results",
        "analysis",
        "model",
        "risk",
        "disease",
        "health",
        "public",
        "data",
        "severe",
        "acute",
        "syndrome",
        "pandemic",
        "cases",
    ];

    /// Documents shaped like scientific abstracts: a title and a text made of common words.
    fn documents(ids: Range<u32>, salt: u32) -> Mmap {
        let text = |i: u32, n: u32| -> String {
            (0..n)
                .map(|j| WORDS[((i * 31 + j * 17 + salt * 7) % WORDS.len() as u32) as usize])
                .collect::<Vec<_>>()
                .join(" ")
        };
        mmap_from_objects(ids.map(|i| {
            let document = serde_json::json!({
                "id": i,
                "title": text(i, 8),
                "text": format!("{} (ref. {})", text(i + 3, 40), i * 13 + salt),
                "year": 2000 + (i + salt) % 21,
            });
            document.as_object().unwrap().clone()
        }))
    }

    fn temp_index(compression: bool) -> TempIndex {
        let mut index = TempIndex::new_with_map_size(4096 * 100_000);
        index.indexer_config.thread_pool =
            ThreadPoolNoAbortBuilder::new_for_indexing().num_threads(4).build().unwrap();
        index.indexer_config.max_threads = Some(4);
        index.indexer_config.documents_compression = compression;
        index
    }

    fn state(index: &TempIndex) -> String {
        let rtxn = index.read_txn().unwrap();
        let compressed = index.document_compression_dictionary(&rtxn).unwrap().is_some();
        let documents = index.number_of_documents(&rtxn).unwrap();
        format!("compressed: {compressed}, documents: {documents}")
    }

    /// Every document as JSON, through the readers of the index.
    fn documents_json(index: &TempIndex) -> Vec<String> {
        let rtxn = index.read_txn().unwrap();
        let fields_ids_map = index.fields_ids_map(&rtxn).unwrap();
        index
            .all_documents(&rtxn)
            .unwrap()
            .map(|entry| {
                let (_, document) = entry.unwrap();
                serde_json::to_string(&all_obkv_to_json(&document, &fields_ids_map).unwrap())
                    .unwrap()
            })
            .collect()
    }

    /// The obkv of every document, through the decompressor.
    fn obkvs(index: &TempIndex) -> Vec<Vec<u8>> {
        let rtxn = index.read_txn().unwrap();
        index.all_documents(&rtxn).unwrap().map(|entry| entry.unwrap().1.into_bytes()).collect()
    }

    /// The entries of the databases that the old versions of the documents feed on update
    /// and deletion, to check that the indexer read them right.
    fn word_entries(index: &TempIndex) -> Vec<(Vec<u8>, Vec<u8>)> {
        let rtxn = index.read_txn().unwrap();
        let mut entries = Vec::new();
        for database in [
            index.word_docids.remap_types::<Bytes, Bytes>(),
            index.word_fid_docids.remap_types(),
            index.word_position_docids.remap_types(),
        ] {
            for entry in database.iter(&rtxn).unwrap() {
                let (key, value) = entry.unwrap();
                entries.push((key.to_vec(), value.to_vec()));
            }
        }
        for entry in index.facet_id_f64_docids.remap_types::<Bytes, Bytes>().iter(&rtxn).unwrap() {
            let (key, value) = entry.unwrap();
            entries.push((key.to_vec(), value.to_vec()));
        }
        entries
    }

    fn documents_bytes(index: &TempIndex) -> usize {
        let rtxn = index.read_txn().unwrap();
        index
            .documents
            .remap_types::<Bytes, Bytes>()
            .iter(&rtxn)
            .unwrap()
            .map(|entry| entry.unwrap().1.len())
            .sum()
    }

    fn assert_same_content(plain: &TempIndex, compressed: &TempIndex) {
        assert_eq!(documents_json(plain), documents_json(compressed));
        assert_eq!(obkvs(plain), obkvs(compressed));
        assert!(word_entries(plain) == word_entries(compressed), "the word databases differ");
    }

    #[test]
    fn compressed_index_matches_uncompressed_one() {
        let mut plain = temp_index(false);
        let mut compressed = temp_index(true);

        // An import into an empty index: the dictionary is trained on the payload.
        for index in [&plain, &compressed] {
            index.add_documents(documents(0..2_000, 0)).unwrap();
        }
        snapshot!(state(&plain), @"compressed: false, documents: 2000");
        snapshot!(state(&compressed), @"compressed: true, documents: 2000");
        assert_same_content(&plain, &compressed);
        assert!(documents_bytes(&compressed) * 2 < documents_bytes(&plain));

        // Replacements of 10% of the documents and new documents: the words of the old
        // versions, read from the compressed entries, must be removed.
        for index in [&plain, &compressed] {
            index.add_documents(documents(1_800..2_200, 5)).unwrap();
        }
        // Partial updates merge new fields into the compressed old versions.
        for index in [&mut plain, &mut compressed] {
            index.index_documents_config.update_method = IndexDocumentsMethod::UpdateDocuments;
            index
                .add_documents(mmap_from_objects((0..100).map(|i: u32| {
                    serde_json::json!({ "id": i, "title": format!("updated title {i}") })
                        .as_object()
                        .unwrap()
                        .clone()
                })))
                .unwrap();
            index.index_documents_config.update_method = IndexDocumentsMethod::ReplaceDocuments;
        }
        for index in [&plain, &compressed] {
            index.delete_documents((100..300).map(|i| i.to_string()).collect());
        }
        snapshot!(state(&compressed), @"compressed: true, documents: 2000");
        assert_same_content(&plain, &compressed);

        // A settings change rebuilds the word databases from the compressed documents.
        for index in [&plain, &compressed] {
            index
                .update_settings(|settings| {
                    settings.set_searchable_fields(vec!["title".to_string()]);
                })
                .unwrap();
        }
        assert_same_content(&plain, &compressed);

        // With the option off, the next batch decompresses the documents: the entries are
        // then the same bytes as in the index that never compressed.
        compressed.indexer_config.documents_compression = false;
        for index in [&plain, &compressed] {
            index.add_documents(documents(5_000..5_001, 0)).unwrap();
        }
        snapshot!(state(&compressed), @"compressed: false, documents: 2001");
        assert_same_content(&plain, &compressed);
        assert_eq!(documents_bytes(&plain), documents_bytes(&compressed));

        // With the option on again, a settings change compresses the existing documents.
        compressed.indexer_config.documents_compression = true;
        for index in [&plain, &compressed] {
            index
                .update_settings(|settings| {
                    settings.set_searchable_fields(vec!["title".to_string(), "text".to_string()]);
                })
                .unwrap();
        }
        snapshot!(state(&compressed), @"compressed: true, documents: 2001");
        assert_same_content(&plain, &compressed);
    }

    #[test]
    fn small_index_is_not_compressed() {
        let index = temp_index(true);
        index.add_documents(documents(0..100, 0)).unwrap();
        snapshot!(state(&index), @"compressed: false, documents: 100");

        // Once the index reaches enough documents, the dictionary is trained on the
        // documents of the index and of the batch.
        index.add_documents(documents(100..1_000, 0)).unwrap();
        snapshot!(state(&index), @"compressed: true, documents: 1000");
        let plain = temp_index(false);
        plain.add_documents(documents(0..100, 0)).unwrap();
        plain.add_documents(documents(100..1_000, 0)).unwrap();
        assert_same_content(&plain, &index);
    }

    #[test]
    fn compression_threshold_counts_live_documents() {
        let index = temp_index(true);
        index.add_documents(documents(0..600, 0)).unwrap();
        index.add_documents(documents(0..600, 1)).unwrap();
        snapshot!(state(&index), @"compressed: false, documents: 600");
        index.add_documents(documents(500..999, 2)).unwrap();
        snapshot!(state(&index), @"compressed: false, documents: 999");
        index.delete_document("0");
        snapshot!(state(&index), @"compressed: false, documents: 998");
        index.add_documents(documents(999..1001, 3)).unwrap();
        snapshot!(state(&index), @"compressed: true, documents: 1000");
    }

    #[test]
    fn clearing_the_documents_deletes_the_dictionary() {
        let index = temp_index(true);
        index.add_documents(documents(0..1_500, 0)).unwrap();
        snapshot!(state(&index), @"compressed: true, documents: 1500");

        let mut wtxn = index.write_txn().unwrap();
        crate::update::ClearDocuments::new(&mut wtxn, &index).execute().unwrap();
        wtxn.commit().unwrap();
        snapshot!(state(&index), @"compressed: false, documents: 0");
    }
}
