//! External sort for individual posting changes. Only offsets and key prefixes
//! move during sorting. A run contains each key once followed by its changes.
//! The existing bucket merge combines runs and in-memory postings.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use memmap2::MmapMut;

use super::{DelAdd, DelAddRoaringBitmap};
use crate::Result;

// Per active sorter, at most 2 MiB of keys and changes and 1 MiB of offsets.
// No buffers or files for buckets which only update existing keys.
const BYTES: usize = 2 * 1024 * 1024;
const ENTRIES: usize = 65_536;
const CHANGE: usize = 5;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Entry {
    prefix: u64,
    start: u32,
    len: u32,
}

impl Entry {
    fn key<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.start as usize..(self.start + self.len) as usize]
    }

    fn change<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        let start = (self.start + self.len) as usize;
        &data[start..start + CHANGE]
    }
}

#[derive(Default)]
pub(super) struct Sorter {
    // A private anonymous mapping avoids retaining dirty sort buffers in
    // allocator arenas while the next phase touches the index files.
    buffer: Option<MmapMut>,
    count: usize,
    used: usize,
    file: Option<File>,
    ends: Vec<u64>,
}

const INDEX_BYTES: usize = ENTRIES * size_of::<Entry>();

// The first bytes of a record describe the shared prefix, suffix length
// and posting count. Most suffixes and counts need just one byte.
fn write_size(writer: &mut impl Write, n: usize) -> io::Result<()> {
    if n < 255 {
        writer.write_u8(n as u8)
    } else {
        writer.write_u8(255)?;
        writer.write_u32::<LittleEndian>(n as u32)
    }
}

fn read_size(reader: &mut impl Read) -> io::Result<usize> {
    match reader.read_u8()? {
        255 => Ok(reader.read_u32::<LittleEndian>()? as usize),
        n => Ok(n as usize),
    }
}

impl Sorter {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn push(&mut self, key: &[u8], side: DelAdd, id: u32) -> Result<()> {
        if key.len() > BYTES - CHANGE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "oversized posting key").into());
        }
        let end = key.len() + CHANGE;
        if self.count == ENTRIES || self.used + end > BYTES {
            self.flush()?;
        }
        let buffer = match &mut self.buffer {
            Some(buffer) => buffer,
            None => self.buffer.insert(MmapMut::map_anon(INDEX_BYTES + BYTES)?),
        };
        let (index, data) = buffer.split_at_mut(INDEX_BYTES);
        let mut prefix = [0; 8];
        let n = key.len().min(8);
        prefix[..n].copy_from_slice(&key[..n]);
        bytemuck::cast_slice_mut::<_, Entry>(index)[self.count] = Entry {
            prefix: u64::from_be_bytes(prefix),
            start: self.used as u32,
            len: key.len() as u32,
        };
        let record = &mut data[self.used..self.used + end];
        record[..key.len()].copy_from_slice(key);
        record[key.len()] = side as u8;
        record[key.len() + 1..].copy_from_slice(&id.to_le_bytes());
        self.count += 1;
        self.used += end;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.count == 0 {
            return Ok(());
        }
        let (index, data) = self.buffer.as_mut().unwrap().split_at_mut(INDEX_BYTES);
        let entries = &mut bytemuck::cast_slice_mut::<_, Entry>(index)[..self.count];
        entries.sort_unstable_by(|a, b| {
            a.prefix.cmp(&b.prefix).then_with(|| a.key(data).cmp(b.key(data)))
        });
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(tempfile::tempfile()?),
        };
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let mut previous: &[u8] = &[];
        for group in entries.chunk_by(|a, b| a.prefix == b.prefix && a.key(data) == b.key(data)) {
            let key = group[0].key(data);
            let shared = previous.iter().zip(key).take(255).take_while(|(a, b)| a == b).count();
            writer.write_u8(shared as u8)?;
            write_size(&mut writer, key.len() - shared)?;
            write_size(&mut writer, group.len())?;
            writer.write_all(&key[shared..])?;
            previous = key;
            for e in group {
                writer.write_all(e.change(data))?;
            }
        }
        writer.flush()?;
        self.ends.push(writer.stream_position()?);
        self.used = 0;
        self.count = 0;
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Vec<Cursor>> {
        self.flush()?;
        drop(self.buffer);
        let Some(file) = self.file else { return Ok(Vec::new()) };
        // One anonymous file per sorter, even if it produced many runs.
        let file = Arc::new(Mutex::new(file));
        let capacity = (256 * 1024 / self.ends.len()).clamp(4096, 32768);
        let mut pos = 0;
        Ok(self
            .ends
            .into_iter()
            .map(|end| {
                let run = Run { file: file.clone(), pos, end };
                pos = end;
                Cursor {
                    reader: BufReader::with_capacity(capacity, run),
                    record: Vec::new(),
                    key_len: 0,
                }
            })
            .collect())
    }
}

// Seek and read together so a buffer refill cannot use another run's position.
// A bucket normally consumes its cursors on the same thread.
struct Run {
    file: Arc<Mutex<File>>,
    pos: u64,
    end: u64,
}

impl Read for Run {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = (self.end - self.pos).min(buf.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        let mut file =
            self.file.lock().map_err(|_| io::Error::other("posting file lock poisoned"))?;
        file.seek(SeekFrom::Start(self.pos))?;
        let n = file.read(&mut buf[..len])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.pos += n as u64;
        Ok(n)
    }
}

pub(super) struct Cursor {
    reader: BufReader<Run>,
    record: Vec<u8>,
    key_len: usize,
}

impl Cursor {
    pub(super) fn current(&self) -> Option<(&[u8], &[u8])> {
        (!self.record.is_empty()).then(|| self.record.split_at(self.key_len))
    }

    pub(super) fn move_on_next(&mut self) -> io::Result<Option<(&[u8], &[u8])>> {
        let run = self.reader.get_ref();
        if self.reader.buffer().is_empty() && run.pos == run.end {
            self.record.clear();
            return Ok(None);
        }
        let shared = self.reader.read_u8()? as usize;
        let suffix = read_size(&mut self.reader)?;
        let count = read_size(&mut self.reader)?;
        if shared > self.key_len
            || !(1..=ENTRIES).contains(&count)
            || suffix > BYTES - count * CHANGE - shared
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid posting record"));
        }
        self.key_len = shared + suffix;
        self.record.resize(self.key_len + count * CHANGE, 0);
        self.reader.read_exact(&mut self.record[shared..])?;
        Ok(self.current())
    }
}

// Changes are sets on each side. A document can be deleted and added for
// the same key in one batch, so neither side supersedes the other.
pub(super) fn merge_into(output: &mut DelAddRoaringBitmap, bytes: &[u8]) -> Result<()> {
    let (changes, tail) = bytes.as_chunks::<CHANGE>();
    if !tail.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "partial posting change").into());
    }
    for &[op, a, b, c, d] in changes {
        let id = u32::from_le_bytes([a, b, c, d]);
        match op {
            0 => output.insert_del_u32(id),
            1 => output.insert_add_u32(id),
            _ => {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidData, "unknown posting operation").into()
                )
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::new::extract::cache::{
        merge_caches_by_source, merge_caches_sorted, transpose_and_freeze_caches, BalancedCaches,
    };
    use bumpalo::Bump;
    use std::collections::BTreeMap;

    #[test]
    fn interleaved_runs_and_in_memory_entries() {
        // Force two runs with identical keys, including NULs, equal prefixes
        // and a hot key spanning several reader buffers. Keep a second
        // source in memory. Both merge orders must emit each key once.
        for ordered in [false, true] {
            let a = Bump::new();
            let b = Bump::new();
            let mut caches =
                [BalancedCaches::new_in(1, Some(0), &a), BalancedCaches::new_in(1, None, &b)];
            let keys: &[&[u8]] = &[b"", b"a", b"a\0", b"prefix00z", b"prefix00a", b"\xff"];
            for i in 0..(ENTRIES * 2 + 23) {
                let key = keys[i % keys.len()];
                caches[0].insert_add_u32(key, i as u32).unwrap();
            }
            for key in keys {
                caches[0].insert_del_u32(key, u32::MAX).unwrap();
                caches[0].insert_del_u32(key, u32::MAX).unwrap();
                caches[1].insert_add_u32(key, u32::MAX).unwrap();
                caches[1].insert_del_u32(key, 0).unwrap();
            }
            let mut buckets = transpose_and_freeze_caches(&mut caches, ordered).unwrap();
            let bucket = buckets.pop().unwrap();
            let mut seen = BTreeMap::new();
            let mut record = |key: &[u8], bitmap: DelAddRoaringBitmap| {
                assert!(seen.insert(key.to_vec(), bitmap).is_none());
                Ok(())
            };
            if ordered {
                merge_caches_sorted(bucket, &mut record).unwrap();
            } else {
                merge_caches_by_source(bucket, &mut record).unwrap();
            }
            assert_eq!(seen.len(), keys.len());
            for (offset, key) in keys.iter().enumerate() {
                let postings = &seen[*key];
                let add = postings.add.as_ref().unwrap();
                let expected = (offset..ENTRIES * 2 + 23)
                    .step_by(keys.len())
                    .map(|i| i as u32)
                    .chain([u32::MAX]);
                assert!(add.iter().eq(expected));
                assert!(postings.del.as_ref().unwrap().iter().eq([0, u32::MAX]));
            }
        }
    }

    #[test]
    fn long_keys_and_prefixes_round_trip() {
        let mut sorter = Sorter::new();
        let keys = [vec![42; 255], vec![42; 511], vec![42; 1024]];
        for key in keys.iter().rev() {
            sorter.push(key, DelAdd::Deletion, u32::MAX).unwrap();
        }
        let mut cursor = sorter.finish().unwrap().pop().unwrap();
        for key in keys {
            let (stored, value) = cursor.move_on_next().unwrap().unwrap();
            assert_eq!(stored, key);
            let mut output = DelAddRoaringBitmap::empty();
            merge_into(&mut output, value).unwrap();
            assert!(output.del.unwrap().contains(u32::MAX));
        }
        assert!(cursor.move_on_next().unwrap().is_none());
    }

    #[test]
    fn truncated_run_is_an_error() {
        let mut sorter = Sorter::new();
        sorter.push(b"key", DelAdd::Addition, 1).unwrap();
        sorter.flush().unwrap();
        sorter.file.as_ref().unwrap().set_len(10).unwrap();
        let mut cursor = sorter.finish().unwrap().pop().unwrap();
        assert_eq!(cursor.move_on_next().unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}
