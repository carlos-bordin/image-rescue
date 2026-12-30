//! Memory of a restore: it grows with the number of chunks, so a disk of several TB needs GBs.
//! One test only, because the counter sees every thread of this program.

use imgcore::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

struct Counting;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to `System` unchanged; only the sizes are counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        PEAK.fetch_max(NOW.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        NOW.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

struct Nowhere;
impl BlockSink for Nowhere {
    fn write_at(&mut self, _: u64, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

/// Chunks in the image, highest use of memory while restoring it as `restore_to_disk` does.
fn restore(size: usize, dir: &std::path::Path) -> (usize, usize) {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let disk: Vec<u8> = (0..size / 8)
        .flat_map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()
        })
        .collect();
    let p = dir.join("m.cimg");
    let opts = CreateOptions {
        compression: Compression::fast(),
        pack_bytes: 1 << 16, // small, so that the packs under way hardly count
        cdc_min: 256,
        cdc_avg: 512,
        cdc_max: 1024,
        group_bytes: 0,
        split_dense: false,
        threads: 2,
        ..Default::default()
    };
    create_image(Box::new(MemSource(disk)), vec![Extent::new(0, size as u64, ExtentKind::Data)], &p, &opts, &mut |_, _| {}).unwrap();

    let before = NOW.load(Relaxed);
    // The confirmed image and the one opened again before writing.
    let open = || {
        let mut i = Image::open(&p).unwrap();
        i.read_disk_range(0, 512).unwrap();
        i.release_maps();
        i
    };
    let (_confirmed, img) = (open(), open());
    PEAK.store(NOW.load(Relaxed), Relaxed);
    let ropts = RestoreOptions::default();
    let room = HashLog::room(img.write_count(&ropts).unwrap() + 1024).unwrap();
    let reserved = room.capacity();
    let mut sink = Nowhere;
    let mut log = HashLog::with_room(&mut sink, room);
    img.restore(&mut log, &ropts, &mut |_, _| {}).unwrap();
    assert_eq!(log.recs.capacity(), reserved, "the list grew while writing");
    (img.footer.ref_count as usize, PEAK.load(Relaxed) - before)
}

#[test]
fn restore_stays_under_80_bytes_per_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let (n1, m1) = restore(16 << 20, dir.path());
    let (n2, m2) = restore(80 << 20, dir.path());
    // The difference leaves out what does not grow (packs under way, one buffer per thread).
    let each = (m2 as f64 - m1 as f64) / (n2 - n1) as f64;
    println!("{n2} chunks, {} KiB at most, {each:.1} bytes per chunk", m2 >> 10);
    assert!(each < 80.0, "{each:.1} bytes per chunk");
}
