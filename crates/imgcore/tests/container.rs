use imgcore::format::{Extent, ExtentKind, Header, HEADER_LEN};
use imgcore::*;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const MIB: usize = 1 << 20;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn fill(&mut self, buf: &mut [u8]) {
        for c in buf.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = vec![0u8; n];
        self.fill(&mut v);
        v
    }
}

fn small_opts() -> CreateOptions {
    CreateOptions {
        compression: Compression::fast(),
        pack_bytes: 256 * 1024,
        cdc_min: 2048,
        cdc_avg: 8192,
        cdc_max: 32768,
        threads: 3,
        ..CreateOptions::default()
    }
}

fn ext(offset: usize, len: usize, kind: ExtentKind) -> Extent {
    Extent::new(offset as u64, len as u64, kind)
}

fn make(disk: &[u8], extents: Vec<Extent>, path: &Path, opts: &CreateOptions) -> CreateSummary {
    create_image(
        Box::new(MemSource(disk.to_vec())),
        extents,
        path,
        opts,
        &mut |_, _| {},
    )
    .expect("create")
}

fn restore_into(img: &Path, size: usize, fill: u8, zero_unalloc: bool) -> Vec<u8> {
    let dir = img.parent().unwrap();
    let target = dir.join("target.bin");
    fs::write(&target, vec![fill; size]).unwrap();
    let image = Image::open(img).unwrap();
    let mut sink = FileSink::open_existing(&target).unwrap();
    image
        .restore(
            &mut sink,
            &RestoreOptions {
                zero_unallocated: zero_unalloc,
                ..Default::default()
            },
            &mut |_, _| {},
        )
        .expect("restore");
    fs::read(&target).unwrap()
}

/// Mixed disk: random data, a long zero run, an unallocated hole with garbage, a far repeat.
fn mixed_disk() -> (Vec<u8>, Vec<Extent>) {
    let mut r = Rng(0x9E3779B97F4A7C15);
    let a = r.bytes(4 * MIB);
    let mut d = Vec::new();
    d.extend_from_slice(&a); // 0..4M random
    d.extend_from_slice(&vec![0u8; 2 * MIB]); // 4..6M zeros (inside a Data extent)
    d.extend_from_slice(&vec![0xEE; 2 * MIB]); // 6..8M unallocated garbage
    d.extend_from_slice(&a); // 8..12M repeat of A
    d.extend_from_slice(&r.bytes(4 * MIB)); // 12..16M random
    let extents = vec![
        ext(0, 6 * MIB, ExtentKind::Data),
        ext(6 * MIB, 2 * MIB, ExtentKind::Unallocated),
        ext(8 * MIB, 8 * MIB, ExtentKind::Data),
    ];
    (d, extents)
}

#[test]
fn roundtrip_with_zero_runs_unallocated_and_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.cimg");
    let (disk, extents) = mixed_disk();
    let s = make(&disk, extents, &img, &small_opts());

    assert_eq!(s.disk_size, 16 * MIB as u64);
    assert_eq!(s.zero_bytes, 2 * MIB as u64, "the zero run inside Data becomes Zero");
    assert_eq!(s.unallocated_bytes, 2 * MIB as u64);
    assert_eq!(s.data_bytes, 12 * MIB as u64);
    assert!(s.ref_count > s.unique_chunks, "repeat of A must dedup");
    assert!(s.packs > 4, "small packs should give several packs, got {}", s.packs);
    assert!(s.unique_bytes < 9 * MIB as u64, "unique {} too large", s.unique_bytes);
    assert!(s.file_bytes < s.disk_size);

    let image = Image::open(&img).unwrap();
    let mut noop = |_: u64, _: u64| {};
    image.verify(VerifyLevel::Structural, false, &mut noop).unwrap();
    let rep = image.verify(VerifyLevel::Full, false, &mut noop).unwrap();
    assert_eq!(rep.chunks_hashed, s.unique_chunks);

    // Unallocated stays untouched (0xAA), everything else matches the source.
    let out = restore_into(&img, disk.len(), 0xAA, false);
    assert_eq!(&out[..6 * MIB], &disk[..6 * MIB]);
    assert!(out[6 * MIB..8 * MIB].iter().all(|&b| b == 0xAA), "Unallocated must be untouched");
    assert_eq!(&out[8 * MIB..], &disk[8 * MIB..]);

    // Zero-fill option.
    let out = restore_into(&img, disk.len(), 0xAA, true);
    assert!(out[6 * MIB..8 * MIB].iter().all(|&b| b == 0));
    assert_eq!(&out[8 * MIB..], &disk[8 * MIB..]);
}

#[test]
fn chunks_straddling_data_and_unallocated_boundaries_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("s.cimg");
    let mut r = Rng(12345);
    let disk = r.bytes(4 * MIB);
    // Odd, unaligned boundaries so chunk edges never line up with extents.
    let extents = vec![
        ext(0, 1_000_003, ExtentKind::Data),
        ext(1_000_003, 999_998, ExtentKind::Unallocated),
        ext(2_000_001, 1_499_999, ExtentKind::Data),
        ext(3_500_000, disk.len() - 3_500_000, ExtentKind::Unallocated),
    ];
    make(&disk, extents, &img, &small_opts());
    let out = restore_into(&img, disk.len(), 0x55, false);
    assert_eq!(&out[..1_000_003], &disk[..1_000_003]);
    assert!(out[1_000_003..2_000_001].iter().all(|&b| b == 0x55));
    assert_eq!(&out[2_000_001..3_500_000], &disk[2_000_001..3_500_000]);
    assert!(out[3_500_000..].iter().all(|&b| b == 0x55));
}

#[test]
fn chunk_repeated_far_away_references_an_early_pack() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("d.cimg");
    let mut r = Rng(777);
    let a = r.bytes(MIB);
    let b = r.bytes(8 * MIB);
    let mut disk = a.clone();
    disk.extend_from_slice(&b);
    disk.extend_from_slice(&a); // same bytes 9 MiB later, many packs apart
    let mut o = small_opts();
    o.pack_bytes = 512 * 1024;
    let s = make(&disk, vec![ext(0, disk.len(), ExtentKind::Data)], &img, &o);
    assert!(s.packs >= 15, "expected many packs, got {}", s.packs);
    assert!(
        s.unique_bytes < (disk.len() - MIB / 2) as u64,
        "the repeated MiB should mostly dedup (unique {})",
        s.unique_bytes
    );
    let out = restore_into(&img, disk.len(), 0, false);
    assert_eq!(out, disk);
}

#[test]
fn compresses_repetitive_data_well() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("c.cimg");
    let mut r = Rng(5);
    let unit = r.bytes(300_000);
    let mut disk = Vec::new();
    for _ in 0..20 {
        disk.extend_from_slice(&unit);
        disk.extend_from_slice(&r.bytes(50_000)); // new junk between repeats
    }
    let s = make(&disk, vec![ext(0, disk.len(), ExtentKind::Data)], &img, &small_opts());
    assert!(
        (s.file_bytes as f64) < disk.len() as f64 * 0.4,
        "file {} vs disk {}",
        s.file_bytes,
        disk.len()
    );
}

fn flip_byte(path: &Path, offset: u64) {
    let mut f = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0x01;
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(&b).unwrap();
}

#[test]
fn one_flipped_byte_inside_a_pack_is_caught_at_both_levels() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("x.cimg");
    let (disk, extents) = mixed_disk();
    make(&disk, extents, &img, &small_opts());
    let len = fs::metadata(&img).unwrap().len();
    // Early in the pack area: well past the 4 KiB header and the META record.
    flip_byte(&img, (HEADER_LEN as u64 + len / 4).min(len - 5000));

    let image = Image::open(&img).expect("header and footer are still fine");
    let mut noop = |_: u64, _: u64| {};
    assert!(matches!(
        image.verify(VerifyLevel::Structural, false, &mut noop),
        Err(Error::Corrupt(_))
    ));
    assert!(matches!(
        image.verify(VerifyLevel::Full, false, &mut noop),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn corrupt_footer_or_header_is_refused_at_quick_level() {
    let dir = tempfile::tempdir().unwrap();
    let (disk, extents) = mixed_disk();

    let img = dir.path().join("f.cimg");
    make(&disk, extents.clone(), &img, &small_opts());
    let len = fs::metadata(&img).unwrap().len();
    flip_byte(&img, len - 30); // inside the footer payload (file_hash area)
    assert!(Image::open(&img).is_err());

    let img2 = dir.path().join("h.cimg");
    make(&disk, extents, &img2, &small_opts());
    flip_byte(&img2, 20); // inside the header (uuid)
    assert!(matches!(Image::open(&img2), Err(Error::Corrupt(_))));
}

#[test]
fn truncated_file_is_refused_but_salvage_reports_the_valid_packs() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("t.cimg");
    let (disk, extents) = mixed_disk();
    let s = make(&disk, extents, &img, &small_opts());
    let full = fs::read(&img).unwrap();

    // Cut in the middle of the pack area.
    let cut = full.len() / 2;
    let part = dir.path().join("part.cimg");
    fs::write(&part, &full[..cut]).unwrap();

    assert!(Image::open(&part).is_err(), "no footer, must be refused");
    let rep = salvage(&part).unwrap();
    assert!(!rep.footer_found);
    assert!(!rep.damage.is_empty());
    assert!(!rep.packs.is_empty() && (rep.packs.len() as u32) < s.packs);
    assert!(rep.valid_end > HEADER_LEN as u64 && rep.valid_end <= cut as u64);
    // Pack ids are consecutive from 0 and chunk ids continue across packs.
    let mut next_chunk = 0u64;
    for (i, p) in rep.packs.iter().enumerate() {
        assert_eq!(p.pack_id as usize, i);
        assert_eq!(p.first_chunk_id, next_chunk);
        next_chunk += p.chunk_count as u64;
    }
    assert_eq!(rep.unique_chunks, next_chunk);

    // The intact file salvages completely, footer included.
    let whole = salvage(&img).unwrap();
    assert!(whole.footer_found && whole.damage.is_empty());
    assert_eq!(whole.packs.len() as u32, s.packs);
}

#[test]
fn newer_major_version_is_refused() {
    let h = Header {
        uuid: [1; 16],
        created_unix: 0,
        sector_size: 512,
        disk_size: 1,
        hash_algo: 1,
        codec: 1,
        cdc_min: 1,
        cdc_avg: 2,
        cdc_max: 3,
        pack_kib: 4,
        features: 0,
        tool: "t".into(),
    };
    let mut b = h.encode();
    assert!(Header::decode(&b).is_ok());
    b[8] = 2; // major 2
    let crc = crc32fast::hash(&b[..HEADER_LEN - 4]);
    b[HEADER_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
    assert!(matches!(Header::decode(&b), Err(Error::Unsupported(_))));
    // Unknown must-understand feature bit.
    let mut b = h.encode();
    b[72] = 1;
    let crc = crc32fast::hash(&b[..HEADER_LEN - 4]);
    b[HEADER_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
    assert!(matches!(Header::decode(&b), Err(Error::Unsupported(_))));
}

#[test]
fn bad_extent_lists_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("e.cimg");
    let disk = vec![1u8; 100_000];
    let gap = vec![ext(0, 40_000, ExtentKind::Data), ext(50_000, 50_000, ExtentKind::Data)];
    let r = create_image(
        Box::new(MemSource(disk.clone())),
        gap,
        &img,
        &small_opts(),
        &mut |_, _| {},
    );
    assert!(matches!(r, Err(Error::Invalid(_))));
    let short = vec![ext(0, 99_999, ExtentKind::Data)];
    let r = create_image(Box::new(MemSource(disk)), short, &img, &small_opts(), &mut |_, _| {});
    assert!(matches!(r, Err(Error::Invalid(_))));
}

#[test]
fn uncached_verify_reads_the_file_without_the_os_cache() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("u.cimg");
    let (disk, extents) = mixed_disk();
    make(&disk, extents, &img, &small_opts());
    let image = Image::open(&img).unwrap();
    let mut noop = |_: u64, _: u64| {};
    image
        .verify(VerifyLevel::Full, true, &mut noop)
        .expect("uncached full verify");
}

#[test]
fn progress_counts_zero_runs() {
    let dir = tempfile::tempdir().unwrap();
    let mut disk = Rng(5).bytes(MIB);
    disk.resize(8 * MIB, 0);
    let mut last = (0, 0);
    let ext = vec![ext(0, 8 * MIB, ExtentKind::Data)];
    create_image(Box::new(MemSource(disk)), ext, &dir.path().join("p.cimg"), &small_opts(), &mut |d, t| last = (d, t)).unwrap();
    assert_eq!(last, (8 * MIB as u64, 8 * MIB as u64));
}

#[test]
fn all_zero_and_tiny_disks_work() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("z.cimg");
    let disk = vec![0u8; 3 * MIB];
    let s = make(&disk, vec![ext(0, disk.len(), ExtentKind::Data)], &img, &small_opts());
    assert_eq!(s.data_bytes, 0);
    assert_eq!(s.zero_bytes, disk.len() as u64);
    assert_eq!(s.unique_chunks, 0);
    let out = restore_into(&img, disk.len(), 0xFF, false);
    assert!(out.iter().all(|&b| b == 0));

    let img2 = dir.path().join("tiny.cimg");
    let disk = b"hello cimg, a 37-byte disk image......".to_vec();
    make(&disk, vec![ext(0, disk.len(), ExtentKind::Data)], &img2, &small_opts());
    assert_eq!(restore_into(&img2, disk.len(), 0, false), disk);
}

#[test]
fn read_disk_range_matches_source() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.cimg");
    let (disk, extents) = mixed_disk();
    make(&disk, extents, &img, &small_opts());
    let image = Image::open(&img).unwrap();
    let mut r = Rng(5);
    let mut ranges = vec![(0usize, 4096usize), (16 * MIB - 512, 512), (4 * MIB - 100, 300), (0, 16 * MIB)];
    for _ in 0..40 {
        let off = (r.next() % (16 * MIB as u64)) as usize;
        let len = 1 + (r.next() % (300 * 1024)) as usize;
        ranges.push((off, len.min(16 * MIB - off)));
    }
    for (off, len) in ranges {
        let got = image.read_disk_range(off as u64, len).unwrap();
        let mut want = disk[off..off + len].to_vec();
        // Unallocated 6..8M reads as zeros.
        for (i, b) in want.iter_mut().enumerate() {
            let at = off + i;
            if (6 * MIB..8 * MIB).contains(&at) {
                *b = 0;
            }
        }
        assert!(got == want, "range {off}+{len} differs");
    }
    assert!(image.read_disk_range(16 * MIB as u64 - 1, 2).is_err());
}

/// A source that fails partway (cancel, unreadable sector) must make create_image return an
/// error promptly, not hang its worker threads.
#[test]
fn failing_source_returns_an_error_instead_of_hanging() {
    struct Failing(Vec<u8>, usize);
    impl BlockSource for Failing {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            if offset as usize + buf.len() > self.1 {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"));
            }
            buf.copy_from_slice(&self.0[offset as usize..offset as usize + buf.len()]);
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("f.cimg");
    let mut r = Rng(3);
    let disk = r.bytes(32 * MIB);
    let (tx, rx) = std::sync::mpsc::channel();
    let p = img.clone();
    std::thread::spawn(move || {
        let res = create_image(
            Box::new(Failing(disk, 20 * MIB)),
            vec![ext(0, 32 * MIB, ExtentKind::Data)],
            &p,
            &small_opts(),
            &mut |_, _| {},
        );
        let _ = tx.send(res.is_err());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(20)) {
        Ok(is_err) => assert!(is_err, "must report the read error"),
        Err(_) => panic!("create_image hung after a source read error"),
    }
}

#[test]
fn cancel_flag_stops_create_image() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("c.cimg");
    let mut r = Rng(9);
    let disk = r.bytes(64 * MIB);
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let opts = CreateOptions { cancel: Some(cancel.clone()), ..small_opts() };
    let c2 = cancel.clone();
    let res = create_image(
        Box::new(MemSource(disk)),
        vec![ext(0, 64 * MIB, ExtentKind::Data)],
        &img,
        &opts,
        &mut |done, _| {
            if done > 8 * MIB as u64 {
                c2.store(true, Ordering::Relaxed);
            }
        },
    );
    let e = res.expect_err("cancel must fail the backup");
    assert!(e.to_string().contains("cancelled"), "{e}");
    assert!(Image::open(&img).is_err(), "a cancelled image must not look finished");
}

/// Restore is pipelined (reader thread, decode workers, ordered writes): a damaged pack in the
/// middle and a sink failing part way must both end in an error, never a hang.
#[test]
fn pipelined_restore_stops_cleanly_on_damage_and_on_sink_errors() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("p.cimg");
    let mut r = Rng(4242);
    let disk = r.bytes(12 * MIB);
    let mut o = small_opts();
    o.pack_bytes = 256 * 1024;
    let s = make(&disk, vec![ext(0, disk.len(), ExtentKind::Data)], &img, &o);
    assert!(s.packs >= 30, "want many packs, got {}", s.packs);

    // Sink that fails after a few writes.
    struct Failing(usize);
    impl BlockSink for Failing {
        fn write_at(&mut self, _: u64, _: &[u8]) -> std::io::Result<()> {
            if self.0 == 0 {
                return Err(std::io::Error::other("disk unplugged"));
            }
            self.0 -= 1;
            Ok(())
        }
    }
    let image = Image::open(&img).unwrap();
    let e = image.restore(&mut Failing(20), &RestoreOptions::default(), &mut |_, _| {});
    assert!(matches!(e, Err(Error::Io(_))), "got {e:?}");

    // Same image, then a byte flipped in the middle of the pack area.
    let out = restore_into(&img, disk.len(), 0, false);
    assert_eq!(out, disk);
    let len = fs::metadata(&img).unwrap().len();
    flip_byte(&img, len / 2);
    let image = Image::open(&img).unwrap();
    let mut sink = FileSink::open_existing(&dir.path().join("target.bin")).unwrap();
    let e = image.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {});
    assert!(e.is_err(), "a damaged pack must fail the restore");
}

/// Slightly different versions of the same data, far apart: with grouping they share packs, the
/// image is smaller, and it restores to the same disk.
#[test]
fn similar_data_far_apart_is_stored_together() {
    let mut r = Rng(77);
    let versions = r.bytes(300 * 1024);
    let mut d = Vec::new();
    for i in 0..12usize {
        let mut v = versions.clone();
        for k in 0..60 {
            v[(i * 7001 + k * 4999) % (300 * 1024)] ^= 0x5A;
        }
        d.extend(v);
        d.extend(r.bytes(724 * 1024));
    }
    d.extend_from_within(..2 * MIB); // exact repeats refer to chunks that were moved
    let e = vec![ext(0, d.len(), ExtentKind::Data)];
    let dir = tempfile::tempdir().unwrap();
    let mut size = Vec::new();
    for group_bytes in [0, 6 * MIB, 256 * MIB] {
        let p = dir.path().join(format!("g{group_bytes}.cimg"));
        let o = CreateOptions { group_bytes, pack_bytes: MIB, ..small_opts() };
        size.push(make(&d, e.clone(), &p, &o).file_bytes);
        let img = Image::open(&p).unwrap();
        img.verify(VerifyLevel::Full, false, &mut |_, _| {}).unwrap();
        assert!(restore_into(&p, d.len(), 0xCC, false) == d);
        // Random access uses the same numbers.
        let mut rd = ImageReader::new(&img, 4 * MIB).unwrap();
        for at in [0, 5 * MIB + 12345, 12 * MIB + 77] {
            let mut b = vec![0u8; 100_000];
            rd.read(at as u64, &mut b).unwrap();
            assert!(b == d[at..at + 100_000]);
        }
    }
    assert!(size[1] + 700 * 1024 < size[0] && size[2] + 1500 * 1024 < size[0], "{size:?}");
}

/// Data that hardly compresses goes into packs of its own, at level 1; the image is as good.
#[test]
fn dense_data_is_kept_apart() {
    let mut r = Rng(5);
    let mut d = Vec::new();
    for i in 0..24u8 {
        d.extend(r.bytes(300 * 1024));
        d.extend(r.bytes(300 * 1024).iter().map(|b| b % 7 + i));
    }
    let e = vec![ext(0, d.len(), ExtentKind::Data)];
    let dir = tempfile::tempdir().unwrap();
    let mut size = Vec::new();
    for (split_dense, group_bytes) in [(false, 256 * MIB), (true, 256 * MIB), (true, 0)] {
        let p = dir.path().join(format!("d{split_dense}{group_bytes}.cimg"));
        let compression = Compression { level: 13, ..Compression::fast() };
        let o = CreateOptions { compression, split_dense, group_bytes, pack_bytes: MIB, ..small_opts() };
        size.push(make(&d, e.clone(), &p, &o).file_bytes);
        let img = Image::open(&p).unwrap();
        img.verify(VerifyLevel::Full, false, &mut |_, _| {}).unwrap();
        assert!(restore_into(&p, d.len(), 0xCC, false) == d);
        let mut rd = ImageReader::new(&img, 4 * MIB).unwrap();
        let mut b = vec![0u8; 700_000];
        rd.read(5 * MIB as u64 + 77, &mut b).unwrap();
        assert!(b == d[5 * MIB + 77..5 * MIB + 77 + 700_000]);
    }
    assert!(size[1] <= size[0] + size[0] / 100 && size[2] <= size[0] + size[0] / 100, "{size:?}");
}
