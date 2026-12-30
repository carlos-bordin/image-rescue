//! Random access to the imaged disk (browsing, layout planning): the maps are loaded once and
//! decoded packs are kept in a small LRU cache.

use crate::codec;
use crate::error::{Error, Result};
use crate::format::*;
use crate::reader::Image;
use crate::source::{validate_extents, BlockSource};
use std::io;
use std::sync::Arc;

/// DISKMAP, STREAM and INDEX in lookup form.
pub struct Maps {
    extents: Vec<Extent>,
    /// Position in the used stream S where each extent starts (same index as `extents`).
    s_start: Vec<u64>,
    refs: Vec<u64>,
    /// Position in S of each reference, plus the end.
    ref_start: Vec<u64>,
    pub index: IndexData,
}

impl Maps {
    pub fn new(extents: Vec<Extent>, refs: Vec<u64>, index: IndexData, disk_size: u64, used: u64) -> Result<Maps> {
        validate_extents(&extents, disk_size)?;
        let mut s = 0u64;
        let mut s_start = Vec::with_capacity(extents.len());
        for e in &extents {
            s_start.push(s);
            if e.kind == ExtentKind::Data {
                s += e.len;
            }
        }
        let mut at = 0u64;
        let mut ref_start = Vec::with_capacity(refs.len() + 1);
        for &r in &refs {
            ref_start.push(at);
            at += *index.chunk_lens.get(r as usize).ok_or_else(|| Error::Corrupt("stream references a missing chunk".into()))? as u64;
        }
        ref_start.push(at);
        if s != used || at != used {
            return Err(Error::Corrupt("stream and diskmap data sizes disagree".into()));
        }
        Ok(Maps { extents, s_start, refs, ref_start, index })
    }
}

/// The pack that holds `chunk`; `packs` are in the order of their chunks.
fn pack_of(packs: &[PackDirEntry], chunk: u64) -> Option<usize> {
    let k = packs.partition_point(|p| p.first_chunk_id <= chunk).checked_sub(1)?;
    (chunk - packs[k].first_chunk_id < packs[k].chunk_count as u64).then_some(k)
}

struct CachedPack {
    index: usize,
    starts: Vec<usize>,
    data: Vec<u8>,
    used: u64,
}

/// Reads any range of the imaged disk. Zero and Unallocated ranges read as zeros. Every chunk's
/// BLAKE3 is checked when its pack is decoded, so what is returned is what was backed up.
pub struct ImageReader {
    image: Image,
    maps: Arc<Maps>,
    cache: Vec<CachedPack>,
    cache_bytes: usize,
    budget: usize,
    tick: u64,
    /// Packs decoded so far (cache misses).
    pub decoded: u64,
}

impl ImageReader {
    /// `budget`: decoded bytes to keep. At least two packs are always kept.
    pub fn new(image: &Image, budget: usize) -> Result<ImageReader> {
        Ok(ImageReader { image: image.clone(), maps: image.maps()?, cache: Vec::new(), cache_bytes: 0, budget, tick: 0, decoded: 0 })
    }

    /// For an image that is not finished: its packs are in the file, the rest is in `maps`.
    pub(crate) fn with_maps(image: Image, maps: Arc<Maps>, budget: usize) -> ImageReader {
        ImageReader { image, maps, cache: Vec::new(), cache_bytes: 0, budget, tick: 0, decoded: 0 }
    }

    fn pack(&mut self, i: usize) -> Result<usize> {
        self.tick += 1;
        if let Some(k) = self.cache.iter().position(|c| c.index == i) {
            self.cache[k].used = self.tick;
            return Ok(k);
        }
        let entry = &self.maps.index.packs[i];
        let rec = self.image.record_at(entry.file_offset, KIND_PACK)?;
        let pv = decode_pack(&rec.payload)?;
        if pv.head.first_chunk_id != entry.first_chunk_id || pv.head.chunk_count != entry.chunk_count {
            return Err(Error::Corrupt("index does not match the packs in the file".into()));
        }
        let data = codec::decompress(pv.head.codec, pv.compressed, pv.head.uncompressed_len as usize)?;
        let mut starts = Vec::with_capacity(pv.table.len() + 1);
        let mut at = 0usize;
        for (n, (h, l)) in pv.table.iter().enumerate() {
            starts.push(at);
            let end = at + *l as usize;
            if blake3::hash(&data[at..end]).as_bytes() != h {
                return Err(Error::Corrupt(format!("chunk {} has the wrong BLAKE3", entry.first_chunk_id + n as u64)));
            }
            at = end;
        }
        starts.push(at);
        while self.cache.len() >= 2 && self.cache_bytes + data.len() > self.budget {
            let old = (0..self.cache.len()).min_by_key(|&k| self.cache[k].used).unwrap();
            self.cache_bytes -= self.cache.swap_remove(old).data.len();
        }
        self.decoded += 1;
        self.cache_bytes += data.len();
        self.cache.push(CachedPack { index: i, starts, data, used: self.tick });
        Ok(self.cache.len() - 1)
    }

    /// Fills `buf` from position `s` of the used stream.
    fn read_stream(&mut self, mut s: u64, buf: &mut [u8]) -> Result<()> {
        let maps = self.maps.clone();
        let mut r = maps.ref_start.partition_point(|&x| x <= s) - 1;
        let mut done = 0usize;
        while done < buf.len() {
            let (a, b) = (maps.ref_start[r], maps.ref_start[r + 1]);
            if s >= b {
                r += 1;
                continue;
            }
            let chunk = maps.refs[r];
            let pi = pack_of(&maps.index.packs, chunk)
                .ok_or_else(|| Error::Corrupt(format!("chunk {chunk} is in no pack")))?;
            let first = maps.index.packs[pi].first_chunk_id;
            let k = self.pack(pi)?;
            let c = &self.cache[k];
            let n = (chunk - first) as usize;
            let data = &c.data[c.starts[n]..c.starts[n + 1]];
            if data.len() as u64 != b - a {
                return Err(Error::Corrupt(format!("chunk {chunk} has another length in the index")));
            }
            let from = (s - a) as usize;
            let take = (data.len() - from).min(buf.len() - done);
            buf[done..done + take].copy_from_slice(&data[from..from + take]);
            done += take;
            s += take as u64;
        }
        Ok(())
    }

    /// Fills `buf` with the source disk's bytes at `offset`.
    pub fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= self.image.footer.disk_size)
            .ok_or_else(|| Error::Format("read past the end of the imaged disk".into()))?;
        let maps = self.maps.clone();
        let mut at = offset;
        let mut i = maps.extents.partition_point(|e| e.end() <= offset);
        while at < end {
            let e = &maps.extents[i];
            let stop = e.end().min(end);
            let out = &mut buf[(at - offset) as usize..(stop - offset) as usize];
            if e.kind == ExtentKind::Data {
                self.read_stream(maps.s_start[i] + (at - e.offset), out)?;
            } else {
                out.fill(0);
            }
            at = stop;
            i += 1;
        }
        Ok(())
    }
}

impl BlockSource for ImageReader {
    fn size(&self) -> u64 {
        self.image.footer.disk_size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read(offset, buf).map_err(|e| match e {
            Error::Io(e) => e,
            e => io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_with_impossible_chunk_numbers_holds_nothing_wrong() {
        let p = |first_chunk_id, chunk_count| PackDirEntry { pack_id: 0, file_offset: 0, first_chunk_id, chunk_count, uncompressed_len: 0 };
        let packs = [p(0, 3), p(3, 2), p(u64::MAX - 1, 9)];
        assert_eq!([0, 2, 3, 4, 5, u64::MAX - 2].map(|c| pack_of(&packs, c)), [Some(0), Some(0), Some(1), Some(1), None, None]);
        assert_eq!(pack_of(&packs, u64::MAX), Some(2));
        assert_eq!(pack_of(&[], 0), None);
    }
}
