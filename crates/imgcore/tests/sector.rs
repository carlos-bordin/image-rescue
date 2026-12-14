use imgcore::format::{Extent, ExtentKind};
use imgcore::*;
use std::io;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// In-memory device that panics on any unaligned access.
struct StrictDev {
    data: Vec<u8>,
    s: usize,
    reads: u64,
    writes: u64,
    flushed: bool,
}

impl StrictDev {
    fn new(data: Vec<u8>, s: usize) -> StrictDev {
        assert_eq!(data.len() % s, 0);
        StrictDev { data, s, reads: 0, writes: 0, flushed: false }
    }
    fn check(&self, off: u64, len: usize, ptr: *const u8) {
        assert_eq!(off % self.s as u64, 0, "unaligned offset {off}");
        assert_eq!(len % self.s, 0, "unaligned length {len}");
        assert!(len > 0, "empty I/O");
        assert_eq!(ptr as usize % 4096, 0, "unaligned memory");
        assert!(off as usize + len <= self.data.len(), "I/O past end");
    }
}

impl SectorDevice for StrictDev {
    fn sector_size(&self) -> usize {
        self.s
    }
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_sectors(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.check(off, buf.len(), buf.as_ptr());
        buf.copy_from_slice(&self.data[off as usize..off as usize + buf.len()]);
        self.reads += 1;
        Ok(())
    }
    fn write_sectors(&mut self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.check(off, buf.len(), buf.as_ptr());
        self.data[off as usize..off as usize + buf.len()].copy_from_slice(buf);
        self.writes += 1;
        Ok(())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.flushed = true;
        Ok(())
    }
}

fn random_writes(seed: u64, sector: usize, size: usize, buf_bytes: usize, n: usize) {
    let mut rng = Rng(seed);
    let init = rng.bytes(size);
    let mut reference = init.clone();
    let mut sink = AlignedSink::new(StrictDev::new(init, sector), buf_bytes);
    let mut cursor = 0usize;
    for _ in 0..n {
        // Mostly contiguous runs (like restore), sometimes jumps (dedup refs, new extents).
        let off = if rng.below(4) == 0 { rng.below(size as u64) as usize } else { cursor };
        let max = (size - off).min(match rng.below(3) {
            0 => 7,
            1 => 3 * sector + 5,
            _ => 5 * buf_bytes,
        });
        if max == 0 {
            cursor = 0;
            continue;
        }
        let len = 1 + rng.below(max as u64) as usize;
        let data = rng.bytes(len);
        sink.write_at(off as u64, &data).unwrap();
        reference[off..off + len].copy_from_slice(&data);
        cursor = off + len;
    }
    sink.finish().unwrap();
    let dev = sink.into_device();
    assert!(dev.flushed);
    assert!(dev.data == reference, "seed {seed} sector {sector} buf {buf_bytes}: content differs");
}

#[test]
fn random_unaligned_writes_512() {
    for seed in 1..40 {
        random_writes(seed, 512, 64 * 1024, 2048, 300);
    }
}

#[test]
fn random_unaligned_writes_4k_one_sector_buffer() {
    for seed in 100..130 {
        random_writes(seed, 4096, 128 * 1024, 4096, 200);
    }
}

#[test]
fn random_unaligned_writes_large_buffer() {
    for seed in 200..210 {
        random_writes(seed, 512, 1 << 20, 64 * 1024, 500);
    }
}

#[test]
fn write_past_end_is_refused() {
    let mut sink = AlignedSink::new(StrictDev::new(vec![0; 4096], 512), 1024);
    assert!(sink.write_at(4000, &[1u8; 97]).is_err());
    sink.write_at(4000, &[1u8; 96]).unwrap();
    sink.finish().unwrap();
}

#[test]
fn aligned_contiguous_run_needs_no_reads() {
    let mut sink = AlignedSink::new(StrictDev::new(vec![0; 1 << 20], 512), 8192);
    let data = vec![7u8; 1000];
    let mut off = 0u64;
    while off + 1000 <= 512 * 1000 {
        sink.write_at(off, &data).unwrap();
        off += 1000;
    }
    sink.finish().unwrap();
    assert_eq!(sink.device().reads, 0);
}

/// Restore through AlignedSink must equal restore through FileSink, with dedup refs
/// and chunks straddling extents (byte-granular placements).
#[test]
fn restore_through_aligned_sink_matches_file_sink() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(77);
    let size = 4 << 20;
    let mut disk = rng.bytes(size);
    // Repeat a 300 KiB block twice later: dedup refs out of pack order.
    let block = disk[100_000..400_000].to_vec();
    disk[2_000_000..2_300_000].copy_from_slice(&block);
    disk[3_500_000..3_800_000].copy_from_slice(&block);
    let extents = vec![
        Extent::new(0, 1_048_576, ExtentKind::Data),
        Extent::new(1_048_576, 262_144, ExtentKind::Zero),
        Extent::new(1_310_720, 512_000, ExtentKind::Unallocated),
        Extent::new(1_822_720, (size - 1_822_720) as u64, ExtentKind::Data),
    ];
    let img_path = dir.path().join("a.cimg");
    let opts = CreateOptions {
        compression: Compression::fast(),
        pack_bytes: 256 * 1024,
        cdc_min: 2048,
        cdc_avg: 8192,
        cdc_max: 32768,
        threads: 3,
        ..CreateOptions::default()
    };
    create_image(Box::new(MemSource(disk.clone())), extents, &img_path, &opts, &mut |_, _| {}).unwrap();
    let img = Image::open(&img_path).unwrap();
    assert!(img.footer.unique_chunks < img.stream_refs().unwrap().len() as u64, "no dedup refs");

    let file_target = dir.path().join("t.bin");
    let mut fs_sink = FileSink::create(&file_target, size as u64).unwrap();
    img.restore(&mut fs_sink, &RestoreOptions::default(), &mut |_, _| {}).unwrap();
    let expect = std::fs::read(&file_target).unwrap();

    for (s, buf) in [(512usize, 1 << 20), (4096, 8192)] {
        let mut sink = AlignedSink::new(StrictDev::new(vec![0; size], s), buf);
        img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {}).unwrap();
        let mut dev = sink.into_device();
        assert!(dev.data == expect, "sector {s}: differs from FileSink restore");
        // Read-back: replaying the restore into a CompareSink must find every written byte
        // (each target byte is written once, so the replay matches) ...
        let mut c = CompareSink::new(dev, buf);
        img.restore(&mut c, &RestoreOptions::default(), &mut |_, _| {}).unwrap();
        let written = (size - 512_000) as u64; // Data + Zero extents; Unallocated is skipped
        assert_eq!(c.compared(), written, "sector {s}: read-back did not cover every written byte");
        // ... and a damaged byte inside a deduplicated chunk.
        dev = c.into_device();
        dev.data[3_600_000] ^= 1;
        let mut c = CompareSink::new(dev, buf);
        let e = img.restore(&mut c, &RestoreOptions::default(), &mut |_, _| {}).expect_err("damage must be found");
        assert!(e.to_string().contains("offset 3600000:"), "sector {s}: {e}");
    }
}

/// Disjoint random pieces covering `[0, size)`, in random order (like restore placements).
fn pieces(rng: &mut Rng, size: usize, max: usize) -> Vec<(u64, Vec<u8>)> {
    let mut v = Vec::new();
    let mut at = 0;
    while at < size {
        let len = (1 + rng.below(max as u64) as usize).min(size - at);
        v.push((at as u64, rng.bytes(len)));
        at += len;
    }
    for i in (1..v.len()).rev() {
        let j = rng.below(i as u64 + 1) as usize;
        if rng.below(3) == 0 {
            v.swap(i, j);
        }
    }
    v
}

#[test]
fn compare_sink_accepts_written_data_and_finds_a_flipped_byte() {
    for (seed, s) in [(1u64, 512usize), (2, 4096), (3, 512)] {
        let mut rng = Rng(seed * 7919);
        let size = 256 * 1024;
        let ps = pieces(&mut rng, size, 5000);
        let mut w = AlignedSink::new(StrictDev::new(rng.bytes(size), s), 16 * 1024);
        for (o, d) in &ps {
            w.write_at(*o, d).unwrap();
        }
        w.finish().unwrap();
        let mut dev = w.into_device();

        let mut c = CompareSink::new(dev, 16 * 1024);
        for (o, d) in ps.iter().rev() {
            c.write_at(*o, d).unwrap();
        }
        c.finish().unwrap();
        assert_eq!(c.compared(), size as u64);
        dev = c.into_device();

        let bad = rng.below(size as u64) as usize;
        dev.data[bad] ^= 0x40;
        let mut c = CompareSink::new(dev, 16 * 1024);
        let mut r = Ok(());
        for (o, d) in &ps {
            r = c.write_at(*o, d);
            if r.is_err() {
                break;
            }
        }
        let r = r.and_then(|_| c.finish());
        let e = r.expect_err("a flipped byte must be found").to_string();
        assert!(e.contains(&format!("offset {bad}:")), "seed {seed}: {e}");
    }
}

#[test]
fn readback_through_remap_compares_overrides_not_replaced_bytes() {
    use imgcore::layout::{LayoutPlan, Region, RemapSink};
    let mut rng = Rng(42);
    let size = 64 * 1024;
    let plan = LayoutPlan {
        target_size: size as u64,
        regions: vec![Region { src: 0, len: size as u64, dst: 0 }],
        overrides: vec![(0, vec![0xAA; 512]), (8192, vec![0x55; 1024])],
        target_parts: Vec::new(),
        notes: Vec::new(),
        mbr_moves: None,
    };
    let ps = pieces(&mut rng, size, 3000);
    let mut a = AlignedSink::new(StrictDev::new(vec![0; size], 512), 4096);
    {
        let mut w = RemapSink::new(&mut a, &plan);
        for (o, d) in &ps {
            w.write_at(*o, d).unwrap();
        }
        w.finish().unwrap();
    }
    let dev = a.into_device();
    assert_eq!(dev.data[0], 0xAA);
    // Plain remap replays the replaced source bytes too: must mismatch at the override.
    let mut c = CompareSink::new(dev, 4096);
    let plain = {
        let mut w = RemapSink::new(&mut c, &plan);
        ps.iter().try_for_each(|(o, d)| w.write_at(*o, d)).and_then(|_| w.finish())
    };
    assert!(plain.is_err());
    let dev = c.into_device();
    let mut c = CompareSink::new(dev, 4096);
    {
        let mut w = RemapSink::readback(&mut c, &plan);
        for (o, d) in &ps {
            w.write_at(*o, d).unwrap();
        }
        w.finish().unwrap();
    }
    assert_eq!(c.compared(), size as u64);
}

/// StrictDev plus write accounting and an unreadable range.
struct DeltaTestDev {
    inner: StrictDev,
    written: Vec<(u64, usize)>,
    bad: Option<(u64, u64)>,
}

impl SectorDevice for DeltaTestDev {
    fn sector_size(&self) -> usize {
        self.inner.s
    }
    fn size(&self) -> u64 {
        self.inner.data.len() as u64
    }
    fn read_sectors(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if let Some((a, b)) = self.bad {
            if off < b && off + buf.len() as u64 > a {
                return Err(io::Error::other("bad sector"));
            }
        }
        self.inner.read_sectors(off, buf)
    }
    fn write_sectors(&mut self, off: u64, buf: &[u8]) -> io::Result<()> {
        self.written.push((off, buf.len()));
        self.inner.write_sectors(off, buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Writes `new` over a device holding `old` through AlignedSink + DeltaDevice in uneven
/// pieces; returns the device. The content must equal `new`.
fn delta_run(old: Vec<u8>, new: &[u8], sector: usize, bad: Option<(u64, u64)>, seed: u64) -> DeltaDevice<DeltaTestDev> {
    let dev = DeltaTestDev { inner: StrictDev::new(old, sector), written: Vec::new(), bad };
    let mut sink = AlignedSink::new(DeltaDevice::new(dev, true), 1 << 20);
    let mut rng = Rng(seed);
    let mut off = 0usize;
    while off < new.len() {
        let k = (1 + rng.below(300_000) as usize).min(new.len() - off);
        sink.write_at(off as u64, &new[off..off + k]).unwrap();
        off += k;
    }
    sink.finish().unwrap();
    let d = sink.into_device();
    assert!(d.inner().inner.data == new, "content differs from a plain write");
    d
}

#[test]
fn delta_identical_writes_nothing() {
    let data = Rng(5).bytes(4 << 20);
    let d = delta_run(data.clone(), &data, 512, None, 1);
    assert_eq!(d.written, 0);
    assert_eq!(d.compared, 4 << 20);
    assert!(d.inner().written.is_empty());
}

#[test]
fn delta_writes_only_changed_granules() {
    let old = Rng(6).bytes(4 << 20);
    let mut new = old.clone();
    // One byte in granule 3, a range across granules 20-21, the last byte.
    new[3 * DELTA_GRANULE + 100] ^= 1;
    for b in &mut new[21 * DELTA_GRANULE - 10..21 * DELTA_GRANULE + 10] {
        *b ^= 0xFF;
    }
    let last = new.len() - 1;
    new[last] ^= 1;
    for sector in [512, 4096] {
        let d = delta_run(old.clone(), &new, sector, None, 2);
        // At most 4 granules per changed spot (a spot can straddle AlignedSink buffer
        // boundaries, which split granules); far below the 64 granules of the disk.
        assert!(d.written <= 8 * DELTA_GRANULE as u64, "wrote {} bytes", d.written);
        assert!(d.written >= 3 * 512);
        for (off, len) in &d.inner().written {
            assert!(*len <= 2 * DELTA_GRANULE, "write of {len} at {off}");
        }
    }
}

#[test]
fn delta_unreadable_range_is_written() {
    let old = Rng(7).bytes(2 << 20);
    let new = old.clone();
    let bad = (5 * DELTA_GRANULE as u64 + 512, 5 * DELTA_GRANULE as u64 + 1024);
    let d = delta_run(old, &new, 512, Some(bad), 3);
    // Only the granule holding the bad sector is written (content was identical).
    assert!(d.written > 0 && d.written <= 2 * DELTA_GRANULE as u64, "wrote {}", d.written);
    assert!(d.inner().written.iter().all(|(o, l)| *o < bad.1 && o + *l as u64 > bad.0));
}

#[test]
fn delta_disabled_passes_through() {
    let old = Rng(8).bytes(1 << 20);
    let dev = DeltaTestDev { inner: StrictDev::new(old.clone(), 512), written: Vec::new(), bad: None };
    let mut sink = AlignedSink::new(DeltaDevice::new(dev, false), 1 << 20);
    sink.write_at(0, &old).unwrap();
    sink.finish().unwrap();
    let d = sink.into_device();
    assert_eq!(d.compared, 0);
    assert_eq!(d.inner().written.iter().map(|w| w.1).sum::<usize>(), 1 << 20);
}

#[test]
fn delta_random_partial_writes_match_plain() {
    for seed in 300..320 {
        let mut rng = Rng(seed);
        let old = rng.bytes(1 << 20);
        let mut new = old.clone();
        for _ in 0..rng.below(20) {
            let a = rng.below(new.len() as u64) as usize;
            let k = (1 + rng.below(5000) as usize).min(new.len() - a);
            let fresh = rng.bytes(k);
            new[a..a + k].copy_from_slice(&fresh);
        }
        delta_run(old, &new, if seed % 2 == 0 { 512 } else { 4096 }, None, seed);
    }
}

#[test]
fn delta_stops_when_most_differs() {
    let old = Rng(9).bytes(4 << 20);
    let new = Rng(10).bytes(4 << 20);
    let dev = DeltaTestDev { inner: StrictDev::new(old, 512), written: Vec::new(), bad: None };
    let mut sink = AlignedSink::new(DeltaDevice::new(dev, true).give_up_after(1 << 20), 256 << 10);
    sink.write_at(0, &new).unwrap();
    sink.finish().unwrap();
    let d = sink.into_device();
    assert!(d.stopped);
    assert!(d.compared >= 1 << 20 && d.compared < 2 << 20, "compared {}", d.compared);
    assert!(d.inner().inner.data == new);
}

#[test]
fn delta_keeps_going_when_little_differs() {
    let old = Rng(11).bytes(4 << 20);
    let mut new = old.clone();
    for b in &mut new[..300 << 10] {
        *b ^= 1;
    }
    let dev = DeltaTestDev { inner: StrictDev::new(old, 512), written: Vec::new(), bad: None };
    let mut sink = AlignedSink::new(DeltaDevice::new(dev, true).give_up_after(1 << 20), 256 << 10);
    sink.write_at(0, &new).unwrap();
    sink.finish().unwrap();
    let d = sink.into_device();
    assert!(!d.stopped);
    assert_eq!(d.compared, 4 << 20);
    assert!(d.inner().inner.data == new);
}

/// Read-back from recorded hashes: every written piece is checked, a flipped byte inside a
/// written range is found with its range, one outside every write is not reported.
#[test]
fn hash_readback_checks_written_ranges_only() {
    for (seed, s) in [(11u64, 512usize), (12, 4096)] {
        let mut rng = Rng(seed);
        let size = 512 * 1024;
        // Writes cover all but the last 64 KiB.
        let ps = pieces(&mut rng, size - 65536, 9000);
        let mut w = AlignedSink::new(StrictDev::new(rng.bytes(size), s), 16 * 1024);
        let recs = {
            let mut log = HashLog::new(&mut w);
            for (o, d) in &ps {
                log.write_at(*o, d).unwrap();
            }
            log.finish().unwrap();
            log.recs
        };
        let mut dev = w.into_device();
        let st = verify_written(&mut dev, recs.clone(), None, None, 64 * 1024, &mut |_, _| {}, &|| false).unwrap();
        assert_eq!(st, ReadBackStats { compared: (size - 65536) as u64, skipped: 0 });

        dev.data[size - 100] ^= 1; // outside every write
        verify_written(&mut dev, recs.clone(), None, None, 64 * 1024, &mut |_, _| {}, &|| false).unwrap();

        let bad = rng.below((size - 65536) as u64);
        dev.data[bad as usize] ^= 0x10;
        let e = verify_written(&mut dev, recs.clone(), None, None, 64 * 1024, &mut |_, _| {}, &|| false).unwrap_err().to_string();
        let r = recs.iter().find(|r| r.off <= bad && bad < r.off + r.len as u64).unwrap();
        assert!(e.contains(&format!("range {}..{}", r.off, r.off + r.len as u64)), "seed {seed}: {e}");

        assert!(verify_written(&mut dev, recs, None, None, 64 * 1024, &mut |_, _| {}, &|| true).is_err(), "stop() cancels");
    }
}

#[test]
fn hash_readback_refuses_overlapping_writes() {
    let mut w = AlignedSink::new(StrictDev::new(vec![0; 8192], 512), 4096);
    let recs = {
        let mut log = HashLog::new(&mut w);
        log.write_at(0, &[1; 1000]).unwrap();
        log.write_at(900, &[2; 10]).unwrap();
        log.finish().unwrap();
        log.recs
    };
    let mut dev = w.into_device();
    assert!(verify_written(&mut dev, recs, None, None, 4096, &mut |_, _| {}, &|| false).is_err());
}

/// Delta write + hash read-back: only what delta actually wrote (or could not compare) is
/// read again; a range delta found identical is skipped.
#[test]
fn hash_readback_skips_what_delta_found_identical() {
    let mut rng = Rng(99);
    let size = 4 << 20;
    let old = rng.bytes(size);
    let mut new = old.clone();
    for b in &mut new[1_000_000..1_000_100] {
        *b ^= 0xFF;
    }
    let dev = DeltaTestDev { inner: StrictDev::new(old, 512), written: Vec::new(), bad: None };
    let mut sink = AlignedSink::new(DeltaDevice::new(dev, true), 1 << 20);
    let recs = {
        let mut log = HashLog::new(&mut sink);
        let mut off = 0usize;
        while off < size {
            let k = (1 + rng.below(200_000) as usize).min(size - off);
            log.write_at(off as u64, &new[off..off + k]).unwrap();
            off += k;
        }
        log.finish().unwrap();
        log.recs
    };
    let mut d = sink.into_device();
    assert_eq!(d.written, DELTA_GRANULE as u64, "one granule differed");
    d.equal.normalize();
    d.wrote.normalize();
    let (eq, wr) = (d.equal.clone(), d.wrote.clone());
    let mut dev = d.into_inner();
    let st = verify_written(&mut dev, recs, Some(&eq), Some(&wr), 1 << 20, &mut |_, _| {}, &|| false).unwrap();
    assert_eq!(st.compared + st.skipped, size as u64);
    assert!(st.compared > 0 && st.compared < 3 * 200_000 + 2 * DELTA_GRANULE as u64, "compared {}", st.compared);
    assert!(dev.inner.data == new);
}

#[test]
fn range_set_cover_and_intersect() {
    let mut r = RangeSet::default();
    r.add(100, 200);
    r.add(200, 300); // merges on the fly
    r.add(50, 60);
    r.add(55, 120); // overlaps, merged by normalize
    r.normalize();
    assert!(r.covers(50, 300));
    assert!(!r.covers(40, 60));
    assert!(!r.covers(299, 301));
    assert!(r.intersects(299, 400));
    assert!(!r.intersects(300, 400));
    assert!(!r.intersects(0, 50));
}
