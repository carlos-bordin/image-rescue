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
    assert_eq!(img.identity(), MrImage::open(&out).unwrap().identity());
    let mut other = img.clone();
    other.parts[1].records[0].md5[0] ^= 1;
    assert_ne!(img.identity(), other.identity(), "other data under the same id");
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

/// Zeros, except the first sectors.
struct Sparse(u64, Vec<u8>);
impl BlockSource for Sparse {
    fn size(&self) -> u64 {
        self.0
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        buf.fill(0);
        if let Some(head) = usize::try_from(offset).ok().and_then(|o| self.1.get(o..)) {
            let n = head.len().min(buf.len());
            buf[..n].copy_from_slice(&head[..n]);
        }
        Ok(())
    }
}

/// Writes a GPT disk with one nearly empty partition of `len` bytes.
fn write_large(len: u64, out: &std::path::Path) -> imgcore::Result<()> {
    let size = len + 64 * MIB;
    let mut head = vec![0u8; 63 * 512];
    head[446..462].copy_from_slice(&mbr_entry(0xEE, 512, 512));
    head[510..512].copy_from_slice(&[0x55, 0xAA]);
    head[1024..1040].copy_from_slice(&imgcore::layout::guid_bytes("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"));
    head[1040] = 1;
    head[1056..1064].copy_from_slice(&2048u64.to_le_bytes());
    head[1064..1072].copy_from_slice(&(2048 + len / 512 - 1).to_le_bytes());
    let entries = crc32fast::hash(&head[1024..1024 + 128 * 128]);
    let h = &mut head[512..1024];
    h[..8].copy_from_slice(b"EFI PART");
    for (at, v) in [(8, 0x10000u32), (12, 92), (80, 128), (84, 128), (88, entries)] {
        h[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    for (at, v) in [(24, 1), (32, size / 512 - 1), (40, 34), (48, size / 512 - 34), (72, 2)] {
        h[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    let c = crc32fast::hash(&h[..92]);
    h[16..20].copy_from_slice(&c.to_le_bytes());
    let part = MrPartition {
        index: 0,
        offset: MIB,
        len,
        entry: mbr_entry(7, MIB, 512),
        kind: 7,
        signature: 0,
        letter: 0,
        volume: String::new(),
        label: String::new(),
        fs: MrFs::Ntfs { cluster: 65536, record: 1024, free_clusters: 0, mft_at: 2 * MIB },
    };
    let extents = [Extent::new(0, 33 * MIB, ExtentKind::Data), Extent::new(33 * MIB, size - 33 * MIB, ExtentKind::Unallocated)];
    let opts = MrWriteOptions {
        compression: 1,
        image_id: [1; 8],
        unix_time: 1_797_216_575,
        name: "t".into(),
        uuid: "975eaa8b-b58a-4b1e-a99b-3c7b6c893671".into(),
        recorded_path: out.to_string_lossy().to_string(),
        threads: 2,
        damage: None,
        cancel: None,
    };
    write_mrimg(&mut Sparse(size, head), &extents, &mrdisk(size), &[part], out, &opts, &mut |_, _| {}).map(|_| ())
}

#[test]
fn the_largest_partition_reads_back_and_a_larger_one_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("large-00-00.mrimg");
    write_large(28 << 40, &out).unwrap();
    assert_eq!(MrImage::open(&out).unwrap().parts[0].len, 28 << 40);
    std::fs::remove_file(&out).unwrap();
    for len in [(28 << 40) + MIB, 40 << 40, 64 << 40] {
        let e = write_large(len, &out).unwrap_err().to_string();
        assert!(e.contains(".cimg"), "{e}");
        assert!(!out.exists(), "refused before the file is made");
    }
}

#[test]
fn a_block_outside_the_file_is_found_on_opening() {
    let d = disk();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("t-00-00.mrimg");
    let opts = MrWriteOptions {
        compression: 1,
        image_id: [1; 8],
        unix_time: 1_797_216_575,
        name: "t".into(),
        uuid: "975eaa8b-b58a-4b1e-a99b-3c7b6c893671".into(),
        recorded_path: out.to_string_lossy().to_string(),
        threads: 2,
        damage: None,
        cancel: None,
    };
    write_mrimg(&mut MemSource(d.bytes.clone()), &d.extents, &mrdisk(d.bytes.len() as u64), &d.parts, &out, &opts, &mut |_, _| {}).unwrap();
    let img = MrImage::open(&out).unwrap();
    // The 21st stored block of the first partition: not read while opening.
    let r = img.parts[0].records.iter().filter(|r| r.clen != 0).nth(20).unwrap();
    let sys = img.parts[2].records.iter().find(|r| r.clen != 0).map(|r| r.off).unwrap();
    assert!(sys > 0);
    let mut b = std::fs::read(&out).unwrap();
    let key = [&r.off.to_le_bytes()[..], &r.md5].concat();
    let at = b.windows(24).rposition(|w| w == key).unwrap();
    let n = b.len();
    let meta = u64::from_le_bytes(b[n - 48..n - 40].try_into().unwrap()) as usize - 512;
    for off in [u64::MAX - 10, n as u64] {
        b[at..at + 8].copy_from_slice(&off.to_le_bytes());
        let h = imgcore::mrimg::md5(&b[meta + 512..n - 16]);
        b[n - 16..].copy_from_slice(&h);
        std::fs::write(&out, &b).unwrap();
        let e = MrImage::open(&out).map(|_| ()).unwrap_err().to_string();
        assert!(e.contains("block outside the data area"), "{e}");
    }
}
