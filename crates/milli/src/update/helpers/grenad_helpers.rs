use std::fs::File;
use std::io::{self, BufReader, BufWriter, Seek};

use grenad::{CompressionType, MergeFunction};

use crate::Result;

/// This is something reasonable given the fact
/// that there is one grenad sorter by thread.
const MAX_GRENAD_SORTER_USAGE: usize = 500 * 1024 * 1024; // 500 MiB

pub fn create_writer<R: io::Write>(
    typ: grenad::CompressionType,
    level: Option<u32>,
    file: R,
) -> grenad::Writer<BufWriter<R>> {
    let mut builder = grenad::Writer::builder();
    builder.compression_type(typ);
    if let Some(level) = level {
        builder.compression_level(level);
    }
    builder.build(BufWriter::new(file))
}

/// A helper function that creates a grenad sorter
/// with the given parameters. The max memory is
/// clamped to something reasonable.
pub fn create_sorter<MF: MergeFunction>(
    sort_algorithm: grenad::SortAlgorithm,
    merge: MF,
    chunk_compression_type: grenad::CompressionType,
    chunk_compression_level: Option<u32>,
    max_nb_chunks: Option<usize>,
    max_memory: Option<usize>,
    sort_in_parallel: bool,
) -> grenad::Sorter<MF> {
    let mut builder = grenad::Sorter::builder(merge);
    builder.chunk_compression_type(chunk_compression_type);
    if let Some(level) = chunk_compression_level {
        builder.chunk_compression_level(level);
    }
    if let Some(nb_chunks) = max_nb_chunks {
        builder.max_nb_chunks(nb_chunks);
    }
    if let Some(memory) = max_memory {
        builder.dump_threshold(memory.min(MAX_GRENAD_SORTER_USAGE));
        builder.allow_realloc(false);
    }
    builder.sort_algorithm(sort_algorithm);
    builder.sort_in_parallel(sort_in_parallel);
    builder.build()
}

pub fn writer_into_reader(
    writer: grenad::Writer<BufWriter<File>>,
) -> Result<grenad::Reader<BufReader<File>>> {
    let mut file = writer.into_inner()?.into_inner().map_err(|err| err.into_error())?;
    file.rewind()?;
    grenad::Reader::new(BufReader::new(file)).map_err(Into::into)
}

#[derive(Debug, Clone, Copy)]
pub struct GrenadParameters {
    pub chunk_compression_type: CompressionType,
    pub chunk_compression_level: Option<u32>,
    pub max_memory: Option<usize>,
    pub max_nb_chunks: Option<usize>,
    /// Number the distinct words of each document and compute its word pairs on those
    /// numbers, instead of on reference-counted copies of the words.
    pub word_pair_ids: bool,
    /// Key the caches of the word databases and of the word pair proximities on numbers that
    /// each extraction thread gives to the words it sees, instead of on the bytes of the words.
    pub numeric_cache_keys: bool,
    /// Sort and write the spilled entries of the extraction caches on the indexing
    /// thread pool before a merge, instead of one cache after the other.
    pub parallel_cache_freeze: bool,
    /// Send the merged word and facet postings to the database in ascending key order.
    pub ordered_index_writes: bool,
    /// Turn ZeroDB's leaf finger on for the databases that the writer fills, during its
    /// write transaction (see `Index::set_writer_sequential_writes`).
    pub writer_leaf_finger: bool,
    /// Compress the documents with a zstd dictionary (see `crate::documents_compression`).
    /// When off, the batch decompresses the documents of an index that compresses them.
    pub documents_compression: bool,
    /// Send the documents to the writer in document id order, and append the new ones at
    /// the end of the documents database (see `extract_in_order`).
    pub ordered_document_writes: bool,
    /// Build no number facet levels for the fields that are faceted only for equality
    /// filters, as for the string facets (see `Metadata::require_facet_level_database`).
    pub equality_only_number_levels: bool,
    /// Write no per-document facet values for the fields that are faceted only for equality
    /// filters (see `Metadata::require_facet_docid_values`). An indexing operation replaces
    /// the launch option with the mode of the index (see `Index::resolve_equality_only_facet_values`).
    pub equality_only_facet_values: bool,
}

impl Default for GrenadParameters {
    fn default() -> Self {
        Self {
            chunk_compression_type: CompressionType::None,
            chunk_compression_level: None,
            max_memory: None,
            max_nb_chunks: None,
            word_pair_ids: false,
            numeric_cache_keys: false,
            parallel_cache_freeze: false,
            ordered_index_writes: false,
            writer_leaf_finger: false,
            documents_compression: false,
            ordered_document_writes: false,
            equality_only_number_levels: false,
            equality_only_facet_values: false,
        }
    }
}

impl GrenadParameters {
    /// This function use the number of threads in the current threadpool to compute the value.
    ///
    /// This should be called inside of a rayon thread pool,
    /// otherwise, it will take the global number of threads.
    pub fn max_memory_by_thread(&self) -> Option<usize> {
        self.max_memory.map(|max_memory| max_memory / rayon::current_num_threads())
    }
}
