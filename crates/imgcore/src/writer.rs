//! Creating an image: chunking, dedup, parallel compression, ordered writing.

use crate::codec::{self, Compression};
use crate::error::{Error, Result};
use crate::format::*;
use crate::random::{ImageReader, Maps};
use crate::reader::Image;
use crate::damaged::Damage;
use crate::source::{validate_extents, BlockSource, UsedStream};
use std::collections::{BTreeMap, HashMap};
use crate::retry::RetryFile;
use std::io::BufWriter;
use std::path::Path;
use std::sync::mpsc::{channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Clone)]
pub struct CreateOptions {
    pub compression: Compression,
    pub pack_bytes: usize,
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
            pack_bytes: 64 << 20,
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
}

struct Job {
    pack_id: u32,
    /// Stream bytes processed up to the end of this pack (for progress).
    processed_end: u64,
    first_chunk_id: u64,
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

fn compress_job(job: Job, c: &Compression) -> Result<Done> {
    let (codec, comp) = codec::compress(&job.data, c)?;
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

    let threads = if opts.threads == 0 {
        // Fewer workers (same compression) when memory is short: Windows PE has no page file.
        let cpus = thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        crate::mem::cap_workers(cpus, opts.compression.worker_bytes(opts.pack_bytes), crate::mem::available())
    } else {
        opts.threads
    };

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
    let mut workers = Vec::new();
    for _ in 0..threads {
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
                    if cancel_k.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                        break;
                    }
                    if tx.send(compress_job(j, &comp)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }));
    }
    drop(done_tx);

    // Progress = stream bytes whose packs are on disk (compression lags the reader by up to
    // threads*2 packs, so counting read bytes would run ahead and then stall).
    let written = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let written_w = written.clone();
    let cancel_w = opts.cancel.clone();
    let damage_w = opts.damage.clone();
    let write_packs = move || -> Result<(Writer, Vec<PackDirEntry>)> {
        let mut dir = Vec::new();
        let mut pending: BTreeMap<u32, Done> = BTreeMap::new();
        let mut next = 0u32;
        loop {
            if cancel_w.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                return Err(Error::Invalid("cancelled".into()));
            }
            let res = match done_rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(r) => r,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let d = res?;
            pending.insert(d.pack_id, d);
            while let Some(d) = pending.remove(&next) {
                let off = rw.write_record(KIND_PACK, 0, &[&d.head_and_table, &d.compressed])?;
                dir.push(PackDirEntry {
                    pack_id: d.pack_id,
                    file_offset: off,
                    first_chunk_id: d.first_chunk_id,
                    chunk_count: d.chunk_count,
                    uncompressed_len: d.uncompressed_len,
                });
                written_w.store(d.processed_end, std::sync::atomic::Ordering::Relaxed);
                next += 1;
            }
        }
        if !pending.is_empty() {
            return Err(Error::Invalid("compression workers ended with packs missing".into()));
        }
        Ok((rw, dir))
    };
    let writer_thread = thread::spawn(move || {
        let r = write_packs();
        // The image cannot be written: do not go on wearing out a damaged disk for it.
        if let (Err(_), Some(d)) = (&r, &damage_w) {
            d.abort();
        }
        r
    });

    // Producer: chunk S, dedup, build packs.
    // Reads the source ahead on its own thread, so reading and chunking overlap.
    let mut stream = UsedStream::new(source, extents, opts.damage.clone(), 4);
    let mut seen: HashMap<[u8; 32], u64> = HashMap::new();
    let mut chunk_lens: Vec<u32> = Vec::new();
    // References per segment (disk offset): one on a healthy disk, else in the order read.
    let mut segments: Vec<(u64, Vec<u64>)> = Vec::new();
    let mut pack_data: Vec<u8> = Vec::with_capacity(opts.pack_bytes + opts.cdc_max as usize);
    let mut pack_table: Vec<([u8; 32], u32)> = Vec::new();
    let mut pack_first_chunk = 0u64;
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
            if opts.cancel.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                produce_err = Some(Error::Invalid("cancelled".into()));
                break 'outer;
            }
            let hash = *blake3::hash(&chunk.data).as_bytes();
            let id = match seen.get(&hash) {
                Some(&id) => id,
                None => {
                    let id = chunk_lens.len() as u64;
                    seen.insert(hash, id);
                    chunk_lens.push(chunk.data.len() as u32);
                    unique_bytes += chunk.data.len() as u64;
                    pack_table.push((hash, chunk.data.len() as u32));
                    pack_data.extend_from_slice(&chunk.data);
                    id
                }
            };
            refs.push(id);
            processed += chunk.data.len() as u64;
            if pack_data.len() >= opts.pack_bytes {
                let job = Job {
                    pack_id: next_pack_id,
                    processed_end: processed,
                    first_chunk_id: pack_first_chunk,
                    data: std::mem::replace(
                        &mut pack_data,
                        Vec::with_capacity(opts.pack_bytes + opts.cdc_max as usize),
                    ),
                    table: std::mem::take(&mut pack_table),
                };
                next_pack_id += 1;
                pack_first_chunk = chunk_lens.len() as u64;
                if job_tx.send(job).is_err() {
                    break 'outer; // a worker or the writer failed; the error is collected below
                }
                progress((processed + written.load(std::sync::atomic::Ordering::Relaxed)) / 2, total_data);
            }
        }
        segments.push((at, refs));
    }
    if produce_err.is_none() && !pack_table.is_empty() {
        let job = Job {
            pack_id: next_pack_id,
            processed_end: processed,
            first_chunk_id: pack_first_chunk,
            data: std::mem::take(&mut pack_data),
            table: std::mem::take(&mut pack_table),
        };
        next_pack_id += 1;
        let _ = job_tx.send(job);
    }
    drop(job_tx);
    while !writer_thread.is_finished() {
        progress((processed + written.load(std::sync::atomic::Ordering::Relaxed)) / 2, total_data);
        thread::sleep(std::time::Duration::from_millis(250));
    }
    // After a cancel, packs still being compressed are abandoned: those workers hold no file
    // handle and exit on their own once their send fails.
    if !opts.cancel.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
        for w in workers {
            let _ = w.join();
        }
    }
    let writer_result = writer_thread
        .join()
        .map_err(|_| Error::Invalid("writer thread panicked".into()))?;
    if let Some(e) = produce_err {
        return Err(e);
    }
    let (mut rw, dir) = writer_result?;
    progress(processed, total_data);

    // Trailing records.
    let final_extents = stream.extents();
    segments.sort_unstable_by_key(|s| s.0);
    let refs: Vec<u64> = segments.into_iter().flat_map(|s| s.1).collect();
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
    })
}
