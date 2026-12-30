//! `.mrimg` writer: images written here must read back through `imgcore::mrimg` (the reader
//! written from Reflect-made samples) with the same bytes wherever the plan stores data.

use imgcore::mrimg::MrImage;
use imgcore::mrimg_write::{write_mrimg, MrDisk, MrFs, MrPartition, MrWriteOptions};
use imgcore::{BlockSource, Extent, ExtentKind, MemSource};

const MIB: u64 = 1 << 20;

fn rnd(seed: u32, n: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 8) as u8
        })
        .collect()
}

fn mbr_entry(kind: u8, off: u64, len: u64) -> [u8; 16] {
    let mut e = [0u8; 16];
    e[4] = kind;
    e[8..12].copy_from_slice(&((off / 512) as u32).to_le_bytes());
    e[12..16].copy_from_slice(&((len / 512) as u32).to_le_bytes());
    e
}

struct Disk {
    bytes: Vec<u8>,
    parts: Vec<MrPartition>,
    extents: Vec<Extent>,
}

/// 40 MiB MBR disk: p1 raw 4 MiB (random), p2 "NTFS" 20 MiB with free gaps and a Zero range,
/// p3 FAT 8 MiB (1 MiB system area + heap). Free-space bytes hold junk that must not matter.
fn disk() -> Disk {
    let size = 40 * MIB;
    let mut b = rnd(7, size as usize);
    let (p1, p2, p3) = ((MIB, 4 * MIB), (6 * MIB, 20 * MIB + 3 * 512), (30 * MIB, 8 * MIB));
    let mut mbr = vec![0u8; 512];
    for (i, (k, (o, l))) in [(0x07u8, p1), (0x07, p2), (0x0c, p3)].into_iter().enumerate() {
        mbr[446 + 16 * i..462 + 16 * i].copy_from_slice(&mbr_entry(k, o, l));
    }
    mbr[440..444].copy_from_slice(&0x1234_abcdu32.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xaa;
    b[..512].copy_from_slice(&mbr);
    // p2: a plausible NTFS boot sector so the reader's backup-boot-sector logic runs.
    let mut bs = vec![0u8; 512];
    bs[3..11].copy_from_slice(b"NTFS    ");
    bs[0x0b..0x0d].copy_from_slice(&512u16.to_le_bytes());
    bs[0x0d] = 8;
    bs[0x28..0x30].copy_from_slice(&(p2.1 / 512 - 1).to_le_bytes());
    bs[510] = 0x55;
    bs[511] = 0xaa;
    b[p2.0 as usize..p2.0 as usize + 512].copy_from_slice(&bs);
    let tail = (p2.0 + p2.1 - 512) as usize;
    b[tail..tail + 512].copy_from_slice(&bs);

    let mut extents = vec![
        Extent::new(0, MIB, ExtentKind::Data),
        Extent::new(p1.0, p1.1, ExtentKind::Data),
        Extent::new(p1.0 + p1.1, MIB, ExtentKind::Unallocated),
        // NTFS: used, free, a Zero range (hiberfil head) inside used data, used, free, tail.
        Extent::new(p2.0, 3 * MIB + 4096, ExtentKind::Data),
        Extent::new(p2.0 + 3 * MIB + 4096, 5 * MIB, ExtentKind::Unallocated),
        Extent::new(p2.0 + 8 * MIB + 4096, 64 << 10, ExtentKind::Zero),
        Extent::new(p2.0 + 8 * MIB + 4096 + (64 << 10), 2 * MIB, ExtentKind::Data),
    ];
    let a = p2.0 + 10 * MIB + 4096 + (64 << 10);
    extents.push(Extent::new(a, p2.0 + p2.1 - 4096 - a, ExtentKind::Unallocated));
    extents.push(Extent::new(p2.0 + p2.1 - 4096, 4096, ExtentKind::Data));
    extents.push(Extent::new(p2.0 + p2.1, p3.0 - p2.0 - p2.1, ExtentKind::Unallocated));
    extents.push(Extent::new(p3.0, p3.1, ExtentKind::Data));
    extents.push(Extent::new(p3.0 + p3.1, size - p3.0 - p3.1, ExtentKind::Unallocated));
    // A zero-filled used stretch (stored, compresses to a run).
    let z = (p2.0 + MIB) as usize;
    b[z..z + 512 * 1024].fill(0);

    let part = |index: u16, (offset, len): (u64, u64), kind: u8, fs: MrFs| MrPartition {
        index,
        offset,
        len,
        entry: mbr_entry(kind, offset, len),
        kind,
        signature: 0x1234_abcd,
        letter: 0,
        volume: String::new(),
        label: String::new(),
        fs,
    };
    let parts = vec![
        part(0, p1, 0x07, MrFs::Raw),
        part(1, p2, 0x07, MrFs::Ntfs { cluster: 4096, record: 1024, free_clusters: 1000, mft_at: a }),
        part(2, p3, 0x0c, MrFs::Fat { cluster: 4096, fat_start: p3.0 + 32 * 512, heap: p3.0 + MIB, clusters: 7 * 256, free_clusters: 10 }),
    ];
    Disk { bytes: b, parts, extents }
}

fn mrdisk(size: u64) -> MrDisk {
    MrDisk {
        number: 3,
        size,
        serial: "SER1".into(),
        vendor: "Msft    ".into(),
        product: "Virtual Disk    ".into(),
        revision: "1.0 ".into(),
        cylinders: 5,
        media_type: 12,
        tracks_per_cylinder: 255,
        sectors_per_track: 63,
        disk_id: "1234ABCD".into(),
        computer: "TESTPC".into(),
    }
}

fn check(compression: u8, recorded: Option<String>) {
    let d = disk();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("t-00-00.mrimg");
    let opts = MrWriteOptions {
        compression,
        image_id: *b"\x01\x02\x03\x04\x05\x06\x07\x08",
        unix_time: 1_797_216_575,
        name: "t".into(),
        uuid: "975eaa8b-b58a-4b1e-a99b-3c7b6c893671".into(),
        recorded_path: recorded.unwrap_or_else(|| out.to_string_lossy().to_string()),
        threads: 3,
        damage: None,
        cancel: None,
    };
    let mut src = MemSource(d.bytes.clone());
    let sum = write_mrimg(&mut src, &d.extents, &mrdisk(d.bytes.len() as u64), &d.parts, &out, &opts, &mut |_, _| {}).unwrap();
    assert_eq!(sum.file_bytes, std::fs::metadata(&out).unwrap().len());

    let img = MrImage::open(&out).unwrap();
    assert_eq!(img.compression, compression);
    assert_eq!(img.image_id, "0102030405060708");
    assert_eq!(img.parts.len(), 3);
    assert_eq!(img.parts[2].heap, MIB, "FAT system area");
    let mut r = img.source().unwrap();
    // Every Data byte of the plan reads back identical; Zero bytes read as zeros.
    for e in &d.extents {
        if e.kind == ExtentKind::Unallocated {
            continue;
        }
        // The image keeps the first 63 sectors of the disk, not the rest of the gap before p1.
        let len = if e.offset == 0 { 63 * 512 } else { e.len };
        let mut got = vec![0u8; len as usize];
        r.read_at(e.offset, &mut got).unwrap();
        let want: Vec<u8> = if e.kind == ExtentKind::Zero {
            vec![0; len as usize]
        } else {
            d.bytes[e.offset as usize..(e.offset + len) as usize].to_vec()
        };
        assert!(got == want, "extent {e:?} differs (compression {compression})");
    }
    // Free space was not stored: the NTFS gap's blocks are absent.
    let p2 = &img.parts[1];
    let free = p2.records.iter().filter(|x| x.clen == 0).count();
    assert!(free >= 5 * 16 - 1, "unstored records {free} of {}", p2.records.len());
    // Footer MD5 covers the metadata.
    let f = std::fs::read(&out).unwrap();
    let ptr = u64::from_le_bytes(f[f.len() - 48..f.len() - 40].try_into().unwrap()) as usize;
    assert_eq!(&f[ptr - 512..ptr - 508], b"mrbm");
    assert_eq!(imgcore::mrimg::md5(&f[ptr..f.len() - 16]), f[f.len() - 16..]);
    // Any damage in the metadata is noticed: a wrong index entry would leave a block out.
    let bad = dir.path().join("bad.mrimg");
    for at in [ptr + 12, ptr + 5000, f.len() - 100, f.len() - 5] {
        let mut b = f.clone();
        b[at] ^= 0x10;
        std::fs::write(&bad, b).unwrap();
        assert!(MrImage::open(&bad).is_err(), "damage at {at}");
    }
}

#[test]
fn blocks_of_huge_partitions_can_be_read_back() {
    for tib in [1u64, 4, 16, 24] {
        assert!(imgcore::mrimg_write::block_size(tib << 40) <= 8 << 20, "{tib} TiB");
    }
}

/// The path is stored with a longer length field from 255 characters on.
#[test]
fn write_then_read_with_a_long_path() {
    check(1, Some(format!("C:\\{}\\t.mrimg", "x".repeat(300))));
}

#[test]
fn write_then_read_none() {
    check(0, None);
}

#[test]
fn write_then_read_medium() {
    check(1, None);
}

#[test]
fn write_then_read_high() {
    check(2, None);
}
