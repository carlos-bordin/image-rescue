//! Used areas of FAT16, FAT32 and exFAT volumes, read straight from the volume (no file system
//! driver needed). Anything that does not add up is an error: the caller then stores the whole
//! partition. Offsets are relative to the start of the partition.

use crate::format::{Extent, ExtentKind};

pub struct FatMap {
    pub fs: &'static str,
    /// Contiguous from 0 to the partition length.
    pub extents: Vec<Extent>,
    /// The allocation tables as they were read here (offset, bytes). A mounted volume can
    /// change meanwhile; the image must hold the tables its extents were made from.
    pub frozen: Vec<(u64, Vec<u8>)>,
    /// The volume was not unmounted cleanly, or is mounted and being written.
    pub dirty: bool,
}

/// Larger tables are not kept in memory (the partition is stored whole).
const MAX_TABLE: u64 = 64 << 20;

type Res<T> = Result<T, String>;
type Read<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> std::io::Result<()>;

fn u16_(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn u32_(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn u64_(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn get(read: Read, off: u64, len: u64) -> Res<Vec<u8>> {
    let mut b = vec![0u8; len as usize];
    read(off, &mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

fn check(ok: bool, what: &str) -> Res<()> {
    if ok {
        Ok(())
    } else {
        Err(what.to_string())
    }
}

/// Builds the extent list: `[0, heap)` stored, clusters by `used`, the rest stored.
fn build(heap: u64, cluster: u64, count: u64, part_len: u64, used: impl Fn(u64) -> bool) -> Vec<Extent> {
    let mut v: Vec<Extent> = Vec::new();
    let mut push = |o: u64, l: u64, k: ExtentKind| {
        if l == 0 {
            return;
        }
        match v.last_mut() {
            Some(p) if p.kind == k => p.len += l,
            _ => v.push(Extent::new(o, l, k)),
        }
    };
    push(0, heap, ExtentKind::Data);
    for c in 0..count {
        push(heap + c * cluster, cluster, if used(c) { ExtentKind::Data } else { ExtentKind::Unallocated });
    }
    let end = heap + count * cluster;
    push(end, part_len - end, ExtentKind::Data);
    v
}

/// `None`: not FAT16/FAT32/exFAT. `Err`: it is, but its tables are not trusted.
pub fn used_extents(part_len: u64, read: Read) -> Option<Res<FatMap>> {
    let boot = match get(read, 0, 4096.min(part_len)) {
        Ok(b) if b.len() >= 512 && b[510] == 0x55 && b[511] == 0xAA => b,
        _ => return None,
    };
    if &boot[3..11] == b"EXFAT   " {
        Some(exfat(&boot, part_len, read))
    } else if &boot[82..90] == b"FAT32   " || &boot[54..62] == b"FAT16   " {
        Some(fat(&boot, part_len, read))
    } else {
        None
    }
}

fn fat(b: &[u8], part_len: u64, read: Read) -> Res<FatMap> {
    let bps = u16_(b, 11);
    let spc = b[13] as u64;
    let reserved = u16_(b, 14);
    let fats = b[16] as u64;
    let root_entries = u16_(b, 17);
    let sectors = if u16_(b, 19) != 0 { u16_(b, 19) } else { u32_(b, 32) };
    let fat_sectors = if u16_(b, 22) != 0 { u16_(b, 22) } else { u32_(b, 36) };
    check([512, 1024, 2048, 4096].contains(&bps) && spc.is_power_of_two() && reserved > 0 && (1..=2).contains(&fats), "implausible boot sector")?;
    let root_sectors = (root_entries * 32).div_ceil(bps);
    let heap_sector = reserved + fats * fat_sectors + root_sectors;
    check(fat_sectors > 0 && heap_sector < sectors && sectors * bps <= part_len, "implausible sizes in the boot sector")?;
    let count = (sectors - heap_sector) / spc;
    // The cluster count alone defines the FAT type.
    check(count >= 4085, "FAT12")?;
    let is32 = count >= 65525;
    check(is32 == (root_entries == 0) && is32 == (&b[82..90] == b"FAT32   "), "FAT type and cluster count disagree")?;
    let width = if is32 { 4 } else { 2 };
    let fat_len = fat_sectors * bps;
    check(fat_len >= (count + 2) * width, "the FAT is shorter than its volume")?;
    check(fat_len * fats <= MAX_TABLE, "the FAT is very large")?;
    // FAT32 can switch mirroring off and use one of its FATs.
    let ext = if is32 { u16_(b, 40) } else { 0 };
    let active = if ext & 0x80 != 0 { ext & 0x0F } else { 0 };
    check(active < fats, "implausible active FAT")?;
    let tables = get(read, reserved * bps, fat_len * fats)?;
    if ext & 0x80 == 0 && fats == 2 {
        let (a, b) = tables.split_at(fat_len as usize);
        let n = ((count + 2) * width) as usize;
        check(a[..n] == b[..n], "the two FATs differ")?;
    }
    let t = &tables[(active * fat_len) as usize..];
    let entry = |c: u64| -> u64 {
        let o = ((c + 2) * width) as usize;
        if is32 {
            u32_(t, o) & 0x0FFF_FFFF
        } else {
            u16_(t, o)
        }
    };
    let bad = if is32 { 0x0FFF_FFF7 } else { 0xFFF7 };
    check(t[0] == b[21] && b[21] >= 0xF0, "the first FAT entry is wrong")?;
    let used = |c: u64| entry(c) != 0 && entry(c) != bad;
    if is32 {
        let root = u32_(b, 44);
        check(root >= 2 && root - 2 < count && used(root - 2), "the root folder is not marked as used")?;
    }
    // Two marks: a bit in the boot sector, and the top bit of FAT entry 1 (cleared = dirty).
    let clean = if is32 { u32_(t, 4) & 0x0800_0000 != 0 } else { u16_(t, 2) & 0x8000 != 0 };
    let dirty = !clean || b[if is32 { 65 } else { 37 }] & 1 != 0;
    Ok(FatMap {
        dirty,
        fs: if is32 { "FAT32" } else { "FAT16" },
        extents: build(heap_sector * bps, spc * bps, count, part_len, used),
        frozen: vec![(reserved * bps, tables)],
    })
}

fn exfat(b: &[u8], part_len: u64, read: Read) -> Res<FatMap> {
    let (bs, cs) = (b[108] as u32, b[109] as u32);
    check((9..=12).contains(&bs) && bs + cs <= 25, "implausible boot sector")?;
    let sector = 1u64 << bs;
    let cluster = 1u64 << (bs + cs);
    let volume = u64_(b, 72);
    let (fat_off, fat_len) = (u32_(b, 80) * sector, u32_(b, 84) * sector);
    let heap = u32_(b, 88) * sector;
    let count = u32_(b, 92);
    let root = u32_(b, 96);
    let flags = u16_(b, 106);
    // Two FATs exist only in TexFAT.
    check(b[110] == 1 && count > 0, "implausible boot sector")?;
    // After a crash the bitmap can miss clusters that are in use.
    check(flags & 2 == 0, "the volume was not closed properly, or is being written")?;
    check(volume.checked_mul(sector).is_some_and(|v| v <= part_len && heap + count * cluster <= v), "implausible sizes in the boot sector")?;
    check(fat_off > 0 && fat_off + fat_len <= heap && fat_len >= (count + 2) * 4, "implausible FAT position")?;
    check(fat_len <= MAX_TABLE, "the FAT is very large")?;
    check(flags & 1 == 0, "implausible active FAT")?;
    let tables = get(read, fat_off, fat_len)?;
    let t = &tables[..];
    let pos = |c: u64| heap + (c - 2) * cluster;
    let chain = |first: u64, max: u64| -> Res<Vec<u64>> {
        let mut v = Vec::new();
        let mut c = first;
        while c != 0xFFFF_FFFF {
            check(c >= 2 && c - 2 < count && (v.len() as u64) < max, "a cluster chain is damaged")?;
            v.push(c);
            c = u32_(t, (c * 4) as usize);
        }
        Ok(v)
    };
    // The allocation bitmap is named by an entry of the root folder.
    let mut found = None;
    let root_chain = chain(root, (4u64 << 20).div_ceil(cluster).max(64))?;
    'root: for &c in &root_chain {
        for e in get(read, pos(c), cluster)?.as_chunks::<32>().0 {
            match e[0] {
                0 => break 'root,
                0x81 if e[1] & 1 == 0 => found = Some((u32_(e, 20), u64_(e, 24))),
                _ => {}
            }
        }
    }
    let (first, len) = found.ok_or("no allocation bitmap")?;
    check(len == count.div_ceil(8) && len <= MAX_TABLE, "the allocation bitmap has the wrong size")?;
    let clusters = chain(first, len.div_ceil(cluster))?;
    check(clusters.len() as u64 == len.div_ceil(cluster), "the allocation bitmap is cut off")?;
    let mut parts = Vec::new();
    let mut map = Vec::with_capacity(len as usize);
    for &c in &clusters {
        let d = get(read, pos(c), cluster)?;
        map.extend_from_slice(&d);
        parts.push((pos(c), d));
    }
    let used = |c: u64| map[(c / 8) as usize] >> (c % 8) & 1 != 0;
    check(clusters.iter().chain(&root_chain).all(|&c| used(c - 2)), "the allocation bitmap does not cover its own clusters")?;
    parts.push((fat_off, tables));
    let mut frozen = parts;
    frozen.sort_by_key(|f| f.0);
    Ok(FatMap { fs: "exFAT", dirty: false, extents: build(heap, cluster, count, part_len, used), frozen })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(d: &mut [u8], o: usize, v: &[u8]) {
        d[o..o + v.len()].copy_from_slice(v);
    }

    fn run(d: &[u8]) -> Option<Res<FatMap>> {
        used_extents(d.len() as u64, &mut |o, b| {
            b.copy_from_slice(&d[o as usize..o as usize + b.len()]);
            Ok(())
        })
    }

    /// 66,000 clusters of one sector; clusters 2 (root), 3, 100 used, 50 bad.
    fn fat32() -> Vec<u8> {
        let (reserved, fat, n) = (32usize, 516usize, 66_000usize);
        let sectors = reserved + 2 * fat + n;
        let mut d = vec![0u8; (sectors + 7) * 512];
        put(&mut d, 11, &512u16.to_le_bytes());
        d[13] = 1;
        put(&mut d, 14, &(reserved as u16).to_le_bytes());
        d[16] = 2;
        d[21] = 0xF8;
        put(&mut d, 32, &(sectors as u32).to_le_bytes());
        put(&mut d, 36, &(fat as u32).to_le_bytes());
        put(&mut d, 44, &2u32.to_le_bytes());
        put(&mut d, 82, b"FAT32   ");
        put(&mut d, 510, &[0x55, 0xAA]);
        for f in 0..2 {
            let t = (reserved + f * fat) * 512;
            for (c, v) in [(0usize, 0x0FFF_FFF8u32), (1, 0x0FFF_FFFF), (2, 0x0FFF_FFFF), (3, 100), (100, 0x0FFF_FFFF), (50, 0x0FFF_FFF7)] {
                put(&mut d, t + c * 4, &v.to_le_bytes());
            }
        }
        d
    }

    #[test]
    fn fat32_used_clusters() {
        let d = fat32();
        let m = run(&d).unwrap().unwrap();
        crate::source::validate_extents(&m.extents, d.len() as u64).unwrap();
        let heap = (32 + 2 * 516) * 512u64;
        let k = |i: usize| (m.extents[i].offset, m.extents[i].len, m.extents[i].kind);
        assert_eq!(k(0), (0, heap + 1024, ExtentKind::Data));
        assert_eq!(k(1).2, ExtentKind::Unallocated);
        assert_eq!(k(2), (heap + 98 * 512, 512, ExtentKind::Data));
        assert_eq!(k(4), (heap + 66_000 * 512, 7 * 512, ExtentKind::Data), "slack after the volume is stored");
        assert_eq!(m.extents.len(), 5);
        assert_eq!((m.frozen[0].0, m.frozen[0].1.len()), (32 * 512, 2 * 516 * 512));
    }

    #[test]
    fn damaged_fat_is_not_trusted() {
        let mut d = fat32();
        d[32 * 512 + 8..32 * 512 + 12].fill(0); // root cluster free in one FAT
        assert!(run(&d).unwrap().is_err_and(|e| e.contains("differ")));
        d[(32 + 516) * 512 + 8..(32 + 516) * 512 + 12].fill(0); // and in the other
        assert!(run(&d).unwrap().is_err_and(|e| e.contains("root folder")));
        // Dirty (either mark): used, but reported.
        assert!(!run(&fat32()).unwrap().unwrap().dirty);
        let mut d = fat32();
        d[65] = 1;
        assert!(run(&d).unwrap().unwrap().dirty);
        let mut d = fat32();
        for f in [32usize, 32 + 516] {
            d[f * 512 + 7] &= !0x08;
        }
        assert!(run(&d).unwrap().unwrap().dirty);
        let mut d = fat32();
        put(&mut d, 32, &0xFFFF_FFF0u32.to_le_bytes()); // larger than the partition
        assert!(run(&d).unwrap().is_err());
        assert!(run(&vec![0u8; 8192]).is_none());
    }

    /// 1000 clusters of 4 KiB; bitmap in cluster 2, root in 5, file in 9..=10.
    fn exfat_disk() -> Vec<u8> {
        let (fat_off, heap, n) = (24usize, 64usize, 1000usize);
        let sectors = heap + n * 8;
        let mut d = vec![0u8; sectors * 512];
        put(&mut d, 3, b"EXFAT   ");
        put(&mut d, 72, &(sectors as u64).to_le_bytes());
        put(&mut d, 80, &(fat_off as u32).to_le_bytes());
        put(&mut d, 84, &8u32.to_le_bytes());
        put(&mut d, 88, &(heap as u32).to_le_bytes());
        put(&mut d, 92, &(n as u32).to_le_bytes());
        put(&mut d, 96, &5u32.to_le_bytes());
        d[108] = 9;
        d[109] = 3;
        d[110] = 1;
        put(&mut d, 510, &[0x55, 0xAA]);
        for c in [2usize, 5] {
            put(&mut d, fat_off * 512 + c * 4, &0xFFFF_FFFFu32.to_le_bytes());
        }
        let cl = |c: usize| heap * 512 + (c - 2) * 4096;
        d[cl(5)] = 0x83; // volume label entry first
        let e = cl(5) + 32;
        d[e] = 0x81;
        put(&mut d, e + 20, &2u32.to_le_bytes());
        put(&mut d, e + 24, &125u64.to_le_bytes());
        for c in [2usize, 5, 9, 10] {
            d[cl(2) + (c - 2) / 8] |= 1 << ((c - 2) % 8);
        }
        d
    }

    #[test]
    fn exfat_used_clusters() {
        let d = exfat_disk();
        let m = run(&d).unwrap().unwrap();
        crate::source::validate_extents(&m.extents, d.len() as u64).unwrap();
        let used: u64 = m.extents.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| e.len).sum();
        assert_eq!(used, 64 * 512 + 4 * 4096);
        assert!(m.extents.iter().any(|e| e.kind == ExtentKind::Data && e.offset == 64 * 512 + 7 * 4096 && e.len == 8192));
        assert_eq!(m.frozen.len(), 2);
        let mut dirty = d.clone();
        dirty[106] = 2;
        assert!(run(&dirty).unwrap().is_err());
        // Bitmap that does not mark the root folder: not trusted.
        let mut bad = d.clone();
        bad[64 * 512] = 0;
        assert!(run(&bad).unwrap().is_err());
    }
}
