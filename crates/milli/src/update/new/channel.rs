use crate::documents_compression::DocumentCompressor;
use std::cell::RefCell;
use std::io::{self, BufWriter};
use std::iter::Cycle;
use std::marker::PhantomData;
use std::mem;
use std::num::NonZeroU16;
use std::ops::Range;
use std::sync::atomic::{self, AtomicUsize};
use std::sync::Arc;
use std::time::Duration;

use bbqueue::framed::{FrameGrantR, FrameProducer};
use bbqueue::BBBuffer;
use bytemuck::{checked, CheckedBitPattern, NoUninit};
use flume::{RecvTimeoutError, SendError};
use memmap2::{Mmap, MmapMut};
use roaring::RoaringBitmap;
use zerodb_typed::types::Bytes;
use zerodb_typed::{BytesDecode, MdbError};

use super::extract::FacetKind;
use super::ref_cell_ext::RefCellExt;
use super::thread_local::{FullySend, ThreadLocal};
use super::StdResult;
use crate::codec::facet::{FieldDocIdFacetF64Codec, FieldDocIdFacetStringCodec};
use crate::index::db_name;
use crate::index::main_key::{GEO_FACETED_DOCUMENTS_IDS_KEY, GEO_RTREE_KEY};
use crate::update::new::KvReaderFieldId;
use crate::vector::Embedding;
use crate::{CboRoaringBitmapCodec, DocumentId, Error, Index, InternalError};

/// Note that the FrameProducer requires up to 9 bytes to
/// encode the length, the max grant has been computed accordingly.
///
/// <https://docs.rs/bbqueue/latest/bbqueue/framed/index.html#frame-header>
const MAX_FRAME_HEADER_SIZE: usize = 9;

/// Creates a tuple of senders/receiver to be used by
/// the extractors and the writer loop.
///
/// The `total_bbbuffer_capacity` represents the number of bytes
/// allocated to all BBQueue buffers. It will be split by the
/// number of threads.
///
/// The `channel_capacity` parameter defines the number of
/// too-large-to-fit-in-BBQueue entries that can be sent through
/// a flume channel. This parameter must stay low to make
/// sure we do not use too much memory.
///
/// Note that the channel is also used to wake-up the receiver
/// when new stuff is available in any BBQueue buffer but we send
/// a message in this queue only if it is empty to avoid filling
/// the channel *and* the BBQueue.
pub fn extractor_writer_bbqueue(
    bbbuffers: &'_ mut Vec<BBBuffer>,
    total_bbbuffer_capacity: usize,
    channel_capacity: usize,
) -> (ExtractorBbqueueSender<'_>, WriterBbqueueReceiver<'_>) {
    let current_num_threads = rayon::current_num_threads();
    let bbbuffer_capacity = total_bbbuffer_capacity.checked_div(current_num_threads).unwrap();
    bbbuffers.resize_with(current_num_threads, || BBBuffer::new(bbbuffer_capacity));

    let capacity = bbbuffers.first().unwrap().capacity();
    // 1. Due to fragmentation in the bbbuffer, we can only accept up to half the capacity in a single message.
    // 2. Read the documentation for `MAX_FRAME_HEADER_SIZE` for more information about why it is here.
    let max_grant = capacity.saturating_div(2).checked_sub(MAX_FRAME_HEADER_SIZE).unwrap();

    let producers = ThreadLocal::with_capacity(bbbuffers.len());
    let consumers = rayon::broadcast(|bi| {
        let bbqueue = &bbbuffers[bi.index()];
        let (producer, consumer) = bbqueue.try_split_framed().unwrap();
        producers.get_or(|| FullySend(RefCell::new(producer)));
        consumer
    });

    let sent_messages_attempts = Arc::new(AtomicUsize::new(0));
    let blocking_sent_messages_attempts = Arc::new(AtomicUsize::new(0));

    let (sender, receiver) = flume::bounded(channel_capacity);
    let sender = ExtractorBbqueueSender {
        sender,
        producers,
        max_grant,
        sent_messages_attempts: sent_messages_attempts.clone(),
        blocking_sent_messages_attempts: blocking_sent_messages_attempts.clone(),
    };
    let receiver = WriterBbqueueReceiver {
        receiver,
        look_at_consumer: (0..consumers.len()).cycle(),
        consumers,
        sent_messages_attempts,
        blocking_sent_messages_attempts,
    };
    (sender, receiver)
}

pub struct ExtractorBbqueueSender<'a> {
    /// This channel is used to wake-up the receiver and
    /// send large entries that cannot fit in the BBQueue.
    sender: flume::Sender<ReceiverAction>,
    /// A memory buffer, one by thread, is used to serialize
    /// the entries directly in this shared, lock-free space.
    producers: ThreadLocal<FullySend<RefCell<FrameProducer<'a>>>>,
    /// The maximum frame grant that a producer can reserve.
    /// It will never be able to store more than that as the
    /// buffer cannot split data into two parts.
    max_grant: usize,
    /// The total number of attempts to send messages
    /// over the bbqueue channel.
    sent_messages_attempts: Arc<AtomicUsize>,
    /// The number of times an attempt to send a
    /// messages failed and we had to pause for a bit.
    blocking_sent_messages_attempts: Arc<AtomicUsize>,
}

pub struct WriterBbqueueReceiver<'a> {
    /// Used to wake up when new entries are available either in
    /// any BBQueue buffer or directly sent throught this channel
    /// (still written to disk).
    receiver: flume::Receiver<ReceiverAction>,
    /// Indicates the consumer to observe. This cycling range
    /// ensures fair distribution of work among consumers.
    look_at_consumer: Cycle<Range<usize>>,
    /// The BBQueue frames to read when waking-up.
    consumers: Vec<bbqueue::framed::FrameConsumer<'a>>,
    /// The total number of attempts to send messages
    /// over the bbqueue channel.
    sent_messages_attempts: Arc<AtomicUsize>,
    /// The number of times an attempt to send a
    /// message failed and we had to pause for a bit.
    blocking_sent_messages_attempts: Arc<AtomicUsize>,
}

/// The action to perform on the receiver/writer side.
#[derive(Debug)]
pub enum ReceiverAction {
    /// Wake up, you have frames to read for the BBQueue buffers.
    WakeUp,
    LargeEntry(LargeEntry),
    LargeVectors(LargeVectors),
    LargeVector(LargeVector),
    LargeGeoJson(LargeGeoJson),
}

/// An entry that cannot fit in the BBQueue buffers has been
/// written to disk, memory-mapped and must be written in the
/// database.
#[derive(Debug)]
pub struct LargeEntry {
    /// The database where the entry must be written.
    pub database: Database,
    /// The key of the entry that must be written in the database.
    pub key: Box<[u8]>,
    /// The large value that must be written.
    ///
    /// Note: We can probably use a `File` here and
    /// use `Database::put_reserved` instead of memory-mapping.
    pub value: Mmap,
}

/// When embeddings are larger than the available
/// BBQueue space it arrives here.
#[derive(Debug)]
pub struct LargeVectors {
    /// The document id associated to the large embedding.
    pub docid: DocumentId,
    /// The embedder id in which to insert the large embedding.
    pub embedder_id: u8,
    /// The large embedding that must be written.
    pub embeddings: Mmap,
}

impl LargeVectors {
    pub fn read_embeddings(&self, dimensions: usize) -> impl Iterator<Item = &[f32]> {
        self.embeddings.chunks_exact(dimensions).map(bytemuck::cast_slice)
    }
}

#[derive(Debug)]
pub struct LargeVector {
    /// The document id associated to the large embedding.
    pub docid: DocumentId,
    /// The embedder id in which to insert the large embedding.
    pub embedder_id: u8,
    /// The extractor id in which to insert the large embedding.
    pub extractor_id: u8,
    /// The large embedding that must be written.
    pub embedding: Mmap,
}

impl LargeVector {
    pub fn read_embedding(&self, dimensions: usize) -> &[f32] {
        self.embedding.chunks_exact(dimensions).map(bytemuck::cast_slice).next().unwrap()
    }
}

#[derive(Debug)]
pub struct LargeGeoJson {
    /// The document id associated to the large geojson.
    pub docid: DocumentId,
    /// The large geojson that must be written.
    pub geojson: Mmap,
}

impl<'a> WriterBbqueueReceiver<'a> {
    /// Tries to receive an action to do until the timeout occurs
    /// and if it does, consider it as a spurious wake up.
    pub fn recv_action(&mut self) -> Option<ReceiverAction> {
        match self.receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(action) => Some(action),
            Err(RecvTimeoutError::Timeout) => Some(ReceiverAction::WakeUp),
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    /// Reads all the BBQueue buffers and selects the first available frame.
    pub fn recv_frame(&mut self) -> Option<FrameWithHeader<'a>> {
        for index in self.look_at_consumer.by_ref().take(self.consumers.len()) {
            if let Some(frame) = self.consumers[index].read() {
                return Some(FrameWithHeader::from(frame));
            }
        }
        None
    }

    /// Returns the total count of attempts to send messages through the BBQueue channel.
    pub fn sent_messages_attempts(&self) -> usize {
        self.sent_messages_attempts.load(atomic::Ordering::Relaxed)
    }

    /// Returns the count of attempts to send messages that had to be paused due to BBQueue being full.
    pub fn blocking_sent_messages_attempts(&self) -> usize {
        self.blocking_sent_messages_attempts.load(atomic::Ordering::Relaxed)
    }
}

pub struct FrameWithHeader<'a> {
    header: EntryHeader,
    frame: FrameGrantR<'a>,
}

impl FrameWithHeader<'_> {
    pub fn header(&self) -> EntryHeader {
        self.header
    }

    pub fn frame(&self) -> &FrameGrantR<'_> {
        &self.frame
    }
}

impl<'a> From<FrameGrantR<'a>> for FrameWithHeader<'a> {
    fn from(mut frame: FrameGrantR<'a>) -> Self {
        frame.auto_release(true);
        FrameWithHeader { header: EntryHeader::from_slice(&frame[..]), frame }
    }
}

/// A header that is written at the beginning of a bbqueue frame.
///
/// Note that the different variants cannot be changed without taking
/// care of their size in the implementation, like, everywhere.
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum EntryHeader {
    DbOperation(DbOperation),
    DeleteVector(DeleteVector),
    SetVectors(SetVectors),
    SetVector(SetVector),
    CelluliteItem(DocumentId),
    CelluliteRemove(DocumentId),
    /// The frame holds several database operations, see [`DbOperationsBatch`].
    DbOperations,
}

impl EntryHeader {
    pub const fn variant_size() -> usize {
        mem::size_of::<u8>()
    }

    const fn variant_id(&self) -> u8 {
        match self {
            EntryHeader::DbOperation(_) => 0,
            EntryHeader::DeleteVector(_) => 1,
            EntryHeader::SetVectors(_) => 2,
            EntryHeader::SetVector(_) => 3,
            EntryHeader::CelluliteItem(_) => 4,
            EntryHeader::CelluliteRemove(_) => 5,
            EntryHeader::DbOperations => 6,
        }
    }

    const fn total_key_value_size(key_length: NonZeroU16, value_length: usize) -> usize {
        Self::variant_size()
            + mem::size_of::<DbOperation>()
            + key_length.get() as usize
            + value_length
    }

    const fn total_key_size(key_length: NonZeroU16) -> usize {
        Self::total_key_value_size(key_length, 0)
    }

    const fn total_delete_vector_size() -> usize {
        Self::variant_size() + mem::size_of::<DeleteVector>()
    }

    const fn total_cellulite_item_size(value_length: usize) -> usize {
        Self::variant_size() + mem::size_of::<DocumentId>() + value_length
    }

    const fn total_cellulite_remove_size() -> usize {
        Self::variant_size() + mem::size_of::<DocumentId>()
    }

    /// The `dimensions` corresponds to the number of `f32` in the embedding.
    fn total_set_vectors_size(count: usize, dimensions: usize) -> usize {
        let embedding_size = dimensions * mem::size_of::<f32>();
        Self::variant_size() + mem::size_of::<SetVectors>() + embedding_size * count
    }

    fn total_set_vector_size(dimensions: usize) -> usize {
        let embedding_size = dimensions * mem::size_of::<f32>();
        Self::variant_size() + mem::size_of::<SetVector>() + embedding_size
    }

    fn header_size(&self) -> usize {
        let payload_size = match self {
            EntryHeader::DbOperation(op) => mem::size_of_val(op),
            EntryHeader::DeleteVector(adv) => mem::size_of_val(adv),
            EntryHeader::SetVectors(asvs) => mem::size_of_val(asvs),
            EntryHeader::SetVector(asv) => mem::size_of_val(asv),
            EntryHeader::CelluliteItem(docid) => mem::size_of_val(docid),
            EntryHeader::CelluliteRemove(docid) => mem::size_of_val(docid),
            EntryHeader::DbOperations => 0,
        };
        Self::variant_size() + payload_size
    }

    fn from_slice(slice: &[u8]) -> EntryHeader {
        let (variant_id, remaining) = slice.split_first().unwrap();
        match variant_id {
            0 => {
                let header_bytes = &remaining[..mem::size_of::<DbOperation>()];
                let header = checked::pod_read_unaligned(header_bytes);
                EntryHeader::DbOperation(header)
            }
            1 => {
                let header_bytes = &remaining[..mem::size_of::<DeleteVector>()];
                let header = checked::pod_read_unaligned(header_bytes);
                EntryHeader::DeleteVector(header)
            }
            2 => {
                let header_bytes = &remaining[..mem::size_of::<SetVectors>()];
                let header = checked::pod_read_unaligned(header_bytes);
                EntryHeader::SetVectors(header)
            }
            3 => {
                let header_bytes = &remaining[..mem::size_of::<SetVector>()];
                let header = checked::pod_read_unaligned(header_bytes);
                EntryHeader::SetVector(header)
            }
            4 => {
                let header_bytes = &remaining[..mem::size_of::<DocumentId>()];
                let header = checked::pod_read_unaligned(header_bytes);
                EntryHeader::CelluliteItem(header)
            }
            5 => {
                let header_bytes = &remaining[..mem::size_of::<DocumentId>()];
                let header = checked::pod_read_unaligned(header_bytes);
                EntryHeader::CelluliteRemove(header)
            }
            6 => EntryHeader::DbOperations,
            id => panic!("invalid variant id: {id}"),
        }
    }

    fn serialize_into(&self, header_bytes: &mut [u8]) {
        let (first, remaining) = header_bytes.split_first_mut().unwrap();
        let payload_bytes = match self {
            EntryHeader::DbOperation(op) => bytemuck::bytes_of(op),
            EntryHeader::DeleteVector(adv) => bytemuck::bytes_of(adv),
            EntryHeader::SetVectors(asvs) => bytemuck::bytes_of(asvs),
            EntryHeader::SetVector(asv) => bytemuck::bytes_of(asv),
            EntryHeader::CelluliteItem(docid) => bytemuck::bytes_of(docid),
            EntryHeader::CelluliteRemove(docid) => bytemuck::bytes_of(docid),
            EntryHeader::DbOperations => &[],
        };
        *first = self.variant_id();
        remaining.copy_from_slice(payload_bytes);
    }
}

#[derive(Debug, Clone, Copy, NoUninit, CheckedBitPattern)]
#[repr(C)]
/// Wether a put of the key/value pair or a delete of the given key.
pub struct DbOperation {
    /// The database on which to perform the operation.
    pub database: Database,
    /// The key length in the buffer.
    ///
    /// If None it means that the buffer is dedicated
    /// to the key and it is therefore a deletion operation.
    pub key_length: Option<NonZeroU16>,
}

impl DbOperation {
    pub fn key_value<'a>(&self, frame: &'a FrameGrantR<'_>) -> (&'a [u8], Option<&'a [u8]>) {
        let skip = EntryHeader::variant_size() + mem::size_of::<Self>();
        match self.key_length {
            Some(key_length) => {
                let (key, value) = frame[skip..].split_at(key_length.get() as usize);
                (key, Some(value))
            }
            None => (&frame[skip..], None),
        }
    }
}

/// The header of an entry in a [`EntryHeader::DbOperations`] frame: the database on
/// two bytes, the key length on two bytes and the value length on four bytes, or
/// [`DELETION`] for a deletion. The key and the value follow.
const BATCHED_ENTRY_HEADER_SIZE: usize =
    mem::size_of::<Database>() + mem::size_of::<u16>() + mem::size_of::<u32>();

/// The value length of a deletion in a [`EntryHeader::DbOperations`] frame.
const DELETION: u32 = u32::MAX;

/// The largest frame that a [`DbOperationsBatch`] sends, unless the BBQueue max grant is smaller.
const DB_OPERATIONS_BATCH_SIZE: usize = 64 * 1024;

/// Iterates over the operations of a [`EntryHeader::DbOperations`] frame, in the order
/// they were batched: the database, the key, and the value or `None` for a deletion.
pub fn db_operations(frame: &[u8]) -> impl Iterator<Item = (Database, &[u8], Option<&[u8]>)> {
    let mut remaining = &frame[EntryHeader::variant_size()..];
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let (header, rest) = remaining.split_at(BATCHED_ENTRY_HEADER_SIZE);
        let database: Database = checked::pod_read_unaligned(&header[..2]);
        let key_length = u16::from_le_bytes([header[2], header[3]]) as usize;
        let value_length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        let (key, rest) = rest.split_at(key_length);
        let (value, rest) = match value_length {
            DELETION => (None, rest),
            length => {
                let (value, rest) = rest.split_at(length as usize);
                (Some(value), rest)
            }
        };
        remaining = rest;
        Some((database, key, value))
    })
}

#[derive(Debug, Clone, Copy, NoUninit, CheckedBitPattern)]
#[repr(transparent)]
pub struct DeleteVector {
    pub docid: DocumentId,
}

#[derive(Debug, Clone, Copy, NoUninit, CheckedBitPattern)]
#[repr(C)]
/// The embeddings are in the remaining space and represents
/// non-aligned [f32] each with dimensions f32s.
pub struct SetVectors {
    pub docid: DocumentId,
    pub embedder_id: u8,
    _padding: [u8; 3],
}

impl SetVectors {
    fn embeddings_bytes<'a>(frame: &'a FrameGrantR<'_>) -> &'a [u8] {
        let skip = EntryHeader::variant_size() + mem::size_of::<Self>();
        &frame[skip..]
    }

    /// Read all the embeddings and write them into an aligned `f32` Vec.
    pub fn read_all_embeddings_into_vec<'v>(
        &self,
        frame: &FrameGrantR<'_>,
        vec: &'v mut Vec<f32>,
    ) -> &'v [f32] {
        let embeddings_bytes = Self::embeddings_bytes(frame);
        let embeddings_count = embeddings_bytes.len() / mem::size_of::<f32>();
        vec.resize(embeddings_count, 0.0);
        bytemuck::cast_slice_mut(vec.as_mut()).copy_from_slice(embeddings_bytes);
        &vec[..]
    }
}

#[derive(Debug, Clone, Copy, NoUninit, CheckedBitPattern)]
#[repr(C)]
/// The embeddings are in the remaining space and represents
/// non-aligned [f32] each with dimensions f32s.
pub struct SetVector {
    pub docid: DocumentId,
    pub embedder_id: u8,
    pub extractor_id: u8,
    _padding: [u8; 2],
}

impl SetVector {
    fn embeddings_bytes<'a>(frame: &'a FrameGrantR<'_>) -> &'a [u8] {
        let skip = EntryHeader::variant_size() + mem::size_of::<Self>();
        &frame[skip..]
    }

    /// Read the embedding and write it into an aligned `f32` Vec.
    pub fn read_all_embeddings_into_vec<'v>(
        &self,
        frame: &FrameGrantR<'_>,
        vec: &'v mut Vec<f32>,
    ) -> &'v [f32] {
        let embeddings_bytes = Self::embeddings_bytes(frame);
        let embeddings_count = embeddings_bytes.len() / mem::size_of::<f32>();
        vec.resize(embeddings_count, 0.0);
        bytemuck::cast_slice_mut(vec.as_mut()).copy_from_slice(embeddings_bytes);
        &vec[..]
    }
}

#[derive(Debug, Clone, Copy, NoUninit, CheckedBitPattern)]
#[repr(u16)]
pub enum Database {
    Main,
    Documents,
    ExternalDocumentsIds,
    ExactWordDocids,
    FidWordCountDocids,
    WordDocids,
    WordFidDocids,
    WordPairProximityDocids,
    DocidWordPositions,
    WordPositionDocids,
    FacetIdIsNullDocids,
    FacetIdIsEmptyDocids,
    FacetIdExistsDocids,
    FacetIdF64Docids,
    FacetIdStringDocids,
    FieldIdDocidFacetStrings,
    FieldIdDocidFacetF64s,
    VectorEmbedderCategoryId,
}

impl Database {
    pub fn database(&self, index: &Index) -> zerodb_typed::Database<Bytes, Bytes> {
        match self {
            Database::Main => index.main.remap_types(),
            Database::Documents => index.documents.remap_types(),
            Database::ExternalDocumentsIds => index.external_documents_ids.remap_types(),
            Database::ExactWordDocids => index.exact_word_docids.remap_types(),
            Database::WordDocids => index.word_docids.remap_types(),
            Database::WordFidDocids => index.word_fid_docids.remap_types(),
            Database::WordPositionDocids => index.word_position_docids.remap_types(),
            Database::FidWordCountDocids => index.field_id_word_count_docids.remap_types(),
            Database::WordPairProximityDocids => index.word_pair_proximity_docids.remap_types(),
            Database::DocidWordPositions => index.docid_word_positions.remap_types(),
            Database::FacetIdIsNullDocids => index.facet_id_is_null_docids.remap_types(),
            Database::FacetIdIsEmptyDocids => index.facet_id_is_empty_docids.remap_types(),
            Database::FacetIdExistsDocids => index.facet_id_exists_docids.remap_types(),
            Database::FacetIdF64Docids => index.facet_id_f64_docids.remap_types(),
            Database::FacetIdStringDocids => index.facet_id_string_docids.remap_types(),
            Database::FieldIdDocidFacetStrings => index.field_id_docid_facet_strings.remap_types(),
            Database::FieldIdDocidFacetF64s => index.field_id_docid_facet_f64s.remap_types(),
            Database::VectorEmbedderCategoryId => index.embedder_category_id.remap_types(),
        }
    }

    pub fn database_name(&self) -> &'static str {
        match self {
            Database::Main => db_name::MAIN,
            Database::Documents => db_name::DOCUMENTS,
            Database::ExternalDocumentsIds => db_name::EXTERNAL_DOCUMENTS_IDS,
            Database::ExactWordDocids => db_name::EXACT_WORD_DOCIDS,
            Database::WordDocids => db_name::WORD_DOCIDS,
            Database::WordFidDocids => db_name::WORD_FIELD_ID_DOCIDS,
            Database::WordPositionDocids => db_name::WORD_POSITION_DOCIDS,
            Database::FidWordCountDocids => db_name::FIELD_ID_WORD_COUNT_DOCIDS,
            Database::WordPairProximityDocids => db_name::WORD_PAIR_PROXIMITY_DOCIDS,
            Database::DocidWordPositions => db_name::DOCID_WORD_POSITIONS,
            Database::FacetIdIsNullDocids => db_name::FACET_ID_IS_NULL_DOCIDS,
            Database::FacetIdIsEmptyDocids => db_name::FACET_ID_IS_EMPTY_DOCIDS,
            Database::FacetIdExistsDocids => db_name::FACET_ID_EXISTS_DOCIDS,
            Database::FacetIdF64Docids => db_name::FACET_ID_F64_DOCIDS,
            Database::FacetIdStringDocids => db_name::FACET_ID_STRING_DOCIDS,
            Database::FieldIdDocidFacetStrings => db_name::FIELD_ID_DOCID_FACET_STRINGS,
            Database::FieldIdDocidFacetF64s => db_name::FIELD_ID_DOCID_FACET_F64S,
            Database::VectorEmbedderCategoryId => db_name::VECTOR_EMBEDDER_CATEGORY_ID,
        }
    }
}

impl From<FacetKind> for Database {
    fn from(value: FacetKind) -> Self {
        match value {
            FacetKind::Number => Database::FacetIdF64Docids,
            FacetKind::String => Database::FacetIdStringDocids,
            FacetKind::Null => Database::FacetIdIsNullDocids,
            FacetKind::Empty => Database::FacetIdIsEmptyDocids,
            FacetKind::Exists => Database::FacetIdExistsDocids,
        }
    }
}

impl<'b> ExtractorBbqueueSender<'b> {
    pub fn docids<'a, D: DatabaseType>(&'a self) -> WordDocidsSender<'a, 'b, D> {
        WordDocidsSender { sender: self, _marker: PhantomData }
    }

    pub fn facet_docids<'a>(&'a self) -> FacetDocidsSender<'a, 'b> {
        FacetDocidsSender { sender: self }
    }

    pub fn field_id_docid_facet_sender<'a>(&'a self) -> FieldIdDocidFacetSender<'a, 'b> {
        FieldIdDocidFacetSender(self)
    }

    pub fn docid_word_positions<'a>(&'a self) -> DocidWordPositionsSender<'a, 'b> {
        DocidWordPositionsSender(self)
    }

    pub fn documents<'a>(&'a self) -> DocumentsSender<'a, 'b> {
        DocumentsSender(self)
    }

    pub fn embeddings<'a>(&'a self) -> EmbeddingSender<'a, 'b> {
        EmbeddingSender(self)
    }

    pub fn geo<'a>(&'a self) -> GeoSender<'a, 'b> {
        GeoSender(self)
    }

    pub fn geojson<'a>(&'a self) -> GeoJsonSender<'a, 'b> {
        GeoJsonSender(self)
    }

    fn delete_vector(&self, docid: DocumentId) -> crate::Result<()> {
        let max_grant = self.max_grant;
        let refcell = self.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        let payload_header = EntryHeader::DeleteVector(DeleteVector { docid });
        let total_length = EntryHeader::total_delete_vector_size();
        if total_length > max_grant {
            panic!("The entry is larger ({total_length} bytes) than the BBQueue max grant ({max_grant} bytes)");
        }

        // Spin loop to have a frame the size we requested.
        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.sender,
            &self.sent_messages_attempts,
            &self.blocking_sent_messages_attempts,
            |grant| {
                payload_header.serialize_into(grant);
                Ok(())
            },
        )?;

        Ok(())
    }

    fn set_vectors(
        &self,
        docid: u32,
        embedder_id: u8,
        embeddings: &[Vec<f32>],
    ) -> crate::Result<()> {
        let max_grant = self.max_grant;
        let refcell = self.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        // If there are no vectors we specify the dimensions
        // to zero to allocate no extra space at all
        let dimensions = embeddings.first().map_or(0, |emb| emb.len());

        let set_vectors = SetVectors { docid, embedder_id, _padding: [0; 3] };
        let payload_header = EntryHeader::SetVectors(set_vectors);
        let total_length = EntryHeader::total_set_vectors_size(embeddings.len(), dimensions);
        if total_length > max_grant {
            let mut value_file = tempfile::tempfile().map(BufWriter::new)?;
            for embedding in embeddings {
                let mut embedding_bytes = bytemuck::cast_slice(embedding);
                io::copy(&mut embedding_bytes, &mut value_file)?;
            }

            let value_file = value_file.into_inner().map_err(|ie| ie.into_error())?;
            let embeddings = unsafe { Mmap::map(&value_file)? };

            let large_vectors = LargeVectors { docid, embedder_id, embeddings };
            self.sender.send(ReceiverAction::LargeVectors(large_vectors)).unwrap();

            return Ok(());
        }

        // Spin loop to have a frame the size we requested.
        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.sender,
            &self.sent_messages_attempts,
            &self.blocking_sent_messages_attempts,
            |grant| {
                let header_size = payload_header.header_size();
                let (header_bytes, remaining) = grant.split_at_mut(header_size);
                payload_header.serialize_into(header_bytes);

                if dimensions != 0 {
                    let output_iter =
                        remaining.chunks_exact_mut(dimensions * mem::size_of::<f32>());
                    for (embedding, output) in embeddings.iter().zip(output_iter) {
                        output.copy_from_slice(bytemuck::cast_slice(embedding));
                    }
                }

                Ok(())
            },
        )?;

        Ok(())
    }

    fn set_vector_for_extractor(
        &self,
        docid: u32,
        embedder_id: u8,
        extractor_id: u8,
        embedding: Option<Embedding>,
    ) -> crate::Result<()> {
        let max_grant = self.max_grant;
        let refcell = self.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        // If there are no vectors we specify the dimensions
        // to zero to allocate no extra space at all
        let dimensions = embedding.as_ref().map_or(0, |emb| emb.len());

        let set_vector = SetVector { docid, embedder_id, extractor_id, _padding: [0; 2] };
        let payload_header = EntryHeader::SetVector(set_vector);
        let total_length = EntryHeader::total_set_vector_size(dimensions);
        if total_length > max_grant {
            let mut value_file = tempfile::tempfile().map(BufWriter::new)?;
            let embedding = embedding.expect("set_vector without a vector does not fit in RAM");

            let mut embedding_bytes = bytemuck::cast_slice(&embedding);
            io::copy(&mut embedding_bytes, &mut value_file)?;

            let value_file = value_file.into_inner().map_err(|ie| ie.into_error())?;
            let embedding = unsafe { Mmap::map(&value_file)? };

            let large_vectors = LargeVector { docid, embedder_id, extractor_id, embedding };
            self.sender.send(ReceiverAction::LargeVector(large_vectors)).unwrap();

            return Ok(());
        }

        // Spin loop to have a frame the size we requested.
        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.sender,
            &self.sent_messages_attempts,
            &self.blocking_sent_messages_attempts,
            |grant| {
                let header_size = payload_header.header_size();
                let (header_bytes, remaining) = grant.split_at_mut(header_size);
                payload_header.serialize_into(header_bytes);

                if dimensions != 0 {
                    let output_iter =
                        remaining.chunks_exact_mut(dimensions * mem::size_of::<f32>());

                    for (embedding, output) in embedding.iter().zip(output_iter) {
                        output.copy_from_slice(bytemuck::cast_slice(embedding));
                    }
                }

                Ok(())
            },
        )?;

        Ok(())
    }

    fn embedding_status(
        &self,
        name: &str,
        infos: crate::vector::db::EmbedderInfo,
    ) -> crate::Result<()> {
        let bytes = infos.to_bytes().map_err(|_| {
            InternalError::Serialization(crate::SerializationError::Encoding {
                db_name: Some(Database::VectorEmbedderCategoryId.database_name()),
            })
        })?;
        self.write_key_value(Database::VectorEmbedderCategoryId, name.as_bytes(), &bytes)
    }

    fn write_key_value(&self, database: Database, key: &[u8], value: &[u8]) -> crate::Result<()> {
        let key_length = key.len().try_into().ok().and_then(NonZeroU16::new).ok_or_else(|| {
            InternalError::StorePut {
                database_name: database.database_name(),
                key: key.into(),
                value_length: value.len(),
                error: MdbError::BadValSize.into(),
            }
        })?;
        self.write_key_value_with(database, key_length, value.len(), |key_buffer, value_buffer| {
            key_buffer.copy_from_slice(key);
            value_buffer.copy_from_slice(value);
            Ok(())
        })
    }

    fn write_key_value_with<F>(
        &self,
        database: Database,
        key_length: NonZeroU16,
        value_length: usize,
        key_value_writer: F,
    ) -> crate::Result<()>
    where
        F: FnOnce(&mut [u8], &mut [u8]) -> crate::Result<()>,
    {
        let max_grant = self.max_grant;
        let refcell = self.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        let operation = DbOperation { database, key_length: Some(key_length) };
        let payload_header = EntryHeader::DbOperation(operation);
        let total_length = EntryHeader::total_key_value_size(key_length, value_length);
        if total_length > max_grant {
            let mut key_buffer = vec![0; key_length.get() as usize].into_boxed_slice();
            let value_file = tempfile::tempfile()?;
            value_file.set_len(value_length.try_into().unwrap())?;
            let mut mmap_mut = unsafe { MmapMut::map_mut(&value_file)? };

            key_value_writer(&mut key_buffer, &mut mmap_mut)?;

            self.sender
                .send(ReceiverAction::LargeEntry(LargeEntry {
                    database,
                    key: key_buffer,
                    value: mmap_mut.make_read_only()?,
                }))
                .unwrap();

            return Ok(());
        }

        // Spin loop to have a frame the size we requested.
        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.sender,
            &self.sent_messages_attempts,
            &self.blocking_sent_messages_attempts,
            |grant| {
                let header_size = payload_header.header_size();
                let (header_bytes, remaining) = grant.split_at_mut(header_size);
                payload_header.serialize_into(header_bytes);
                let (key_buffer, value_buffer) = remaining.split_at_mut(key_length.get() as usize);
                key_value_writer(key_buffer, value_buffer)
            },
        )?;

        Ok(())
    }

    fn delete_entry(&self, database: Database, key: &[u8]) -> crate::Result<()> {
        let key_length = key.len().try_into().ok().and_then(NonZeroU16::new).ok_or_else(|| {
            InternalError::StoreDeletion {
                database_name: database.database_name(),
                key: key.into(),
                error: MdbError::BadValSize.into(),
            }
        })?;
        self.delete_entry_with(database, key_length, |buffer| {
            buffer.copy_from_slice(key);
            Ok(())
        })
    }

    fn delete_entry_with<F>(
        &self,
        database: Database,
        key_length: NonZeroU16,
        key_writer: F,
    ) -> crate::Result<()>
    where
        F: FnOnce(&mut [u8]) -> crate::Result<()>,
    {
        let max_grant = self.max_grant;
        let refcell = self.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        // For deletion we do not specify the key length,
        // it's in the remaining bytes.
        let operation = DbOperation { database, key_length: None };
        let payload_header = EntryHeader::DbOperation(operation);
        let total_length = EntryHeader::total_key_size(key_length);
        if total_length > max_grant {
            panic!("The entry is larger ({total_length} bytes) than the BBQueue max grant ({max_grant} bytes)");
        }

        // Spin loop to have a frame the size we requested.
        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.sender,
            &self.sent_messages_attempts,
            &self.blocking_sent_messages_attempts,
            |grant| {
                let header_size = payload_header.header_size();
                let (header_bytes, remaining) = grant.split_at_mut(header_size);
                payload_header.serialize_into(header_bytes);
                key_writer(remaining)
            },
        )?;

        Ok(())
    }
}

/// Try to reserve a frame grant of `total_length` by spin
/// looping on the BBQueue buffer, panics if the receiver
/// has been disconnected or send a WakeUp message if necessary.
fn reserve_and_write_grant<F>(
    producer: &mut FrameProducer,
    total_length: usize,
    sender: &flume::Sender<ReceiverAction>,
    sent_messages_attempts: &AtomicUsize,
    blocking_sent_messages_attempts: &AtomicUsize,
    f: F,
) -> crate::Result<()>
where
    F: FnOnce(&mut [u8]) -> crate::Result<()>,
{
    loop {
        // An attempt means trying multiple times
        // whether is succeeded or not.
        sent_messages_attempts.fetch_add(1, atomic::Ordering::Relaxed);

        for _ in 0..10_000 {
            match producer.grant(total_length) {
                Ok(mut grant) => {
                    // We could commit only the used memory.
                    f(&mut grant)?;
                    grant.commit(total_length);

                    // We only send a wake up message when the channel is empty
                    // so that we don't fill the channel with too many WakeUps.
                    if sender.is_empty() {
                        sender.send(ReceiverAction::WakeUp).unwrap();
                    }

                    return Ok(());
                }
                Err(bbqueue::Error::InsufficientSize) => continue,
                Err(e) => unreachable!("{e:?}"),
            }
        }
        if sender.is_disconnected() {
            return Err(Error::InternalError(InternalError::AbortedIndexation));
        }

        // We made an attempt to send a message in the
        // bbqueue channel but it didn't succeed.
        blocking_sent_messages_attempts.fetch_add(1, atomic::Ordering::Relaxed);

        // We prefer to yield and allow the writing thread
        // to do its job, especially beneficial when there
        // is only one CPU core available.
        std::thread::yield_now();
    }
}

/// Groups database operations to send them to the writer as one frame per batch
/// rather than one frame per entry, which spares a BBQueue grant and commit per entry.
///
/// The writer applies the operations in the order they are given. An entry too large
/// for a batch, or with a key that the database refuses, is sent on its own as with
/// [`ExtractorBbqueueSender::write_key_value`] and
/// [`ExtractorBbqueueSender::delete_entry`], after the pending batch so that the order is kept.
///
/// A batch writes to the BBQueue of the thread that sends it: it must be used and
/// flushed on a single thread of the indexing pool. The entries are only sent once
/// the batch is full or [`Self::flush`] is called.
pub struct DbOperationsBatch<'a, 'b> {
    sender: &'a ExtractorBbqueueSender<'b>,
    /// The serialized entries, see [`BATCHED_ENTRY_HEADER_SIZE`].
    entries: Vec<u8>,
    /// The largest frame to send, header included.
    max_frame_size: usize,
}

impl<'a, 'b> DbOperationsBatch<'a, 'b> {
    fn new(sender: &'a ExtractorBbqueueSender<'b>, max_frame_size: usize) -> Self {
        let max_frame_size = max_frame_size.min(sender.max_grant);
        Self { sender, entries: Vec::with_capacity(max_frame_size), max_frame_size }
    }

    pub fn put(&mut self, database: Database, key: &[u8], value: &[u8]) -> crate::Result<()> {
        if self.push(database, key, Some(value))? {
            return Ok(());
        }
        self.flush()?;
        self.sender.write_key_value(database, key, value)
    }

    pub fn delete(&mut self, database: Database, key: &[u8]) -> crate::Result<()> {
        if self.push(database, key, None)? {
            return Ok(());
        }
        self.flush()?;
        self.sender.delete_entry(database, key)
    }

    /// Appends the entry, after sending the batch if the entry does not fit in what is left.
    ///
    /// Returns `false` without appending the entry when it does not fit in a frame of its
    /// own or when its key is empty or too long, so that the caller sends it on its own.
    fn push(
        &mut self,
        database: Database,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> crate::Result<bool> {
        let key_length = match u16::try_from(key.len()) {
            Ok(length) if length != 0 => length,
            _ => return Ok(false),
        };
        let entry_size = BATCHED_ENTRY_HEADER_SIZE + key.len() + value.map_or(0, <[u8]>::len);
        let header_size = EntryHeader::DbOperations.header_size();
        if header_size + entry_size > self.max_frame_size {
            return Ok(false);
        }
        if header_size + self.entries.len() + entry_size > self.max_frame_size {
            self.flush()?;
        }

        // The value fits in a frame, so its length is smaller than `DELETION`.
        let value_length = value.map_or(DELETION, |value| value.len() as u32);
        self.entries.extend_from_slice(bytemuck::bytes_of(&database));
        self.entries.extend_from_slice(&key_length.to_le_bytes());
        self.entries.extend_from_slice(&value_length.to_le_bytes());
        self.entries.extend_from_slice(key);
        self.entries.extend_from_slice(value.unwrap_or_default());
        Ok(true)
    }

    /// Sends the pending entries to the writer as one frame.
    pub fn flush(&mut self) -> crate::Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let refcell = self.sender.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        let payload_header = EntryHeader::DbOperations;
        let header_size = payload_header.header_size();
        let entries = &self.entries;
        reserve_and_write_grant(
            &mut producer,
            header_size + entries.len(),
            &self.sender.sender,
            &self.sender.sent_messages_attempts,
            &self.sender.blocking_sent_messages_attempts,
            |grant| {
                let (header_bytes, remaining) = grant.split_at_mut(header_size);
                payload_header.serialize_into(header_bytes);
                remaining.copy_from_slice(entries);
                Ok(())
            },
        )?;

        self.entries.clear();
        Ok(())
    }
}

pub enum ExactWordDocids {}
pub enum FidWordCountDocids {}
pub enum WordDocids {}
pub enum WordFidDocids {}
pub enum WordPairProximityDocids {}
pub enum WordPositionDocids {}

pub trait DatabaseType {
    const DATABASE: Database;
}

impl DatabaseType for ExactWordDocids {
    const DATABASE: Database = Database::ExactWordDocids;
}

impl DatabaseType for FidWordCountDocids {
    const DATABASE: Database = Database::FidWordCountDocids;
}

impl DatabaseType for WordDocids {
    const DATABASE: Database = Database::WordDocids;
}

impl DatabaseType for WordFidDocids {
    const DATABASE: Database = Database::WordFidDocids;
}

impl DatabaseType for WordPairProximityDocids {
    const DATABASE: Database = Database::WordPairProximityDocids;
}

impl DatabaseType for WordPositionDocids {
    const DATABASE: Database = Database::WordPositionDocids;
}

#[derive(Clone, Copy)]
pub struct WordDocidsSender<'a, 'b, D> {
    sender: &'a ExtractorBbqueueSender<'b>,
    _marker: PhantomData<D>,
}

impl<'a, 'b, D: DatabaseType> WordDocidsSender<'a, 'b, D> {
    pub fn write(&self, key: &[u8], bitmap: &RoaringBitmap) -> crate::Result<()> {
        let value_length = CboRoaringBitmapCodec::serialized_size(bitmap);
        let key_length = key.len().try_into().ok().and_then(NonZeroU16::new).ok_or_else(|| {
            InternalError::StorePut {
                database_name: D::DATABASE.database_name(),
                key: key.into(),
                value_length,
                error: MdbError::BadValSize.into(),
            }
        })?;
        self.sender.write_key_value_with(
            D::DATABASE,
            key_length,
            value_length,
            |key_buffer, value_buffer| {
                key_buffer.copy_from_slice(key);
                CboRoaringBitmapCodec::serialize_into_writer(bitmap, value_buffer)?;
                Ok(())
            },
        )
    }

    pub fn delete(&self, key: &[u8]) -> crate::Result<()> {
        self.sender.delete_entry(D::DATABASE, key)
    }

    /// A batch to send many entries at once, see [`DbOperationsBatch`].
    pub fn batch(&self) -> DbOperationsBatch<'a, 'b> {
        DbOperationsBatch::new(self.sender, DB_OPERATIONS_BATCH_SIZE)
    }
}

#[derive(Clone, Copy)]
pub struct FacetDocidsSender<'a, 'b> {
    sender: &'a ExtractorBbqueueSender<'b>,
}

impl<'a, 'b> FacetDocidsSender<'a, 'b> {
    pub fn write(&self, key: &[u8], bitmap: &RoaringBitmap) -> crate::Result<()> {
        let (facet_kind, key) = FacetKind::extract_from_key(key);
        let database = Database::from(facet_kind);

        let value_length = CboRoaringBitmapCodec::serialized_size(bitmap);
        let value_length = match facet_kind {
            // We must take the facet group size into account
            // when we serialize strings and numbers.
            FacetKind::Number | FacetKind::String => value_length + 1,
            FacetKind::Null | FacetKind::Empty | FacetKind::Exists => value_length,
        };
        let key_length = key.len().try_into().ok().and_then(NonZeroU16::new).ok_or_else(|| {
            InternalError::StorePut {
                database_name: database.database_name(),
                key: key.into(),
                value_length,
                error: MdbError::BadValSize.into(),
            }
        })?;

        self.sender.write_key_value_with(
            database,
            key_length,
            value_length,
            |key_out, value_out| {
                key_out.copy_from_slice(key);

                let value_out = match facet_kind {
                    // We must take the facet group size into account
                    // when we serialize strings and numbers.
                    FacetKind::String | FacetKind::Number => {
                        let (first, remaining) = value_out.split_first_mut().unwrap();
                        *first = 1;
                        remaining
                    }
                    FacetKind::Null | FacetKind::Empty | FacetKind::Exists => value_out,
                };

                CboRoaringBitmapCodec::serialize_into_writer(bitmap, value_out)?;

                Ok(())
            },
        )
    }

    pub fn delete(&self, key: &[u8]) -> crate::Result<()> {
        let (facet_kind, key) = FacetKind::extract_from_key(key);
        let database = Database::from(facet_kind);
        self.sender.delete_entry(database, key)
    }

    /// A batch to send many entries at once, see [`DbOperationsBatch`]. Unlike the
    /// methods of this sender, the batch takes keys without their [`FacetKind`].
    pub fn batch(&self) -> DbOperationsBatch<'a, 'b> {
        DbOperationsBatch::new(self.sender, DB_OPERATIONS_BATCH_SIZE)
    }
}

#[derive(Clone, Copy)]
pub struct FieldIdDocidFacetSender<'a, 'b>(&'a ExtractorBbqueueSender<'b>);

impl FieldIdDocidFacetSender<'_, '_> {
    pub fn write_facet_string(&self, key: &[u8], value: &[u8]) -> crate::Result<()> {
        debug_assert!(FieldDocIdFacetStringCodec::bytes_decode(key).is_ok());
        self.0.write_key_value(Database::FieldIdDocidFacetStrings, key, value)
    }

    pub fn write_facet_f64(&self, key: &[u8]) -> crate::Result<()> {
        debug_assert!(FieldDocIdFacetF64Codec::bytes_decode(key).is_ok());
        self.0.write_key_value(Database::FieldIdDocidFacetF64s, key, &[])
    }

    pub fn delete_facet_string(&self, key: &[u8]) -> crate::Result<()> {
        debug_assert!(FieldDocIdFacetStringCodec::bytes_decode(key).is_ok());
        self.0.delete_entry(Database::FieldIdDocidFacetStrings, key)
    }

    pub fn delete_facet_f64(&self, key: &[u8]) -> crate::Result<()> {
        debug_assert!(FieldDocIdFacetF64Codec::bytes_decode(key).is_ok());
        self.0.delete_entry(Database::FieldIdDocidFacetF64s, key)
    }
}

/// Sends the positions of the words of documents, see [`crate::docid_word_positions`].
#[derive(Clone, Copy)]
pub struct DocidWordPositionsSender<'a, 'b>(&'a ExtractorBbqueueSender<'b>);

impl DocidWordPositionsSender<'_, '_> {
    pub fn write(&self, docid: DocumentId, positions: &[u8]) -> crate::Result<()> {
        self.0.write_key_value(Database::DocidWordPositions, &docid.to_be_bytes(), positions)
    }

    pub fn delete(&self, docid: DocumentId) -> crate::Result<()> {
        self.0.delete_entry(Database::DocidWordPositions, &docid.to_be_bytes())
    }
}

#[derive(Clone, Copy)]
pub struct DocumentsSender<'a, 'b>(&'a ExtractorBbqueueSender<'b>);

impl<'a, 'b> DocumentsSender<'a, 'b> {
    /// Writes a document, compressed with `compressor` when the index compresses its
    /// documents. `buffer` holds the compressed document and is reused between calls.
    pub fn write(
        &self,
        docid: DocumentId,
        external_id: String,
        document: &KvReaderFieldId,
        compressor: Option<&DocumentCompressor>,
        buffer: &mut Vec<u8>,
    ) -> crate::Result<()> {
        let entry = match compressor {
            Some(compressor) => {
                compressor.compress_into(document.as_bytes(), buffer)?;
                buffer.as_slice()
            }
            None => document.as_bytes(),
        };
        self.0.write_key_value(Database::Documents, &docid.to_be_bytes(), entry)?;
        self.0.write_key_value(
            Database::ExternalDocumentsIds,
            external_id.as_bytes(),
            &docid.to_be_bytes(),
        )
    }

    pub fn delete(&self, docid: DocumentId, external_id: String) -> crate::Result<()> {
        self.0.delete_entry(Database::Documents, &docid.to_be_bytes())?;
        self.0.delete_vector(docid)?;
        self.0.delete_entry(Database::ExternalDocumentsIds, external_id.as_bytes())
    }

    /// A batch to send many entries at once, see [`DbOperationsBatch`].
    pub fn batch(&self) -> DbOperationsBatch<'a, 'b> {
        DbOperationsBatch::new(self.0, DB_OPERATIONS_BATCH_SIZE)
    }

    /// Sends the writes recorded in `writes` (see [`DocumentWrites`]), in the order they
    /// were recorded, through `batch`. The caller flushes the batch.
    pub fn send_writes(
        &self,
        writes: &[u8],
        batch: &mut DbOperationsBatch<'_, '_>,
    ) -> crate::Result<()> {
        for write in DocumentWrites::iter(writes) {
            let key = write.docid.to_be_bytes();
            match write.document {
                Some(document) => {
                    batch.put(Database::Documents, &key, document)?;
                    batch.put(Database::ExternalDocumentsIds, write.external_id, &key)?;
                }
                None => {
                    batch.delete(Database::Documents, &key)?;
                    // The vector deletion is a frame of its own, sent after the pending batch.
                    batch.flush()?;
                    self.0.delete_vector(write.docid)?;
                    batch.delete(Database::ExternalDocumentsIds, write.external_id)?;
                }
            }
        }
        Ok(())
    }
}

/// The writes of [`DocumentsSender::write`] and [`DocumentsSender::delete`], kept in
/// memory to be sent later with [`DocumentsSender::send_writes`], in the same order.
///
/// Each write is a tag byte (`DOCUMENT_WRITE` or `DOCUMENT_DELETE`), the document id on
/// four bytes, the length of the external id on four bytes and the external id, then for
/// a write the length of the stored document on four bytes and the stored document. The
/// lengths are little-endian.
#[derive(Default)]
pub struct DocumentWrites(Vec<u8>);

const DOCUMENT_WRITE: u8 = 0;
const DOCUMENT_DELETE: u8 = 1;

/// One write read back from a [`DocumentWrites`]: no `document` means a deletion.
struct DocumentWrite<'a> {
    docid: DocumentId,
    external_id: &'a [u8],
    document: Option<&'a [u8]>,
}

impl DocumentWrites {
    /// Records a document, compressed with `compressor` when the index compresses its
    /// documents. `buffer` holds the compressed document and is reused between calls.
    pub fn write(
        &mut self,
        docid: DocumentId,
        external_id: &str,
        document: &KvReaderFieldId,
        compressor: Option<&DocumentCompressor>,
        buffer: &mut Vec<u8>,
    ) -> crate::Result<()> {
        let entry = match compressor {
            Some(compressor) => {
                compressor.compress_into(document.as_bytes(), buffer)?;
                buffer.as_slice()
            }
            None => document.as_bytes(),
        };
        self.push_header(DOCUMENT_WRITE, docid, external_id);
        self.0.extend_from_slice(&Self::length(entry.len())?.to_le_bytes());
        self.0.extend_from_slice(entry);
        Ok(())
    }

    pub fn delete(&mut self, docid: DocumentId, external_id: &str) {
        self.push_header(DOCUMENT_DELETE, docid, external_id);
    }

    /// Takes the recorded writes out, leaving an empty buffer.
    pub fn take(&mut self) -> Vec<u8> {
        mem::take(&mut self.0)
    }

    fn push_header(&mut self, tag: u8, docid: DocumentId, external_id: &str) {
        // An external id is at most 511 bytes long, its length always fits.
        let external_id_length = external_id.len() as u32;
        self.0.push(tag);
        self.0.extend_from_slice(&docid.to_be_bytes());
        self.0.extend_from_slice(&external_id_length.to_le_bytes());
        self.0.extend_from_slice(external_id.as_bytes());
    }

    fn length(length: usize) -> crate::Result<u32> {
        u32::try_from(length).map_err(|_| {
            InternalError::StorePut {
                database_name: db_name::DOCUMENTS,
                key: Default::default(),
                value_length: length,
                error: MdbError::BadValSize.into(),
            }
            .into()
        })
    }

    fn iter(mut bytes: &[u8]) -> impl Iterator<Item = DocumentWrite<'_>> {
        fn take<'a>(bytes: &mut &'a [u8], length: usize) -> &'a [u8] {
            let (head, tail) = bytes.split_at(length);
            *bytes = tail;
            head
        }
        fn take_u32(bytes: &mut &[u8]) -> u32 {
            u32::from_le_bytes(take(bytes, 4).try_into().unwrap())
        }

        std::iter::from_fn(move || {
            let (&tag, rest) = bytes.split_first()?;
            bytes = rest;
            let docid = DocumentId::from_be_bytes(take(&mut bytes, 4).try_into().unwrap());
            let external_id_length = take_u32(&mut bytes) as usize;
            let external_id = take(&mut bytes, external_id_length);
            let document = match tag {
                DOCUMENT_WRITE => {
                    let length = take_u32(&mut bytes) as usize;
                    Some(take(&mut bytes, length))
                }
                _ => None,
            };
            Some(DocumentWrite { docid, external_id, document })
        })
    }
}

#[derive(Clone, Copy)]
pub struct EmbeddingSender<'a, 'b>(&'a ExtractorBbqueueSender<'b>);

impl EmbeddingSender<'_, '_> {
    pub fn set_vectors(
        &self,
        docid: DocumentId,
        embedder_id: u8,
        embeddings: Vec<Embedding>,
    ) -> crate::Result<()> {
        self.0.set_vectors(docid, embedder_id, &embeddings[..])
    }

    pub fn set_vector(
        &self,
        docid: DocumentId,
        embedder_id: u8,
        extractor_id: u8,
        embedding: Option<Embedding>,
    ) -> crate::Result<()> {
        self.0.set_vector_for_extractor(docid, embedder_id, extractor_id, embedding)
    }

    pub(crate) fn embedding_status(
        &self,
        name: &str,
        infos: crate::vector::db::EmbedderInfo,
    ) -> crate::Result<()> {
        self.0.embedding_status(name, infos)
    }
}

#[derive(Clone, Copy)]
pub struct GeoSender<'a, 'b>(&'a ExtractorBbqueueSender<'b>);

impl GeoSender<'_, '_> {
    pub fn set_rtree(&self, value: Mmap) -> StdResult<(), SendError<()>> {
        self.0
            .sender
            .send(ReceiverAction::LargeEntry(LargeEntry {
                database: Database::Main,
                key: GEO_RTREE_KEY.to_string().into_bytes().into_boxed_slice(),
                value,
            }))
            .map_err(|_| SendError(()))
    }

    pub fn set_geo_faceted(&self, bitmap: &RoaringBitmap) -> crate::Result<()> {
        let database = Database::Main;
        let value_length = bitmap.serialized_size();
        let key = GEO_FACETED_DOCUMENTS_IDS_KEY.as_bytes();
        let key_length = key.len().try_into().ok().and_then(NonZeroU16::new).ok_or_else(|| {
            InternalError::StorePut {
                database_name: database.database_name(),
                key: key.into(),
                value_length,
                error: MdbError::BadValSize.into(),
            }
        })?;

        self.0.write_key_value_with(
            database,
            key_length,
            value_length,
            |key_buffer, value_buffer| {
                key_buffer.copy_from_slice(key);
                bitmap.serialize_into(value_buffer)?;
                Ok(())
            },
        )
    }
}

#[derive(Clone, Copy)]
pub struct GeoJsonSender<'a, 'b>(&'a ExtractorBbqueueSender<'b>);

impl GeoJsonSender<'_, '_> {
    pub fn insert_geojson(&self, docid: DocumentId, mut value: &[u8]) -> crate::Result<()> {
        let max_grant = self.0.max_grant;
        let refcell = self.0.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        let payload_header = EntryHeader::CelluliteItem(docid);
        let value_length = value.len();
        let total_length = EntryHeader::total_cellulite_item_size(value_length);
        if total_length > max_grant {
            let mut value_file = tempfile::tempfile().map(BufWriter::new)?;
            io::copy(&mut value, &mut value_file)?;

            let value_file = value_file.into_inner().map_err(|ie| ie.into_error())?;
            let geojson = unsafe { Mmap::map(&value_file)? }; // Safe because the file is never modified

            let large_geojson = LargeGeoJson { docid, geojson };
            self.0.sender.send(ReceiverAction::LargeGeoJson(large_geojson)).unwrap();

            return Ok(());
        }

        // Spin loop to have a frame the size we requested.
        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.0.sender,
            &self.0.sent_messages_attempts,
            &self.0.blocking_sent_messages_attempts,
            |grant| {
                let header_size = payload_header.header_size();
                let (header_bytes, remaining) = grant.split_at_mut(header_size);
                payload_header.serialize_into(header_bytes);
                remaining.copy_from_slice(value);
                Ok(())
            },
        )?;

        Ok(())
    }

    pub fn delete_geojson(&self, docid: DocumentId) -> crate::Result<()> {
        let refcell = self.0.producers.get().unwrap();
        let mut producer = refcell.0.borrow_mut_or_yield();

        let payload_header = EntryHeader::CelluliteRemove(docid);
        let total_length = EntryHeader::total_cellulite_remove_size();

        reserve_and_write_grant(
            &mut producer,
            total_length,
            &self.0.sender,
            &self.0.sent_messages_attempts,
            &self.0.blocking_sent_messages_attempts,
            |grant| {
                payload_header.serialize_into(grant);
                Ok(())
            },
        )?;

        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::{
        db_operations, extractor_writer_bbqueue, Database, DbOperationsBatch, EntryHeader,
        ReceiverAction, WriterBbqueueReceiver,
    };

    type Operation = (u16, Vec<u8>, Option<Vec<u8>>);

    /// Reads what the writer would receive so far, in the order it would apply it.
    fn receive(receiver: &mut WriterBbqueueReceiver<'_>, received: &mut Vec<Operation>) -> usize {
        let mut batch_frames = 0;
        // A batch is flushed before an entry sent on its own, so the frames come first.
        while let Some(frame) = receiver.recv_frame() {
            match frame.header() {
                EntryHeader::DbOperation(operation) => {
                    let (key, value) = operation.key_value(frame.frame());
                    received.push((operation.database as u16, key.to_vec(), value.map(Vec::from)));
                }
                EntryHeader::DbOperations => {
                    batch_frames += 1;
                    for (database, key, value) in db_operations(frame.frame()) {
                        received.push((database as u16, key.to_vec(), value.map(Vec::from)));
                    }
                }
                header => panic!("unexpected frame {header:?}"),
            }
        }
        while let Ok(action) = receiver.receiver.try_recv() {
            match action {
                ReceiverAction::WakeUp => (),
                ReceiverAction::LargeEntry(entry) => received.push((
                    entry.database as u16,
                    entry.key.to_vec(),
                    Some(entry.value.to_vec()),
                )),
                other => panic!("unexpected action {other:?}"),
            }
        }
        batch_frames
    }

    /// A batch delivers the same operations, in the same order, as one frame per entry
    /// would: across databases, with deletions, and with entries too large for a batch
    /// or for a frame in the middle of small ones.
    #[test]
    fn a_batch_keeps_the_operations_and_their_order() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        pool.install(|| {
            let mut bbbuffers = Vec::new();
            let (sender, mut receiver) = extractor_writer_bbqueue(&mut bbbuffers, 1024 * 1024, 16);
            let mut batch = DbOperationsBatch::new(&sender, 256);

            let databases = [
                Database::FacetIdStringDocids,
                Database::FacetIdF64Docids,
                Database::FacetIdExistsDocids,
            ];
            let mut operations: Vec<(Database, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
            for i in 0..200u32 {
                let database = databases[i as usize % databases.len()];
                let key = format!("key-{i:04}").into_bytes();
                let value = match i {
                    _ if i % 5 == 0 => None,
                    // Larger than a batch, sent as a frame of its own.
                    50 | 51 => Some(vec![b'm'; 1_000]),
                    // Larger than the max grant, sent as a large entry.
                    120 => Some(vec![b'l'; 600 * 1024]),
                    _ => Some(i.to_be_bytes().repeat(1 + i as usize % 7)),
                };
                operations.push((database, key, value));
            }

            let mut received = Vec::new();
            let mut batch_frames = 0;
            for (database, key, value) in &operations {
                match value {
                    Some(value) => batch.put(*database, key, value).unwrap(),
                    None => batch.delete(*database, key).unwrap(),
                }
                batch_frames += receive(&mut receiver, &mut received);
            }
            // Nothing leaves before the batch is full or flushed.
            let before_flush = received.len();
            batch.flush().unwrap();
            batch_frames += receive(&mut receiver, &mut received);
            assert!(received.len() > before_flush);

            let expected: Vec<Operation> = operations
                .into_iter()
                .map(|(database, key, value)| (database as u16, key, value))
                .collect();
            assert_eq!(received.len(), expected.len());
            assert!(received == expected, "the writer receives other operations");
            assert!(
                batch_frames > 1 && batch_frames < expected.len() / 4,
                "{batch_frames} batches"
            );

            // An empty key is refused as a single entry is, and leaves the batch usable.
            assert!(batch.put(Database::FacetIdStringDocids, b"", b"value").is_err());
            assert!(batch.delete(Database::FacetIdStringDocids, b"").is_err());
            batch.put(Database::FacetIdStringDocids, b"after", b"value").unwrap();
            batch.flush().unwrap();
            let mut received = Vec::new();
            receive(&mut receiver, &mut received);
            let expected =
                (Database::FacetIdStringDocids as u16, b"after".to_vec(), Some(b"value".to_vec()));
            assert_eq!(received, [expected]);
        });
    }
}
