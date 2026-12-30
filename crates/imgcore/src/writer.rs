//! Creating an image: chunking, dedup, parallel compression, ordered writing.

use crate::codec::{self, Compression};
use crate::error::{Error, Result};
use crate::format::*;
use crate::group::{Grouper, Pack, Waiting};
use crate::mem::Gate;
use crate::random::{ImageReader, Maps};
use crate::reader::Image;
use crate::damaged::Damage;
use crate::source::{validate_extents, BlockSource, UsedStream};
use std::collections::{BTreeMap, HashMap};
use crate::retry::RetryFile;
use std::io::BufWriter;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Clone)]
pub struct CreateOptions {
    pub compression: Compression,
    pub pack_bytes: usize,
    /// Unique data held back so that similar chunks can share a pack (`group`); less when memory
    /// is short, 0 = packs in the order of the disk.
    pub group_bytes: usize,
    /// Chunks that hardly compress get packs of their own, compressed at level 1 (only where
    /// `compression` is slow, from level 13).
    pub split_dense: bool,
    pub cdc_min: u32,
    pub cdc_avg: u32,
    pub cdc_max: u32,
    /// Compression worker threads (0 = one per logical CPU).
    pub threads: usize,
    pub sector_size: u32,
    pub meta_json: String,
    /// When set, META is made and written after the data instead of before it (for facts known
    /// only then, such as unreadable sectors); `meta_json` is not used. When places could not be
    /// read, it gets a reader for the image as it is so far (to find out which files they are in).
    #[allow(clippy::type_complexity)]
    pub meta_at_end: Option<Arc<dyn Fn(Option<&mut ImageReader>) -> String + Send + Sync>>,
    /// Bad sectors: when set, they are read last, and what stays unreadable is stored as zeros
    /// (`Damage::lost`); else the first one is an error.
    pub damage: Option<Arc<Damage>>,
    pub tool: String,
    /// Set to true to stop: create_image returns an error and leaves an unfinished file.
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Default for CreateOptions {
    fn default() -> Self {
        CreateOptions {
            compression: Compression::max(),
            pack_bytes: Compression::max().pack_bytes(),
            group_bytes: 256 << 20,
            split_dense: true,
            cdc_min: 32 << 10,
            cdc_avg: 128 << 10,
            cdc_max: 512 << 10,
            threads: 0,
            sector_size: 512,
            meta_json: "{\"schema\":1}".to_string(),
            meta_at_end: None,
            damage: None,
            tool: format!("cimg {}", env!("CARGO_PKG_VERSION")),
            cancel: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CreateSummary {
    pub disk_size: u64,
    pub data_bytes: u64,
    pub zero_bytes: u64,
    pub unallocated_bytes: u64,
    pub unique_chunks: u64,
    pub ref_count: u64,
    pub unique_bytes: u64,
    pub packs: u32,
    pub file_bytes: u64,
    /// The destination dropped out meanwhile: the image must be checked (`RetryFile::reopened`).
    pub reopened: bool,
}

struct Job {
    pack_id: u32,
    /// Stream bytes processed up to the end of this pack (for progress).
    processed_end: u64,
    first_chunk_id: u64,
    /// Hardly compresses: level 1.
    dense: bool,
    data: Vec<u8>,
    table: Vec<([u8; 32], u32)>,
}

struct Done {
    pack_id: u32,
    processed_end: u64,
    first_chunk_id: u64,
    chunk_count: u32,
    uncompressed_len: u64,
    head_and_table: Vec<u8>,
    compressed: Vec<u8>,
}

fn new_uuid() -> [u8; 16] {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let marker = 0u8;
    let mut h = blake3::Hasher::new();
    h.update(&now.to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    h.update(&(&marker as *const u8 as usize).to_le_bytes());
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

/// Level for data that hardly compresses.
const DENSE_LEVEL: i32 = 1;
/// From this level on such data is kept apart. At levels 3 and 9 it saved no time (2026-12-22).
const SPLIT_FROM: i32 = 13;

fn compress_job(job: Job, c: &Compression) -> Result<Done> {
    let level = if job.dense { DENSE_LEVEL } else { c.level };
    let (codec, comp) = codec::compress(&job.data, &Compression { level, ..c.clone() })?;
    let head = PackHead {
        pack_id: job.pack_id,
        codec,
        first_chunk_id: job.first_chunk_id,
        chunk_count: job.table.len() as u32,
        uncompressed_len: job.data.len() as u64,
        compressed_len: comp.len() as u64,
    };
    let mut hb = head.encode();
    hb.reserve(job.table.len() * PACK_ENTRY_LEN);
    for (h, l) in &job.table {
        hb.extend_from_slice(h);
        hb.extend_from_slice(&l.to_le_bytes());
    }
    Ok(Done {
        pack_id: job.pack_id,
        processed_end: job.processed_end,
        first_chunk_id: job.first_chunk_id,
        chunk_count: job.table.len() as u32,
        uncompressed_len: job.data.len() as u64,
        head_and_table: hb,
        compressed: comp,
    })
}

type Writer = RecordWriter<BufWriter<RetryFile>>;

/// Compression threads, bytes that wait to be grouped, and whether dense data is kept apart. When memory is short (Windows PE has no
/// page file) there are fewer threads; grouping never costs one, since it saves about 1 % only.
fn plan_memory(opts: &CreateOptions, cpus: usize, free: Option<u64>) -> (usize, usize, bool) {
    let each = opts.compression.worker_bytes(opts.pack_bytes);
    let fit = |f: Option<u64>| crate::mem::cap_workers(cpus, each, f);
    let threads = if opts.threads == 0 { fit(free) } else { opts.threads };
    // What is left of the free memory when `n` bytes are used otherwise: still enough?
    let spare = |n: u64| {
        let left = free.map_or(u64::MAX, |f| f.saturating_sub(n));
        left / 2 >= each && fit(Some(left)) >= threads.min(cpus)
    };
    let split = opts.split_dense && opts.compression.level >= SPLIT_FROM;
    let mut window = opts.group_bytes;
    while window >= 2 * opts.pack_bytes {
        // Twice: the pack being put together and the allocator's waste.
        if spare(2 * window as u64) {
            return (threads, window, split);
        }
        window /= 2;
    }
    // Two packs are open then instead of one, and a part of the next.
    (threads, opts.pack_bytes, split && spare(3 * opts.pack_bytes as u64))
}

/// Bytes of packs that may be between the reader and the file at once. Packs are written in order,
/// so quick ones pile up behind a slow one, and all of them in front of a slow destination. What
/// the workers need is always there; some more keeps them busy meanwhile.
fn pack_room(threads: usize, pack_bytes: usize, free: Option<u64>) -> u64 {
    4 * threads as u64 * pack_bytes as u64 + free.map_or(256 << 20, |f| (f / 8).min(2 << 30))
}

/// Creates `out_path` from `source` using the extent list. Returns a summary.
/// `progress(done, total)` is called with used-stream bytes processed.
pub fn create_image(
    source: Box<dyn BlockSource>,
    extents: Vec<Extent>,
    out_path: &Path,
    opts: &CreateOptions,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<CreateSummary> {
    let disk_size = source.size();
    validate_extents(&extents, disk_size)?;
    if opts.cdc_min == 0 || opts.cdc_min > opts.cdc_avg || opts.cdc_avg > opts.cdc_max {
        return Err(Error::Invalid("chunking sizes must satisfy min <= avg <= max".into()));
    }
    if opts.pack_bytes < opts.cdc_max as usize {
        return Err(Error::Invalid("pack size must be at least the maximum chunk size".into()));
    }
    let total_data: u64 = extents
        .iter()
        .filter(|e| e.kind == ExtentKind::Data)
        .map(|e| e.len)
        .sum();

    // The table of known chunks grows with the disk: about 128 bytes per chunk while it is enlarged.
    let known = total_data / opts.cdc_avg as u64 * 128;
    let free = crate::mem::available().map(|f| f - known.min(f / 2));
    let (threads, window, split) = plan_memory(opts, thread::available_parallelism().map(|n| n.get()).unwrap_or(2), free);

    // Survives short network drops / a replugged USB drive (waits, reopens, continues).
    let file = RetryFile::create(out_path)?;
    let mut rw: Writer = RecordWriter::new(BufWriter::with_capacity(4 << 20, file));
    let header = Header {
        uuid: new_uuid(),
        created_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        sector_size: opts.sector_size,
        disk_size,
        hash_algo: HASH_BLAKE3,
        codec: Codec::Zstd as u8,
        cdc_min: opts.cdc_min,
        cdc_avg: opts.cdc_avg,
        cdc_max: opts.cdc_max,
        pack_kib: (opts.pack_bytes / 1024) as u32,
        features: 0,
        tool: opts.tool.clone(),
    };
    rw.write_raw(&header.encode())?;
    let mut meta_off = 0;
    if opts.meta_at_end.is_none() {
        meta_off = rw.write_record(KIND_META, 0, &[opts.meta_json.as_bytes()])?;
    }

    // Worker pool + ordered writer thread.
    let (job_tx, job_rx) = sync_channel::<Job>(threads * 2);
    let job_rx = Arc::new(Mutex::new(job_rx));
    let (done_tx, done_rx) = channel::<Result<Done>>();
    #[cfg(test)]
    let free = if opts.tool == "slow" { Some(0) } else { free };
    let room = Arc::new(Gate::new(pack_room(threads, opts.pack_bytes, free)));
    let mut workers = Vec::new();
    for _ in 0..threads {
        let room = room.clone();
        let rx = job_rx.clone();
        let tx = done_tx.clone();
        let comp = opts.compression.clone();
        let cancel_k = opts.cancel.clone();
        workers.push(thread::spawn(move || loop {
            let job = {
                let g = rx.lock().unwrap();
                g.recv()
            };
            match job {
                Ok(j) => {
                    if cancel_k.as_ref().is_some_and(|c| c.load(Relaxed)) {
                        break;
                    }
                    let raw = j.data.len() as u64;
                    let done = compress_job(j, &comp);
                    // From here on only the compressed bytes are held.
                    if let Ok(d) = &done {
                        room.release(raw - (d.compressed.len() as u64).min(raw));
                    }
                    if tx.send(done).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }));
    }
    drop(done_tx);
    // Only the workers receive: once they have stopped, sending fails instead of waiting forever.
    drop(job_rx);

    // Stream bytes whose packs are on disk. Progress is the mean of this and the bytes read,
    // since compression lags the reader.
    let written = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let written_w = written.clone();
    let cancel_w = opts.cancel.clone();
    let damage_w = opts.damage.clone();
    let room_w = room.clone();
    #[cfg(test)]
    let tool = opts.tool.clone();
    let write_packs = move || -> Result<(Writer, Vec<PackDirEntry>)> {
        let mut dir = Vec::new();
        let mut pending: BTreeMap<u32, Done> = BTreeMap::new();
        let mut next = 0u32;
        loop {
            if cancel_w.as_ref().is_some_and(|c| c.load(Relaxed)) {
                return Err(Error::Invalid("cancelled".into()));
            }
            let res = match done_rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(r) => r,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let d = res?;
            #[cfg(test)]
            if tool == "full" && d.pack_id == 3 {
                return Err(Error::Io(std::io::Error::from_raw_os_error(112)));
            }
            #[cfg(test)]
            if tool == "slow" && d.pack_id == 0 {
                thread::sleep(std::time::Duration::from_millis(1500));
            }
            pending.insert(d.pack_id, d);
            while let Some(d) = pending.remove(&next) {
                // Many packs can wait here for a slow one.
                if cancel_w.as_ref().is_some_and(|c| c.load(Relaxed)) {
                    return Err(Error::Invalid("cancelled".into()));
                }
                let off = rw.write_record(KIND_PACK, 0, &[&d.head_and_table, &d.compressed])?;
                dir.push(PackDirEntry {
                    pack_id: d.pack_id,
                    file_offset: off,
                    first_chunk_id: d.first_chunk_id,
                    chunk_count: d.chunk_count,
                    uncompressed_len: d.uncompressed_len,
                });
                written_w.store(d.processed_end, Relaxed);
                next += 1;
                room_w.release((d.compressed.len() as u64).min(d.uncompressed_len));
            }
        }
        if !pending.is_empty() {
            return Err(Error::Invalid("compression workers ended with packs missing".into()));
        }
        Ok((rw, dir))
    };
    let room_p = room.clone();
    let writer_thread = thread::spawn(move || {
        let r = write_packs();
        // However it ended: nobody may go on waiting for it.
        room.close();
        // The image cannot be written: do not go on wearing out a damaged disk for it.
        if let (Err(_), Some(d)) = (&r, &damage_w) {
            d.abort();
        }
        r
    });

    // False when a worker or the writer failed; their error is collected at the end.
    let send = |job: Job| room_p.acquire(job.data.len() as u64) && job_tx.send(job).is_ok();

    // Producer: chunk S, dedup, build packs.
    // Reads the source ahead on its own thread, so reading and chunking overlap.
    let mut stream = UsedStream::new(source, extents, opts.damage.clone(), 4);
    let zeros = stream.zeros.clone();
    // Half for reading, half for writing; long zero runs are never written.
    let done = |processed: u64| (processed + written.load(Relaxed)) / 2 + zeros.load(Relaxed);
    let mut seen: HashMap<[u8; 32], u64> = HashMap::new();
    // In the order of the packs, which gives the chunks their final numbers. Until then a chunk
    // has a number in the order of the stream; `final_id` translates.
    let mut chunk_lens: Vec<u32> = Vec::new();
    let mut final_id: Vec<u64> = Vec::new();
    // References per segment (disk offset): one on a healthy disk, else in the order read.
    let mut segments: Vec<(u64, Vec<u64>)> = Vec::new();
    let mut waiting = Grouper::new(opts.pack_bytes, window, threads.min(4), split);
    let mut make_job = |pack: Pack, pack_id: u32, processed_end: u64, final_id: &mut Vec<u64>| {
        let first_chunk_id = chunk_lens.len() as u64;
        let mut data = Vec::with_capacity(pack.bytes);
        let mut table = Vec::with_capacity(pack.chunks.len());
        for c in pack.chunks {
            final_id[c.id as usize] = chunk_lens.len() as u64;
            chunk_lens.push(c.data.len() as u32);
            table.push((c.hash, c.data.len() as u32));
            data.extend_from_slice(&c.data);
        }
        Job { pack_id, processed_end, first_chunk_id, dense: pack.dense, data, table }
    };
    let mut next_pack_id = 0u32;
    let mut processed = 0u64;
    let mut unique_bytes = 0u64;
    let mut produce_err: Option<Error> = None;

    'outer: loop {
        let mut refs: Vec<u64> = Vec::new();
        let at = match stream.next_segment() {
            Ok(Some(at)) => at,
            Ok(None) => break,
            Err(e) => {
                produce_err = Some(Error::Io(e));
                break;
            }
        };
        let cdc = fastcdc::v2020::StreamCDC::new(&mut stream, opts.cdc_min as usize, opts.cdc_avg as usize, opts.cdc_max as usize);
        for item in cdc {
            let chunk = match item {
                Ok(c) => c,
                Err(fastcdc::v2020::Error::Empty) => break,
                Err(fastcdc::v2020::Error::IoError(e)) => {
                    produce_err = Some(Error::Io(e));
                    break 'outer;
                }
                Err(e) => {
                    produce_err = Some(Error::Invalid(format!("chunker: {e:?}")));
                    break 'outer;
                }
            };
            if opts.cancel.as_ref().is_some_and(|c| c.load(Relaxed)) {
                produce_err = Some(Error::Invalid("cancelled".into()));
                break 'outer;
            }
            let hash = *blake3::hash(&chunk.data).as_bytes();
            processed += chunk.data.len() as u64;
            let id = match seen.get(&hash) {
                Some(&id) => id,
                None => {
                    let id = final_id.len() as u64;
                    seen.insert(hash, id);
                    final_id.push(0);
                    unique_bytes += chunk.data.len() as u64;
                    waiting.push(Waiting { id, hash, data: chunk.data });
                    id
                }
            };
            refs.push(id);
            while let Some(pack) = waiting.next_pack(false) {
                let job = make_job(pack, next_pack_id, processed - waiting.waiting() as u64, &mut final_id);
                next_pack_id += 1;
                if !send(job) {
                    break 'outer;
                }
                progress(done(processed), total_data);
            }
        }
        segments.push((at, refs));
    }
    while produce_err.is_none() {
        if opts.cancel.as_ref().is_some_and(|c| c.load(Relaxed)) {
            produce_err = Some(Error::Invalid("cancelled".into()));
            break;
        }
        let Some(pack) = waiting.next_pack(true) else { break };
        let job = make_job(pack, next_pack_id, processed - waiting.waiting() as u64, &mut final_id);
        next_pack_id += 1;
        if !send(job) {
            break;
        }
        progress(done(processed), total_data);
    }
    drop(waiting);
    drop(job_tx);
    while !writer_thread.is_finished() {
        progress(done(processed), total_data);
        thread::sleep(std::time::Duration::from_millis(250));
    }
    // After a cancel, packs still being compressed are abandoned: those workers hold no file
    // handle and exit on their own once their send fails.
    if !opts.cancel.as_ref().is_some_and(|c| c.load(Relaxed)) {
        for w in workers {
            let _ = w.join();
        }
    }
    let writer_result = writer_thread
        .join()
        .map_err(|_| Error::Invalid("writer thread panicked".into()))?;
    if opts.cancel.as_ref().is_some_and(|c| c.load(Relaxed)) {
        return Err(Error::Invalid("cancelled".into()));
    }
    // First: when the image cannot be written, reading is stopped too, which can fail in turn.
    let (mut rw, dir) = writer_result?;
    if let Some(e) = produce_err {
        return Err(e);
    }
    progress(processed + zeros.load(Relaxed), total_data);

    // Trailing records.
    let final_extents = stream.extents();
    segments.sort_unstable_by_key(|s| s.0);
    let refs: Vec<u64> = segments.into_iter().flat_map(|s| s.1).map(|id| final_id[id as usize]).collect();
    validate_extents(&final_extents, disk_size)
        .map_err(|e| Error::Invalid(format!("internal: final extent list is inconsistent: {e}")))?;
    let used: u64 = final_extents
        .iter()
        .filter(|e| e.kind == ExtentKind::Data)
        .map(|e| e.len)
        .sum();
    if used != processed {
        return Err(Error::Invalid(format!(
            "internal: used stream is {processed} bytes but the diskmap says {used}"
        )));
    }
    if let Some(f) = &opts.meta_at_end {
        let mut reader = None;
        if opts.damage.as_ref().is_some_and(|d| !d.lost().is_empty()) {
            rw.flush()?;
            let index = IndexData { packs: dir.clone(), chunk_lens: chunk_lens.clone() };
            let maps = Maps::new(final_extents.clone(), refs.clone(), index, disk_size, used)?;
            let footer = Footer {
                meta_off: 0,
                diskmap_off: 0,
                stream_off: 0,
                index_off: 0,
                disk_size,
                used_bytes: used,
                unique_chunks: chunk_lens.len() as u64,
                ref_count: refs.len() as u64,
                file_hash: [0; 32],
            };
            reader = Some(ImageReader::with_maps(Image::from_parts(out_path, header, footer, rw.pos), Arc::new(maps), 256 << 20));
        }
        meta_off = rw.write_record(KIND_META, 0, &[f(reader.as_mut()).as_bytes()])?;
    }
    let diskmap_off = rw.write_record(KIND_DISKMAP, 0, &[&encode_diskmap(&final_extents)])?;
    let stream_off = rw.write_record(KIND_STREAM, 0, &[&encode_stream(&refs)])?;
    let index_off = rw.write_record(KIND_INDEX, 0, &[&encode_index(&dir, &chunk_lens)])?;
    let file_hash = rw.hash_so_far();
    let footer = Footer {
        meta_off,
        diskmap_off,
        stream_off,
        index_off,
        disk_size,
        used_bytes: used,
        unique_chunks: chunk_lens.len() as u64,
        ref_count: refs.len() as u64,
        file_hash,
    };
    rw.write_record(KIND_FOOTER, 0, &[&footer.encode()])?;
    rw.flush()?;
    let file_bytes = rw.pos;
    let bw = rw.into_inner();
    let mut f = bw.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    f.sync_all()?;

    let sum_kind = |k: ExtentKind| -> u64 {
        final_extents.iter().filter(|e| e.kind == k).map(|e| e.len).sum()
    };
    Ok(CreateSummary {
        disk_size,
        data_bytes: used,
        zero_bytes: sum_kind(ExtentKind::Zero),
        unallocated_bytes: sum_kind(ExtentKind::Unallocated),
        unique_chunks: chunk_lens.len() as u64,
        ref_count: refs.len() as u64,
        unique_bytes,
        packs: next_pack_id,
        file_bytes,
        reopened: f.reopened(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full destination ends the backup with its error, however much is still to be read.
    #[test]
    fn a_failing_destination_ends_the_job() {
        let mut x = 1u64;
        let d: Vec<u8> = (0..4 << 20).flat_map(|_| {
            x = x.wrapping_mul(0x5851F42D4C957F2D).wrapping_add(0x14057B7EF767814F);
            (x >> 32).to_le_bytes()
        }).collect();
        let e = vec![Extent::new(0, d.len() as u64, ExtentKind::Data)];
        let dir = tempfile::tempdir().unwrap();
        for group_bytes in [0, 256 << 20] {
            let o = CreateOptions { compression: Compression::fast(), pack_bytes: 512 << 10, group_bytes, threads: 2, tool: "full".into(), ..Default::default() };
            let (tx, rx) = channel();
            let (d, e, p) = (d.clone(), e.clone(), dir.path().join("x.cimg"));
            thread::spawn(move || tx.send(create_image(Box::new(crate::MemSource(d)), e, &p, &o, &mut |_, _| {}).err().map(|e| e.to_string())));
            let r = rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the job hangs");
            assert!(r.unwrap().contains("112"));
        }
    }

    /// While the destination is slow, only so much is read ahead.
    #[test]
    fn a_slow_destination_holds_the_reading_back() {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Counted(Vec<u8>, Arc<AtomicU64>);
        impl BlockSource for Counted {
            fn size(&self) -> u64 {
                self.0.len() as u64
            }
            fn read_at(&mut self, at: u64, b: &mut [u8]) -> std::io::Result<()> {
                self.1.fetch_max(at + b.len() as u64, Ordering::Relaxed);
                b.copy_from_slice(&self.0[at as usize..at as usize + b.len()]);
                Ok(())
            }
        }
        const SIZE: usize = 192 << 20;
        let mut d = vec![0u8; SIZE];
        blake3::Hasher::new().finalize_xof().fill(&mut d);
        let e = vec![Extent::new(0, SIZE as u64, ExtentKind::Data)];
        let dir = tempfile::tempdir().unwrap();
        let o = CreateOptions { compression: Compression::fast(), pack_bytes: 512 << 10, group_bytes: 0, threads: 2, tool: "slow".into(), ..Default::default() };
        let read = Arc::new(AtomicU64::new(0));
        let (seen, path) = (read.clone(), dir.path().join("x.cimg"));
        let job = thread::spawn(move || create_image(Box::new(Counted(d, seen)), e, &path, &o, &mut |_, _| {}));
        thread::sleep(std::time::Duration::from_millis(1000));
        let ahead = read.load(Ordering::Relaxed);
        assert!(ahead < SIZE as u64 / 2, "{ahead} bytes read while the first pack was being written");
        assert_eq!(job.join().unwrap().unwrap().data_bytes, SIZE as u64);
    }

    #[test]
    fn grouping_gives_way_when_memory_is_short() {
        const M: u64 = 1 << 20;
        let o = CreateOptions { compression: Compression::balanced(), pack_bytes: 64 << 20, ..Default::default() };
        let each = o.compression.worker_bytes(o.pack_bytes);
        assert_eq!(plan_memory(&o, 8, None), (8, 256 << 20, false));
        assert_eq!(plan_memory(&o, 8, Some(16 * each + 512 * M)), (8, 256 << 20, false));
        assert_eq!(plan_memory(&o, 8, Some(16 * each + 256 * M)), (8, 128 << 20, false));
        assert_eq!(plan_memory(&o, 8, Some(16 * each)), (8, 64 << 20, false));
        assert_eq!(plan_memory(&o, 8, Some(6 * each)), (3, 64 << 20, false));
        assert_eq!(plan_memory(&CreateOptions { group_bytes: 0, ..o }, 8, None), (8, 64 << 20, false));
        // One thread, asked for or all that fits: still not more than there is.
        assert_eq!(plan_memory(&CreateOptions::default(), 8, Some(200 * M)), (1, 32 << 20, true));
        assert_eq!(plan_memory(&CreateOptions { threads: 1, ..Default::default() }, 8, Some(200 * M)), (1, 32 << 20, true));
        // The default groups on a rescue stick with 2 GiB free as well.
        assert_eq!(plan_memory(&CreateOptions::default(), 8, Some(2048 * M)), (8, 256 << 20, true));
        // Dense data is not kept apart when that would take the memory of a thread.
        let u = CreateOptions { compression: Compression::ultra(), pack_bytes: 64 << 20, ..Default::default() };
        let each = u.compression.worker_bytes(u.pack_bytes);
        assert_eq!(plan_memory(&u, 8, Some(16 * each)), (8, 64 << 20, false));
        assert_eq!(plan_memory(&CreateOptions { group_bytes: 0, ..u }, 8, Some(16 * each + 192 * M)), (8, 64 << 20, true));
    }
}
