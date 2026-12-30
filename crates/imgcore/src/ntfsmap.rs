//! Which files of an NTFS volume lie in given places (unreadable ranges of an image): one walk
//! over the volume's file table. Reads the finished copy, never the failing disk, and takes
//! damaged tables as they come: a record that makes no sense is skipped.

use crate::error::{Error, Result};
use std::collections::{HashMap, HashSet};

/// Reads `buf.len()` bytes at a volume offset.
pub type ReadVolume<'a> = dyn FnMut(u64, &mut [u8]) -> Result<()> + 'a;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// NTFS' own tables.
    Table,
    /// Below `Windows`, `Boot`, ... : repaired by Windows' own tools.
    Windows,
    File,
    /// The list of names in a folder.
    Folder,
    /// File or folder whose entry in the file table is lost: nothing of it can be opened.
    Gone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub kind: Kind,
    /// `Users\me\a.txt`, without a drive letter.
    pub path: String,
    /// Bytes of it that are lost.
    pub lost: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Sorted by kind, then path.
    pub hits: Vec<Hit>,
    /// File records that are lost and named in no folder either: up to that many more are gone.
    pub lost_records: u64,
    /// Lost bytes that belong to no file (free space, boot sectors, or the file is not known).
    pub elsewhere: u64,
}

fn u16_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as u64)
}
fn u32_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as u64)
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}
/// Number of a file record in a reference (the upper 16 bits count its reuse).
fn record_no(reference: u64) -> u64 {
    reference & 0xFFFF_FFFF_FFFF
}

/// Piece of a file: first cluster in the file, first cluster on the volume (None = sparse), count.
type Run = (u64, Option<u64>, u64);

fn decode_runs(mut b: &[u8], mut vcn: u64) -> Option<Vec<Run>> {
    let mut v = Vec::new();
    let mut lcn = 0i64;
    while let Some(&head) = b.first() {
        if head == 0 {
            break;
        }
        let (nl, no) = ((head & 15) as usize, (head >> 4) as usize);
        if nl == 0 || nl > 8 || no > 8 || b.len() < 1 + nl + no {
            return None;
        }
        let len = (0..nl).fold(0u64, |a, i| a | (b[1 + i] as u64) << (8 * i));
        let at = if no == 0 {
            None
        } else {
            let mut d = if b[nl + no] & 0x80 != 0 { -1i64 } else { 0 };
            for i in (0..no).rev() {
                d = d << 8 | b[1 + nl + i] as i64;
            }
            lcn = lcn.checked_add(d)?;
            Some(u64::try_from(lcn).ok()?)
        };
        v.push((vcn, at, len));
        vcn = vcn.checked_add(len)?;
        b = &b[1 + nl + no..];
    }
    Some(v)
}

struct Attr<'a> {
    kind: u64,
    body: &'a [u8],
    resident: bool,
}

impl<'a> Attr<'a> {
    /// Content of a resident attribute.
    fn value(&self) -> Option<&'a [u8]> {
        let (n, o) = (u32_at(self.body, 16)? as usize, u16_at(self.body, 20)? as usize);
        self.resident.then(|| self.body.get(o..o.checked_add(n)?)).flatten()
    }
    fn runs(&self) -> Option<Vec<Run>> {
        if self.resident {
            return None;
        }
        decode_runs(self.body.get(u16_at(self.body, 32)? as usize..)?, u64_at(self.body, 16)?)
    }
    /// Bytes in use (only in the first piece of an attribute).
    fn size(&self) -> Option<u64> {
        (u64_at(self.body, 16)? == 0).then(|| u64_at(self.body, 48)).flatten()
    }
}

/// Puts back the two bytes at the end of every sector; false = not a whole file record.
fn fix_record(r: &mut [u8]) -> bool {
    fix_block(r, b"FILE")
}

fn fix_block(r: &mut [u8], magic: &[u8; 4]) -> bool {
    let (Some(at), Some(n)) = (u16_at(r, 4), u16_at(r, 6)) else { return false };
    let (at, n) = (at as usize, n as usize);
    if &r[..4] != magic || n < 2 || at + 2 * n > r.len() || (n - 1) * 512 > r.len() {
        return false;
    }
    for i in 1..n {
        let end = i * 512 - 2;
        if r[end..end + 2] != r[at..at + 2] {
            return false;
        }
        let good = [r[at + 2 * i], r[at + 2 * i + 1]];
        r[end..end + 2].copy_from_slice(&good);
    }
    true
}

fn attrs(r: &[u8]) -> Vec<Attr<'_>> {
    let mut v = Vec::new();
    let mut at = u16_at(r, 20).unwrap_or(0) as usize;
    while let (Some(kind), Some(len)) = (u32_at(r, at), u32_at(r, at + 4)) {
        let len = len as usize;
        if kind == 0xFFFF_FFFF || len < 24 || at + len > r.len() {
            break;
        }
        v.push(Attr { kind, body: &r[at..at + len], resident: r[at + 8] == 0 });
        at += len;
    }
    v
}

/// Best name in a record: (folder's record, name). The short DOS name only if there is no other.
fn name_of(list: &[Attr]) -> Option<(u64, String)> {
    let mut best = None;
    for a in list.iter().filter(|a| a.kind == 0x30) {
        let Some(v) = a.value() else { continue };
        let (Some(parent), Some(&n), Some(&space)) = (u64_at(v, 0), v.get(64), v.get(65)) else { continue };
        let Some(raw) = v.get(66..66 + 2 * n as usize) else { continue };
        let name = utf16(raw);
        if space != 2 {
            return Some((record_no(parent), name));
        }
        best = Some((record_no(parent), name));
    }
    best
}

/// Entries of a folder's list, starting at an index header: (file record, folder, name).
fn entries(b: &[u8]) -> Vec<(u64, u64, String)> {
    let mut v = Vec::new();
    let (Some(at), Some(end)) = (u32_at(b, 0), u32_at(b, 4)) else { return v };
    let (mut at, end) = (at as usize, (end as usize).min(b.len()));
    while at + 16 <= end {
        let (Some(rec), Some(len), Some(key), Some(flags)) = (u64_at(b, at), u16_at(b, at + 8), u16_at(b, at + 10), u16_at(b, at + 12)) else { break };
        if flags & 2 != 0 || len < 16 {
            break;
        }
        if let Some(k) = b.get(at + 16..at + 16 + key as usize) {
            if let (Some(up), Some(&n), Some(&space)) = (u64_at(k, 0), k.get(64), k.get(65)) {
                if let (Some(raw), true) = (k.get(66..66 + 2 * n as usize), space != 2) {
                    v.push((record_no(rec), record_no(up), utf16(raw)));
                }
            }
        }
        at += len as usize;
    }
    v
}

fn utf16(raw: &[u8]) -> String {
    String::from_utf16_lossy(&raw.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
}

/// 2^32 clusters of 2 MiB: the largest NTFS volume.
const MAX_VOLUME: u64 = 1 << 53;

struct Volume {
    cluster: u64,
    record: usize,
    /// The file table's own pieces.
    mft: Vec<Run>,
}

fn cancelled() -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"))
}

fn bad(what: &str) -> Error {
    Error::Format(format!("NTFS: {what}"))
}

impl Volume {
    fn open(read: &mut ReadVolume) -> Result<Volume> {
        let mut b = vec![0u8; 4096];
        read(0, &mut b)?;
        if &b[3..11] != b"NTFS    " {
            return Err(bad("the boot sector is damaged"));
        }
        let sector = u16::from_le_bytes([b[11], b[12]]) as u64;
        // Above 128 the byte is a negative power of two.
        let per = if b[13] > 128 { 1u64 << (256 - b[13] as u32).min(16) } else { b[13] as u64 };
        let cluster = sector * per;
        let size = b[0x40] as i8;
        let record = if size > 0 { size as u64 * cluster } else { 1u64 << (-(size as i32)).min(20) };
        if !(256..=4096).contains(&sector) || !cluster.is_power_of_two() || cluster > 2 << 20 || !(512..=65536).contains(&record) {
            return Err(bad("the boot sector makes no sense"));
        }
        let mut v = Volume { cluster, record: record as usize, mft: Vec::new() };
        let mut lcns = [u64_at(&b, 0x30).unwrap(), u64_at(&b, 0x38).unwrap()].into_iter();
        // The first records exist twice.
        let first = loop {
            let lcn = lcns.next().ok_or_else(|| bad("the start of the file table is damaged"))?;
            let mut r = vec![0u8; v.record];
            if lcn < u64::MAX / cluster && read(lcn * cluster, &mut r).is_ok() && fix_record(&mut r) {
                break r;
            }
        };
        let list = attrs(&first);
        v.mft = list.iter().find(|a| a.kind == 0x80).and_then(|a| a.runs()).ok_or_else(|| bad("the file table has no location"))?;
        // A table in very many pieces: the rest of its location is in other records.
        if let Some(l) = list.iter().find(|a| a.kind == 0x20) {
            let content = match l.value() {
                Some(c) => c.to_vec(),
                None => {
                    let mut c = Vec::new();
                    for (_, lcn, n) in l.runs().unwrap_or_default() {
                        let at = c.len();
                        if let (Some(place), true) = (lcn.and_then(|l| l.checked_mul(cluster)), (at as u64).saturating_add(n.saturating_mul(cluster)) <= 1 << 20) {
                            c.resize(at + (n * cluster) as usize, 0);
                            read(place, &mut c[at..])?;
                        }
                    }
                    c.truncate(l.size().unwrap_or(0) as usize);
                    c
                }
            };
            let mut at = 0;
            while let (Some(kind), Some(len)) = (u32_at(&content, at), u16_at(&content, at + 4)) {
                let no = u64_at(&content, at + 16).map_or(0, record_no);
                if kind == 0x80 && no != 0 {
                    if let Some(r) = v.read_record(read, no) {
                        let more: Vec<Run> = attrs(&r).iter().filter(|a| a.kind == 0x80).filter_map(|a| a.runs()).flatten().collect();
                        v.mft.extend(more.into_iter().filter(|m| m.0 > 0));
                    }
                }
                if len == 0 {
                    break;
                }
                at += len as usize;
            }
            v.mft.sort_unstable();
            v.mft.dedup();
        }
        // Everything below multiplies these by the cluster size; no volume is larger.
        let fits = |first: u64, n: u64| first.checked_add(n).and_then(|e| e.checked_mul(cluster)).is_some_and(|e| e <= MAX_VOLUME);
        if !v.mft.iter().all(|&(vcn, lcn, n)| fits(vcn, n) && fits(lcn.unwrap_or(0), n)) {
            return Err(bad("the location of the file table makes no sense"));
        }
        Ok(v)
    }

    /// Reads the clusters of `runs`, at most `max` bytes.
    fn read_runs(&self, read: &mut ReadVolume, runs: &[Run], max: u64) -> Vec<u8> {
        let mut out = Vec::new();
        for &(_, lcn, n) in runs {
            let len = n.saturating_mul(self.cluster).min(max.saturating_sub(out.len() as u64)) as usize;
            let at = out.len();
            out.resize(at + len, 0);
            if let Some(l) = lcn.and_then(|l| l.checked_mul(self.cluster)) {
                if read(l, &mut out[at..]).is_err() {
                    out[at..].fill(0);
                }
            }
        }
        out
    }

    /// Numbers of the records that lie in `holes` and are in use.
    fn lost_records(&self, read: &mut ReadVolume, holes: &[(u64, u64)]) -> HashSet<u64> {
        let mut v = HashSet::new();
        for &(vcn, lcn, n) in &self.mft {
            let Some(at) = lcn.map(|l| l * self.cluster) else { continue };
            for h in holes {
                let (a, b) = (h.0.max(at), (h.0 + h.1).min(at + n * self.cluster));
                if a < b {
                    let first = vcn * self.cluster + (a - at);
                    v.extend(first / self.record as u64..(first + b - a).div_ceil(self.record as u64));
                }
            }
        }
        if v.is_empty() {
            return v;
        }
        let map = self.read_record(read, 0).and_then(|r| {
            let list = attrs(&r);
            let a = list.iter().find(|a| a.kind == 0xB0)?;
            Some(a.value().map(|b| b.to_vec()).unwrap_or_else(|| self.read_runs(read, &a.runs().unwrap_or_default(), 64 << 20)))
        });
        // A map that is damaged itself says nothing.
        if let Some(m) = map.filter(|m| m.first().is_some_and(|b| b & 1 != 0)) {
            v.retain(|&no| m.get((no / 8) as usize).is_none_or(|b| b >> (no % 8) & 1 != 0));
        }
        v
    }

    fn read_record(&self, read: &mut ReadVolume, no: u64) -> Option<Vec<u8>> {
        let mut r = vec![0u8; self.record];
        let mut done = 0;
        while done < self.record {
            let at = no.checked_mul(self.record as u64)? + done as u64;
            let (vcn, lcn, _) = *self.mft.iter().find(|m| m.0 <= at / self.cluster && at / self.cluster < m.0 + m.2)?;
            let inside = at - vcn * self.cluster;
            let n = ((self.cluster - at % self.cluster) as usize).min(self.record - done);
            read(lcn? * self.cluster + inside, &mut r[done..done + n]).ok()?;
            done += n;
        }
        fix_record(&mut r).then_some(r)
    }
}

/// Where the file table of the NTFS volume lies: `(volume offset, length)`.
pub fn table_ranges(read: &mut ReadVolume) -> Result<Vec<(u64, u64)>> {
    let v = Volume::open(read)?;
    Ok(v.mft.iter().filter_map(|m| Some((m.1?.checked_mul(v.cluster)?, m.2.checked_mul(v.cluster)?))).collect())
}

/// First piece of the file `name` in the top folder: `(volume offset, length)`. None = no such
/// file, or its place is not in its own record.
pub fn root_file_start(read: &mut ReadVolume, name: &str) -> Result<Option<(u64, u64)>> {
    let v = Volume::open(read)?;
    let Some(root) = v.read_record(read, 5) else { return Ok(None) };
    let mut all = Vec::new();
    for a in &attrs(&root) {
        if a.kind == 0x90 {
            all.extend(a.value().and_then(|b| b.get(16..)).map(entries).unwrap_or_default());
        } else if a.kind == 0xA0 {
            let mut b = v.read_runs(read, &a.runs().unwrap_or_default(), 64 << 20);
            for block in b.chunks_mut(4096) {
                if block.len() == 4096 && fix_block(block, b"INDX") {
                    all.extend(entries(&block[24..]));
                }
            }
        }
    }
    let Some(no) = all.iter().find(|e| e.2.eq_ignore_ascii_case(name)).map(|e| e.0) else { return Ok(None) };
    let Some(r) = v.read_record(read, no) else { return Ok(None) };
    // Unnamed $DATA only.
    let runs = attrs(&r).iter().find(|a| a.kind == 0x80 && a.body[9] == 0).and_then(|a| a.runs()).unwrap_or_default();
    Ok(runs.first().filter(|r| r.0 == 0).and_then(|r| Some((r.1?.checked_mul(v.cluster)?, r.2.checked_mul(v.cluster)?))))
}

/// The files that own the bytes in `holes` (volume offset, length; sorted, not overlapping).
/// `progress(done, total)` returns false to stop.
pub fn files_at(read: &mut ReadVolume, holes: &[(u64, u64)], progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<Report> {
    let v = Volume::open(read)?;
    // Overlap of one piece of a file with the holes; `keep` = bytes of it that count.
    let overlap = |at: u64, len: u64| -> u64 {
        let first = holes.partition_point(|h| h.0 + h.1 <= at);
        holes[first..].iter().take_while(|h| h.0 < at + len).map(|h| (h.0 + h.1).min(at + len) - h.0.max(at)).sum()
    };
    let mut lost: HashMap<u64, (u64, bool)> = HashMap::new(); // record -> bytes, folder list
    let mut folders: HashMap<u64, (u64, String)> = HashMap::new();
    let mut names: HashMap<u64, (u64, String)> = HashMap::new();
    let mut in_files = 0u64;
    let mut gone = v.lost_records(read, holes);
    let mut gone_names: Vec<(u64, u64, String)> = Vec::new();
    let mut lists: Vec<Vec<Run>> = Vec::new();
    let total: u64 = v.mft.iter().fold(0, |t, m| t.saturating_add(m.2 * v.cluster));
    let mut done = 0u64;
    let mut buf = vec![0u8; 1 << 20];
    let mut rest: Vec<u8> = Vec::new();
    let mut no = 0u64;
    for &(vcn, lcn, n) in &v.mft {
        let Some(lcn) = lcn else { continue };
        if rest.is_empty() {
            no = vcn * v.cluster / v.record as u64;
        }
        let (mut at, end) = (lcn * v.cluster, (lcn + n) * v.cluster);
        while at < end {
            if !progress(done, total) {
                return Err(cancelled());
            }
            let k = (end - at).min(buf.len() as u64) as usize;
            read(at, &mut buf[..k])?;
            at += k as u64;
            done += k as u64;
            rest.extend_from_slice(&buf[..k]);
            let whole = rest.len() / v.record * v.record;
            for r in rest[..whole].chunks_mut(v.record) {
                let me = no;
                no += 1;
                if !fix_record(r) || r[22] & 1 == 0 {
                    continue;
                }
                let base = match record_no(u64_at(r, 32).unwrap_or(0)) {
                    0 => me,
                    b => b,
                };
                let list = attrs(r);
                if r[22] & 2 != 0 || base != me {
                    if let Some(name) = name_of(&list) {
                        if r[22] & 2 != 0 { &mut folders } else { &mut names }.insert(base, name);
                    }
                }
                if !gone.is_empty() {
                    for a in &list {
                        if a.kind == 0x90 {
                            gone_names.extend(a.value().and_then(|b| b.get(16..)).map(entries).unwrap_or_default().into_iter().filter(|e| gone.contains(&e.0)));
                        } else if a.kind == 0xA0 {
                            lists.extend(a.runs());
                        }
                    }
                }
                for a in &list {
                    // $BadClus: places Windows already knows to be bad; nothing is stored there.
                    if base == 8 {
                        break;
                    }
                    let size = a.size();
                    for (vcn, lcn, n) in a.runs().unwrap_or_default() {
                        let Some(at) = lcn.and_then(|l| l.checked_mul(v.cluster)) else { continue };
                        let Some(len) = n.checked_mul(v.cluster).filter(|l| at.checked_add(*l).is_some()) else { continue };
                        let all = overlap(at, len);
                        if all == 0 {
                            continue;
                        }
                        in_files += all;
                        // What lies behind the end of the file is nobody's data.
                        let used = size.map_or(len, |s| s.saturating_sub(vcn.saturating_mul(v.cluster)).min(len));
                        let real = overlap(at, used);
                        if real > 0 {
                            let e = lost.entry(base).or_insert((0, true));
                            e.0 += real;
                            e.1 &= a.kind == 0xA0 || a.kind == 0xB0;
                        }
                    }
                }
            }
            rest.drain(..whole);
        }
    }
    // In disk order: an image is slow to read back and forth.
    if v.cluster >= 4096 {
        lists = lists.into_iter().flatten().map(|r| vec![r]).collect();
    }
    lists.sort_unstable_by_key(|l| l.first().and_then(|r| r.1));
    for runs in lists {
        if !progress(done, total) {
            return Err(cancelled());
        }
        let mut b = v.read_runs(read, &runs, 256 << 20);
        // The blocks of a list are 4 KiB, or a cluster where that is larger (then they repeat).
        for block in b.chunks_mut(4096) {
            if block.len() == 4096 && fix_block(block, b"INDX") {
                gone_names.extend(entries(&block[24..]).into_iter().filter(|e| gone.contains(&e.0)));
            }
        }
    }
    let mut out = Report { elsewhere: holes.iter().map(|h| h.1).sum::<u64>().saturating_sub(in_files), ..Default::default() };
    let mut lost: Vec<(u64, (u64, bool))> = lost.into_iter().collect();
    lost.sort_unstable();
    for (rec, (bytes, list_only)) in lost {
        let own = v.read_record(read, rec).and_then(|r| name_of(&attrs(&r)));
        let (parent, name) = own.or_else(|| names.get(&rec).cloned()).unwrap_or((u64::MAX, format!("(file {rec}, its name is lost)")));
        let folder = folders.contains_key(&rec);
        let (path, table) = if rec == 5 { ("\\".to_string(), false) } else if rec < 24 { (name, true) } else { full_path(&folders, parent, name) };
        let top = path.split('\\').next().unwrap_or("").to_ascii_lowercase();
        let kind = if table && rec != 5 {
            Kind::Table
        } else if folder && list_only {
            Kind::Folder
        } else if ["windows", "boot", "bootmgr", "efi", "recovery"].contains(&top.as_str()) {
            Kind::Windows
        } else {
            Kind::File
        };
        out.hits.push(Hit { kind, path, lost: bytes });
    }
    gone_names.sort_unstable();
    gone_names.dedup_by_key(|g| g.0);
    for (rec, parent, name) in gone_names {
        gone.remove(&rec);
        let (path, own) = if rec < 24 { (name, true) } else { full_path(&folders, parent, name) };
        out.hits.push(Hit { kind: if own { Kind::Table } else { Kind::Gone }, path, lost: v.record as u64 });
    }
    out.lost_records = gone.len() as u64;
    out.hits.sort_by(|a, b| (a.kind, &a.path).cmp(&(b.kind, &b.path)));
    Ok(out)
}

/// Path from the top folder, and whether it is below `$Extend` (NTFS' own files).
fn full_path(folders: &HashMap<u64, (u64, String)>, mut parent: u64, name: String) -> (String, bool) {
    let mut path = name;
    for _ in 0..256 {
        if parent == 5 {
            return (path, false);
        }
        let Some((up, n)) = folders.get(&parent) else { break };
        path = format!("{n}\\{path}");
        if parent == 11 {
            return (path, true);
        }
        parent = *up;
    }
    // A folder above it is lost.
    (format!("...\\{path}"), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_are_decoded() {
        // 0x21: 1 byte length, 2 bytes offset; then a sparse run; then a negative step.
        let b = [0x21, 0x18, 0x34, 0x56, 0x01, 0x10, 0x11, 0x05, 0xF0, 0x00];
        assert_eq!(decode_runs(&b, 7).unwrap(), vec![(7, Some(0x5634), 0x18), (0x1F, None, 0x10), (0x2F, Some(0x5624), 5)]);
        assert!(decode_runs(&[0x21, 1], 0).is_none());
        assert!(decode_runs(&[0x11, 1, 0xF0], 0).is_none());
    }

    #[test]
    fn nonsense_is_an_error_not_a_crash() {
        let mut x = 88172645463325252u64;
        for i in 0..400 {
            let mut d: Vec<u8> = (0..32768).flat_map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x.to_le_bytes() }).collect();
            d[3..11].copy_from_slice(b"NTFS    ");
            d[11..14].copy_from_slice(&[0, 2, 8]);
            d[0x30..0x40].copy_from_slice(&[4, 0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0]);
            d[0x40] = 0xF6;
            // A plausible record with random contents.
            let r = &mut d[16384..17408];
            r[..4].copy_from_slice(b"FILE");
            r[4..8].copy_from_slice(&[48, 0, 3, 0]);
            r[20..22].copy_from_slice(&[56, 0]);
            let mark = [r[48], r[49]];
            r[510..512].copy_from_slice(&mark);
            r[1022..1024].copy_from_slice(&mark);
            r[56..64].copy_from_slice(&[0x80, 0, 0, 0, 72, 0, 0, 0]);
            r[64] = 1;
            r[72..80].fill(0);
            r[88..90].copy_from_slice(&[64, 0]);
            r[120..124].copy_from_slice(&[0x11, (i % 50) as u8, 4, 0]);
            r[128..132].copy_from_slice(&[0xFF; 4]);
            let mut read = |o: u64, b: &mut [u8]| -> Result<()> {
                let o = usize::try_from(o).ok().filter(|o| o.checked_add(b.len()).is_some_and(|e| e <= d.len())).ok_or_else(|| bad("outside"))?;
                b.copy_from_slice(&d[o..o + b.len()]);
                Ok(())
            };
            let _ = files_at(&mut read, &[(4096, 8192)], &mut |_, _| true);
            let _ = root_file_start(&mut read, "hiberfil.sys");
        }
    }

    /// Runs of the file table with numbers of any size: they used to wrap around, and the list named
    /// the wrong files or none.
    #[test]
    fn a_file_table_outside_any_volume_is_an_error() {
        let open = |len: u64, lcn: u64| {
            let mut d = vec![0u8; 32768];
            d[3..11].copy_from_slice(b"NTFS    ");
            d[11..14].copy_from_slice(&[0, 2, 8]);
            d[0x30..0x38].copy_from_slice(&4u64.to_le_bytes());
            d[0x40] = 0xF6;
            let r = &mut d[16384..17408];
            r[..4].copy_from_slice(b"FILE");
            r[4..8].copy_from_slice(&[48, 0, 3, 0]);
            r[20..22].copy_from_slice(&[56, 0]);
            r[56..64].copy_from_slice(&[0x80, 0, 0, 0, 88, 0, 0, 0]);
            r[64] = 1;
            r[88..90].copy_from_slice(&[64, 0]);
            r[120] = 0x88;
            r[121..129].copy_from_slice(&len.to_le_bytes());
            r[129..137].copy_from_slice(&lcn.to_le_bytes());
            r[144..148].copy_from_slice(&[0xFF; 4]);
            let mut read = |o: u64, b: &mut [u8]| -> Result<()> {
                let o = usize::try_from(o).ok().filter(|o| o.checked_add(b.len()).is_some_and(|e| e <= d.len())).ok_or_else(|| bad("outside"))?;
                b.copy_from_slice(&d[o..o + b.len()]);
                Ok(())
            };
            files_at(&mut read, &[(4096, 8192)], &mut |_, _| true).map(|_| ()).map_err(|e| e.to_string())
        };
        assert_eq!(open(1, 4), Ok(()), "a sound table is read");
        for (len, lcn) in [(u64::MAX, 4), (u64::MAX / 4096, 4), (1 << 52, 4), (1, i64::MAX as u64), (1, 1 << 52), (1 << 51, 1 << 51)] {
            assert!(open(len, lcn).unwrap_err().contains("location of the file table"), "{len} at {lcn}");
        }
    }
}
