//! Tables that a disk keeps twice: a bad one is taken from its spare copy, never a wrong one.

use imgcore::spare::*;
use imgcore::*;
use std::io;
use std::sync::Arc;
use std::time::Duration;

const S: usize = 512;
const MIB: usize = 1 << 20;
const NTFS: usize = MIB;
const FAT: usize = 5 * MIB;
const EXFAT: usize = 9 * MIB;
const PART: usize = 4 * MIB;
const SIZE: usize = 16 * MIB;
const MFT: usize = NTFS + MIB;
const MIRR: usize = NTFS + 2 * MIB;
const NTFS_SPARE: usize = NTFS + PART - S;

fn p32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn p64(d: &mut [u8], o: usize, v: u64) {
    d[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn gpt_header(entries: &[u8], my: u64, other: u64, at: u64) -> Vec<u8> {
    let last = (SIZE / S - 1) as u64;
    let mut h = vec![0u8; S];
    h[..8].copy_from_slice(b"EFI PART");
    p32(&mut h, 8, 0x10000);
    p32(&mut h, 12, 92);
    p64(&mut h, 24, my);
    p64(&mut h, 32, other);
    p64(&mut h, 40, 34);
    p64(&mut h, 48, last - 33);
    h[56..72].fill(7);
    p64(&mut h, 72, at);
    p32(&mut h, 80, 128);
    p32(&mut h, 84, 128);
    p32(&mut h, 88, crc32fast::hash(entries));
    let c = crc32fast::hash(&h[..92]);
    p32(&mut h, 16, c);
    h
}

/// A GPT disk with an NTFS, a FAT32 and an exFAT partition (tables only; the rest is noise).
fn disk() -> Vec<u8> {
    let mut d: Vec<u8> = (0..SIZE as u32 / 4).flat_map(|i| (i.wrapping_mul(2654435761) | 1).to_le_bytes()).collect();
    let head = {
        let mut e = vec![0u8; 128 * 128];
        for (i, at) in [NTFS, FAT, EXFAT].iter().enumerate() {
            e[i * 128..i * 128 + 32].fill(i as u8 + 1);
            p64(&mut e, i * 128 + 32, (at / S) as u64);
            p64(&mut e, i * 128 + 40, ((at + PART) / S - 1) as u64);
            e[i * 128 + 56] = b'A' + i as u8;
        }
        let last = (SIZE / S - 1) as u64;
        let tail = [e.clone(), gpt_header(&e, last, 1, last - 32)].concat();
        d[SIZE - 33 * S..].copy_from_slice(&tail);
        let mut mbr = mbr_sector(512, 0, &[(0, false, 0xEE, 1, last as u32)]);
        mbr[447..450].copy_from_slice(&[0, 2, 0]);
        mbr[451..454].fill(0xFF);
        [mbr, gpt_header(&e, 1, last, 2), e].concat()
    };
    d[..34 * S].copy_from_slice(&head);
    let mut b = vec![0u8; S];
    b[3..11].copy_from_slice(b"NTFS    ");
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = 8;
    p64(&mut b, 0x28, (PART / S - 1) as u64);
    p64(&mut b, 0x30, ((MFT - NTFS) / 4096) as u64);
    p64(&mut b, 0x38, ((MIRR - NTFS) / 4096) as u64);
    b[0x40] = 0xF6;
    b[100..400].fill(0x33);
    b[510..].copy_from_slice(&[0x55, 0xAA]);
    d[NTFS..NTFS + S].copy_from_slice(&b);
    d[NTFS_SPARE..NTFS_SPARE + S].copy_from_slice(&b);
    for r in 0..4 {
        for at in [MFT, MIRR] {
            d[at + r * 1024..][..1024].fill(r as u8 + 60);
            d[at + r * 1024..][..4].copy_from_slice(b"FILE");
        }
    }
    let mut b = vec![0x44u8; 3 * S];
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[14..16].copy_from_slice(&32u16.to_le_bytes());
    b[50..52].copy_from_slice(&6u16.to_le_bytes());
    b[82..90].copy_from_slice(b"FAT32   ");
    b[S..S + 4].copy_from_slice(b"RRaA");
    b[S + 488..S + 496].fill(0xFF);
    for i in 1..=3 {
        b[i * S - 2..i * S].copy_from_slice(&[0x55, 0xAA]);
    }
    d[FAT..FAT + 3 * S].copy_from_slice(&b);
    d[FAT + 6 * S..FAT + 9 * S].copy_from_slice(&b);
    let mut b = vec![0x22u8; 11 * S];
    b[3..11].copy_from_slice(b"EXFAT   ");
    b[108] = 9;
    b[510..512].copy_from_slice(&[0x55, 0xAA]);
    let sum = b.iter().enumerate().filter(|(i, _)| ![106, 107, 112].contains(i)).fold(0u32, |c, (_, &x)| (c >> 1 | c << 31).wrapping_add(x as u32));
    b.extend(sum.to_le_bytes().repeat(S / 4));
    d[EXFAT..EXFAT + 12 * S].copy_from_slice(&b);
    d[EXFAT + 12 * S..EXFAT + 24 * S].copy_from_slice(&b);
    d
}

fn parts() -> Vec<(u32, u64, u64)> {
    [NTFS, FAT, EXFAT].iter().enumerate().map(|(i, &a)| (i as u32 + 1, a as u64, PART as u64)).collect()
}

fn known() -> Known {
    Known { sector: 512, parts: parts(), ..Default::default() }
}

struct Bad(Arc<Vec<u8>>, Vec<(usize, usize)>);

impl BlockSource for Bad {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&mut self, o: u64, b: &mut [u8]) -> io::Result<()> {
        let (o, e) = (o as usize, o as usize + b.len());
        if self.1.iter().any(|r| r.0 < e && r.0 + r.1 > o) {
            return Err(io::Error::from_raw_os_error(23));
        }
        b.copy_from_slice(&self.0[o..e]);
        Ok(())
    }
}

/// Copies the disk both ways (healthy first / in disk order). Checks that both give the same, and
/// returns the copy, what is lost and what was mended.
fn copy(d: &[u8], bad: &[(usize, usize)], k: Known, physical: u32) -> (Vec<u8>, Vec<(u64, u64)>, Vec<String>) {
    let data = Arc::new(d.to_vec());
    let new = || {
        let mut x = Damage::new(physical, Duration::from_secs(600));
        x.known = Some(k.clone());
        Arc::new(x)
    };
    let (a, mut one) = (new(), vec![0u8; d.len()]);
    let mut seen = 0;
    damaged::read_ranges(&mut Bad(data.clone(), bad.to_vec()), &[(0, d.len() as u64)], 4 * MIB, Some(&a), &mut |at, b| {
        one[at as usize..at as usize + b.len()].copy_from_slice(b);
        seen += b.len() as u64;
        Ok(())
    })
    .unwrap();
    assert_eq!(seen + a.lost().iter().map(|r| r.1).sum::<u64>(), d.len() as u64);
    let (b, mut two) = (new(), vec![0u8; d.len()]);
    let mut s = BadSectorSource::new(Bad(data, bad.to_vec()), b.clone());
    for (i, c) in two.chunks_mut(MIB).enumerate() {
        s.read_at((i * MIB) as u64, c).unwrap();
    }
    assert_eq!(a.lost(), b.lost(), "bad {bad:?}");
    assert!(one == two, "bad {bad:?}");
    let sorted = |d: &Damage| {
        let mut m = d.mended();
        m.sort();
        m
    };
    assert_eq!(sorted(&a), sorted(&b));
    (one, a.lost(), sorted(&a))
}

#[test]
fn every_table_with_a_spare_is_repaired() {
    let d = disk();
    let end = SIZE - S;
    let cases: &[(&[(usize, usize)], &str)] = &[
        (&[(0, S)], "sector 0"),
        (&[(S, S)], "partition table"),
        (&[(0, 34 * S)], "partition table"),
        (&[(20 * S, S)], "partition table"),
        (&[(end, S)], "partition table"),
        (&[(SIZE - 33 * S, 33 * S)], "partition table"),
        (&[(0, 8 * S), (NTFS_SPARE, S)], "boot sector of partition 1, partition table"),
        (&[(NTFS, S)], "boot sector of partition 1"),
        (&[(NTFS_SPARE, S)], "boot sector of partition 1"),
        (&[(NTFS, S), (MFT, 4096)], "boot sector of partition 1, first records"),
        (&[(MFT + 1024, S)], "first records"),
        (&[(MIRR, 4096)], "first records"),
        (&[(FAT, S)], "boot sector of partition 2"),
        (&[(FAT, 3 * S)], "boot sector of partition 2"),
        (&[(FAT + 7 * S, S)], "boot sector of partition 2"),
        (&[(EXFAT, 12 * S)], "boot sector of partition 3"),
        (&[(EXFAT + 3 * S, S)], "boot sector of partition 3"),
        (&[(EXFAT + 12 * S, 12 * S)], "boot sector of partition 3"),
    ];
    for (bad, what) in cases {
        for k in [known(), Known { parts: Vec::new(), ..known() }] {
            let (got, lost, mended) = copy(&d, bad, k, 512);
            assert!(lost.is_empty() && got == d, "bad {bad:?}: lost {lost:?}");
            let all = mended.join(", ");
            assert!(what.split(", ").all(|w| all.contains(w)), "bad {bad:?}: {mended:?}");
        }
    }
}

#[test]
fn a_big_sector_is_repaired_as_far_as_the_spare_goes() {
    let d = disk();
    // The rest of the 4 KiB around the NTFS boot sector has no spare.
    let (got, lost, _) = copy(&d, &[(NTFS, S)], known(), 4096);
    assert_eq!(lost, vec![(NTFS as u64 + 512, 4096 - 512)]);
    assert!(got[NTFS..NTFS + S] == d[NTFS..NTFS + S]);
    let (got, lost, _) = copy(&d, &[(S, S)], known(), 4096);
    assert!(lost.is_empty() && got == d);
    // Both copies of the FAT32 boot sector are in the same 4 KiB.
    let (_, lost, mended) = copy(&d, &[(FAT, S)], known(), 4096);
    assert_eq!((lost, mended), (vec![(FAT as u64, 4096)], vec![]));
}

#[test]
fn a_wrong_spare_is_not_used() {
    let whole = |at: usize, n: usize| vec![(at as u64, n as u64)];
    let end = SIZE - S;
    // Both copies bad.
    let d = disk();
    for (a, b, n) in [(NTFS, NTFS_SPARE, S), (S, end, S), (MFT, MIRR, 4096), (EXFAT, EXFAT + 12 * S, S)] {
        let (_, lost, _) = copy(&d, &[(a, n), (b, n)], known(), 512);
        assert_eq!(lost, [whole(a, n), whole(b, n)].concat());
    }
    // A damaged spare: one bit in the header, in the entries, in the boot sector's size.
    for (flip, bad) in [(end + 60, S), (SIZE - 33 * S + 3, S), (NTFS_SPARE + 0x29, NTFS), (EXFAT + 20 * S, EXFAT), (MIRR, MFT)] {
        let mut d = disk();
        d[flip] ^= 1;
        let (_, lost, mended) = copy(&d, &[(bad, S)], known(), 512);
        assert_eq!((lost, mended), (whole(bad, S), vec![]), "flip {flip}");
    }
    // An older, valid spare that does not fit the entries that can still be read, nor Windows' list.
    let mut d = disk();
    let mut e = d[SIZE - 33 * S..end].to_vec();
    p64(&mut e, 40, (NTFS / S + 100) as u64);
    let last = (SIZE / S - 1) as u64;
    d[SIZE - 33 * S..].copy_from_slice(&[e.clone(), gpt_header(&e, last, 1, last - 32)].concat());
    for k in [known(), Known { parts: Vec::new(), ..known() }] {
        let (_, lost, _) = copy(&d, &[(S, S)], k, 512);
        assert_eq!(lost, whole(S, S));
    }
    // Partitions that were NTFS once: the old spare at their end is still valid, the file table too.
    let mut d = disk();
    let mut old = d[NTFS_SPARE..NTFS_SPARE + S].to_vec();
    for p in [FAT, EXFAT] {
        d[p + PART - S..p + PART].copy_from_slice(&old);
        d.copy_within(MFT..MFT + 4096, p + MFT - NTFS);
    }
    let (got, lost, _) = copy(&d, &[(FAT, S), (EXFAT, S)], known(), 512);
    assert!(lost.is_empty() && got == d);
    // The same with nothing left where that spare says the file table is.
    p64(&mut old, 0x30, 300);
    p64(&mut old, 0x38, 301);
    let mut d = disk();
    d[NTFS_SPARE..NTFS_SPARE + S].copy_from_slice(&old);
    let (_, lost, _) = copy(&d, &[(NTFS, S)], known(), 512);
    assert_eq!(lost, whole(NTFS, S));
    // Readable data where the first GPT was: the one at the end is a leftover.
    let mut d = disk();
    d[S..34 * S].fill(9);
    let mut raw = Bad(Arc::new(d), vec![(0, S)]);
    assert!(gpt_parts(512, SIZE as u64, &mut |o, b| raw.read_at(o, b)).is_none());
    // A FAT32 volume without a copy of its third sector.
    let mut d = disk();
    d[FAT + 8 * S..FAT + 9 * S].fill(0);
    let (_, lost, _) = copy(&d, &[(FAT + 2 * S, S)], known(), 512);
    assert_eq!(lost, whole(FAT + 2 * S, S));
    // An MBR disk with the leftovers of a GPT.
    let (_, lost, _) = copy(&disk(), &[(0, S)], Known { is_mbr: true, ..known() }, 512);
    assert_eq!(lost, whole(0, S));
}

#[test]
fn an_mbr_comes_from_what_windows_knows() {
    let mut d = disk();
    let m = mbr_sector(512, 0x12345678, &[(0, true, 7, (NTFS / S) as u32, (PART / S) as u32)]);
    d[..S].copy_from_slice(&m);
    d[S..NTFS].fill(0);
    d[SIZE - MIB..].fill(0);
    let k = Known { mbr: Some(m), is_mbr: true, parts: parts()[..1].to_vec(), ..known() };
    let (got, lost, mended) = copy(&d, &[(0, S)], k, 512);
    assert!(lost.is_empty() && got == d);
    assert!(mended[0].contains("startup code"));
    let mut read = |o: u64, l: usize| Ok(got[o as usize..o as usize + l].to_vec());
    let l = layout::SourceLayout::parse(512, SIZE as u64, &mut read).unwrap();
    assert_eq!(l.parts.iter().map(|p| (p.number, p.offset, p.len)).collect::<Vec<_>>(), parts()[..1]);
}

#[test]
fn the_planner_reads_tables_through_their_spares() {
    let d = disk();
    let bad = vec![(0, 8 * S), (NTFS, S)];
    let mut s = SpareSource::new(Bad(Arc::new(d.clone()), bad.clone()), known());
    let l = layout::SourceLayout::parse(512, SIZE as u64, &mut |o, n| {
        let mut b = vec![0u8; n];
        s.read_at(o, &mut b)?;
        Ok(b)
    })
    .unwrap();
    assert_eq!(l.parts.iter().map(|p| (p.number, p.offset, p.len)).collect::<Vec<_>>(), parts());
    let mut b = vec![0u8; S];
    s.read_at(NTFS as u64, &mut b).unwrap();
    assert!(b == d[NTFS..NTFS + S]);
    let mut raw = Bad(Arc::new(d), vec![(0, 8 * S)]);
    let got = gpt_parts(512, SIZE as u64, &mut |o, b| raw.read_at(o, b)).unwrap();
    assert_eq!(got.iter().map(|p| (p.0, p.1, p.2)).collect::<Vec<_>>(), parts());
    assert_eq!((got[1].3, got[1].4.as_str()), ([2; 16], "B"));
    // No spare for it: the error stays.
    let mut s = SpareSource::new(Bad(Arc::new(disk()), vec![(3 * MIB + 8192, S)]), known());
    assert!(is_bad_sector(&s.read_at(3 * MIB as u64, &mut vec![0u8; MIB]).unwrap_err()));
}
