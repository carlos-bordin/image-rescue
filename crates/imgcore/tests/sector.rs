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
        assert!(sink.into_device().data == expect, "sector {s}: differs from FileSink restore");
    }
}
