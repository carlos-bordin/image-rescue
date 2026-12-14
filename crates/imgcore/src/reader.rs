//! Opening, verifying, salvaging and restoring images.

use crate::codec;
use crate::error::{Error, Result};
use crate::format::*;
use crate::source::validate_extents;
use crate::uncached;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub struct Image {
    path: PathBuf,
    pub header: Header,
    pub footer: Footer,
    pub file_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyLevel {
    /// Every record CRC, the whole-file hash, directory consistency. No decompression.
    Structural,
    /// Structural plus decompression of every pack and BLAKE3 of every chunk.
    Full,
}

#[derive(Clone, Debug, Default)]
pub struct VerifyReport {
    pub packs: u32,
    pub unique_chunks: u64,
    pub refs: u64,
    pub used_bytes: u64,
    pub file_bytes: u64,
    pub chunks_hashed: u64,
}

impl Image {
    /// Quick-level open: header CRC, footer CRC, offsets in range.
    pub fn open(path: &Path) -> Result<Image> {
        let mut f = File::open(path)?;
        let file_len = f.metadata()?.len();
        if file_len < (HEADER_LEN + FOOTER_TOTAL_LEN) as u64 {
            return Err(Error::Format("file is too small to be a finished image".into()));
        }
        let mut hb = vec![0u8; HEADER_LEN];
        f.read_exact(&mut hb)?;
        let header = Header::decode(&hb)?;
        f.seek(SeekFrom::End(-(FOOTER_TOTAL_LEN as i64)))?;
        let mut fb = vec![0u8; FOOTER_TOTAL_LEN];
        f.read_exact(&mut fb)?;
        let rec = RecordReader::new(Cursor::new(fb))
            .next_record()
            .map_err(|e| match e {
                Error::Corrupt(m) => Error::Corrupt(format!("footer: {m}")),
                other => other,
            })?
            .ok_or_else(|| Error::Format("no footer".into()))?;
        if rec.kind != KIND_FOOTER {
            return Err(Error::Format(
                "the file does not end with a footer (unfinished or truncated image?)".into(),
            ));
        }
        let footer = Footer::decode(&rec.payload)?;
        if footer.disk_size != header.disk_size {
            return Err(Error::Corrupt("header and footer disagree on the disk size".into()));
        }
        let footer_off = file_len - FOOTER_TOTAL_LEN as u64;
        for off in [footer.meta_off, footer.diskmap_off, footer.stream_off, footer.index_off] {
            if off < HEADER_LEN as u64 || off >= footer_off {
                return Err(Error::Corrupt("footer record offset is out of range".into()));
            }
        }
        Ok(Image {
            path: path.to_path_buf(),
            header,
            footer,
            file_len,
        })
    }

    fn record_at(&self, offset: u64, kind: u8) -> Result<Record> {
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(offset))?;
        let rec = RecordReader::new(f)
            .next_record()?
            .ok_or_else(|| Error::Format("record offset is at the end of the file".into()))?;
        if rec.kind != kind {
            return Err(Error::Corrupt(format!(
                "expected record kind {kind} at offset {offset}, found {}",
                rec.kind
            )));
        }
        Ok(rec)
    }

    pub fn meta_json(&self) -> Result<String> {
        let r = self.record_at(self.footer.meta_off, KIND_META)?;
        String::from_utf8(r.payload).map_err(|_| Error::Corrupt("metadata is not UTF-8".into()))
    }

    pub fn diskmap(&self) -> Result<Vec<Extent>> {
        let r = self.record_at(self.footer.diskmap_off, KIND_DISKMAP)?;
        decode_diskmap(&r.payload)
    }

    pub fn stream_refs(&self) -> Result<Vec<u64>> {
        let r = self.record_at(self.footer.stream_off, KIND_STREAM)?;
        decode_stream(&r.payload)
    }

    pub fn index(&self) -> Result<IndexData> {
        let r = self.record_at(self.footer.index_off, KIND_INDEX)?;
        decode_index(&r.payload, self.footer.unique_chunks)
    }

    /// Random-access read of source-disk bytes `[offset, offset+len)` from the image.
    /// Zero and Unallocated ranges read as zeros. Decodes only the packs it needs.
    pub fn read_disk_range(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let end = offset
            .checked_add(len as u64)
            .filter(|&e| e <= self.footer.disk_size)
            .ok_or_else(|| Error::Format("read past the end of the imaged disk".into()))?;
        let diskmap = self.diskmap()?;
        let refs = self.stream_refs()?;
        let index = self.index()?;
        let placements = build_placements(&diskmap, &refs, &index.chunk_lens, self.footer.used_bytes)?;
        let mut out = vec![0u8; len];
        let wanted: Vec<&Placement> = placements
            .iter()
            .filter(|p| p.disk_offset < end && p.disk_offset + p.len as u64 > offset)
            .collect();
        let mut i = 0;
        while i < wanted.len() {
            let chunk = wanted[i].chunk_id;
            let pi = index.packs.partition_point(|pk| pk.first_chunk_id <= chunk);
            let pack = pi
                .checked_sub(1)
                .and_then(|k| index.packs.get(k))
                .filter(|pk| chunk < pk.first_chunk_id + pk.chunk_count as u64)
                .ok_or_else(|| Error::Corrupt(format!("chunk {chunk} is in no pack")))?;
            let rec = self.record_at(pack.file_offset, KIND_PACK)?;
            let pv = decode_pack(&rec.payload)?;
            let data = codec::decompress(pv.head.codec, pv.compressed, pv.head.uncompressed_len as usize)?;
            let mut starts = Vec::with_capacity(pv.table.len());
            let mut at = 0usize;
            for (_, l) in pv.table.iter() {
                starts.push(at);
                at += *l as usize;
            }
            let last = pack.first_chunk_id + pack.chunk_count as u64;
            while i < wanted.len() && wanted[i].chunk_id < last {
                let p = wanted[i];
                let k = (p.chunk_id - pack.first_chunk_id) as usize;
                let (h, clen) = &pv.table[k];
                let c = &data[starts[k]..starts[k] + *clen as usize];
                if blake3::hash(c).as_bytes() != h {
                    return Err(Error::Corrupt(format!("chunk {} has the wrong BLAKE3", p.chunk_id)));
                }
                let piece = &c[p.inner as usize..(p.inner + p.len) as usize];
                let s = p.disk_offset.max(offset);
                let e = (p.disk_offset + p.len as u64).min(end);
                let src = (s - p.disk_offset) as usize;
                out[(s - offset) as usize..(e - offset) as usize]
                    .copy_from_slice(&piece[src..src + (e - s) as usize]);
                i += 1;
            }
        }
        Ok(out)
    }

    /// Reads the whole file sequentially and checks it. `uncached` bypasses the OS cache.
    pub fn verify(
        &self,
        level: VerifyLevel,
        uncached: bool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<VerifyReport> {
        let reader = uncached::open_reader(&self.path, uncached)?;
        let mut rr = RecordReader::new(reader);
        let hb = rr.read_header_block()?;
        if Header::decode(&hb)? != self.header {
            return Err(Error::Corrupt("header changed while verifying".into()));
        }
        let mut report = VerifyReport::default();
        let mut seen_meta = false;
        let mut diskmap: Option<Vec<Extent>> = None;
        let mut refs: Option<Vec<u64>> = None;
        let mut index: Option<IndexData> = None;
        let mut pack_dir: Vec<PackDirEntry> = Vec::new();
        let mut chunks_total = 0u64;
        let mut saw_footer = false;

        while let Some(rec) = rr.next_record()? {
            if saw_footer {
                return Err(Error::Corrupt("data after the footer".into()));
            }
            match rec.kind {
                KIND_META => {
                    if seen_meta || rec.offset != self.footer.meta_off {
                        return Err(Error::Corrupt("unexpected metadata record".into()));
                    }
                    seen_meta = true;
                }
                KIND_PACK => {
                    let pv = decode_pack(&rec.payload)?;
                    if pv.head.pack_id != report.packs {
                        return Err(Error::Corrupt(format!(
                            "pack ids are out of order at offset {}",
                            rec.offset
                        )));
                    }
                    if pv.head.first_chunk_id != chunks_total {
                        return Err(Error::Corrupt(format!(
                            "chunk ids are not consecutive at pack {}",
                            pv.head.pack_id
                        )));
                    }
                    if level == VerifyLevel::Full {
                        let data = codec::decompress(
                            pv.head.codec,
                            pv.compressed,
                            pv.head.uncompressed_len as usize,
                        )?;
                        let mut at = 0usize;
                        for (i, (hash, len)) in pv.table.iter().enumerate() {
                            let end = at + *len as usize;
                            if blake3::hash(&data[at..end]).as_bytes() != hash {
                                return Err(Error::Corrupt(format!(
                                    "chunk {} (pack {}) has the wrong BLAKE3",
                                    pv.head.first_chunk_id + i as u64,
                                    pv.head.pack_id
                                )));
                            }
                            at = end;
                            report.chunks_hashed += 1;
                        }
                    }
                    pack_dir.push(PackDirEntry {
                        pack_id: pv.head.pack_id,
                        file_offset: rec.offset,
                        first_chunk_id: pv.head.first_chunk_id,
                        chunk_count: pv.head.chunk_count,
                        uncompressed_len: pv.head.uncompressed_len,
                    });
                    chunks_total += pv.head.chunk_count as u64;
                    report.packs += 1;
                    progress(rr.pos, self.file_len);
                }
                KIND_DISKMAP => {
                    if rec.offset != self.footer.diskmap_off {
                        return Err(Error::Corrupt("unexpected diskmap record".into()));
                    }
                    diskmap = Some(decode_diskmap(&rec.payload)?);
                }
                KIND_STREAM => {
                    if rec.offset != self.footer.stream_off {
                        return Err(Error::Corrupt("unexpected stream record".into()));
                    }
                    refs = Some(decode_stream(&rec.payload)?);
                }
                KIND_INDEX => {
                    if rec.offset != self.footer.index_off {
                        return Err(Error::Corrupt("unexpected index record".into()));
                    }
                    index = Some(decode_index(&rec.payload, self.footer.unique_chunks)?);
                }
                KIND_FOOTER => {
                    saw_footer = true;
                    let f = Footer::decode(&rec.payload)?;
                    if f != self.footer {
                        return Err(Error::Corrupt("footer changed while verifying".into()));
                    }
                    let before = rr
                        .hash_before_footer
                        .ok_or_else(|| Error::Corrupt("footer hash was not captured".into()))?;
                    if before != f.file_hash {
                        return Err(Error::Corrupt(
                            "whole-file BLAKE3 does not match the footer".into(),
                        ));
                    }
                }
                KIND_CHECKPOINT => {}
                other => {
                    return Err(Error::Corrupt(format!("unknown record kind {other}")));
                }
            }
        }
        if !saw_footer || !seen_meta {
            return Err(Error::Format("image is missing its metadata or footer".into()));
        }
        let (diskmap, refs, index) = match (diskmap, refs, index) {
            (Some(d), Some(r), Some(i)) => (d, r, i),
            _ => return Err(Error::Format("image is missing diskmap, stream or index".into())),
        };
        validate_extents(&diskmap, self.footer.disk_size)?;
        let data_total: u64 = diskmap
            .iter()
            .filter(|e| e.kind == ExtentKind::Data)
            .map(|e| e.len)
            .sum();
        if data_total != self.footer.used_bytes {
            return Err(Error::Corrupt("diskmap data size does not match the footer".into()));
        }
        if chunks_total != self.footer.unique_chunks {
            return Err(Error::Corrupt("pack chunk counts do not match the footer".into()));
        }
        if refs.len() as u64 != self.footer.ref_count {
            return Err(Error::Corrupt("stream length does not match the footer".into()));
        }
        if index.packs.len() != pack_dir.len()
            || index.packs.iter().zip(&pack_dir).any(|(a, b)| {
                a.pack_id != b.pack_id
                    || a.file_offset != b.file_offset
                    || a.first_chunk_id != b.first_chunk_id
                    || a.chunk_count != b.chunk_count
                    || a.uncompressed_len != b.uncompressed_len
            })
        {
            return Err(Error::Corrupt("index does not match the packs in the file".into()));
        }
        let mut sum = 0u64;
        for &r in &refs {
            let len = *index
                .chunk_lens
                .get(r as usize)
                .ok_or_else(|| Error::Corrupt("stream references a missing chunk".into()))?;
            sum += len as u64;
        }
        if sum != self.footer.used_bytes {
            return Err(Error::Corrupt(
                "stream references do not add up to the used data size".into(),
            ));
        }
        report.unique_chunks = chunks_total;
        report.refs = refs.len() as u64;
        report.used_bytes = self.footer.used_bytes;
        report.file_bytes = self.file_len;
        progress(self.file_len, self.file_len);
        Ok(report)
    }

    /// Restores the image into `sink`, reading the file sequentially exactly once.
    ///
    /// Pipelined: a reader thread reads PACK records in file order, worker threads decompress
    /// them and check every chunk's BLAKE3, and this thread writes the packs to `sink` in file
    /// order. Image reads, decompression and target writes overlap; at most a few packs are in
    /// memory at a time. The sink never leaves the caller's thread.
    pub fn restore(
        &self,
        sink: &mut dyn BlockSink,
        opts: &RestoreOptions,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<RestoreReport> {
        let diskmap = self.diskmap()?;
        validate_extents(&diskmap, self.footer.disk_size)?;
        let refs = self.stream_refs()?;
        let index = self.index()?;
        let placements = build_placements(&diskmap, &refs, &index.chunk_lens, self.footer.used_bytes)?;
        drop(refs);
        let mut report = RestoreReport::default();

        for e in &diskmap {
            match e.kind {
                ExtentKind::Zero if !opts.target_is_zeroed => {
                    write_zeros(sink, e.offset, e.len)?;
                    report.zero_bytes += e.len;
                }
                ExtentKind::Unallocated if opts.zero_unallocated => {
                    write_zeros(sink, e.offset, e.len)?;
                    report.unallocated_zeroed_bytes += e.len;
                }
                _ => {}
            }
        }

        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
        let gate = Gate::new(workers + 2);
        let reader = uncached::open_reader(&self.path, false)?;
        let total = self.footer.used_bytes;
        let mut cursor = 0usize;
        let mut next_chunk = 0u64;

        std::thread::scope(|sc| -> Result<()> {
            let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<(u64, Vec<u8>)>(workers);
            let job_rx = std::sync::Arc::new(std::sync::Mutex::new(job_rx));
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<(u64, Result<Decoded>)>(workers * 2);
            // Reader: PACK payloads in file order, numbered; stops at the first trailing record.
            {
                let done_tx = done_tx.clone();
                let gate = &gate;
                sc.spawn(move || {
                    let mut rr = RecordReader::new(reader);
                    if let Err(e) = rr.read_header_block() {
                        let _ = done_tx.send((0, Err(e)));
                        return;
                    }
                    let mut seq = 0u64;
                    loop {
                        let rec = match rr.next_record() {
                            Ok(Some(r)) => r,
                            Ok(None) => return,
                            Err(e) => {
                                if gate.acquire() {
                                    let _ = done_tx.send((seq, Err(e)));
                                }
                                return;
                            }
                        };
                        match rec.kind {
                            KIND_META | KIND_CHECKPOINT => continue,
                            KIND_PACK => {}
                            _ => return,
                        }
                        if !gate.acquire() || job_tx.send((seq, rec.payload)).is_err() {
                            return;
                        }
                        seq += 1;
                    }
                });
            }
            for _ in 0..workers {
                let rx = job_rx.clone();
                let tx = done_tx.clone();
                sc.spawn(move || loop {
                    let job = rx.lock().unwrap().recv();
                    let Ok((seq, payload)) = job else { return };
                    if tx.send((seq, decode_checked(&payload))).is_err() {
                        return;
                    }
                });
            }
            drop(done_tx);
            let r = (|| -> Result<()> {
                let mut pending: std::collections::BTreeMap<u64, Result<Decoded>> = std::collections::BTreeMap::new();
                let mut next_seq = 0u64;
                while let Ok((seq, d)) = done_rx.recv() {
                    pending.insert(seq, d);
                    while let Some(d) = pending.remove(&next_seq) {
                        let d = d?;
                        if d.first_chunk_id != next_chunk {
                            return Err(Error::Corrupt("chunk ids are not consecutive".into()));
                        }
                        let mut writes: Vec<(u64, usize, usize)> = Vec::new(); // (disk_offset, from, to) in `data`
                        let mut at = 0usize;
                        for (i, len) in d.lens.iter().enumerate() {
                            let id = d.first_chunk_id + i as u64;
                            while cursor < placements.len() && placements[cursor].chunk_id == id {
                                let p = &placements[cursor];
                                let from = at + p.inner as usize;
                                writes.push((p.disk_offset, from, from + p.len as usize));
                                cursor += 1;
                            }
                            if cursor < placements.len() && placements[cursor].chunk_id < id {
                                return Err(Error::Corrupt("stream references a chunk out of order".into()));
                            }
                            at += *len as usize;
                        }
                        next_chunk += d.lens.len() as u64;
                        // Disk order within the pack keeps target seeks short.
                        writes.sort_by_key(|w| w.0);
                        for (off, from, to) in writes {
                            sink.write_at(off, &d.data[from..to])?;
                            report.data_bytes += (to - from) as u64;
                        }
                        progress(report.data_bytes, total);
                        next_seq += 1;
                        gate.release();
                    }
                }
                if !pending.is_empty() {
                    return Err(Error::Corrupt("a pack went missing while restoring".into()));
                }
                Ok(())
            })();
            // Unblocks the reader (and through it the workers) when this side stopped early.
            gate.close();
            drop(done_rx);
            r
        })?;

        if cursor != placements.len() || next_chunk != self.footer.unique_chunks {
            return Err(Error::Corrupt("the image ended before all chunks were restored".into()));
        }
        if report.data_bytes != self.footer.used_bytes {
            return Err(Error::Corrupt("restored size does not match the used data size".into()));
        }
        sink.finish()?;
        progress(total, total);
        Ok(report)
    }
}

/// A pack decompressed and checked by a restore worker.
struct Decoded {
    first_chunk_id: u64,
    lens: Vec<u32>,
    data: Vec<u8>,
}

/// Decompresses one PACK payload and checks the BLAKE3 of every chunk.
fn decode_checked(payload: &[u8]) -> Result<Decoded> {
    let pv = decode_pack(payload)?;
    let data = codec::decompress(pv.head.codec, pv.compressed, pv.head.uncompressed_len as usize)?;
    let mut at = 0usize;
    let mut lens = Vec::with_capacity(pv.table.len());
    for (i, (hash, len)) in pv.table.iter().enumerate() {
        let end = at
            .checked_add(*len as usize)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| Error::Corrupt("pack chunk table is longer than its data".into()))?;
        if blake3::hash(&data[at..end]).as_bytes() != hash {
            return Err(Error::Corrupt(format!("chunk {} has the wrong BLAKE3", pv.head.first_chunk_id + i as u64)));
        }
        lens.push(*len);
        at = end;
    }
    Ok(Decoded { first_chunk_id: pv.head.first_chunk_id, lens, data })
}

/// Counting gate bounding the packs between the reader and the writer (memory). `close`
/// wakes and refuses every waiter (the writer stopped).
struct Gate {
    state: std::sync::Mutex<(usize, bool)>,
    cv: std::sync::Condvar,
}

impl Gate {
    fn new(n: usize) -> Gate {
        Gate { state: std::sync::Mutex::new((n, false)), cv: std::sync::Condvar::new() }
    }
    /// Takes a slot; false once closed.
    fn acquire(&self) -> bool {
        let mut g = self.state.lock().unwrap();
        while g.0 == 0 && !g.1 {
            g = self.cv.wait(g).unwrap();
        }
        if g.1 {
            return false;
        }
        g.0 -= 1;
        true
    }
    fn release(&self) {
        self.state.lock().unwrap().0 += 1;
        self.cv.notify_one();
    }
    fn close(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------- placements

struct Placement {
    chunk_id: u64,
    disk_offset: u64,
    inner: u32,
    len: u32,
}

fn build_placements(
    diskmap: &[Extent],
    refs: &[u64],
    chunk_lens: &[u32],
    used_bytes: u64,
) -> Result<Vec<Placement>> {
    let data_extents: Vec<&Extent> = diskmap.iter().filter(|e| e.kind == ExtentKind::Data).collect();
    let mut ei = 0usize;
    let mut consumed = 0u64; // bytes taken from data_extents[ei]
    let mut out: Vec<Placement> = Vec::with_capacity(refs.len() + data_extents.len());
    let mut total = 0u64;
    for &id in refs {
        let clen = *chunk_lens
            .get(id as usize)
            .ok_or_else(|| Error::Corrupt("stream references a missing chunk".into()))?;
        let mut left = clen as u64;
        let mut inner = 0u32;
        while left > 0 {
            let ext = data_extents
                .get(ei)
                .ok_or_else(|| Error::Corrupt("stream is longer than the diskmap data".into()))?;
            let avail = ext.len - consumed;
            let take = avail.min(left);
            out.push(Placement {
                chunk_id: id,
                disk_offset: ext.offset + consumed,
                inner,
                len: take as u32,
            });
            consumed += take;
            left -= take;
            inner += take as u32;
            total += take;
            if consumed == ext.len {
                ei += 1;
                consumed = 0;
            }
        }
    }
    if ei != data_extents.len() || consumed != 0 || total != used_bytes {
        return Err(Error::Corrupt("stream and diskmap data sizes disagree".into()));
    }
    out.sort_by_key(|p| p.chunk_id); // stable: keeps disk order within one chunk id
    Ok(out)
}

// ---------------------------------------------------------------- sinks

pub trait BlockSink {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Called once after the last write (flush, etc).
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct FileSink {
    f: File,
}

impl FileSink {
    /// Opens (creating or truncating) `path` and sizes it to `size`.
    pub fn create(path: &Path, size: u64) -> io::Result<FileSink> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        f.set_len(size)?;
        Ok(FileSink { f })
    }
    /// Opens an existing file without truncating it (to test "untouched" areas).
    pub fn open_existing(path: &Path) -> io::Result<FileSink> {
        let f = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        Ok(FileSink { f })
    }
}

impl BlockSink for FileSink {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.f.seek(SeekFrom::Start(offset))?;
        self.f.write_all(data)
    }
    fn finish(&mut self) -> io::Result<()> {
        self.f.sync_all()
    }
}

fn write_zeros(sink: &mut dyn BlockSink, offset: u64, len: u64) -> io::Result<()> {
    static Z: [u8; 1 << 20] = [0u8; 1 << 20];
    let mut at = 0u64;
    while at < len {
        let n = ((len - at) as usize).min(Z.len());
        sink.write_at(offset + at, &Z[..n])?;
        at += n as u64;
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct RestoreOptions {
    /// Also zero-fill Unallocated extents (default: leave them untouched).
    pub zero_unallocated: bool,
    /// The target already reads as zeros (a dynamic VHDX created for this restore): Zero
    /// extents are not written.
    pub target_is_zeroed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RestoreReport {
    pub data_bytes: u64,
    pub zero_bytes: u64,
    pub unallocated_zeroed_bytes: u64,
}

// ---------------------------------------------------------------- salvage

#[derive(Clone, Debug)]
pub struct SalvageReport {
    pub header: Header,
    /// Packs whose records are complete and CRC-valid, in order.
    pub packs: Vec<PackDirEntry>,
    pub unique_chunks: u64,
    pub uncompressed_bytes: u64,
    /// File offset just past the last valid record.
    pub valid_end: u64,
    pub footer_found: bool,
    /// Why scanning stopped, if it stopped on damage.
    pub stopped_because: Option<String>,
}

/// Scans a (possibly unfinished or damaged) image from the start, keeping what is valid.
pub fn salvage(path: &Path) -> Result<SalvageReport> {
    let reader = uncached::open_reader(path, false)?;
    let mut rr = RecordReader::new(reader);
    let hb = rr.read_header_block()?;
    let header = Header::decode(&hb)?;
    let mut rep = SalvageReport {
        header,
        packs: Vec::new(),
        unique_chunks: 0,
        uncompressed_bytes: 0,
        valid_end: HEADER_LEN as u64,
        footer_found: false,
        stopped_because: None,
    };
    loop {
        match rr.next_record() {
            Ok(None) => break,
            Ok(Some(rec)) => {
                if rec.kind == KIND_PACK {
                    match decode_pack(&rec.payload) {
                        Ok(pv) => {
                            rep.packs.push(PackDirEntry {
                                pack_id: pv.head.pack_id,
                                file_offset: rec.offset,
                                first_chunk_id: pv.head.first_chunk_id,
                                chunk_count: pv.head.chunk_count,
                                uncompressed_len: pv.head.uncompressed_len,
                            });
                            rep.unique_chunks += pv.head.chunk_count as u64;
                            rep.uncompressed_bytes += pv.head.uncompressed_len;
                        }
                        Err(e) => {
                            rep.stopped_because = Some(e.to_string());
                            break;
                        }
                    }
                }
                if rec.kind == KIND_FOOTER {
                    rep.footer_found = true;
                }
                rep.valid_end = rr.pos;
            }
            Err(e) => {
                rep.stopped_because = Some(e.to_string());
                break;
            }
        }
    }
    Ok(rep)
}
