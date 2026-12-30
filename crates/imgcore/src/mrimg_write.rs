//! Writes Macrium Reflect disk images (`.mrimg`, Reflect 8 layout, footer version 7).
//!
//! Layout and field meanings: `docs/research/05-mrimg-format.md` ("Writing"). Every field is
//! filled the way Reflect 8.0.6353 fills it for the same disk; the metadata model was checked by
//! rebuilding the metadata of seven Reflect-made images byte for byte. The image is one file:
//! the blocks of each partition in partition order (FAT volumes: the area before the cluster
//! heap first, raw), then the metadata (`mrbm` header, image header, backup definition XML,
//! disk information with the first 63 sectors, one descriptor + index per partition), then the
//! 48-byte footer whose MD5 covers the metadata.
//!
//! Only full images of whole disks with 512-byte sectors are written; no encryption, no
//! splitting. Blocks with any used byte are stored ("intelligent sector copy"); each index
//! record holds the MD5 of the uncompressed block.

use crate::error::{Error, Result};
use crate::format::{Extent, ExtentKind};
use crate::mrimg::{compress_block, md5};
use crate::source::BlockSource;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const SECTOR: u64 = 512;
/// Sectors at the start of the disk stored in the metadata (MBR, GPT, gap before the first partition).
const LEAD_SECTORS: u64 = 63;
/// Reflect keeps a partition's index below about this many records and grows the block size
/// (in 4 KiB steps) on bigger volumes: 64 KiB up to ~224 GiB, 68 KiB at 236.9 GiB, 88 KiB at
/// 298.9 GiB (observed). The reader takes the block size from the descriptor.
const MAX_RECORDS: u64 = 0x38_0000;

/// The source disk as Reflect records it.
#[derive(Clone, Debug)]
pub struct MrDisk {
    /// Windows disk number at backup time.
    pub number: u32,
    pub size: u64,
    /// Storage descriptor strings as the device reports them (untrimmed).
    pub serial: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// DISK_GEOMETRY: cylinders, media type, tracks per cylinder, sectors per track.
    pub cylinders: u64,
    pub media_type: u32,
    pub tracks_per_cylinder: u32,
    pub sectors_per_track: u32,
    /// `<disk id>` of the backup definition: GPT disk GUID (upper case, no braces) or the MBR
    /// signature as 8 hex digits.
    pub disk_id: String,
    /// `<netbios>`: computer name.
    pub computer: String,
}

/// What Reflect knows about a partition's file system.
#[derive(Clone, Debug)]
pub enum MrFs {
    /// Smart copy of NTFS: cluster size, file record size, free clusters, absolute disk offset
    /// of the first $MFT cluster (Reflect's field equals it on every sample volume).
    Ntfs { cluster: u32, record: u32, free_clusters: u64, mft_at: u64 },
    /// FAT32: the area before the cluster heap (boot sector, reserved sectors, FATs) is
    /// stored raw; the index covers the heap. Offsets are absolute disk offsets.
    Fat { cluster: u32, fat_start: u64, heap: u64, clusters: u64, free_clusters: u64 },
    /// Anything else: every sector stored.
    Raw,
}

#[derive(Clone, Debug)]
pub struct MrPartition {
    /// 0-based slot in the partition table (GPT entry / MBR slot).
    pub index: u16,
    pub offset: u64,
    pub len: u64,
    /// MBR partition entry (MBR disks: the real one; GPT: a made-up entry with `kind`).
    pub entry: [u8; 16],
    /// MBR type byte (GPT: 0x07 NTFS/exFAT, 0x0C FAT32, 0x99 other, as Reflect).
    pub kind: u8,
    /// MBR disk signature (0 on GPT).
    pub signature: u32,
    /// Drive letter (b'C'..) or 0.
    pub letter: u8,
    /// `\??\Volume{GUID}` or empty.
    pub volume: String,
    pub label: String,
    pub fs: MrFs,
}

impl MrPartition {
    /// Absolute disk offset where the index starts (cluster heap for FAT).
    fn index_start(&self) -> u64 {
        match self.fs {
            MrFs::Fat { heap, .. } => heap,
            _ => self.offset,
        }
    }
}

/// Block size Reflect uses for a partition of `len` bytes.
pub fn block_size(len: u64) -> u64 {
    let mut bs = 65536u64;
    while len.div_ceil(bs) > MAX_RECORDS {
        bs += 4096;
    }
    bs
}

/// Longest partition a `.mrimg` can hold: a longer one needs blocks that `mrimg` does not read.
pub const MAX_PARTITION: u64 = MAX_RECORDS * crate::mrimg::MAX_BLOCK;

/// Number of index records Reflect writes for a partition (64 KiB blocks: rounded up to 16).
fn record_count(len: u64, bs: u64) -> u64 {
    let n = len.div_ceil(bs);
    if bs == 65536 { n.div_ceil(16) * 16 } else { n }
}

#[derive(Clone)]
pub struct MrWriteOptions {
    /// 0 none, 1 medium, 2 high (Reflect's `<compression>`).
    pub compression: u8,
    pub image_id: [u8; 8],
    /// Backup time, Unix seconds.
    pub unix_time: u32,
    /// `<name>` of the backup definition.
    pub name: String,
    /// `<backup_uuid>` (8-4-4-4-12 hex).
    pub uuid: String,
    /// Path recorded in the image (the file's full path at backup time).
    pub recorded_path: String,
    pub threads: usize,
    pub cancel: Option<Arc<AtomicBool>>,
    /// The source's bad-sector state: no more tries once writing the image fails.
    pub damage: Option<Arc<crate::damaged::Damage>>,
}

#[derive(Clone, Debug, Default)]
pub struct MrWriteSummary {
    /// Uncompressed bytes of the stored blocks and system areas.
    pub data_bytes: u64,
    pub file_bytes: u64,
    /// The destination dropped out meanwhile: the image must be checked (`RetryFile::reopened`).
    pub reopened: bool,
}

/// MFC CArchive string (ANSI): u8 length, or 0xFF + u16, or 0xFF 0xFFFF + u32. Characters
/// outside ASCII become '?' (Reflect stores the ANSI code page; these strings are informational).
fn cstring(o: &mut Vec<u8>, s: &str) {
    let b: Vec<u8> = s.chars().map(|c| if c.is_ascii() && c != '\0' { c as u8 } else { b'?' }).collect();
    let n = b.len();
    if n < 0xff {
        o.push(n as u8);
    } else if n < 0xffff {
        o.push(0xff);
        o.extend_from_slice(&(n as u16).to_le_bytes());
    } else {
        o.extend_from_slice(&[0xff, 0xff, 0xff]);
        o.extend_from_slice(&(n as u32).to_le_bytes());
    }
    o.extend_from_slice(&b);
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The backup definition Reflect embeds (same elements and order as Reflect 8.0.6353 writes for
/// a full image of whole partitions, comments left out).
fn backup_xml(disk: &MrDisk, parts: &[MrPartition], o: &MrWriteOptions, dir: &str, bitmap_location: u64) -> String {
    let mut src = String::new();
    for (i, p) in parts.iter().enumerate() {
        src += &format!(
            "        <image_entry id=\"{}\">\n            <disk id=\"{}\">{}</disk>\n            <partition BitLocker=\"0\">{}</partition>\n        </image_entry>\n",
            i + 1,
            xml_escape(&disk.disk_id),
            disk.number + 1,
            p.index as u32 + 1
        );
    }
    let mail = |tag: &str, extra: &str| {
        format!(
            "            <{tag}>\n                <enabled>N</enabled>\n                <attach_log>N</attach_log>\n                <attach_vss_log>N</attach_vss_log>\n                <recipients/>\n                <subject/>\n                <body/>\n{extra}            </{tag}>\n"
        )
    };
    let mut x = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    x += "<backup_definition version=\"2.0\" reflect=\"v8.0.6353\">\n    <properties>\n        <index_type>0</index_type>\n";
    x += &format!("        <name>{}</name>\n", xml_escape(&o.name));
    x += "        <autoverify>N</autoverify>\n        <fsverify>N</fsverify>\n        <backup_type>0</backup_type>\n        <method>3</method>\n";
    x += &format!("        <compression>{}</compression>\n", o.compression);
    x += "        <intelligent>Y</intelligent>\n        <maxfilesize>0</maxfilesize>\n        <password Type=\"Clear\"/>\n        <aes>0</aes>\n        <disable_timeout>N</disable_timeout>\n        <comment/>\n";
    x += "        <power level=\"-1\" force=\"N\">N</power>\n        <pepower level=\"0\">N</pepower>\n        <email>\n";
    x += &mail("success", "");
    x += &mail("warning", "");
    x += &mail("failure", "                <include_cancelled>N</include_cancelled>\n");
    x += "        </email>\n        <plan>\n            <name/>\n            <clone>N</clone>\n            <retention>\n";
    x += "                <full retain=\"y\">\n                    <period>0</period>\n                    <interval>12</interval>\n                </full>\n";
    x += "                <diff retain=\"y\">\n                    <period>0</period>\n                    <interval>4</interval>\n                </diff>\n";
    x += "                <inc retain=\"y\">\n                    <period>0</period>\n                    <interval>10</interval>\n                </inc>\n";
    x += "                <flags synthetic_full=\"N\" applyto=\"0\" before=\"N\"/>\n            </retention>\n        </plan>\n    </properties>\n";
    x += "    <source>\n";
    x += &src;
    x += "        <backup_ntfs_permissions/>\n        <file_and_folder_match_type/>\n        <follow_system_reparse_ponts/>\n        <follow_user_reparse_ponts/>\n";
    x += "        <folder_filter id=\"1\">\n            <folder/>\n            <sub_folders/>\n            <include_file_filter/>\n            <exclude_file_filter/>\n            <include_folder_filter/>\n            <exclude_folder_filter/>\n            <exclude_system_files/>\n            <exclude_hidden_files/>\n        </folder_filter>\n";
    x += "        <exchange>N</exchange>\n        <exchange_components/>\n        <exchange_metadata/>\n        <sql>N</sql>\n        <sql_databases/>\n    </source>\n";
    x += &format!("    <destination>\n        <directory>{}</directory>\n", xml_escape(dir));
    x += &format!("        <file_name SetPrefix=\"N\" PrefixType=\"0\" CollisionNumber=\"0\">{}</file_name>\n", xml_escape(&o.name));
    x += "        <dsm>\n            <free_space_threshold active=\"1\">0</free_space_threshold>\n        </dsm>\n    </destination>\n";
    x += &format!("    <netbios>{}</netbios>\n    <bootable>N</bootable>\n", xml_escape(&disk.computer));
    x += &format!("    <backup_set_date>{}</backup_set_date>\n    <consolidation_type>0</consolidation_type>\n", o.unix_time);
    x += "    <merged_files version=\"2\"/>\n    <saved_highest_block_offset>0</saved_highest_block_offset>\n";
    x += &format!("    <bitmap_location>{bitmap_location}</bitmap_location>\n");
    x += &format!("    <backup_uuid>{}</backup_uuid>\n</backup_definition>\n", o.uuid);
    x
}

/// Per-partition plan: which index records get a stored block.
struct PartPlan {
    bs: u64,
    count: u64,
    stored: Vec<bool>,
    sys_len: u64,
}

fn plan_partition(p: &MrPartition, extents: &[Extent]) -> PartPlan {
    let bs = block_size(p.len);
    let count = record_count(p.len, bs);
    let start = p.index_start();
    let end = p.offset + p.len;
    let mut stored = vec![false; count as usize];
    match p.fs {
        MrFs::Raw => {
            for (i, s) in stored.iter_mut().enumerate() {
                *s = start + i as u64 * bs < end;
            }
        }
        _ => {
            // A block is stored when any of its bytes is Data or Zero in the plan.
            let i0 = extents.partition_point(|e| e.end() <= start);
            for e in &extents[i0..] {
                if e.offset >= end {
                    break;
                }
                if e.kind == ExtentKind::Unallocated {
                    continue;
                }
                let s = e.offset.max(start);
                let t = e.end().min(end);
                if s >= t {
                    continue;
                }
                let (a, b) = ((s - start) / bs, (t - 1 - start) / bs);
                for k in a..=b.min(count - 1) {
                    stored[k as usize] = true;
                }
            }
        }
    }
    PartPlan { bs, count, stored, sys_len: start - p.offset }
}

/// Zero ranges of the plan inside `[at, at+len)` (they must read as zeros in the image).
fn zero_ranges(extents: &[Extent], at: u64, buf: &mut [u8]) {
    let end = at + buf.len() as u64;
    let i0 = extents.partition_point(|e| e.end() <= at);
    for e in &extents[i0..] {
        if e.offset >= end {
            break;
        }
        if e.kind == ExtentKind::Zero {
            let s = e.offset.max(at);
            let t = e.end().min(end);
            buf[(s - at) as usize..(t - at) as usize].fill(0);
        }
    }
}

/// Reads `buf.len()` bytes at `at`; bytes past the end of the disk read as zero.
fn read_block(src: &mut dyn BlockSource, extents: &[Extent], at: u64, buf: &mut [u8]) -> Result<()> {
    buf.fill(0);
    let size = src.size();
    if at < size {
        let n = ((size - at) as usize).min(buf.len());
        src.read_at(at, &mut buf[..n])?;
    }
    zero_ranges(extents, at, buf);
    Ok(())
}

fn check_inputs(disk: &MrDisk, parts: &[MrPartition]) -> Result<()> {
    let bad = |m: String| Err(Error::Unsupported(format!("Macrium image: {m}")));
    if parts.is_empty() {
        return bad("no partitions to image".into());
    }
    for w in parts.windows(2) {
        if w[1].offset < w[0].offset + w[0].len {
            return bad("partitions must be in disk order and must not overlap".into());
        }
    }
    for p in parts {
        if p.offset % SECTOR != 0 || p.len % SECTOR != 0 || p.offset + p.len > disk.size {
            return bad(format!("partition {} is not sector-aligned or lies outside the disk", p.index + 1));
        }
        if p.len > MAX_PARTITION {
            return bad(format!("partition {} is larger than {} TiB, too large for this image type; save the backup as .cimg", p.index + 1, MAX_PARTITION >> 40));
        }
        if p.offset < LEAD_SECTORS * SECTOR {
            return bad(format!("partition {} starts inside the first 63 sectors", p.index + 1));
        }
        if let MrFs::Fat { heap, .. } = p.fs {
            if heap <= p.offset || heap >= p.offset + p.len || (heap - p.offset) % SECTOR != 0 || heap - p.offset > 256 << 20 {
                return bad(format!("partition {}: FAT cluster heap outside the partition", p.index + 1));
            }
        }
    }
    Ok(())
}

/// Writes the image to `out`. `extents` is the backup plan for the whole disk (sorted, from
/// offset 0): blocks touching Data or Zero are stored, Zero bytes are stored as zeros.
pub fn write_mrimg(
    source: &mut dyn BlockSource,
    extents: &[Extent],
    disk: &MrDisk,
    parts: &[MrPartition],
    out: &Path,
    opts: &MrWriteOptions,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<MrWriteSummary> {
    check_inputs(disk, parts)?;
    if opts.compression > 2 {
        return Err(Error::Unsupported(format!("Macrium compression level {}", opts.compression)));
    }
    let cancelled = || opts.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed));
    let depth = match opts.compression {
        1 => 2,
        _ => 16,
    };
    let plans: Vec<PartPlan> = parts.iter().map(|p| plan_partition(p, extents)).collect();
    let total: u64 = plans
        .iter()
        .map(|pl| pl.sys_len + pl.stored.iter().filter(|&&s| s).count() as u64 * pl.bs)
        .sum();

    let mut lead = vec![0u8; (LEAD_SECTORS * SECTOR) as usize];
    read_block(source, extents, 0, &mut lead)?;

    // Retries transient errors (network folder drops), like the .cimg writer.
    let file = crate::retry::RetryFile::create(out)?;
    let mut w = BufWriter::with_capacity(8 << 20, file);
    let mut pos = 0u64;
    let mut done = 0u64;
    let mut sum = MrWriteSummary::default();
    // Per partition: (system area file offset, length, md5), records (offset, md5, stored len).
    let mut sys: Vec<(u64, u64, [u8; 16])> = Vec::new();
    let mut records: Vec<Vec<(u64, [u8; 16], u32)>> = Vec::new();
    let threads = opts.threads.max(1);
    // Three stages at once: one thread reads the source, `threads` hash + compress, one writes.
    enum Item {
        /// System area (FAT): raw, at its own file offset.
        Sys(Vec<u8>),
        Blocks(usize, Vec<(usize, Vec<u8>)>),
    }
    // Bytes per batch: bounded, whatever the block size (about four batches are in memory).
    const BATCH_BYTES: u64 = 32 << 20;
    for pl in &plans {
        sys.push((0, 0, [0; 16]));
        records.push(vec![(0u64, [0u8; 16], 0u32); pl.count as usize]);
    }
    let stop = || Error::Io(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
    w = std::thread::scope(|sc| -> Result<_> {
        let (raw_tx, raw_rx) = std::sync::mpsc::sync_channel::<Result<(usize, Item)>>(1);
        let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<Vec<Vec<u8>>>(1);
        let plans = &plans;
        sc.spawn(move || {
            let r = (|| -> Result<()> {
                for (k, (p, pl)) in parts.iter().zip(plans).enumerate() {
                    if pl.sys_len > 0 {
                        let mut b = vec![0u8; pl.sys_len as usize];
                        read_block(source, extents, p.offset, &mut b)?;
                        if raw_tx.send(Ok((k, Item::Sys(b)))).is_err() {
                            return Ok(());
                        }
                    }
                    let todo: Vec<usize> = (0..pl.count as usize).filter(|&i| pl.stored[i]).collect();
                    let start = p.index_start();
                    let n = (BATCH_BYTES / pl.bs.max(1)).max(1) as usize;
                    for batch in todo.chunks(n) {
                        let mut raw = Vec::with_capacity(batch.len());
                        for &i in batch {
                            let mut b = vec![0u8; pl.bs as usize];
                            read_block(source, extents, start + i as u64 * pl.bs, &mut b)?;
                            raw.push((i, b));
                        }
                        if raw_tx.send(Ok((k, Item::Blocks(k, raw)))).is_err() {
                            return Ok(());
                        }
                    }
                }
                Ok(())
            })();
            if let Err(e) = r {
                let _ = raw_tx.send(Err(e));
            }
        });
        let writer = sc.spawn(move || -> std::io::Result<_> {
            for blocks in out_rx {
                for c in &blocks {
                    w.write_all(c).inspect_err(|_| {
                        if let Some(d) = &opts.damage {
                            d.abort();
                        }
                    })?;
                }
            }
            Ok(w)
        });
        let mut failed = None;
        while let Ok(item) = raw_rx.recv() {
            if cancelled() {
                failed = Some(stop());
                break;
            }
            let out = match item {
                Err(e) => {
                    failed = Some(e);
                    break;
                }
                Ok((k, Item::Sys(b))) => {
                    let n = b.len() as u64;
                    sys[k] = (pos, n, md5(&b));
                    pos += n;
                    done += n;
                    sum.data_bytes += n;
                    vec![b]
                }
                Ok((_, Item::Blocks(k, raw))) => {
                    let mut enc: Vec<([u8; 16], Vec<u8>)> = vec![([0; 16], Vec::new()); raw.len()];
                    let per = raw.len().div_ceil(threads).max(1);
                    std::thread::scope(|s| {
                        for (src, dst) in raw.chunks(per).zip(enc.chunks_mut(per)) {
                            s.spawn(move || {
                                for ((_, b), d) in src.iter().zip(dst.iter_mut()) {
                                    let h = md5(b);
                                    let c = if opts.compression == 0 { b.clone() } else { compress_block(b, depth) };
                                    *d = (h, c);
                                }
                            });
                        }
                    });
                    let mut out = Vec::with_capacity(enc.len());
                    for ((i, _), (h, c)) in raw.iter().zip(enc) {
                        records[k][*i] = (pos, h, c.len() as u32);
                        pos += c.len() as u64;
                        sum.data_bytes += plans[k].bs;
                        done += plans[k].bs;
                        out.push(c);
                    }
                    out
                }
            };
            if out_tx.send(out).is_err() {
                break; // the writer stopped; its error is returned below
            }
            progress(done, total);
        }
        drop(raw_rx); // stops the reader
        drop(out_tx);
        let w = writer.join().expect("image writer")?;
        match failed {
            Some(e) => Err(e),
            None => Ok(w),
        }
    })?;

    // ------------------------------------------------------------ metadata
    let meta_at = pos;
    let ts = opts.unix_time;
    let mut m: Vec<u8> = Vec::with_capacity(1 << 20);
    m.extend_from_slice(b"mrbm");
    m.extend_from_slice(&0x4e3d_477fu32.to_le_bytes());
    m.extend_from_slice(&0x200u32.to_le_bytes());
    m.resize(512, 0);
    m.extend_from_slice(&opts.image_id);
    m.extend_from_slice(&0u32.to_le_bytes());
    cstring(&mut m, &opts.recorded_path);
    // 32 bytes: constants, compression, "all sectors" flag (0 = intelligent copy), constants.
    m.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x40, 0x1f, 0, 0, 0, 0, 0, 0, 0, 0]);
    m.extend_from_slice(&(opts.compression as u32).to_le_bytes());
    m.extend_from_slice(&[0x30, 0x2a, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0]);
    let dir = Path::new(&opts.recorded_path)
        .parent()
        .map(|d| {
            let s = d.to_string_lossy().to_string();
            if s.ends_with('\\') { s } else { s + "\\" }
        })
        .unwrap_or_default();
    cstring(&mut m, &backup_xml(disk, parts, opts, &dir, meta_at));
    // Disk information.
    m.extend_from_slice(&ts.to_le_bytes());
    m.extend_from_slice(&[0; 16]);
    m.extend_from_slice(&[1, 1, 0, 0, 0]);
    m.extend_from_slice(&disk.number.to_le_bytes());
    m.extend_from_slice(&[0; 4]);
    // Full name: the non-empty strings joined with a space, trailing spaces trimmed (observed).
    let full: Vec<&str> = [disk.vendor.as_str(), disk.product.as_str(), disk.revision.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    for s in [disk.serial.as_str(), &disk.vendor, &disk.product, &disk.revision, full.join(" ").trim_end()] {
        cstring(&mut m, s);
    }
    m.extend_from_slice(&disk.cylinders.to_le_bytes());
    m.extend_from_slice(&disk.media_type.to_le_bytes());
    m.extend_from_slice(&disk.tracks_per_cylinder.to_le_bytes());
    m.extend_from_slice(&disk.sectors_per_track.to_le_bytes());
    m.extend_from_slice(&(SECTOR as u32).to_le_bytes());
    m.extend_from_slice(&lead);
    m.extend_from_slice(&[0; 8]);
    m.extend_from_slice(&(parts.len() as u32).to_le_bytes());
    for (k, (p, pl)) in parts.iter().zip(&plans).enumerate() {
        let last = p.offset + p.len - 1;
        m.extend_from_slice(&p.offset.to_le_bytes());
        m.extend_from_slice(&last.to_le_bytes());
        m.extend_from_slice(&[0; 8]);
        m.extend_from_slice(&p.entry);
        m.extend_from_slice(&p.signature.to_le_bytes());
        m.extend_from_slice(&p.offset.to_le_bytes());
        m.push(p.letter);
        cstring(&mut m, &p.volume);
        cstring(&mut m, &p.label);
        m.extend_from_slice(&p.index.to_le_bytes());
        m.extend_from_slice(&(p.kind as u16).to_le_bytes());
        m.extend_from_slice(&disk.number.to_le_bytes());
        m.extend_from_slice(&[0; 7]);
        m.push(0x80);
        m.extend_from_slice(&ts.to_le_bytes());
        m.extend_from_slice(&p.offset.to_le_bytes());
        m.extend_from_slice(&p.len.to_le_bytes());
        let (fat_start, mft_at, record, cluster, free, clusters, ntfs) = match p.fs {
            MrFs::Ntfs { cluster, record, free_clusters, mft_at } => {
                (0, mft_at, record, cluster, free_clusters, p.len / cluster as u64, 1u32)
            }
            MrFs::Fat { cluster, fat_start, clusters, free_clusters, .. } => (fat_start, 0, 0, cluster, free_clusters, clusters, 0),
            MrFs::Raw => (0, 0, 0, 4096, 0, p.len / 4096, 0),
        };
        m.extend_from_slice(&p.index_start().to_le_bytes());
        m.extend_from_slice(&fat_start.to_le_bytes());
        m.extend_from_slice(&mft_at.to_le_bytes());
        m.extend_from_slice(&last.to_le_bytes());
        m.extend_from_slice(&record.to_le_bytes());
        m.extend_from_slice(&(cluster / SECTOR as u32).to_le_bytes());
        m.extend_from_slice(&(SECTOR as u32).to_le_bytes());
        m.extend_from_slice(&(free.min(u32::MAX as u64) as u32).to_le_bytes());
        m.extend_from_slice(&(clusters.min(u32::MAX as u64) as u32).to_le_bytes());
        m.extend_from_slice(&ntfs.to_le_bytes());
        m.extend_from_slice(&0u32.to_le_bytes());
        m.extend_from_slice(&(pl.bs as u32).to_le_bytes());
        m.extend_from_slice(&1u32.to_le_bytes());
        m.extend_from_slice(&[0, 0]);
        cstring(&mut m, &opts.recorded_path);
        m.extend_from_slice(&[3, 0, 0, 0, 1, 0, 0, 0]);
        let (so, sl, sh) = sys[k];
        m.extend_from_slice(&0u16.to_le_bytes());
        m.extend_from_slice(&so.to_le_bytes());
        m.extend_from_slice(&(sl as u32).to_le_bytes());
        m.extend_from_slice(&sh);
        m.extend_from_slice(&(pl.count as u32).to_le_bytes());
        for &(off, h, clen) in &records[k] {
            if clen == 0 {
                m.extend_from_slice(&[0; 24]);
                m.extend_from_slice(&(1u32 << 24).to_le_bytes());
            } else {
                m.extend_from_slice(&off.to_le_bytes());
                m.extend_from_slice(&h);
                m.extend_from_slice(&(clen | 1 << 24).to_le_bytes());
            }
            m.extend_from_slice(&0u16.to_le_bytes());
        }
    }
    // Footer: metadata pointer (+512), magic, version 7, MD5 of the metadata after `mrbm`.
    m.extend_from_slice(&(meta_at + 512).to_le_bytes());
    m.extend_from_slice(b"__79241006_2651_11D4_\0");
    m.extend_from_slice(&7u16.to_le_bytes());
    let h = md5(&m[512..]);
    m.extend_from_slice(&h);
    w.write_all(&m)?;
    w.flush()?;
    let mut f = w.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    f.sync_all()?;
    sum.file_bytes = f.seek(SeekFrom::End(0))?;
    sum.reopened = f.reopened();
    progress(total, total);
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_size_matches_reflect() {
        assert_eq!(block_size(100 << 20), 65536);
        assert_eq!(block_size(117 << 30), 65536);
        assert_eq!(block_size(0x3b_3780_0000), 0x11000); // 236.9 GiB, owner image
        assert_eq!(block_size(0x4a_b8a0_0000), 0x16000); // 298.9 GiB, GPT sample
        assert_eq!(record_count(0x5ef_0000, 65536), 1520);
        assert_eq!(record_count(0x533e_0000, 65536), 21312);
        assert_eq!(record_count(0x2580_0000, 65536), 9600);
        assert_eq!(record_count(0x4a_b8a0_0000, 0x16000), 3_561_403);
        assert_eq!(record_count(0x3b_3780_0000, 0x11000), 3_652_548);
    }

    #[test]
    fn cstring_forms() {
        let mut v = Vec::new();
        cstring(&mut v, "abc");
        assert_eq!(v, b"\x03abc");
        let mut v = Vec::new();
        cstring(&mut v, &"x".repeat(300));
        assert_eq!(&v[..3], &[0xff, 0x2c, 0x01]);
        let mut v = Vec::new();
        cstring(&mut v, "é");
        assert_eq!(v, b"\x01?");
    }
}
