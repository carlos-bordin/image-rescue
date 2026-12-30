//! Damaged images: scanning past damage (salvage), rebuilding the INDEX from the pack tables,
//! and opening an image whose header or footer is damaged.

use crate::error::{Error, Result};
use crate::format::*;
use crate::reader::Image;
use crate::retry::RetryFile;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct SalvageReport {
    /// None when the header itself is damaged.
    pub header: Option<Header>,
    /// Packs whose records are complete and CRC-valid, in file order (also after damage).
    pub packs: Vec<PackDirEntry>,
    pub unique_chunks: u64,
    pub uncompressed_bytes: u64,
    /// File offset just past the last valid record.
    pub valid_end: u64,
    pub footer_found: bool,
    /// Undamaged DISKMAP / STREAM / INDEX found.
    pub diskmap_found: bool,
    pub stream_found: bool,
    pub index_found: bool,
    /// Damaged file ranges `[from, to)` and what is wrong there.
    pub damage: Vec<(u64, u64, String)>,
}

fn read_exact_at(f: &mut RetryFile, off: u64, buf: &mut [u8]) -> Result<()> {
    f.seek(SeekFrom::Start(off))?;
    f.read_exact(buf)?;
    Ok(())
}

/// Kind and total length of a plausible record header (sync, known kind, fits in the file).
fn plausible(h: &[u8], off: u64, file_len: u64) -> Option<(u8, u64)> {
    let len = u64_at(h, 8);
    let ok = h[0..4] == SYNC.to_le_bytes() && (KIND_META..=KIND_FOOTER).contains(&h[4]) && h[6..8] == [0, 0];
    let total = len.checked_add(REC_HDR_LEN as u64 + 4)?;
    (ok && off.checked_add(total)? <= file_len).then_some((h[4], total))
}

/// The record at `off` when it is complete and its CRC is right.
fn valid_record(f: &mut RetryFile, off: u64, file_len: u64) -> Result<std::result::Result<Record, String>> {
    let mut h = [0u8; REC_HDR_LEN];
    if off + REC_HDR_LEN as u64 > file_len {
        return Ok(Err("file ends inside a record header".into()));
    }
    read_exact_at(f, off, &mut h)?;
    if plausible(&h, off, file_len).is_none() {
        return Ok(Err(if h[0..4] == SYNC.to_le_bytes() { "file ends inside this record, or its length is damaged".into() } else { "record header is damaged".into() }));
    }
    f.seek(SeekFrom::Start(off))?;
    let mut rr = RecordReader::new(&mut *f);
    rr.set_limit(file_len - off);
    match rr.next_record() {
        Ok(Some(mut r)) => {
            r.offset = off;
            Ok(Ok(r))
        }
        Ok(None) => Ok(Err("end of file".into())),
        Err(Error::Io(e)) => Err(Error::Io(e)),
        Err(_) => Ok(Err("record CRC mismatch".into())),
    }
}

/// Offset of the next valid record at or after `from`.
fn resync(f: &mut RetryFile, from: u64, file_len: u64) -> Result<Option<u64>> {
    const WIN: usize = 1 << 20;
    let sync = SYNC.to_le_bytes();
    let mut base = from;
    let mut buf = vec![0u8; WIN + 3];
    while base + (REC_HDR_LEN as u64) < file_len {
        let n = ((file_len - base) as usize).min(buf.len());
        read_exact_at(f, base, &mut buf[..n])?;
        for i in 0..n.saturating_sub(3) {
            if buf[i..i + 4] == sync && valid_record(f, base + i as u64, file_len)?.is_ok() {
                return Ok(Some(base + i as u64));
            }
        }
        base += WIN as u64;
    }
    Ok(None)
}

/// Scans a (possibly unfinished or damaged) image, keeping every valid record. After damage it
/// goes on at the next valid record.
pub fn salvage(path: &Path) -> Result<SalvageReport> {
    let mut f = RetryFile::open(path, 0)?;
    let file_len = f.file().metadata()?.len();
    if file_len < HEADER_LEN as u64 {
        return Err(Error::Format("file shorter than the 4096-byte header".into()));
    }
    let mut hb = vec![0u8; HEADER_LEN];
    read_exact_at(&mut f, 0, &mut hb)?;
    let mut rep = SalvageReport {
        header: None,
        packs: Vec::new(),
        unique_chunks: 0,
        uncompressed_bytes: 0,
        valid_end: HEADER_LEN as u64,
        footer_found: false,
        diskmap_found: false,
        stream_found: false,
        index_found: false,
        damage: Vec::new(),
    };
    match Header::decode(&hb) {
        Ok(h) => rep.header = Some(h),
        Err(e @ Error::Unsupported(_)) => return Err(e),
        Err(e) => rep.damage.push((0, HEADER_LEN as u64, e.to_string())),
    }
    let mut at = HEADER_LEN as u64;
    while at < file_len {
        let rec = match valid_record(&mut f, at, file_len)? {
            Ok(r) => r,
            Err(why) => {
                // Trust the record's length when another record (or the end) follows it: its
                // payload may itself hold an image, whose records must not be taken for ours.
                let mut h = [0u8; REC_HDR_LEN + 4];
                let mut next = None;
                if at + h.len() as u64 <= file_len {
                    read_exact_at(&mut f, at, &mut h)?;
                    if let Some((_, total)) = plausible(&h, at, file_len) {
                        let n = at + total;
                        if n == file_len || valid_record(&mut f, n, file_len)?.is_ok() {
                            next = Some(n);
                        }
                    }
                }
                let next = match next {
                    Some(n) => n,
                    None => resync(&mut f, at + 1, file_len)?.unwrap_or(file_len),
                };
                rep.damage.push((at, next, why));
                at = next;
                continue;
            }
        };
        let end = at + (REC_HDR_LEN + rec.payload.len() + 4) as u64;
        match rec.kind {
            KIND_PACK => match decode_pack(&rec.payload) {
                Ok(pv) => {
                    rep.packs.push(PackDirEntry {
                        pack_id: pv.head.pack_id,
                        file_offset: at,
                        first_chunk_id: pv.head.first_chunk_id,
                        chunk_count: pv.head.chunk_count,
                        uncompressed_len: pv.head.uncompressed_len,
                    });
                    rep.unique_chunks += pv.head.chunk_count as u64;
                    rep.uncompressed_bytes += pv.head.uncompressed_len;
                }
                Err(e) => rep.damage.push((at, end, e.to_string())),
            },
            KIND_DISKMAP => rep.diskmap_found = true,
            KIND_STREAM => rep.stream_found = true,
            KIND_INDEX => rep.index_found = true,
            KIND_FOOTER => rep.footer_found = true,
            _ => {}
        }
        rep.valid_end = end;
        at = end;
    }
    Ok(rep)
}

/// Rebuilds the INDEX by walking the packs' heads and chunk tables (payloads are skipped, so
/// this is quick). Nothing is taken on trust: ids, lengths and record chaining must fit, and
/// readers check every chunk's BLAKE3 against the same tables.
pub(crate) fn rebuild_index(path: &Path, unique_chunks: Option<u64>) -> Result<IndexData> {
    let mut f = RetryFile::open(path, 0)?;
    let file_len = f.file().metadata()?.len();
    let bad = |at: u64| Error::Corrupt(format!("the index is damaged and cannot be rebuilt: the pack table at offset {at} is damaged too"));
    let mut out = IndexData::default();
    let mut at = HEADER_LEN as u64;
    while at + (REC_HDR_LEN as u64) < file_len {
        let mut h = [0u8; REC_HDR_LEN];
        read_exact_at(&mut f, at, &mut h)?;
        let Some((kind, total)) = plausible(&h, at, file_len) else {
            // Everything after the last pack may be damaged; a gap between packs shows below.
            break;
        };
        match kind {
            KIND_META | KIND_CHECKPOINT => {}
            KIND_PACK => {
                let payload = total - REC_HDR_LEN as u64 - 4;
                if payload < PACK_HEAD_LEN as u64 {
                    return Err(bad(at));
                }
                let mut head = vec![0u8; PACK_HEAD_LEN];
                f.read_exact(&mut head)?;
                let count = u32::from_le_bytes(head[16..20].try_into().unwrap());
                let table = count as u64 * PACK_ENTRY_LEN as u64;
                // Fits = the table is not longer than the record, so not longer than the file.
                if (PACK_HEAD_LEN as u64 + table).checked_add(u64_at(&head, 28)) != Some(payload) {
                    return Err(bad(at));
                }
                let mut t = Vec::new();
                t.try_reserve_exact(table as usize).map_err(|_| Error::Corrupt(format!("not enough memory for the pack table at offset {at} ({table} bytes)")))?;
                t.resize(table as usize, 0u8);
                f.read_exact(&mut t)?;
                let e = PackDirEntry {
                    pack_id: u32::from_le_bytes(head[0..4].try_into().unwrap()),
                    file_offset: at,
                    first_chunk_id: u64_at(&head, 8),
                    chunk_count: count,
                    uncompressed_len: u64_at(&head, 20),
                };
                if e.pack_id as usize != out.packs.len() || e.first_chunk_id != out.chunk_lens.len() as u64 {
                    return Err(bad(at));
                }
                let lens = t.as_chunks::<PACK_ENTRY_LEN>().0.iter().map(|c| u32::from_le_bytes(c[32..36].try_into().unwrap()));
                if lens.clone().map(|l| l as u64).sum::<u64>() != e.uncompressed_len {
                    return Err(bad(at));
                }
                out.chunk_lens.extend(lens);
                out.packs.push(e);
            }
            _ => break,
        }
        at += total;
    }
    if unique_chunks.is_some_and(|n| n != out.chunk_lens.len() as u64) {
        return Err(bad(at));
    }
    Ok(out)
}

/// Size of the disk and of its used data by its map; an error when they pass 64 bits.
fn sizes(d: &[Extent]) -> Result<(u64, u64)> {
    let sum = || {
        let end = d.last().map_or(Some(0), |e| e.offset.checked_add(e.len))?;
        let used = d.iter().filter(|e| e.kind == ExtentKind::Data).try_fold(0u64, |s, e| s.checked_add(e.len))?;
        Some((end, used))
    };
    sum().ok_or_else(|| Error::Corrupt("the disk map names impossible sizes".into()))
}

/// Opens an image whose header or footer is damaged, by finding its other records. The
/// trailing records are searched in the last 512 MiB. Notes say what was damaged.
fn recover_open(path: &Path) -> Result<(Image, Vec<String>)> {
    const TAIL: u64 = 512 << 20;
    let mut f = RetryFile::open(path, 0)?;
    let file_len = f.file().metadata()?.len();
    let mut notes = Vec::new();
    let mut hb = vec![0u8; HEADER_LEN];
    read_exact_at(&mut f, 0, &mut hb)?;
    let header = match Header::decode(&hb) {
        Ok(h) => Some(h),
        Err(e @ Error::Unsupported(_)) => return Err(e),
        Err(_) => None,
    };
    let foot_at = file_len.saturating_sub(FOOTER_TOTAL_LEN as u64);
    let footer = match valid_record(&mut f, foot_at, file_len)? {
        Ok(r) if r.kind == KIND_FOOTER => Some(Footer::decode(&r.payload)?),
        _ => None,
    };
    if header.is_none() && footer.is_none() {
        return Err(Error::Format("neither the header nor the footer is readable; not a .cimg image?".into()));
    }
    let footer = match footer {
        Some(f) => f,
        None => {
            notes.push("the image's footer is damaged; its records were found by searching".to_string());
            let meta_first = matches!(valid_record(&mut f, HEADER_LEN as u64, file_len)?, Ok(r) if r.kind == KIND_META);
            let mut meta_off = meta_first.then_some(HEADER_LEN as u64);
            let (mut diskmap, mut stream, mut index_off) = (None, None, None);
            let mut at = file_len.saturating_sub(TAIL).max(HEADER_LEN as u64);
            while let Some(o) = resync(&mut f, at, file_len)? {
                let Ok(r) = valid_record(&mut f, o, file_len)? else { break };
                match r.kind {
                    KIND_META => meta_off = Some(o),
                    KIND_DISKMAP => diskmap = Some((o, decode_diskmap(&r.payload)?)),
                    KIND_STREAM => stream = Some((o, decode_stream(&r.payload)?)),
                    KIND_INDEX => index_off = Some(o),
                    _ => {}
                }
                at = o + (REC_HDR_LEN + r.payload.len() + 4) as u64;
            }
            let (Some((diskmap_off, d)), Some((stream_off, s))) = (diskmap, stream) else {
                return Err(Error::Corrupt("the footer is damaged and the disk map was not found: the image is unfinished, cut off or damaged at its end".into()));
            };
            let (disk_size, used_bytes) = sizes(&d)?;
            Footer {
                meta_off: meta_off.unwrap_or(HEADER_LEN as u64),
                diskmap_off,
                stream_off,
                // 0 = none: reading it fails, and the index is rebuilt.
                index_off: index_off.unwrap_or(0),
                disk_size,
                used_bytes,
                unique_chunks: rebuild_index(path, None)?.chunk_lens.len() as u64,
                ref_count: s.len() as u64,
                file_hash: [0; 32],
            }
        }
    };
    let header = match header {
        Some(h) => h,
        None => {
            notes.push("the image's header is damaged; its facts were taken from the other records".to_string());
            let meta = match valid_record(&mut f, footer.meta_off, file_len)? {
                Ok(r) if r.kind == KIND_META => String::from_utf8(r.payload).unwrap_or_default(),
                _ => return Err(Error::Corrupt("both the header and the metadata are damaged: the sector size is unknown".into())),
            };
            let sector = crate::json::Value::parse(&meta)
                .and_then(|j| j.get("source_disk").and_then(|d| d.get("sector_size")).and_then(|v| v.u64()))
                .ok_or_else(|| Error::Corrupt("the header is damaged and the metadata does not name the sector size".into()))?;
            Header {
                uuid: [0; 16],
                created_unix: 0,
                sector_size: sector as u32,
                disk_size: footer.disk_size,
                hash_algo: HASH_BLAKE3,
                codec: Codec::Zstd as u8,
                cdc_min: 0,
                cdc_avg: 0,
                cdc_max: 0,
                pack_kib: 64 << 10,
                features: 0,
                tool: String::new(),
            }
        }
    };
    if header.disk_size != footer.disk_size {
        return Err(Error::Corrupt("the image's records disagree on the disk size".into()));
    }
    Ok((Image::from_parts(path, header, footer, file_len), notes))
}

impl Image {
    /// Quick: could `open_or_recover` succeed on a file that `open` refuses? (Its header or its
    /// footer is that of an image.)
    pub fn may_recover(path: &Path) -> bool {
        let check = || -> Result<bool> {
            let mut f = RetryFile::open(path, 0)?;
            let len = f.file().metadata()?.len();
            let mut hb = vec![0u8; HEADER_LEN];
            read_exact_at(&mut f, 0, &mut hb)?;
            match Header::decode(&hb) {
                Ok(_) => Ok(true),
                Err(Error::Unsupported(_)) => Ok(false),
                Err(_) => Ok(matches!(valid_record(&mut f, len.saturating_sub(FOOTER_TOTAL_LEN as u64), len)?, Ok(r) if r.kind == KIND_FOOTER)),
            }
        };
        check().unwrap_or(false)
    }

    /// Like `open`, but an image with a damaged header, footer or index is still opened when
    /// its remaining records are enough to restore it. The notes say what is damaged (empty =
    /// nothing found at this level). `verify` still fails on such an image.
    pub fn open_or_recover(path: &Path) -> Result<(Image, Vec<String>)> {
        let (img, mut notes) = match Image::open(path) {
            Ok(i) => (i, Vec::new()),
            Err(e @ (Error::Corrupt(_) | Error::Format(_))) => recover_open(path).map_err(|r| match r {
                Error::Format(_) | Error::Corrupt(_) => r,
                _ => e,
            })?,
            Err(e) => return Err(e),
        };
        if img.index_or_rebuild()?.1 {
            notes.push("the image's index is damaged; it was rebuilt from the packs".into());
        }
        if matches!(img.meta_json(), Err(Error::Corrupt(_) | Error::Format(_))) {
            notes.push("the image's description is damaged: its warnings about unreadable areas, if any, are not known".into());
        }
        Ok((img, notes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_map_with_impossible_sizes_is_an_error() {
        let e = |offset, len| Extent { offset, len, kind: ExtentKind::Data };
        assert_eq!(sizes(&[e(0, 512), e(512, 1024)]).unwrap(), (1536, 1536));
        assert_eq!(sizes(&[]).unwrap(), (0, 0));
        assert!(sizes(&[e(0, 512), e(u64::MAX, 512)]).is_err());
        assert!(sizes(&[e(0, u64::MAX), e(1, 512)]).is_err());
    }
}
