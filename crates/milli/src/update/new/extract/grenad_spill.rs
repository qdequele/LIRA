//! Original Grenad backend for posting caches.

use std::fs::File;
use std::io::BufReader;
use std::mem;

use grenad::ReaderCursor;
use roaring::RoaringBitmap;

use super::{DelAdd, DelAddRoaringBitmap};
use crate::update::del_add::KvWriterDelAdd;
use crate::update::new::KvReaderDelAdd;
use crate::update::MergeDeladdCboRoaringBitmaps;
use crate::{CboRoaringBitmapCodec, Result};

pub(super) type Cursor = ReaderCursor<BufReader<File>>;

pub(super) struct Sorter {
    sorter: grenad::Sorter<MergeDeladdCboRoaringBitmaps>,
    value: Vec<u8>,
    bitmap: Vec<u8>,
}

impl Sorter {
    pub(super) fn new() -> Self {
        let mut builder = grenad::SorterBuilder::new(MergeDeladdCboRoaringBitmaps);
        builder.dump_threshold(0).allow_realloc(false);
        Self { sorter: builder.build(), value: Vec::new(), bitmap: Vec::new() }
    }

    pub(super) fn push(&mut self, key: &[u8], side: DelAdd, id: u32) -> Result<()> {
        self.value.clear();
        self.bitmap.clear();
        CboRoaringBitmapCodec::serialize_into_vec(&RoaringBitmap::from([id]), &mut self.bitmap);
        let mut writer = KvWriterDelAdd::new(&mut self.value);
        writer.insert(side, &self.bitmap)?;
        self.sorter.insert(key, writer.into_inner().unwrap()).map_err(Into::into)
    }

    pub(super) fn finish(self) -> Result<Vec<Cursor>> {
        self.sorter
            .into_reader_cursors()?
            .into_iter()
            .map(|cursor| {
                let reader = grenad::Reader::new(BufReader::new(cursor.into_inner()))?;
                reader.into_cursor().map_err(Into::into)
            })
            .collect()
    }
}

pub(super) fn merge_into(output: &mut DelAddRoaringBitmap, bytes: &[u8]) -> Result<()> {
    let reader = KvReaderDelAdd::from_slice(bytes);
    let del =
        reader.get(DelAdd::Deletion).map(CboRoaringBitmapCodec::deserialize_from).transpose()?;
    let add =
        reader.get(DelAdd::Addition).map(CboRoaringBitmapCodec::deserialize_from).transpose()?;
    *output = mem::take(output).merge(DelAddRoaringBitmap { del, add });
    Ok(())
}
