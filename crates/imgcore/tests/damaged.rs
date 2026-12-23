//! Disks with bad sectors: what is lost, what is saved, and in which order.

use imgcore::damaged::{is_gone, read_ranges};
use imgcore::*;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MIB: usize = 1 << 20;

/// A disk that fails on purpose.
#[derive(Clone, Default)]
struct Sick {
    data: Arc<Vec<u8>>,
    /// Bad ranges (start, end).
    bad: Vec<(u64, u64)>,
    code: i32,
    /// Fails so many reads of a bad place, then reads it.
    heals_after: Option<u64>,
    /// Goes away after so many reads, and comes back after so many tries to open it.
    vanish: Option<(u64, u64)>,
    reads: Arc<AtomicU64>,
    fails: Arc<AtomicU64>,
    opens: Arc<AtomicU64>,
    /// Every successful read (offset, length) with the number of failures before it.
    log: Arc<Mutex<Vec<(u64, u64, u64)>>>,
    pause: Duration,
    /// Reads at once that it offers.
    many: usize,
    busy: Arc<AtomicU64>,
    /// Reads that began while another one was under way.
    together: Arc<AtomicU64>,
}

impl BlockSource for Sick {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn readers(&self) -> Vec<Box<dyn BlockSource>> {
        (0..self.many).map(|_| Box::new(self.clone()) as Box<dyn BlockSource>).collect()
    }
    fn read_at(&mut self, o: u64, b: &mut [u8]) -> io::Result<()> {
        if self.busy.fetch_add(1, Relaxed) > 0 {
            self.together.fetch_add(1, Relaxed);
        }
        let r = self.try_read(o, b);
        self.busy.fetch_sub(1, Relaxed);
        r
    }
    fn reopen(&mut self) -> io::Result<()> {
        if self.vanish.is_some_and(|v| self.opens.fetch_add(1, Relaxed) + 1 >= v.1) { Ok(()) } else { Err(io::ErrorKind::NotFound.into()) }
    }
}

impl Sick {
    fn try_read(&self, o: u64, b: &mut [u8]) -> io::Result<()> {
        let n = self.reads.fetch_add(1, Relaxed);
        if let Some((after, tries)) = self.vanish {
            if n >= after && self.opens.load(Relaxed) < tries {
                return Err(io::Error::other(SourceGone("unplugged".into())));
            }
        }
        let e = o + b.len() as u64;
        if self.bad.iter().any(|r| r.0 < e && r.1 > o) {
            std::thread::sleep(self.pause);
            let f = self.fails.fetch_add(1, Relaxed);
            if self.code == -1 {
                return Err(io::Error::other(SourceGone("dropped out".into())));
            }
            if self.heals_after.is_none_or(|h| f < h) {
                return Err(io::Error::from_raw_os_error(self.code));
            }
        }
        b.copy_from_slice(&self.data[o as usize..e as usize]);
        self.log.lock().unwrap().push((o, b.len() as u64, self.fails.load(Relaxed)));
        Ok(())
    }
    }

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
}

/// Noise with zero runs of many lengths.
fn disk(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let mut d: Vec<u8> = (0..len / 8).flat_map(|_| r.next().to_le_bytes()).collect();
    for _ in 0..len / MIB {
        let (at, n) = (r.below(len as u64) as usize & !511, r.below(300 << 10) as usize);
        let end = (at + n).min(len);
        d[at..end].fill(0);
    }
    d
}

thread_local! {
    /// Reads at once that new disks offer.
    static MANY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn sick(data: Vec<u8>, bad: Vec<(u64, u64)>) -> Sick {
    Sick { data: Arc::new(data), bad, code: 23, many: MANY.get(), ..Default::default() }
}

fn damage(limit_ms: u64, physical: u32) -> Damage {
    let mut d = Damage::new(physical, Duration::from_millis(limit_ms));
    d.poll = Duration::from_millis(1);
    // Noise has no spare tables; looking for them must not disturb anything.
    d.known = Some(spare::Known { sector: 512, parts: vec![(1, 0, 4 * MIB as u64)], ..Default::default() });
    d
}

fn opts() -> CreateOptions {
    CreateOptions { compression: Compression::fast(), pack_bytes: 2 * MIB, ..Default::default() }
}

/// `bad` widened to `unit`, joined, and cut to the Data extents.
fn expected(bad: &[(u64, u64)], extents: &[Extent], unit: u64) -> Vec<(u64, u64)> {
    let mut hit = Vec::new();
    for e in extents.iter().filter(|e| e.kind == ExtentKind::Data) {
        let mut at = e.offset;
        while at < e.end() {
            let n = (unit - at % unit).min(e.end() - at);
            if bad.iter().any(|b| b.0 < at + n && b.1 > at) {
                match hit.last_mut() {
                    Some((a, l)) if *a + *l == at => *l += n,
                    _ => hit.push((at, n)),
                }
            }
            at += n;
        }
    }
    hit
}

/// Backs up through the writer and compares the restored disk with the truth.
fn backup(s: Sick, extents: Vec<Extent>, d: Damage, dir: &std::path::Path) -> (Image, Arc<Damage>, Vec<u8>) {
    let size = s.data.len();
    backup_from(Box::new(s), size, extents, d, dir)
}

fn backup_from(s: Box<dyn BlockSource>, size: usize, extents: Vec<Extent>, d: Damage, dir: &std::path::Path) -> (Image, Arc<Damage>, Vec<u8>) {
    let p = dir.join("d.cimg");
    let d = Arc::new(d);
    let sum = create_image(s, extents, &p, &CreateOptions { damage: Some(d.clone()), ..opts() }, &mut |_, _| {}).unwrap();
    assert_eq!(sum.disk_size, size as u64);
    let img = Image::open(&p).unwrap();
    img.verify(VerifyLevel::Full, false, &mut |_, _| {}).unwrap();
    let t = dir.join("d.raw");
    let mut sink = FileSink::create(&t, size as u64).unwrap();
    img.restore(&mut sink, &RestoreOptions::default(), &mut |_, _| {}).unwrap();
    drop(sink);
    let got = std::fs::read(&t).unwrap();
    (img, d, got)
}

fn truth(s: &Sick, extents: &[Extent], lost: &[(u64, u64)]) -> Vec<u8> {
    let mut want = s.data.to_vec();
    for e in extents.iter().filter(|e| e.kind != ExtentKind::Data) {
        want[e.offset as usize..e.end() as usize].fill(0);
    }
    for &(o, l) in lost {
        want[o as usize..(o + l) as usize].fill(0);
    }
    want
}

fn exactly_the_bad_sectors_are_lost() {
    for seed in 1..=24u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let len = 24 * MIB + r.below(8) as usize * 4096;
        let physical = if seed % 3 == 0 { 512 } else { 4096 };
        // Extents of random lengths; every third one not stored.
        let mut extents = Vec::new();
        let mut at = 0u64;
        while at < len as u64 {
            let n = ((r.below(5 * MIB as u64) / 4096 + 1) * 4096).min(len as u64 - at);
            let kind = match r.below(6) {
                0 => ExtentKind::Zero,
                1 => ExtentKind::Unallocated,
                _ => ExtentKind::Data,
            };
            extents.push(Extent::new(at, n, kind));
            at += n;
        }
        let bad: Vec<(u64, u64)> = (0..r.below(12) + 1)
            .map(|_| {
                let a = r.below(len as u64 / 512) * 512;
                let n = if r.below(3) == 0 { r.below(3000) + 1 } else { r.below(6) + 1 } * 512;
                (a, (a + n).min(len as u64))
            })
            .collect();
        let mut s = sick(disk(len, seed), bad.clone());
        s.code = [23, 27, 121, 483, 1117][seed as usize % 5];
        let mut d = damage(600_000, physical);
        if seed % 2 == 0 {
            d.first = vec![(15 * MIB as u64, 700_000), (3 * MIB as u64, 65536)];
        }
        let want_lost = expected(&bad, &extents, physical as u64);
        let dir = tempfile::tempdir().unwrap();
        let (img, d, got) = backup(s.clone(), extents.clone(), d, dir.path());
        assert_eq!(d.lost(), want_lost, "seed {seed}");
        assert!(got == truth(&s, &extents, &want_lost), "seed {seed}");
        let st = d.status();
        assert_eq!(st.saved + want_lost.iter().map(|l| l.1).sum::<u64>(), st.total, "seed {seed}");
        assert_eq!(st.phase, Phase::Done);
        // Random access across the holes.
        for &(o, l) in want_lost.iter().take(5) {
            let a = o.saturating_sub(5000);
            let n = (l + 10_000).min(len as u64 - a) as usize;
            assert!(img.read_disk_range(a, n).unwrap() == got[a as usize..a as usize + n]);
        }
    }
}

fn healthy_areas_come_first() {
    // 256 MiB with one badly damaged area and a few single bad sectors.
    let len = 256 * MIB;
    let bad = vec![(40 * MIB as u64, 46 * MIB as u64), (100 * MIB as u64 + 4096, 100 * MIB as u64 + 8192), (200 * MIB as u64, 200 * MIB as u64 + 512)];
    let s = sick(vec![7u8; len], bad.clone());
    let d = damage(600_000, 4096);
    let mut got = vec![0u8; len];
    let mut twice = false;
    read_ranges(&mut s.clone(), &[(0, len as u64)], MIB, Some(&d), &mut |at, b| {
        let g = &mut got[at as usize..at as usize + b.len()];
        twice |= g.iter().any(|&x| x != 0);
        g.copy_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert!(!twice, "a byte was passed on twice");
    let whole = [Extent::new(0, len as u64, ExtentKind::Data)];
    assert_eq!(d.lost(), expected(&bad, &whole, 4096));
    // 99 % of the readable data was there after a handful of failed reads.
    let log = s.log.lock().unwrap();
    let good = len as u64 - expected(&bad, &whole, 4096).iter().map(|l| l.1).sum::<u64>();
    let mut sum = 0;
    let at_99 = log.iter().find(|l| {
        sum += l.1;
        sum * 100 >= good * 99
    });
    assert!(at_99.unwrap().2 <= 25, "{:?}", at_99);
}

fn a_healthy_disk_is_read_in_order() {
    let s = sick(disk(9 * MIB, 5), vec![]);
    let d = damage(0, 4096);
    let ranges = [(0, 3 * MIB as u64 + 4096), (5 * MIB as u64, 4 * MIB as u64)];
    let mut at = Vec::new();
    read_ranges(&mut s.clone(), &ranges, MIB, Some(&d), &mut |o, b| {
        at.push((o, b.len() as u64));
        Ok(())
    })
    .unwrap();
    let m = MIB as u64;
    assert_eq!(at, vec![(0, m), (m, m), (2 * m, m), (3 * m, 4096), (5 * m, m), (6 * m, m), (7 * m, m), (8 * m, m)]);
    assert!(d.lost().is_empty() && d.status().errors == 0);
}

fn time_limit_and_finish_keep_everything_healthy() {
    let bad = vec![(8 * MIB as u64, 12 * MIB as u64), (20 * MIB as u64, 20 * MIB as u64 + 4096)];
    let extents = vec![Extent::new(0, 32 * MIB as u64, ExtentKind::Data)];
    for finish in [false, true] {
        let mut s = sick(disk(32 * MIB, 9), bad.clone());
        s.pause = Duration::from_millis(1);
        let d = damage(if finish { 600_000 } else { 60 }, 4096);
        d.finish.store(finish, Relaxed);
        let dir = tempfile::tempdir().unwrap();
        let t = std::time::Instant::now();
        let (_, d, got) = backup(s.clone(), extents.clone(), d, dir.path());
        assert!(t.elapsed() < Duration::from_secs(20));
        let lost = d.lost();
        assert!(got == truth(&s, &extents, &lost));
        // Everything bad is listed, and little else.
        assert!(bad.iter().all(|b| lost.iter().any(|l| l.0 <= b.0 && l.0 + l.1 >= b.1)), "{lost:?}");
        assert!(lost.iter().map(|l| l.1).sum::<u64>() <= 10 * MIB as u64, "{lost:?}");
    }
}

fn a_disk_that_went_away_is_waited_for() {
    let extents = vec![Extent::new(0, 32 * MIB as u64, ExtentKind::Data)];
    // While it reads well, and among the damaged places.
    for (after, bad) in [(16, vec![]), (45, vec![(8 * MIB as u64, 8 * MIB as u64 + 65536)])] {
        let mut s = sick(disk(32 * MIB, 11), bad.clone());
        s.vanish = Some((after, 5));
        let dir = tempfile::tempdir().unwrap();
        let (_, d, got) = backup(s.clone(), extents.clone(), damage(600_000, 4096), dir.path());
        assert_eq!(s.opens.load(Relaxed), 5);
        assert_eq!(d.lost(), expected(&bad, &extents, 4096));
        assert!(got == truth(&s, &extents, &d.lost()));
    }
    // A place that makes the disk go away every time is given up after a few times.
    let mut s = sick(disk(8 * MIB, 11), vec![(3 * MIB as u64, 3 * MIB as u64 + 4096)]);
    s.code = -1;
    s.vanish = Some((u64::MAX, 0));
    let few = vec![Extent::new(0, 8 * MIB as u64, ExtentKind::Data)];
    let (_, d, got) = backup(s.clone(), few.clone(), damage(600_000, 4096), tempfile::tempdir().unwrap().path());
    assert_eq!(d.lost(), vec![(3 * MIB as u64, 4096)]);
    assert!(got == truth(&s, &few, &d.lost()));
    // It never comes back, but everything healthy was saved: that is kept.
    let bad = vec![(8 * MIB as u64, 8 * MIB as u64 + 65536)];
    let mut s = sick(disk(32 * MIB, 11), bad);
    s.vanish = Some((45, u64::MAX));
    let dir = tempfile::tempdir().unwrap();
    let (_, d, got) = backup_from(Box::new(Plain(s.clone())), 32 * MIB, extents.clone(), damage(600_000, 4096), dir.path());
    let lost = d.lost();
    assert!(lost.iter().map(|l| l.1).sum::<u64>() <= MIB as u64 && !lost.is_empty(), "{lost:?}");
    assert!(got == truth(&s, &extents, &lost));
    // Without a way to reopen it, it is an error, and says so.
    let mut s = sick(vec![1; 4 * MIB], vec![]);
    s.vanish = Some((2, u64::MAX));
    struct Plain(Sick);
    impl BlockSource for Plain {
        fn size(&self) -> u64 {
            self.0.size()
        }
        fn read_at(&mut self, o: u64, b: &mut [u8]) -> io::Result<()> {
            self.0.read_at(o, b)
        }
    }
    let e = read_ranges(&mut Plain(s), &[(0, 4 * MIB as u64)], MIB, Some(&damage(1, 4096)), &mut |_, _| Ok(())).unwrap_err();
    assert!(is_gone(&e));
}

fn a_full_target_ends_the_wait_for_a_vanished_disk() {
    let mut s = sick(vec![1; 8 * MIB], vec![]);
    s.vanish = Some((2, u64::MAX));
    let d = Arc::new(damage(600_000, 4096));
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    struct Stop(Sick, Arc<std::sync::atomic::AtomicBool>);
    impl BlockSource for Stop {
        fn size(&self) -> u64 {
            self.0.size()
        }
        fn read_at(&mut self, o: u64, b: &mut [u8]) -> io::Result<()> {
            self.0.read_at(o, b)
        }
        fn reopen(&mut self) -> io::Result<()> {
            if self.1.load(Relaxed) { Err(io::ErrorKind::Interrupted.into()) } else { self.0.reopen() }
        }
    }
    let (c, dd) = (cancel.clone(), d.clone());
    let t = std::thread::spawn(move || {
        while dd.status().phase != Phase::Gone {
            std::thread::sleep(Duration::from_millis(1));
        }
        c.store(true, Relaxed);
    });
    let dir = tempfile::tempdir().unwrap();
    let o = CreateOptions { damage: Some(d), cancel: Some(cancel.clone()), ..opts() };
    let e = vec![Extent::new(0, 8 * MIB as u64, ExtentKind::Data)];
    assert!(create_image(Box::new(Stop(s, cancel)), e, &dir.path().join("x.cimg"), &o, &mut |_, _| {}).is_err());
    t.join().unwrap();
}

fn the_metadata_can_be_made_from_the_unfinished_image() {
    let bad = vec![(5 * MIB as u64, 5 * MIB as u64 + 9000)];
    let s = sick(disk(16 * MIB, 21), bad);
    let extents = vec![Extent::new(0, 16 * MIB as u64, ExtentKind::Data)];
    let want = truth(&s, &extents, &expected(&s.bad, &extents, 4096));
    let d = Arc::new(damage(600_000, 4096));
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.cimg");
    let make = move |r: Option<&mut ImageReader>| {
        let mut got = vec![0u8; 16 * MIB];
        r.unwrap().read(0, &mut got).unwrap();
        format!("{{\"same\":{}}}", got == want)
    };
    let o = CreateOptions { damage: Some(d), meta_at_end: Some(Arc::new(make)), ..opts() };
    create_image(Box::new(s), extents, &p, &o, &mut |_, _| {}).unwrap();
    let img = Image::open(&p).unwrap();
    img.verify(VerifyLevel::Full, false, &mut |_, _| {}).unwrap();
    assert_eq!(img.meta_json().unwrap(), "{\"same\":true}");
}

fn a_place_that_reads_on_the_second_try_is_kept() {
    let mut s = sick(disk(16 * MIB, 3), vec![(5 * MIB as u64, 5 * MIB as u64 + 4096)]);
    s.heals_after = Some(1);
    let extents = vec![Extent::new(0, 16 * MIB as u64, ExtentKind::Data)];
    let dir = tempfile::tempdir().unwrap();
    let (_, d, got) = backup(s.clone(), extents, damage(600_000, 4096), dir.path());
    assert!(d.lost().is_empty() && got == *s.data);
}

fn a_marginal_sector_is_tried_again() {
    // Fails in the big block and twice on its own.
    let mut s = sick(disk(16 * MIB, 3), vec![(5 * MIB as u64 + 8192, 5 * MIB as u64 + 12288)]);
    s.heals_after = Some(3);
    let extents = vec![Extent::new(0, 16 * MIB as u64, ExtentKind::Data)];
    let dir = tempfile::tempdir().unwrap();
    let (_, d, got) = backup(s.clone(), extents, damage(600_000, 4096), dir.path());
    assert!(d.lost().is_empty() && got == *s.data);
    let mut s = Sick { fails: Default::default(), ..s };
    s.heals_after = Some(3);
    let d = Arc::new(damage(600_000, 4096));
    let mut b = vec![0u8; MIB];
    BadSectorSource::new(s.clone(), d.clone()).read_at(5 * MIB as u64, &mut b).unwrap();
    assert!(d.lost().is_empty() && b == s.data[5 * MIB..6 * MIB]);
}

fn a_failed_write_ends_the_tries_on_damaged_places() {
    // Every place of the second half is bad and slow: minutes, unless it stops.
    let mut s = sick(disk(64 * MIB, 13), vec![(32 * MIB as u64, 64 * MIB as u64)]);
    s.pause = Duration::from_millis(20);
    let d = Arc::new(damage(600_000, 4096));
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (dd, f) = (d.clone(), flag.clone());
    // Cancelled while damaged places are tried: the writer ends first.
    let t = std::thread::spawn(move || {
        while dd.status().phase != Phase::Damaged {
            std::thread::sleep(Duration::from_millis(1));
        }
        f.store(true, Relaxed);
        std::time::Instant::now()
    });
    let dir = tempfile::tempdir().unwrap();
    let o = CreateOptions { damage: Some(d), cancel: Some(flag), ..opts() };
    let e = vec![Extent::new(0, 64 * MIB as u64, ExtentKind::Data)];
    assert!(create_image(Box::new(s), e, &dir.path().join("w.cimg"), &o, &mut |_, _| {}).is_err());
    assert!(t.join().unwrap().elapsed() < Duration::from_secs(5));
}

fn the_job_may_refuse_at_the_first_bad_sector() {
    let s = sick(vec![1; 4 * MIB], vec![(MIB as u64, MIB as u64 + 512)]);
    let mut d = damage(600_000, 4096);
    d.on_damage = Some(Box::new(|_| Err(io::Error::other("same disk"))));
    let e = read_ranges(&mut s.clone(), &[(0, 4 * MIB as u64)], MIB, Some(&d), &mut |_, _| Ok(())).unwrap_err();
    assert_eq!(e.to_string(), "same disk");
    // Without settings for damage it is an error too, with its code.
    let e = read_ranges(&mut s.clone(), &[(0, 4 * MIB as u64)], MIB, None, &mut |_, _| Ok(())).unwrap_err();
    assert!(is_bad_sector(&e));
}

fn in_place_reading_loses_only_the_bad_sectors() {
    let bad = vec![(5120, 6144), (100_000 / 512 * 512, 100_000 / 512 * 512 + 512), (3 * MIB as u64, 3 * MIB as u64 + 70_000 / 512 * 512)];
    let s = sick(disk(4 * MIB, 3), bad.clone());
    let whole = [Extent::new(0, 4 * MIB as u64, ExtentKind::Data)];
    for (physical, unit) in [(512, 512), (4096, 4096)] {
        let d = Arc::new(damage(600_000, physical));
        let mut src = BadSectorSource::new(s.clone(), d.clone());
        let mut got = vec![0u8; 4 * MIB];
        for (i, b) in got.chunks_mut(65536).enumerate() {
            src.read_at(i as u64 * 65536, b).unwrap();
        }
        let lost = expected(&bad, &whole, unit);
        assert_eq!(d.lost(), lost);
        assert!(got == truth(&s, &whole, &lost));
    }
}

#[test]
fn several_reads_at_once_until_the_first_bad_sector() {
    MANY.set(8);
    let m = MIB as u64;
    let bad = vec![(40 * m + 8192, 40 * m + 12288), (43 * m, 43 * m + 4096)];
    let mut s = sick(disk(64 * MIB, 17), bad.clone());
    s.pause = Duration::from_millis(3);
    let d = damage(600_000, 4096);
    let (mut at, mut serial_from) = (0, None);
    let mut got = vec![0u8; 64 * MIB];
    read_ranges(&mut s.clone(), &[(0, 64 * m)], MIB, Some(&d), &mut |o, b| {
        if d.status().phase == Phase::Healthy {
            assert_eq!(o, at, "in order");
            at += b.len() as u64;
        } else if serial_from.is_none() {
            serial_from = Some(s.together.load(Relaxed));
        }
        got[o as usize..o as usize + b.len()].copy_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(at, 40 * m, "nothing behind the bad block is passed on before it");
    assert!(serial_from.unwrap() > 0, "never two reads at once");
    assert_eq!(serial_from.unwrap(), s.together.load(Relaxed), "one read at a time after the first bad sector");
    let whole = [Extent::new(0, 64 * m, ExtentKind::Data)];
    assert_eq!(d.lost(), expected(&bad, &whole, 4096));
    assert!(got == truth(&s, &whole, &d.lost()));
}

/// An error that only comes from reading too much at once does not end the job.
#[test]
fn a_disk_that_cannot_take_many_reads_is_read_one_by_one() {
    struct Weak(Arc<Vec<u8>>, bool);
    impl BlockSource for Weak {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, o: u64, b: &mut [u8]) -> io::Result<()> {
            if self.1 && o >= 5 * MIB as u64 {
                return Err(io::Error::from_raw_os_error(1450)); // no system resources
            }
            b.copy_from_slice(&self.0[o as usize..o as usize + b.len()]);
            Ok(())
        }
        fn readers(&self) -> Vec<Box<dyn BlockSource>> {
            (0..4).map(|_| Box::new(Weak(self.0.clone(), true)) as Box<dyn BlockSource>).collect()
        }
    }
    let data = Arc::new(disk(16 * MIB, 5));
    let mut got = Vec::new();
    read_ranges(&mut Weak(data.clone(), false), &[(0, 16 * MIB as u64)], MIB, None, &mut |_, b| {
        got.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert!(got == *data);
}

/// Every test with one read at a time and with eight.
macro_rules! one_and_many {
    ($($t:ident)*) => {
        mod one {
            $(#[test] fn $t() { super::MANY.set(0); super::$t() })*
        }
        mod many {
            $(#[test] fn $t() { super::MANY.set(8); super::$t() })*
        }
    };
}
one_and_many! {
    exactly_the_bad_sectors_are_lost
    healthy_areas_come_first
    a_healthy_disk_is_read_in_order
    time_limit_and_finish_keep_everything_healthy
    a_disk_that_went_away_is_waited_for
    a_full_target_ends_the_wait_for_a_vanished_disk
    the_metadata_can_be_made_from_the_unfinished_image
    a_place_that_reads_on_the_second_try_is_kept
    a_marginal_sector_is_tried_again
    a_failed_write_ends_the_tries_on_damaged_places
    the_job_may_refuse_at_the_first_bad_sector
    in_place_reading_loses_only_the_bad_sectors
}
