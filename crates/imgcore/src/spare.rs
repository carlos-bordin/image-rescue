//! Disks keep second copies of a few small tables: the GPT (end of the disk), the boot sector of
//! NTFS (last sector of the partition), FAT32 and exFAT (a few sectors further on), and the first
//! four records of the NTFS file table ($MFTMirr). When one of the two cannot be read, the other
//! one is put in its place in the copy. A spare is used only when it is valid by itself and fits
//! what can still be read of the original.

use crate::source::{is_bad_sector, BlockSource};
use std::io;

const GPT_SIG: &[u8; 8] = b"EFI PART";

/// What is known about the disk without reading it.
#[derive(Clone, Debug, Default)]
pub struct Known {
    pub sector: u64,
    /// Partition number, offset, length; empty when Windows cannot tell.
    pub parts: Vec<(u32, u64, u64)>,
    /// Windows sees an MBR disk: the sector 0 its partition list stands for (`mbr_sector`).
    pub mbr: Option<Vec<u8>>,
    pub is_mbr: bool,
}

/// Bytes that belong at a place of the disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub at: u64,
    pub bytes: Vec<u8>,
    pub what: String,
}

fn le16(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap()) as u64
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn signed(b: &[u8]) -> bool {
    b[510] == 0x55 && b[511] == 0xAA
}

/// Sector 0 of an MBR disk without startup code. `parts`: slot (0..4), active, type, first sector,
/// sectors.
pub fn mbr_sector(sector: u64, signature: u32, parts: &[(usize, bool, u8, u32, u32)]) -> Vec<u8> {
    let mut b = vec![0u8; sector as usize];
    b[440..444].copy_from_slice(&signature.to_le_bytes());
    for &(slot, active, ty, first, count) in parts {
        let e = &mut b[446 + 16 * slot..462 + 16 * slot];
        e[0] = if active { 0x80 } else { 0 };
        // Cylinder/head/sector: "too large", so that everyone uses the sector numbers.
        e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        e[4] = ty;
        e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        e[8..12].copy_from_slice(&first.to_le_bytes());
        e[12..16].copy_from_slice(&count.to_le_bytes());
    }
    b[510] = 0x55;
    b[511] = 0xAA;
    b
}

type Read<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> io::Result<()>;

struct Finder<'a> {
    k: &'a Known,
    size: u64,
    read: Read<'a>,
    out: Vec<Patch>,
}

struct Gpt {
    header: Vec<u8>,
    entries: Vec<u8>,
}

/// Every place the disk keeps twice, with the bytes that belong there. `read` fails for places
/// that cannot be read.
pub fn find(k: &Known, size: u64, read: Read) -> Vec<Patch> {
    if !matches!(k.sector, 512 | 1024 | 2048 | 4096) || size / k.sector < 100 {
        return Vec::new();
    }
    let mut f = Finder { k, size, read, out: Vec::new() };
    let mut parts = k.parts.clone();
    if let Some(m) = &k.mbr {
        f.put(0, m.clone(), "the partition table (as Windows knew it, without the startup code)");
    } else if !k.is_mbr {
        let found = f.gpt();
        if parts.is_empty() {
            parts = found;
        }
    }
    for (n, off, len) in parts {
        if len >= 64 * k.sector && off.checked_add(len).is_some_and(|e| e <= size) {
            f.partition(n, off, len);
        }
    }
    f.out
}

/// The partitions of a GPT disk: number, offset, length, type, name.
pub type GptPart = (u32, u64, u64, [u8; 16], String);

/// The partition list of a GPT disk; from the spare copy only when that fits what can still be
/// read of the first one.
pub fn gpt_parts(sector: u64, size: u64, read: Read) -> Option<Vec<GptPart>> {
    let k = Known { sector, ..Default::default() };
    if !matches!(sector, 512 | 1024 | 2048 | 4096) || size / sector < 100 {
        return None;
    }
    let mut f = Finder { k: &k, size, read, out: Vec::new() };
    if let Some(g) = f.gpt_at(1) {
        return Some(f.list(&g));
    }
    let g = f.gpt_at(size / sector - 1)?;
    (!f.gpt().is_empty()).then(|| f.list(&g))
}

impl Finder<'_> {
    fn get(&mut self, at: u64, len: u64) -> Option<Vec<u8>> {
        let mut b = vec![0u8; len as usize];
        (at.checked_add(len)? <= self.size && (self.read)(at, &mut b).is_ok()).then_some(b)
    }

    fn put(&mut self, at: u64, bytes: Vec<u8>, what: impl Into<String>) {
        self.out.push(Patch { at, bytes, what: what.into() });
    }

    /// Does everything readable at `at` equal `bytes`?
    fn agrees(&mut self, at: u64, bytes: &[u8]) -> bool {
        let s = self.k.sector;
        let mut o = 0u64;
        while o < bytes.len() as u64 {
            let n = (4096 - (at + o) % 4096).min(bytes.len() as u64 - o);
            let want = &bytes[o as usize..(o + n) as usize];
            let same = match self.get(at + o, n) {
                Some(b) => b == want,
                // Sector by sector: a difference next to the bad sector counts.
                None if n > s => want.chunks(s as usize).enumerate().all(|(i, w)| self.get(at + o + i as u64 * s, w.len() as u64).is_none_or(|b| b == w)),
                None => true,
            };
            if !same {
                return false;
            }
            o += n;
        }
        true
    }

    fn gpt_at(&mut self, lba: u64) -> Option<Gpt> {
        let s = self.k.sector;
        let header = self.get(lba * s, s)?;
        let hsize = le32(&header, 12) as usize;
        if &header[..8] != GPT_SIG || !(92..=s as usize).contains(&hsize) || le64(&header, 24) != lba {
            return None;
        }
        let mut c = header[..hsize].to_vec();
        c[16..20].fill(0);
        let (n, esz) = (le32(&header, 80) as u64, le32(&header, 84) as u64);
        if crc32fast::hash(&c) != le32(&header, 16) || n == 0 || n > 4096 || !(128..=4096).contains(&esz) || esz % 8 != 0 {
            return None;
        }
        let entries = self.get(le64(&header, 72).checked_mul(s)?, (n * esz).div_ceil(s) * s)?;
        (crc32fast::hash(&entries[..(n * esz) as usize]) == le32(&header, 88)).then_some(Gpt { header, entries })
    }

    fn list(&self, g: &Gpt) -> Vec<GptPart> {
        let (s, esz) = (self.k.sector, le32(&g.header, 84) as usize);
        let used = g.entries.chunks_exact(esz).take(le32(&g.header, 80) as usize).enumerate().filter(|(_, e)| e[..16] != [0; 16]);
        let mut v: Vec<GptPart> = used
            .filter_map(|(i, e)| {
                let (first, last) = (le64(e, 32), le64(e, 40));
                let len = last.checked_sub(first)?.checked_add(1)?.checked_mul(s)?;
                let off = first.checked_mul(s)?;
                let name: Vec<u16> = e[56..128].as_chunks::<2>().0.iter().map(|c| le16(c, 0) as u16).take_while(|&c| c != 0).collect();
                (off.checked_add(len)? <= self.size).then(|| (i as u32 + 1, off, len, e[..16].try_into().unwrap(), String::from_utf16_lossy(&name)))
            })
            .collect();
        v.sort_by_key(|p| p.1);
        v
    }

    /// Both copies of the GPT and sector 0; returns the partitions (none when the only valid copy
    /// does not fit the rest of the disk).
    fn gpt(&mut self) -> Vec<(u32, u64, u64)> {
        let s = self.k.sector;
        let last = self.size / s - 1;
        let (main, back) = (self.gpt_at(1), self.gpt_at(last));
        let Some(any) = main.as_ref().or(back.as_ref()) else { return Vec::new() };
        let list: Vec<_> = self.list(any).into_iter().map(|p| (p.0, p.1, p.2)).collect();
        let places = |v: &[(u32, u64, u64)]| {
            let mut v: Vec<_> = v.iter().map(|p| (p.1, p.2)).collect();
            v.sort_unstable();
            v
        };
        // An old leftover?
        if !self.k.parts.is_empty() && places(&self.k.parts) != places(&list) {
            return Vec::new();
        }
        let es = any.entries.len() as u64 / s;
        // The same table as the copy at `my`, its entries at `entries`.
        let moved = |g: &Gpt, my: u64, other: u64, entries: u64| {
            let mut h = g.header.clone();
            for (o, v) in [(24, my), (32, other), (72, entries)] {
                h[o..o + 8].copy_from_slice(&v.to_le_bytes());
            }
            h[16..20].fill(0);
            let c = crc32fast::hash(&h[..le32(&h, 12) as usize]);
            h[16..20].copy_from_slice(&c.to_le_bytes());
            h
        };
        let (first_usable, last_usable) = (le64(&any.header, 40), le64(&any.header, 48));
        let table = "the partition table";
        match (&main, &back) {
            (Some(m), _) => {
                self.put(s, m.header.clone(), table);
                self.put(le64(&m.header, 72) * s, m.entries.clone(), table);
            }
            (None, Some(b)) if first_usable >= 2 + es => {
                let mut v = moved(b, 1, last, 2);
                v.extend_from_slice(&b.entries);
                if !self.agrees(s, &v) {
                    return Vec::new();
                }
                self.put(s, v, table);
            }
            _ => return Vec::new(),
        }
        match (&main, &back) {
            (_, Some(b)) => {
                self.put(last * s, b.header.clone(), table);
                self.put(le64(&b.header, 72) * s, b.entries.clone(), table);
            }
            (Some(m), None) if last_usable < last.saturating_sub(es) => {
                let mut v = m.entries.clone();
                v.extend(moved(m, last, 1, last - es));
                if self.agrees((last - es) * s, &v) {
                    self.put((last - es) * s, v, table);
                }
            }
            _ => {}
        }
        // Sector 0 of a GPT disk says "everything belongs to a GPT", for old programs.
        let mut b = mbr_sector(s, 0, &[(0, false, 0xEE, 1, last.min(u32::MAX as u64) as u32)]);
        b[447..450].copy_from_slice(&[0, 2, 0]);
        b[451..454].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
        self.put(0, b, "sector 0 (without startup code, which only PCs that start in BIOS mode need)");
        list
    }

    fn partition(&mut self, n: u32, off: u64, len: u64) {
        let s = self.k.sector;
        let b0 = self.get(off, s);
        let boot = format!("the boot sector of partition {n}");
        // Position of the spare boot sector of NTFS when `b` is a valid one.
        let ntfs = |b: &[u8]| {
            let at = le64(b, 0x28).checked_mul(s)?;
            (&b[3..11] == b"NTFS    " && signed(b) && le16(b, 11) == s && at > 0 && at.checked_add(s)? <= len).then_some(at)
        };
        let main = b0.as_ref().and_then(|b| Some((ntfs(b)?, b.clone())));
        if let Some((at, b)) = main {
            self.put(off, b.clone(), &*boot);
            self.put(off + at, b.clone(), &*boot);
            self.mft_mirror(n, off, len, &b);
            return;
        }
        // FAT32 and exFAT first: their spares lie where a newer NTFS would have overwritten them,
        // but the spare of an older NTFS at the end survives formatting.
        if self.fat(off, &b0, &boot) || b0.is_some() {
            return;
        }
        if let Some(b) = self.get(off + len - s, s).filter(|b| ntfs(b) == Some(len - s)) {
            if self.mft_mirror(n, off, len, &b) {
                self.put(off, b.clone(), &*boot);
                self.put(off + len - s, b, &*boot);
            }
        }
    }

    /// FAT32 and exFAT; `b0` = the first sector if it can be read. False = neither.
    fn fat(&mut self, off: u64, b0: &Option<Vec<u8>>, boot: &str) -> bool {
        let s = self.k.sector;
        let fat32 = |b: &[u8]| &b[82..90] == b"FAT32   " && signed(b) && le16(b, 11) == s && (3..=u64::max(le16(b, 14), 3) - 3).contains(&le16(b, 50));
        let spare = match b0 {
            Some(b) => fat32(b).then(|| le16(b, 50)),
            // Every known program puts it there.
            None => self.get(off + 6 * s, s).filter(|b| fat32(b) && le16(b, 50) == 6).map(|_| 6),
        };
        if let Some(spare) = spare {
            for i in 0..3 {
                let here = self.get(off + i * s, s);
                let there = self.get(off + (spare + i) * s, s);
                let Some(mut b) = here.or(there) else { continue };
                if i == 1 {
                    if &b[..4] != b"RRaA" {
                        continue;
                    }
                    // Free space "not known": it is counted again when the volume is opened.
                    b[488..496].fill(0xFF);
                } else if !signed(&b) {
                    // Not every program keeps a copy of the third sector.
                    continue;
                }
                self.put(off + i * s, b.clone(), boot);
                self.put(off + (spare + i) * s, b, boot);
            }
            return true;
        }
        // exFAT: two sets of twelve sectors, the last one a checksum over the others.
        let set = |f: &mut Self, at: u64| {
            let v = f.get(at, 12 * s)?;
            if &v[3..11] != b"EXFAT   " || !signed(&v) || 1u64.checked_shl(v[108] as u32) != Some(s) {
                return None;
            }
            let sum = v[..11 * s as usize].iter().enumerate().filter(|(i, _)| !matches!(i, 106 | 107 | 112)).fold(0u32, |c, (_, &b)| c.rotate_right(1).wrapping_add(b as u32));
            v[11 * s as usize..].as_chunks::<4>().0.iter().all(|c| le32(c, 0) == sum).then_some(v)
        };
        let other = b0.as_ref().is_some_and(|b| &b[3..11] != b"EXFAT   ");
        if other {
            return false;
        }
        let mut found = false;
        let (a, b) = (off, off + 12 * s);
        for (at, from) in [(a, b), (b, a)] {
            let Some(v) = set(self, at).or_else(|| set(self, from)) else { continue };
            // The first sector holds a "being written" mark, which only the main set gets.
            if self.agrees(at + s, &v[s as usize..]) {
                self.put(at, v, boot);
                found = true;
            }
        }
        found
    }

    /// The first four records of the file table, kept twice. False when neither is where the boot
    /// sector says.
    fn mft_mirror(&mut self, n: u32, off: u64, len: u64, boot: &[u8]) -> bool {
        let s = self.k.sector;
        let units = |b: u8| if b > 0x80 { 1u64.checked_shl(256 - b as u32) } else { Some(b as u64) };
        let Some(cluster) = units(boot[13]).and_then(|c| c.checked_mul(s)).filter(|c| (512..=2 << 20).contains(c)) else { return false };
        let record = if boot[0x40] >= 0x80 { 1u64.checked_shl(256 - boot[0x40] as u32) } else { Some(boot[0x40] as u64 * cluster) };
        let Some(record) = record.filter(|r| matches!(r, 1024 | 2048 | 4096)) else { return false };
        let place = |o: usize| le64(boot, o).checked_mul(cluster).filter(|p| p.checked_add(4 * record).is_some_and(|e| e <= len)).map(|p| off + p);
        let (Some(a), Some(b)) = (place(0x30), place(0x38)) else { return false };
        let valid = |v: &Vec<u8>| v.chunks_exact(record as usize).all(|r| &r[..4] == b"FILE");
        let (main, mirror) = (self.get(a, 4 * record).filter(valid), self.get(b, 4 * record).filter(valid));
        for (at, own, other) in [(a, &main, &mirror), (b, &mirror, &main)] {
            if let Some(v) = own.as_ref().or(other.as_ref()) {
                if own.is_some() || self.agrees(at, v) {
                    self.put(at, v.clone(), format!("the first records of the file table of partition {n}"));
                }
            }
        }
        main.is_some() || mirror.is_some()
    }
}

/// Reads tables: a bad sector is replaced from its spare copy where there is one.
pub struct SpareSource<S: BlockSource> {
    inner: S,
    known: Known,
    patches: Option<Vec<Patch>>,
}

impl<S: BlockSource> SpareSource<S> {
    pub fn new(inner: S, known: Known) -> SpareSource<S> {
        SpareSource { inner, known, patches: None }
    }
}

impl<S: BlockSource> BlockSource for SpareSource<S> {
    fn size(&self) -> u64 {
        self.inner.size()
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let e = match self.inner.read_at(off, buf) {
            Err(e) if is_bad_sector(&e) => e,
            r => return r,
        };
        let (size, inner) = (self.inner.size(), &mut self.inner);
        let patches = self.patches.get_or_insert_with(|| find(&self.known, size, &mut |o, b| inner.read_at(o, b)));
        let s = self.known.sector;
        let mut at = off;
        while at < off + buf.len() as u64 {
            let n = (s - at % s).min(off + buf.len() as u64 - at);
            let piece = &mut buf[(at - off) as usize..(at + n - off) as usize];
            if self.inner.read_at(at, piece).is_err() {
                let Some(p) = patches.iter().find(|p| p.at <= at && at + n <= p.at + p.bytes.len() as u64) else { return Err(e) };
                piece.copy_from_slice(&p.bytes[(at - p.at) as usize..(at - p.at + n) as usize]);
            }
            at += n;
        }
        Ok(())
    }
}
