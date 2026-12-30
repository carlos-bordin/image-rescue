//! Read-only access to Macrium Reflect disk images (`.mrimg`), for importing them into `.cimg`.
//!
//! Written from the black-box analysis in `docs/research/05-mrimg-format.md` (files made by
//! Reflect 8.0.6353 from disks with known content). Anything outside what was observed there is
//! refused: other footer versions, encryption, incremental/differential or split images,
//! sector sizes other than 512, unknown block or token forms. Every block is checked against
//! the MD5 stored in the index before it is used.
//!
//! The image is presented as the whole source disk (`MrimgSource`, a `BlockSource`) plus an
//! extent list (`MrImage::extents`): partition-table sectors, the stored 64 KiB blocks of each
//! partition, a rebuilt GPT backup and NTFS backup boot sector are Data; the rest is Unallocated.

use crate::error::{Error, Result};
use crate::format::{Extent, ExtentKind};
use crate::source::BlockSource;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const SECTOR: u64 = 512;
const FOOTER_MAGIC: &[u8] = b"__79241006_2651_11D4_";
const RECORD: usize = 30;
/// Largest block size read. The writer refuses partitions that would need larger ones.
pub(crate) const MAX_BLOCK: u64 = 8 << 20;

fn fmt_err(m: impl Into<String>) -> Error {
    Error::Format(format!("Macrium image: {}", m.into()))
}
fn unsup(m: impl Into<String>) -> Error {
    Error::Unsupported(format!("Macrium image: {}", m.into()))
}
fn le16(b: &[u8], p: usize) -> usize {
    u16::from_le_bytes([b[p], b[p + 1]]) as usize
}
fn le32(b: &[u8], p: usize) -> usize {
    u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]) as usize
}
fn le64(b: &[u8], p: usize) -> u64 {
    u64::from_le_bytes(b[p..p + 8].try_into().unwrap())
}
fn get(b: &[u8], p: usize, n: usize) -> Result<&[u8]> {
    b.get(p..p.checked_add(n).ok_or_else(|| fmt_err("offset overflow"))?).ok_or_else(|| fmt_err("truncated metadata"))
}

/// Decompresses one Macrium block payload (after its 9-byte header) to exactly `dlen` bytes.
///
/// Stream: a little-endian u32 control word, then 31 items (bit 0 first; bit 31 is a marker):
/// bit 0 = one literal byte, bit 1 = a token whose low bits select the form:
/// `..00` 1 byte: copy 3 from distance b0>>2;  `..01` 2 bytes: copy 3, distance u16>>2;
/// `..10` 2 bytes: copy ((u16>>2)&15)+3, distance u16>>6;  `.011` 3 bytes: copy (b0>>3)+3,
/// distance u16 at +1;  `0111` 4 bytes: copy ((u32>>4)&0x7ff)+3, distance u32>>15, or if the
/// u32 is exactly 7: 12 bytes with u32 length and u32 distance;  `1111` 3 bytes: run of byte
/// at +2, length (b1<<4|b0>>4), or if that is 0: 7 bytes with u32 length at +3.
pub fn decompress(src: &[u8], dlen: usize) -> Result<Vec<u8>> {
    let bad = |m: &str| Error::Corrupt(format!("Macrium block: {m}"));
    let mut out: Vec<u8> = Vec::with_capacity(dlen);
    let mut p = 0usize;
    while out.len() < dlen {
        let cw = le32(get(src, p, 4).map_err(|_| bad("stream ends early"))?, 0);
        p += 4;
        for bit in 0..31 {
            if out.len() >= dlen {
                break;
            }
            if cw & (1 << bit) == 0 {
                out.push(*src.get(p).ok_or_else(|| bad("stream ends early"))?);
                p += 1;
                continue;
            }
            let t = src.get(p..(p + 12).min(src.len())).ok_or_else(|| bad("stream ends early"))?;
            let need = |n: usize| if t.len() >= n { Ok(()) } else { Err(bad("stream ends early")) };
            need(1)?;
            let b0 = t[0] as usize;
            let (len, dist, n) = match b0 & 3 {
                0 => (3, b0 >> 2, 1),
                1 => {
                    need(2)?;
                    (3, le16(t, 0) >> 2, 2)
                }
                2 => {
                    need(2)?;
                    let w = le16(t, 0);
                    (((w >> 2) & 15) + 3, w >> 6, 2)
                }
                _ => match b0 & 0xf {
                    0x3 | 0xb => {
                        need(3)?;
                        ((b0 >> 3) + 3, le16(t, 1), 3)
                    }
                    0x7 => {
                        need(4)?;
                        let w = le32(t, 0);
                        if w == 7 {
                            need(12)?;
                            (le32(t, 4), le32(t, 8), 12)
                        } else {
                            (((w >> 4) & 0x7ff) + 3, w >> 15, 4)
                        }
                    }
                    _ => {
                        // 0xf: run of one byte value
                        need(3)?;
                        let short = ((t[1] as usize) << 4) | (b0 >> 4);
                        let (len, n) = if short == 0 {
                            need(7)?;
                            (le32(t, 3), 7)
                        } else {
                            (short, 3)
                        };
                        if out.len() + len > dlen {
                            return Err(bad("run past the end of the block"));
                        }
                        let v = t[2];
                        out.resize(out.len() + len, v);
                        p += n;
                        continue;
                    }
                },
            };
            if dist == 0 || dist > out.len() || out.len() + len > dlen {
                return Err(bad("copy outside the block"));
            }
            let from = out.len() - dist;
            // A copy may reach into what it writes: then the piece that is there repeats.
            let mut left = len;
            while left > 0 {
                let n = left.min(out.len() - from);
                out.extend_from_within(from..from + n);
                left -= n;
            }
            p += n;
        }
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct MrRecord {
    /// File offset of the stored block; meaningless when `clen == 0` (block not stored).
    pub off: u64,
    pub clen: u32,
    pub md5: [u8; 16],
}

#[derive(Clone, Debug)]
pub struct MrPart {
    pub number: u32,
    pub offset: u64,
    pub len: u64,
    /// Uncompressed bytes per index record.
    pub block: u64,
    /// Partition-relative offset of record 0. Non-zero for FAT: the area before the cluster
    /// heap (boot sector, FATs) is stored raw and separately, the index starts after it.
    pub heap: u64,
    pub records: Vec<MrRecord>,
}

impl MrPart {
    pub fn stored_blocks(&self) -> usize {
        self.records.iter().filter(|r| r.clen != 0).count()
    }
}

#[derive(Clone, Debug)]
pub struct MrImage {
    pub path: PathBuf,
    pub image_id: String,
    pub reflect: String,
    /// 0 none, 1 medium, 2 high (blocks carry a 9-byte header unless 0).
    pub compression: u8,
    pub disk_model: String,
    pub disk_size: u64,
    pub gpt: bool,
    pub parts: Vec<MrPart>,
    /// Sectors served verbatim: (disk offset, bytes). Partition tables and rebuilt copies.
    pub fixed: Vec<(u64, Vec<u8>)>,
    pub notes: Vec<String>,
}

fn find(h: &[u8], n: &[u8], from: usize) -> Option<usize> {
    if from >= h.len() || n.is_empty() {
        return None;
    }
    h[from..].windows(n.len()).position(|w| w == n).map(|p| p + from)
}

/// Text of the first `<t ...>` element; None when there is none or it is `<t/>`.
fn xml_tag(xml: &str, t: &str) -> Option<String> {
    let open = format!("<{t}");
    let mut rest = xml;
    loop {
        rest = &rest[rest.find(&open)? + open.len()..];
        // Not a longer name that starts the same.
        if !rest.starts_with(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace()) {
            continue;
        }
        let end = rest.find('>')?;
        if rest[..end].ends_with('/') {
            return None;
        }
        return rest[end + 1..].split('<').next().map(|s| s.trim().to_string());
    }
}

impl MrImage {
    /// Tells this image from every other one, also from a newer one of the same name.
    pub fn identity(&self) -> String {
        let mut h = [0u8; 16];
        for p in &self.parts {
            // In pieces: a big partition has millions of records.
            for piece in p.records.chunks(4096) {
                let mut b = h.to_vec();
                for r in piece {
                    b.extend_from_slice(&r.off.to_le_bytes());
                    b.extend_from_slice(&r.clen.to_le_bytes());
                    b.extend_from_slice(&r.md5);
                }
                h = md5(&b);
            }
        }
        let parts: Vec<_> = self.parts.iter().map(|p| (p.number, p.offset, p.len, p.block, p.heap)).collect();
        format!("{}-{}-{parts:?}-{:?}-{h:02x?}", self.image_id, self.disk_size, self.fixed.iter().map(|f| (f.0, md5(&f.1))).collect::<Vec<_>>())
    }

    pub fn open(path: &Path) -> Result<MrImage> {
        let mut f = File::open(path)?;
        let n = f.metadata()?.len();
        if n < 4096 {
            return Err(fmt_err("file too small"));
        }
        let mut tail = [0u8; 48];
        f.seek(SeekFrom::Start(n - 48))?;
        f.read_exact(&mut tail)?;
        if &tail[8..29] != FOOTER_MAGIC {
            return Err(fmt_err("not a Macrium Reflect image (footer magic missing)"));
        }
        if tail[29] != 0 || le16(&tail, 30) != 7 {
            return Err(unsup(format!("footer version {} (only 7, Reflect 8.0, is known)", le16(&tail, 30))));
        }
        let ptr = le64(&tail, 0);
        if ptr < 512 || ptr > n - 48 {
            return Err(fmt_err("bad metadata pointer"));
        }
        let meta_at = ptr - 512;
        let meta_len = n - meta_at;
        if meta_len > 4 << 30 {
            return Err(fmt_err("metadata too large"));
        }
        let mut magic = [0u8; 4];
        f.seek(SeekFrom::Start(meta_at))?;
        f.read_exact(&mut magic)?;
        if &magic != b"mrbm" {
            return Err(fmt_err("metadata magic missing"));
        }
        // The length comes from the file; the search for images opens every one it finds.
        let mut m = Vec::new();
        if m.try_reserve_exact(meta_len as usize).is_err() {
            return Err(std::io::Error::new(std::io::ErrorKind::OutOfMemory, format!("Macrium image: not enough memory for its index ({meta_len} bytes)")).into());
        }
        m.resize(meta_len as usize, 0u8);
        f.seek(SeekFrom::Start(meta_at))?;
        f.read_exact(&mut m)?;
        // Without this a damaged index entry can pass for a block that was not stored.
        if md5(&m[512..m.len() - 16])[..] != m[m.len() - 16..] {
            return Err(Error::Corrupt("Macrium image: its index is damaged (MD5 mismatch)".into()));
        }
        let image_id: String = get(&m, 512, 8)?.iter().map(|b| format!("{b:02X}")).collect();
        // Length: one byte, or FF and two bytes.
        let (head, plen) = match get(&m, 524, 1)?[0] {
            0xff => (3, le16(get(&m, 525, 2)?, 0)),
            n => (1, n as usize),
        };
        let anchor = get(&m, 524, head + plen)?.to_vec();

        let xs = find(&m, b"<?xml", 0).ok_or_else(|| fmt_err("backup definition missing"))?;
        let xe = find(&m, b"</backup_definition>", xs).ok_or_else(|| fmt_err("backup definition truncated"))? + 20;
        let xml = String::from_utf8_lossy(&m[xs..xe]).to_string();
        let reflect = xml.split("reflect=\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("?").to_string();
        let compression: u8 = match xml_tag(&xml, "compression").as_deref() {
            Some("0") => 0,
            Some("1") => 1,
            Some("2") => 2,
            c => return Err(unsup(format!("compression setting {c:?}"))),
        };
        if xml_tag(&xml, "aes").is_some_and(|a| a != "0" && !a.is_empty())
            || xml_tag(&xml, "password").is_some_and(|p| !p.is_empty())
        {
            return Err(unsup("encrypted or password-protected images are not supported"));
        }
        if xml_tag(&xml, "backup_type").is_some_and(|t| t != "0") {
            return Err(unsup("not a disk image (file and folder backup)"));
        }
        if let Some(mth) = xml_tag(&xml, "method") {
            if mth == "1" || mth == "2" {
                return Err(unsup("incremental and differential images are not supported; use the full image"));
            }
        }

        // Disk information: fixed 33 bytes after the XML (and its newline), five length-prefixed
        // strings (serial, vendor, product, revision, full name), DISK_GEOMETRY, sector 0.
        let mut p = xe + 1 + 33;
        let mut strs = Vec::new();
        for _ in 0..5 {
            let l = get(&m, p, 1)?[0] as usize;
            strs.push(String::from_utf8_lossy(get(&m, p + 1, l)?).trim().to_string());
            p += 1 + l;
        }
        let geo = get(&m, p, 24)?;
        let (cyl, tpc, spt, bps) = (le64(geo, 0), le32(geo, 12) as u64, le32(geo, 16) as u64, le32(geo, 20) as u64);
        if bps != SECTOR {
            return Err(unsup(format!("{bps}-byte sectors (only 512 is supported)")));
        }
        p += 24;
        let mbr = get(&m, p, 512)?.to_vec();
        if mbr[510] != 0x55 || mbr[511] != 0xAA {
            return Err(fmt_err("stored MBR has no signature"));
        }
        let gpt = (0..4).any(|i| mbr[446 + 16 * i + 4] == 0xEE);
        // Reflect stores the first 63 sectors (MBR or protective MBR + GPT, the gap before the
        // first partition, e.g. a boot loader there).
        let lead = get(&m, p, 63 * SECTOR as usize)?.to_vec();
        let mut fixed: Vec<(u64, Vec<u8>)> = vec![(0, lead)];
        let mut table: Vec<(u64, u64)> = Vec::new();
        let disk_size;
        if gpt {
            let h = get(&m, p + 512, 512)?.to_vec();
            if &h[0..8] != b"EFI PART" {
                return Err(fmt_err("stored GPT header missing"));
            }
            let hsize = le32(&h, 12);
            if !(92..=512).contains(&hsize) {
                return Err(fmt_err("GPT header size"));
            }
            let mut hc = h[..hsize].to_vec();
            hc[16..20].fill(0);
            if crc32fast::hash(&hc) != le32(&h, 16) as u32 {
                return Err(Error::Corrupt("Macrium image: stored GPT header CRC mismatch".into()));
            }
            let (alt, ent_lba, ne, es) = (le64(&h, 32), le64(&h, 72), le32(&h, 80), le32(&h, 84));
            if le64(&h, 24) != 1 || ent_lba < 2 || es < 128 || ne == 0 || ne * es > 1 << 20 || alt >= 1 << 48 || ent_lba >= alt || alt <= (ne * es) as u64 / SECTOR + 1 {
                return Err(unsup("unusual GPT geometry"));
            }
            let entries = get(&m, p + 1024, ne * es)?.to_vec();
            if crc32fast::hash(&entries) != le32(&h, 88) as u32 {
                return Err(Error::Corrupt("Macrium image: stored GPT entries CRC mismatch".into()));
            }
            disk_size = (alt + 1) * SECTOR;
            for i in 0..ne {
                let e = &entries[i * es..(i + 1) * es];
                if e[0..16].iter().all(|&b| b == 0) {
                    continue;
                }
                let (s, l) = (le64(e, 32), le64(e, 40));
                if l < s || l >= alt {
                    return Err(fmt_err("a GPT entry has an impossible place"));
                }
                table.push((s * SECTOR, (l - s + 1) * SECTOR));
            }
            // Backup GPT at the end: entries then header, LBAs swapped, CRC recomputed.
            let ent_sectors = ((ne * es) as u64).div_ceil(SECTOR);
            let back_ent = alt - ent_sectors;
            let mut bh = h.clone();
            bh[24..32].copy_from_slice(&alt.to_le_bytes());
            bh[32..40].copy_from_slice(&1u64.to_le_bytes());
            bh[72..80].copy_from_slice(&back_ent.to_le_bytes());
            bh[16..20].fill(0);
            let c = crc32fast::hash(&bh[..hsize]);
            bh[16..20].copy_from_slice(&c.to_le_bytes());
            fixed.push((SECTOR, h));
            fixed.push((ent_lba * SECTOR, entries.clone()));
            fixed.push((back_ent * SECTOR, entries));
            fixed.push((alt * SECTOR, bh));
        } else {
            for i in 0..4 {
                let e = &mbr[446 + 16 * i..446 + 16 * (i + 1)];
                if e[4] == 0 {
                    continue;
                }
                if e[4] == 0x05 || e[4] == 0x0F || e[4] == 0x85 {
                    return Err(unsup("MBR disks with extended/logical partitions"));
                }
                table.push((le32(e, 8) as u64 * SECTOR, le32(e, 12) as u64 * SECTOR));
            }
            let end = table.iter().map(|&(o, l)| o + l).max().unwrap_or(0);
            let geometry = cyl.saturating_mul(tpc * spt).saturating_mul(SECTOR);
            if geometry > 1 << 50 {
                return Err(fmt_err("impossible disk geometry"));
            }
            disk_size = geometry.max(end).div_ceil(1 << 20) * (1 << 20);
        }
        if table.iter().any(|&(o, l)| o + l > disk_size || o % SECTOR != 0) {
            return Err(fmt_err("a partition lies outside the disk"));
        }

        // Partition descriptors: each contains the image path, then 03 00 00 00 01 00 00 00,
        // 30 more bytes, the u32 record count and the 30-byte records.
        let mut parts: Vec<MrPart> = Vec::new();
        let mut prev_end = xe;
        let mut at = find(&m, &anchor, 524 + anchor.len());
        while let Some(a) = at {
            let after = a + anchor.len();
            if get(&m, after, 8)? != [3, 0, 0, 0, 1, 0, 0, 0] {
                return Err(fmt_err("partition descriptor layout"));
            }
            let cnt = le32(get(&m, after + 38, 4)?, 0);
            // Block size of this partition (64 KiB usually; larger on big volumes, e.g. 68 KiB).
            let bs = le32(get(&m, a - 10, 4)?, 0) as u64;
            // Our own images of partitions over 3.5 TiB have blocks over 1 MiB.
            if !(4096..=MAX_BLOCK).contains(&bs) || !bs.is_multiple_of(SECTOR) {
                return Err(unsup(format!("block size {bs}")));
            }
            let rec0 = after + 42;
            // System area: [u16 file part][u64 file offset][u32 length][MD5], stored raw (FAT;
            // all zero for NTFS).
            let sa = get(&m, after + 8, 30)?;
            let (sys_off, sys_len) = (le64(sa, 2), le32(sa, 10) as u64);
            if le16(sa, 0) != 0 {
                return Err(unsup("split image sets (more than one file) are not supported yet"));
            }
            let region = m.get(prev_end..a).ok_or_else(|| fmt_err("partition descriptor layout"))?;
            let hits: Vec<usize> = table
                .iter()
                .enumerate()
                .filter(|(_, &(o, l))| (cnt as u64) <= l.div_ceil(bs) + 16 && find(region, &o.to_le_bytes(), 0).is_some())
                .map(|(i, _)| i)
                .filter(|i| !parts.iter().any(|p| p.number == *i as u32 + 1))
                .collect();
            if hits.len() != 1 {
                let t: Vec<String> = table.iter().map(|(o, l)| format!("{o}+{l}")).collect();
                return Err(fmt_err(format!(
                    "cannot match partition descriptor {} ({cnt} records of {bs} bytes, {} candidates) to the partition table [{}]",
                    parts.len() + 1,
                    hits.len(),
                    t.join(", ")
                )));
            }
            let (offset, len) = table[hits[0]];
            if sys_len >= len || sys_len % SECTOR != 0 || sys_len > 256 << 20 || (sys_len != 0 && sys_off.checked_add(sys_len).is_none_or(|e| e > meta_at)) {
                return Err(fmt_err("system area outside the partition or the data area"));
            }
            if sys_len != 0 {
                let mut b = vec![0u8; sys_len as usize];
                f.seek(SeekFrom::Start(sys_off))?;
                f.read_exact(&mut b)?;
                if md5(&b)[..] != sa[14..30] {
                    return Err(Error::Corrupt(format!("Macrium image: partition {} system area: MD5 mismatch", hits[0] + 1)));
                }
                fixed.push((offset, b));
            }
            let raw = get(&m, rec0, cnt * RECORD)?;
            let mut records = Vec::with_capacity(cnt);
            for r in 0..cnt {
                let x = &raw[r * RECORD..(r + 1) * RECORD];
                let w = le32(x, 24);
                let (clen, flag, part) = (w & 0xff_ffff, w >> 24, le16(x, 28));
                if part != 0 {
                    return Err(unsup("split image sets (more than one file) are not supported yet"));
                }
                if flag != 1 {
                    return Err(unsup(format!("index record flag {flag}")));
                }
                let off = le64(x, 0);
                if clen != 0 {
                    if sys_len + (r as u64) * bs >= len {
                        return Err(fmt_err("stored block past the end of its partition"));
                    }
                    if off.checked_add(clen as u64).is_none_or(|e| e > meta_at) || clen as u64 > bs + bs / 8 + 64 {
                        return Err(fmt_err("block outside the data area"));
                    }
                }
                records.push(MrRecord { off, clen: clen as u32, md5: x[8..24].try_into().unwrap() });
            }
            parts.push(MrPart { number: hits[0] as u32 + 1, offset, len, block: bs, heap: sys_len, records });
            prev_end = rec0 + cnt * RECORD;
            at = find(&m, &anchor, prev_end);
        }
        if parts.is_empty() {
            return Err(fmt_err("no partitions found"));
        }
        let mut notes = Vec::new();
        for (i, &(o, l)) in table.iter().enumerate() {
            if !parts.iter().any(|p| p.number == i as u32 + 1) {
                notes.push(format!("partition {} ({} bytes at {o}) is not in the image; that place on the target disk is not written and keeps what it holds now", i + 1, l));
            }
        }
        let mut img = MrImage {
            path: path.to_path_buf(),
            image_id,
            reflect,
            compression,
            disk_model: strs[4].clone(),
            disk_size,
            gpt,
            parts,
            fixed,
            notes,
        };
        img.add_ntfs_backup_boot_sectors()?;
        Ok(img)
    }

    /// NTFS keeps a copy of its boot sector after the last cluster; Macrium does not store it
    /// when it lies past the last indexed block. Rebuild it from the boot sector (as our own
    /// backup does) so restored volumes pass chkdsk.
    fn add_ntfs_backup_boot_sectors(&mut self) -> Result<()> {
        let mut src = MrimgSource::new(self)?;
        let mut add = Vec::new();
        for p in &self.parts {
            if p.heap != 0 || p.records.first().is_none_or(|r| r.clen == 0) {
                continue;
            }
            let mut bs = vec![0u8; 512];
            src.read_at(p.offset, &mut bs)?;
            if &bs[3..11] != b"NTFS    " || bs[510] != 0x55 || bs[511] != 0xAA {
                continue;
            }
            // As in our own backups: a valid old header must not stay on the disk.
            let base = p.offset;
            let mut rd = |o: u64, b: &mut [u8]| -> Result<()> {
                Ok(src.read_at(base.checked_add(o).ok_or_else(|| fmt_err("offset overflow"))?, b)?)
            };
            if let Ok(Some((o, l))) = crate::ntfsmap::root_file_start(&mut rd, "hiberfil.sys") {
                let l = l.min(64 << 10);
                if o.checked_add(l).is_some_and(|e| e <= p.len) {
                    add.push((base + o, vec![0u8; l as usize]));
                }
            }
            let Some(at) = le64(&bs, 0x28).checked_mul(SECTOR).filter(|a| a.checked_add(SECTOR).is_some_and(|e| e <= p.len)) else { continue };
            let blk = (at / p.block) as usize;
            if p.records.get(blk).is_none_or(|r| r.clen == 0) {
                add.push((p.offset + at, bs));
            }
        }
        self.fixed.extend(add);
        Ok(())
    }

    /// Extent list for `create_image`: Data where the image has bytes, Unallocated elsewhere.
    pub fn extents(&self) -> Vec<Extent> {
        let mut data: Vec<(u64, u64)> = self.fixed.iter().map(|(o, b)| (*o, *o + b.len() as u64)).collect();
        for p in &self.parts {
            for (i, r) in p.records.iter().enumerate() {
                if r.clen == 0 {
                    continue;
                }
                let s = p.heap + i as u64 * p.block;
                data.push((p.offset + s, p.offset + (s + p.block).min(p.len)));
            }
        }
        data.sort_unstable();
        let mut out = Vec::new();
        let mut at = 0u64;
        for (s, e) in data {
            let e = e.min(self.disk_size);
            if e <= at {
                continue;
            }
            let s = s.max(at);
            if s > at {
                out.push(Extent::new(at, s - at, ExtentKind::Unallocated));
            }
            match out.last_mut() {
                Some(l) if l.kind == ExtentKind::Data && l.offset + l.len == s => l.len += e - s,
                _ => out.push(Extent::new(s, e - s, ExtentKind::Data)),
            }
            at = e;
        }
        if at < self.disk_size {
            out.push(Extent::new(at, self.disk_size - at, ExtentKind::Unallocated));
        }
        out
    }

    pub fn stored_bytes(&self) -> u64 {
        self.extents().iter().filter(|e| e.kind == ExtentKind::Data).map(|e| e.len).sum()
    }

    pub fn source(&self) -> Result<MrimgSource> {
        MrimgSource::new(self)
    }
}

/// The imaged disk as a `BlockSource`. Blocks are read, MD5-checked and decompressed on demand.
pub struct MrimgSource {
    f: crate::retry::RetryFile,
    compression: u8,
    disk_size: u64,
    parts: Vec<MrPart>,
    fixed: Vec<(u64, Vec<u8>)>,
    /// Decoded blocks by (partition, block).
    cache: std::collections::HashMap<(usize, usize), Vec<u8>>,
    /// Where the last read ended.
    next: u64,
}

impl MrimgSource {
    fn new(img: &MrImage) -> Result<MrimgSource> {
        Ok(MrimgSource {
            f: crate::retry::RetryFile::open(&img.path, 0)?,
            compression: img.compression,
            disk_size: img.disk_size,
            parts: img.parts.clone(),
            fixed: img.fixed.clone(),
            cache: Default::default(),
            next: u64::MAX,
        })
    }

    /// Decoded length a block must at least have.
    fn want(&self, pi: usize, bi: usize) -> usize {
        let p = &self.parts[pi];
        (p.len - p.heap - bi as u64 * p.block).min(p.block) as usize
    }

    /// Makes sure blocks `first..=last` of a partition are decoded. When reads go on where the
    /// last one ended, blocks after them are decoded too: reading is done here, MD5 and
    /// decompression by several threads.
    fn load(&mut self, pi: usize, first: usize, last: usize, ahead: bool) -> io::Result<()> {
        let recs = &self.parts[pi].records;
        let last = last.min(recs.len().saturating_sub(1));
        if (first..=last).all(|b| recs[b].clen == 0 || self.cache.contains_key(&(pi, b))) {
            return Ok(());
        }
        self.cache.retain(|k, _| k.0 == pi && (first..=last).contains(&k.1));
        let mut todo: Vec<usize> = (first..=last).filter(|&b| recs[b].clen != 0 && !self.cache.contains_key(&(pi, b))).collect();
        if ahead {
            let room = (READ_AHEAD / self.parts[pi].block.max(1)) as usize;
            todo.extend((last + 1..recs.len()).take(4 * room).filter(|&b| recs[b].clen != 0).take(room));
        }
        let mut raw: Vec<(usize, Vec<u8>)> = Vec::with_capacity(todo.len());
        for b in todo {
            let mut v = vec![0u8; recs[b].clen as usize];
            let r = self.f.seek(SeekFrom::Start(recs[b].off)).and_then(|_| self.f.read_exact(&mut v));
            match r {
                Ok(()) => raw.push((b, v)),
                Err(e) if b <= last => return Err(e),
                // Only read ahead: reported when that block is really needed.
                Err(_) => break,
            }
        }
        let (p, compression) = (&self.parts[pi], self.compression);
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(raw.len().div_ceil(4)).max(1);
        let per = raw.len().div_ceil(threads).max(1);
        let one = |(b, v): (usize, Vec<u8>)| (b, decode_block(p, b, v, compression, self.want(pi, b)));
        let done: Vec<(usize, io::Result<Vec<u8>>)> = if threads == 1 {
            raw.into_iter().map(one).collect()
        } else {
            let mut groups: Vec<Vec<(usize, Vec<u8>)>> = Vec::new();
            let mut it = raw.into_iter().peekable();
            while it.peek().is_some() {
                groups.push(it.by_ref().take(per).collect());
            }
            std::thread::scope(|s| {
                let h: Vec<_> = groups.into_iter().map(|g| s.spawn(|| g.into_iter().map(one).collect::<Vec<_>>())).collect();
                h.into_iter().flat_map(|h| h.join().expect("block decoder")).collect()
            })
        };
        for (b, r) in done {
            match r {
                Ok(v) => {
                    self.cache.insert((pi, b), v);
                }
                Err(e) if b <= last => return Err(e),
                Err(_) => {}
            }
        }
        Ok(())
    }
}

/// Decoded bytes kept ready after a sequential read.
const READ_AHEAD: u64 = 8 << 20;

/// Decompresses block `bi` of `p` and checks its MD5.
fn decode_block(p: &MrPart, bi: usize, b: Vec<u8>, compression: u8, want: usize) -> io::Result<Vec<u8>> {
    let ctx = |m: String| io::Error::new(io::ErrorKind::InvalidData, format!("partition {} block {bi}: {m}", p.number));
    let plain = if compression == 0 {
        b
    } else {
        if b.len() < 9 || le32(&b, 1) != b.len() {
            return Err(ctx("block header does not match the index".into()));
        }
        let dl = le32(&b, 5);
        if dl as u64 > p.block {
            return Err(ctx("block too large".into()));
        }
        match b[0] {
            3 => decompress(&b[9..], dl).map_err(|e| ctx(e.to_string()))?,
            2 if b.len() >= 9 + dl => b[9..9 + dl].to_vec(),
            fl => return Err(ctx(format!("unknown block type {fl}"))),
        }
    };
    if md5(&plain) != p.records[bi].md5 {
        return Err(ctx("MD5 mismatch: the image is damaged".into()));
    }
    if plain.len() < want {
        return Err(ctx("block shorter than its partition range".into()));
    }
    Ok(plain)
}

impl BlockSource for MrimgSource {
    fn size(&self) -> u64 {
        self.disk_size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset + buf.len() as u64;
        if end > self.disk_size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end of the disk"));
        }
        buf.fill(0);
        let ahead = offset == self.next;
        self.next = end;
        for pi in 0..self.parts.len() {
            // Indexed range of the partition: [offset + heap, offset + len). The system area
            // before it (FAT) is in `fixed`.
            let (po, pl) = (self.parts[pi].offset + self.parts[pi].heap, self.parts[pi].len - self.parts[pi].heap);
            if end <= po || offset >= po + pl {
                continue;
            }
            let s = offset.max(po);
            let e = end.min(po + pl);
            let mut at = s;
            if s < e && !self.parts[pi].records.is_empty() {
                let bs = self.parts[pi].block;
                let first = ((s - po) / bs) as usize;
                if first < self.parts[pi].records.len() {
                    self.load(pi, first, ((e - 1 - po) / bs) as usize, ahead)?;
                }
            }
            while at < e {
                let rel = at - po;
                let bs = self.parts[pi].block;
                let bi = (rel / bs) as usize;
                let in_blk = (rel % bs) as usize;
                let take = ((bs - rel % bs).min(e - at)) as usize;
                let stored = self.parts[pi].records.get(bi).is_some_and(|r| r.clen != 0);
                if stored {
                    let b = &self.cache[&(pi, bi)];
                    let d = (at - offset) as usize;
                    buf[d..d + take].copy_from_slice(&b[in_blk..in_blk + take]);
                }
                at += take as u64;
            }
        }
        for (o, bytes) in &self.fixed {
            let (fo, fe) = (*o, *o + bytes.len() as u64);
            if fe <= offset || fo >= end {
                continue;
            }
            let s = fo.max(offset);
            let e = fe.min(end);
            buf[(s - offset) as usize..(e - offset) as usize].copy_from_slice(&bytes[(s - fo) as usize..(e - fo) as usize]);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- block compressor

/// Bytes at the end of a block that are always written as literals. Reflect's decoder (like
/// QuickLZ, whose short token forms it shares) switches to "literals only" once it meets a
/// literal within the last 10 bytes of the block; its own encoder never starts a match after a
/// literal at `len - 11` or later (measured over 4,000 Reflect 8 blocks). Ending every token at
/// least this far before the end keeps all such positions literal.
const TAIL_LITERALS: usize = 10;

/// Reflect's decoder copies 4 bytes at a time: its own encoder never emits a match closer than 4
/// bytes back, and every run length is a multiple of 4 (both observed over 3,000 Reflect 8 blocks;
/// a block with a 7-byte run or a distance-1 match fails MRVerify).
const MIN_DIST: usize = 4;

/// Compresses one block into Reflect's block format (9-byte header included): type 3
/// (compressed) or, when that does not save anything, type 2 (stored). `depth` = match
/// candidates tried per position (1 = fast, larger = smaller output).
pub fn compress_block(src: &[u8], depth: usize) -> Vec<u8> {
    let n = src.len();
    let mut out: Vec<u8> = Vec::with_capacity(n + n / 8 + 32);
    out.extend_from_slice(&[3, 0, 0, 0, 0]);
    out.extend_from_slice(&(n as u32).to_le_bytes());
    let mut cw_at = out.len();
    out.extend_from_slice(&[0; 4]);
    let mut cw: u32 = 0;
    let mut items = 0u32;
    // Starts a new control word when the current one holds 31 items (bit 31 is the marker).
    let mut item = |out: &mut Vec<u8>, cw: &mut u32, cw_at: &mut usize, token: bool| {
        if items == 31 {
            out[*cw_at..*cw_at + 4].copy_from_slice(&(*cw | 1 << 31).to_le_bytes());
            *cw_at = out.len();
            out.extend_from_slice(&[0; 4]);
            *cw = 0;
            items = 0;
        }
        if token {
            *cw |= 1 << items;
        }
        items += 1;
    };
    const HBITS: u32 = 15;
    let mut head = vec![u32::MAX; 1 << HBITS];
    let mut prev = vec![u32::MAX; n];
    let hash = |p: usize| -> usize {
        let v = u32::from_le_bytes([src[p], src[p + 1], src[p + 2], 0]);
        (v.wrapping_mul(2654435761) >> (32 - HBITS)) as usize
    };
    let limit = n.saturating_sub(TAIL_LITERALS); // tokens end at or before this
    let mut i = 0usize;
    let insert = |p: usize, head: &mut Vec<u32>, prev: &mut Vec<u32>| {
        if p + 3 <= n {
            let h = hash(p);
            prev[p] = head[h];
            head[h] = p as u32;
        }
    };
    while i < n {
        let room = limit.saturating_sub(i);
        // Run of one byte value (needs no history; covers zero-filled blocks).
        let mut run = 0usize;
        if room >= 4 {
            let v = src[i];
            while run < room && src[i + run] == v {
                run += 1;
            }
            run &= !3;
        }
        // Longest earlier match among `depth` candidates.
        let (mut best, mut dist) = (0usize, 0usize);
        if room >= 3 {
            let mut c = head[hash(i)];
            let mut tries = depth;
            while c != u32::MAX && tries > 0 {
                let cp = c as usize;
                if i - cp < MIN_DIST {
                    c = prev[cp];
                    tries -= 1;
                    continue;
                }
                // Longer than the best so far only if it also matches there.
                if best > 0 && src[cp + best] != src[i + best] {
                    c = prev[cp];
                    tries -= 1;
                    continue;
                }
                let mut l = 0;
                while l < room && src[cp + l] == src[i + l] {
                    l += 1;
                }
                if l > best {
                    best = l;
                    dist = i - cp;
                    if l == room {
                        break;
                    }
                }
                c = prev[cp];
                tries -= 1;
            }
        }
        if run >= 4 && run >= best {
            item(&mut out, &mut cw, &mut cw_at, true);
            if run < 4096 {
                out.extend_from_slice(&[((run & 15) << 4) as u8 | 0x0f, (run >> 4) as u8, src[i]]);
            } else {
                out.extend_from_slice(&[0x0f, 0, src[i]]);
                out.extend_from_slice(&(run as u32).to_le_bytes());
            }
            for p in i..i + run {
                insert(p, &mut head, &mut prev);
            }
            i += run;
            continue;
        }
        // Reflect encodes a 3-byte match only in the 1- and 2-byte forms (never the 3-byte form).
        if best >= 3 && !(best == 3 && dist >= 16384) {
            let (l, d) = (best, dist);
            item(&mut out, &mut cw, &mut cw_at, true);
            if l == 3 && d < 64 {
                out.push((d << 2) as u8);
            } else if l == 3 && d < 16384 {
                out.extend_from_slice(&(((d << 2) | 1) as u16).to_le_bytes());
            } else if l <= 18 && d < 1024 {
                out.extend_from_slice(&(((d << 6) | ((l - 3) << 2) | 2) as u16).to_le_bytes());
            } else if l <= 34 && d < 65536 {
                out.push((((l - 3) << 3) | 3) as u8);
                out.extend_from_slice(&(d as u16).to_le_bytes());
            } else if l <= 2050 && d < 131072 {
                out.extend_from_slice(&(((d << 15) | ((l - 3) << 4) | 7) as u32).to_le_bytes());
            } else {
                out.extend_from_slice(&7u32.to_le_bytes());
                out.extend_from_slice(&(l as u32).to_le_bytes());
                out.extend_from_slice(&(d as u32).to_le_bytes());
            }
            for p in i..i + l {
                insert(p, &mut head, &mut prev);
            }
            i += l;
            continue;
        }
        item(&mut out, &mut cw, &mut cw_at, false);
        out.push(src[i]);
        insert(i, &mut head, &mut prev);
        i += 1;
    }
    out[cw_at..cw_at + 4].copy_from_slice(&(cw | 1 << 31).to_le_bytes());
    if out.len() >= n + 9 {
        out.clear();
        out.push(2);
        out.extend_from_slice(&((n + 9) as u32).to_le_bytes());
        out.extend_from_slice(&(n as u32).to_le_bytes());
        out.extend_from_slice(src);
        return out;
    }
    let total = out.len() as u32;
    out[1..5].copy_from_slice(&total.to_le_bytes());
    out
}

// ---------------------------------------------------------------- MD5 (RFC 1321)

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4,
    11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];
const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501, 0x698098d8, 0x8b44f7af,
    0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa,
    0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8,
    0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244, 0x432aff97,
    0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1, 0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1,
    0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

fn md5_chunk(st: &mut [u32; 4], chunk: &[u8]) {
    let mut w = [0u32; 16];
    for (i, x) in w.iter_mut().enumerate() {
        *x = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let [mut a, mut b, mut c, mut d] = *st;
    for i in 0..64 {
        let (f, g) = match i / 16 {
            0 => ((b & c) | (!b & d), i),
            1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
            2 => (b ^ c ^ d, (3 * i + 5) % 16),
            _ => (c ^ (b | !d), (7 * i) % 16),
        };
        let f2 = f.wrapping_add(a).wrapping_add(MD5_K[i]).wrapping_add(w[g]);
        a = d;
        d = c;
        c = b;
        b = b.wrapping_add(f2.rotate_left(MD5_S[i]));
    }
    st[0] = st[0].wrapping_add(a);
    st[1] = st[1].wrapping_add(b);
    st[2] = st[2].wrapping_add(c);
    st[3] = st[3].wrapping_add(d);
}

/// MD5 of `data`; Macrium's index stores it for every block.
pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut st = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    let full = data.len() / 64 * 64;
    for chunk in data[..full].as_chunks::<64>().0 {
        md5_chunk(&mut st, chunk);
    }
    let mut tail = data[full..].to_vec();
    tail.push(0x80);
    while tail.len() % 64 != 56 {
        tail.push(0);
    }
    tail.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for chunk in tail.as_chunks::<64>().0 {
        md5_chunk(&mut st, chunk);
    }
    let mut out = [0u8; 16];
    for (i, v) in st.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_known_values() {
        let h = |d: &[u8]| md5(d).iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(h(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(h(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(h(&vec![0u8; 65536]), "fcd6bcb56c1689fcef28b57c22475bad");
    }

    #[test]
    fn tags_with_attributes() {
        let x = r#"<password Type="Clear"/><aes>0</aes>"#;
        assert_eq!(xml_tag(x, "password"), None);
        assert_eq!(xml_tag(x, "aes").as_deref(), Some("0"));
        assert_eq!(xml_tag(r#"<password Type="Clear">x</password>"#, "password").as_deref(), Some("x"));
        assert_eq!(xml_tag("<passwords>y</passwords><password>x</password>", "password").as_deref(), Some("x"));
    }

    /// One stream exercising every token form; expected output built by hand.
    #[test]
    fn decompress_all_forms() {
        let mut s = Vec::new();
        let mut expect: Vec<u8> = b"abcd".to_vec();
        // control word: items 0-3 literal, 4..=10 tokens, 11 literal z, 12 long run.
        let cw: u32 = 0b1_0111_1111_0000 | (1 << 31);
        s.extend_from_slice(&cw.to_le_bytes());
        s.extend_from_slice(b"abcd");
        // ..00: copy 3, dist 4 => "abc"
        s.push(4 << 2);
        expect.extend_from_slice(b"abc");
        // ..01: copy 3, dist 7 (u16 = 7<<2|1) => "abc"
        s.extend_from_slice(&((7u16 << 2) | 1).to_le_bytes());
        expect.extend_from_slice(b"abc");
        // ..10: copy (5+3)=8, dist 3: u16 = 3<<6 | 5<<2 | 2 => "bcabcabc"
        s.extend_from_slice(&((3u16 << 6) | (5 << 2) | 2).to_le_bytes());
        for _ in 0..8 {
            let c = expect[expect.len() - 3];
            expect.push(c);
        }
        // .011: copy (2+3)=5, dist 10
        s.push((2 << 3) | 3);
        s.extend_from_slice(&10u16.to_le_bytes());
        for _ in 0..5 {
            let c = expect[expect.len() - 10];
            expect.push(c);
        }
        // 0111: copy (20+3)=23, dist 1 (run of last byte)
        s.extend_from_slice(&((1u32 << 15) | (20 << 4) | 7).to_le_bytes());
        for _ in 0..23 {
            let c = *expect.last().unwrap();
            expect.push(c);
        }
        // long: 7, len 40, dist 30
        s.extend_from_slice(&7u32.to_le_bytes());
        s.extend_from_slice(&40u32.to_le_bytes());
        s.extend_from_slice(&30u32.to_le_bytes());
        for _ in 0..40 {
            let c = expect[expect.len() - 30];
            expect.push(c);
        }
        // run: short (len 0x25: b1=2, b0>>4=5) of 0xcc
        s.extend_from_slice(&[0x5f, 0x02, 0xcc]);
        expect.extend(std::iter::repeat_n(0xcc, 0x25));
        // literal
        s.push(b'z');
        expect.push(b'z');
        // item 12: long run of zeros (short length 0 -> u32 length)
        s.extend_from_slice(&[0x0f, 0x00, 0x00]);
        s.extend_from_slice(&300u32.to_le_bytes());
        expect.extend(std::iter::repeat_n(0u8, 300));
        assert_eq!(decompress(&s, expect.len()).unwrap(), expect);
    }

    /// Decodes `compress_block` output with the reader's decoder and checks the end rule:
    /// the last `TAIL_LITERALS` bytes come from literals.
    fn roundtrip(data: &[u8], depth: usize) -> usize {
        let b = compress_block(data, depth);
        assert_eq!(le32(&b, 1), b.len(), "stored length");
        assert_eq!(le32(&b, 5), data.len());
        match b[0] {
            2 => assert_eq!(&b[9..], data),
            3 => {
                assert_eq!(decompress(&b[9..], data.len()).unwrap(), data);
                // Re-walk the items: every item starting in the tail must be a literal.
                let (s, n) = (&b[9..], data.len());
                let (mut p, mut dst) = (0usize, 0usize);
                while dst < n {
                    let cw = le32(s, p);
                    assert!(cw >> 31 == 1, "control word marker");
                    p += 4;
                    for bit in 0..31 {
                        if dst >= n {
                            assert_eq!((cw & ((1usize << 31) - 1)) >> bit, 0, "unused bits set");
                            break;
                        }
                        if cw & (1 << bit) == 0 {
                            p += 1;
                            dst += 1;
                            continue;
                        }
                        assert!(dst + TAIL_LITERALS < n, "token in the literal tail at {dst} of {n}");
                        let b0 = s[p] as usize;
                        // (length, size, distance; 0 = run)
                        let (len, sz, dist) = match b0 & 3 {
                            0 => (3, 1, b0 >> 2),
                            1 => (3, 2, le16(s, p) >> 2),
                            2 => (((le16(s, p) >> 2) & 15) + 3, 2, le16(s, p) >> 6),
                            _ => match b0 & 0xf {
                                0x3 | 0xb => {
                                    assert!(b0 >> 3 != 0, "3-byte form used for a 3-byte match");
                                    ((b0 >> 3) + 3, 3, le16(s, p + 1))
                                }
                                0x7 if le32(s, p) == 7 => (le32(s, p + 4), 12, le32(s, p + 8)),
                                0x7 => (((le32(s, p) >> 4) & 0x7ff) + 3, 4, le32(s, p) >> 15),
                                _ => {
                                    let short = ((s[p + 1] as usize) << 4) | (b0 >> 4);
                                    if short == 0 { (le32(s, p + 3), 7, 0) } else { (short, 3, 0) }
                                }
                            },
                        };
                        if dist == 0 {
                            assert!(len % 4 == 0, "run of {len} bytes (Reflect: multiple of 4)");
                        } else {
                            assert!(dist >= MIN_DIST, "match distance {dist}");
                        }
                        assert!(dst + len + TAIL_LITERALS <= n, "token reaches into the tail");
                        p += sz;
                        dst += len;
                    }
                }
                assert_eq!(p, s.len(), "trailing bytes in the stream");
            }
            t => panic!("block type {t}"),
        }
        b.len()
    }

    #[test]
    fn compress_roundtrips() {
        let mut x = 0x1234_5678u32;
        let mut rnd = |n: usize| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect()
        };
        let zeros = vec![0u8; 65536];
        assert!(roundtrip(&zeros, 8) < 40);
        let random = rnd(65536);
        assert_eq!(roundtrip(&random, 8), 65536 + 9, "random data is stored");
        let mut text = Vec::new();
        while text.len() < 90112 {
            text.extend_from_slice(b"Image Rescue writes Macrium Reflect images. ");
        }
        text.truncate(90112);
        assert!(roundtrip(&text, 8) < 2000);
        // Mixed: text, random, runs of several values, short repeats at every distance form.
        let mut mixed = Vec::new();
        for k in 0..200 {
            mixed.extend_from_slice(&rnd(37 + k));
            mixed.extend(std::iter::repeat_n((k % 3) as u8 * 0x55, k * 7));
            let back = mixed.len().saturating_sub(k * 13 + 5);
            let piece: Vec<u8> = mixed[back..back + 3 + k % 40].to_vec();
            mixed.extend_from_slice(&piece);
            if mixed.len() > 65536 {
                break;
            }
        }
        mixed.truncate(65536);
        for depth in [1, 4, 32] {
            roundtrip(&mixed, depth);
        }
        for n in [0usize, 1, 5, 10, 11, 12, 13, 20, 100, 4097, 5000] {
            roundtrip(&vec![7u8; n], 4);
            roundtrip(&rnd(n), 4);
            roundtrip(&text[..n.min(text.len())], 4);
        }
        // Long match (> 2050) and long run (> 4095).
        let mut long = rnd(3000);
        long.extend_from_slice(&long.clone());
        long.extend(std::iter::repeat_n(0xAB, 9000));
        long.extend_from_slice(&rnd(100));
        roundtrip(&long, 4);
    }

    #[test]
    fn decompress_rejects_bad_streams() {
        // copy before any output
        let mut s = 2u32.to_le_bytes().to_vec();
        s.push(b'a');
        s.push(4 << 2);
        assert!(decompress(&s, 10).is_err());
        // truncated
        assert!(decompress(&[0, 0, 0, 0, b'a'], 5).is_err());
        // run past the end
        let mut s = 1u32.to_le_bytes().to_vec();
        s.extend_from_slice(&[0x5f, 0x02, 0xcc]);
        assert!(decompress(&s, 10).is_err());
    }
}
