//! Reading a disk with bad sectors: everything healthy first, damaged places last (the order of
//! GNU ddrescue), so most data is safe before the disk is put under stress. A healthy disk is
//! read in order, as if this did not exist; with several reads under way where the source offers
//! that (`BlockSource::readers`).

use crate::source::{is_bad_sector, BlockSource};
use crate::spare::{self, Known, Patch};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Block size while the healthy areas are read.
const BIG: u64 = 1 << 20;
const MAX_SKIP: u64 = 1 << 30;
/// Block size inside damaged areas.
const UNIT: u64 = 4096;
/// A place where the disk goes away this often is treated as damaged.
const MAX_GONE: u32 = 3;
/// More tries for the smallest pieces, after everything else was tried.
const RETRIES: usize = 2;
/// Reads done out of order are joined up to this size before they are passed on.
const GATHER: usize = 16 << 20;
/// After a bad block: a read slower than this (bytes per second) and ten times slower than usual
/// means that damage is near.
const SLOW: f64 = 1e6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    /// No bad sector so far.
    Healthy,
    /// Bad sectors exist; the areas that read well come first.
    Good,
    /// All that reads well is saved; the damaged places are tried.
    Damaged,
    /// The disk went away; waiting until it is back.
    Gone,
    Done,
}

/// Settings and state of one read job, shared with the program's window.
pub struct Damage {
    /// Physical sector size: the smallest piece worth reading on its own.
    pub physical: u64,
    /// Longest time spent on damaged places, unless `no_limit` is set.
    pub limit: Duration,
    /// Disk ranges to read first once the disk turns out to be damaged (file tables).
    pub first: Vec<(u64, u64)>,
    /// Called at the first bad sector; an error ends the job.
    #[allow(clippy::type_complexity)]
    pub on_damage: Option<Box<dyn Fn(&io::Error) -> io::Result<()> + Send + Sync>>,
    /// Time between tries to find a disk that went away.
    pub poll: Duration,
    /// Set by the user: leave the damaged places as they are now / try them however long it takes.
    pub finish: AtomicBool,
    pub no_limit: AtomicBool,
    aborted: AtomicBool,
    in_place: AtomicBool,
    healthy_saved: AtomicBool,
    phase: AtomicU8,
    total: AtomicU64,
    saved: AtomicU64,
    errors: AtomicU64,
    spent_ms: AtomicU64,
    t0: Instant,
    /// Start of the read that runs now (ms since `t0`, plus 1), 0 = none.
    reading: AtomicU64,
    lost: Mutex<Vec<(u64, u64)>>,
    /// What is known about the disk, to put spare copies of its tables in the place of bad ones.
    pub known: Option<Known>,
    patches: Mutex<Option<Arc<Vec<Patch>>>>,
    mended: Mutex<Vec<String>>,
}

/// What to show while a damaged disk is read.
#[derive(Clone, Debug)]
pub struct DamageStatus {
    pub phase: Phase,
    /// Damaged places are read as they come (`BadSectorSource`); `total` is not known.
    pub in_place: bool,
    /// Only damaged places are left: the job can be finished at any time (`Damage::finish`).
    pub healthy_saved: bool,
    pub total: u64,
    pub saved: u64,
    /// Reads that failed.
    pub errors: u64,
    /// How long the disk has not answered the read that runs now.
    pub waiting: Duration,
    /// Time left for damaged places (None = no limit).
    pub left: Option<Duration>,
}

impl Damage {
    pub fn new(physical: u32, limit: Duration) -> Damage {
        Damage {
            physical: physical.max(512) as u64,
            limit,
            first: Vec::new(),
            on_damage: None,
            poll: Duration::from_secs(2),
            finish: AtomicBool::new(false),
            no_limit: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            in_place: AtomicBool::new(false),
            healthy_saved: AtomicBool::new(false),
            phase: AtomicU8::new(Phase::Healthy as u8),
            total: AtomicU64::new(0),
            saved: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            spent_ms: AtomicU64::new(0),
            t0: Instant::now(),
            reading: AtomicU64::new(0),
            lost: Mutex::new(Vec::new()),
            known: None,
            patches: Mutex::new(None),
            mended: Mutex::new(Vec::new()),
        }
    }

    pub fn status(&self) -> DamageStatus {
        let now = self.t0.elapsed().as_millis() as u64 + 1;
        let since = self.reading.load(Relaxed);
        DamageStatus {
            phase: match self.phase.load(Relaxed) {
                0 => Phase::Healthy,
                1 => Phase::Good,
                2 => Phase::Damaged,
                3 => Phase::Gone,
                _ => Phase::Done,
            },
            in_place: self.in_place.load(Relaxed),
            healthy_saved: self.healthy_saved.load(Relaxed),
            total: self.total.load(Relaxed),
            saved: self.saved.load(Relaxed),
            errors: self.errors.load(Relaxed),
            waiting: Duration::from_millis(if since == 0 { 0 } else { now.saturating_sub(since) }),
            left: (!self.no_limit.load(Relaxed)).then(|| self.limit.saturating_sub(Duration::from_millis(self.spent_ms.load(Relaxed)))),
        }
    }

    /// Unreadable ranges `(offset, length)` in disk order; complete once reading has ended.
    pub fn lost(&self) -> Vec<(u64, u64)> {
        merged(self.lost.lock().unwrap().iter().map(|r| (r.0, r.0 + r.1)).collect()).into_iter().map(|(a, b)| (a, b - a)).collect()
    }

    /// The job is over for another reason: ends the wait for a disk that went away and the tries
    /// on damaged places.
    pub(crate) fn abort(&self) {
        self.aborted.store(true, Relaxed);
    }

    fn set(&self, p: Phase) {
        self.phase.store(p as u8, Relaxed);
    }

    fn lose(&self, a: u64, b: u64) {
        if b > a {
            self.lost.lock().unwrap().push((a, b - a));
        }
    }

    /// Tables that could not be read and were taken from their spare copies.
    pub fn mended(&self) -> Vec<String> {
        self.mended.lock().unwrap().clone()
    }

    /// The bad range [a, b): passes on what spare copies have of it; the rest is lost.
    /// `bad` = all places known to be unreadable (not tried again).
    fn mend(&self, src: &mut dyn BlockSource, (a, b): (u64, u64), bad: &Ranges, put: &mut dyn FnMut(u64, &[u8]) -> io::Result<()>) -> io::Result<()> {
        let known = self.patches.lock().unwrap().clone();
        let patches = match (known, &self.known) {
            (Some(p), _) => p,
            (None, None) => Arc::default(),
            (None, Some(k)) => {
                let size = src.size();
                let mut end = None;
                let p = spare::find(k, size, &mut |o, buf| {
                    let e = o + buf.len() as u64;
                    if end.is_some() || bad.iter().any(|r| r.0 < e && r.1 > o) {
                        return Err(io::ErrorKind::Other.into());
                    }
                    match self.read(src, o, buf, true, None) {
                        Ok(Got::Data(_)) => return Ok(()),
                        Ok(Got::Bad) => {}
                        // The disk is away and stays away.
                        Ok(Got::GaveUp) => end = Some(Ok(())),
                        Err(e) => end = Some(Err(e)),
                    }
                    Err(io::ErrorKind::Other.into())
                });
                let away = end.is_some();
                end.unwrap_or(Ok(()))?;
                // Cut short: what was found is not checked. In disk order the next table may
                // have better luck; otherwise the time is up.
                let p = Arc::new(if away { Vec::new() } else { p });
                if !(away && self.in_place.load(Relaxed)) {
                    *self.patches.lock().unwrap() = Some(p.clone());
                }
                p
            }
        };
        let mut at = a;
        while at < b {
            // The patch that covers `at`, or else the next one.
            let hit = patches.iter().find(|p| p.at <= at && at < p.at + p.bytes.len() as u64);
            let Some(p) = hit else {
                let to = patches.iter().map(|p| p.at).filter(|&x| x > at).min().map_or(b, |x| x.min(b));
                self.lose(at, to);
                at = to;
                continue;
            };
            let to = (p.at + p.bytes.len() as u64).min(b);
            put(at, &p.bytes[(at - p.at) as usize..(to - p.at) as usize])?;
            let mut m = self.mended.lock().unwrap();
            if !m.contains(&p.what) {
                m.push(p.what.clone());
            }
            at = to;
        }
        Ok(())
    }

    /// No more tries on damaged places.
    fn stop(&self) -> bool {
        self.finish.load(Relaxed) || self.aborted.load(Relaxed) || (!self.no_limit.load(Relaxed) && self.spent_ms.load(Relaxed) >= self.limit.as_millis() as u64)
    }

    /// First bad sector: the job may refuse to go on.
    fn damaged(&self, e: &io::Error) -> io::Result<()> {
        if self.errors.fetch_add(1, Relaxed) == 0 {
            if let Some(f) = &self.on_damage {
                f(e)?;
            }
        }
        Ok(())
    }

    /// Runs `f`, which waits for the disk; the window shows for how long.
    fn waiting<T>(&self, f: impl FnOnce() -> T) -> T {
        self.reading.store(self.t0.elapsed().as_millis() as u64 + 1, Relaxed);
        let r = f();
        self.reading.store(0, Relaxed);
        r
    }

    /// One read. A disk that went away is waited for; `late` = the time counts against the limit.
    /// `failed` = this read was tried already, with this error.
    fn read(&self, src: &mut dyn BlockSource, off: u64, buf: &mut [u8], late: bool, mut failed: Option<io::Error>) -> io::Result<Got> {
        let mut gone = 0;
        loop {
            let t = Instant::now();
            let r = match failed.take() {
                Some(e) => Err(e),
                None => self.waiting(|| src.read_at(off, buf)),
            };
            if late {
                self.spend(t.elapsed());
            }
            let e = match r {
                Ok(()) => return Ok(Got::Data(t.elapsed())),
                Err(e) if is_bad_sector(&e) || (is_gone(&e) && gone == MAX_GONE) => {
                    self.damaged(&e)?;
                    return Ok(Got::Bad);
                }
                Err(e) if is_gone(&e) => e,
                Err(e) => return Err(e),
            };
            gone += 1;
            let before = self.phase.swap(Phase::Gone as u8, Relaxed);
            loop {
                match src.reopen() {
                    Ok(()) => break,
                    // It will never come back. What is healthy is saved already: keep that.
                    Err(x) if x.kind() == io::ErrorKind::Unsupported && late => {
                        self.finish.store(true, Relaxed);
                        return Ok(Got::GaveUp);
                    }
                    Err(x) if x.kind() == io::ErrorKind::Unsupported => return Err(if x.get_ref().is_some() { x } else { e }),
                    Err(x) if x.kind() == io::ErrorKind::Interrupted => return Err(x),
                    Err(_) => {}
                }
                if self.aborted.load(Relaxed) {
                    return Err(e);
                }
                if late && self.stop() {
                    return Ok(Got::GaveUp);
                }
                std::thread::sleep(self.poll);
                if late {
                    self.spend(self.poll);
                }
            }
            self.phase.store(before, Relaxed);
        }
    }

    fn spend(&self, d: Duration) {
        // Rounded up, so that many quick failures count too.
        self.spent_ms.fetch_add((d.as_micros() as u64).div_ceil(1000), Relaxed);
    }
}

enum Got {
    Data(Duration),
    Bad,
    /// The disk is away and the time is up.
    GaveUp,
}

/// Marks an error as "the source is gone" (unplugged, failed), not a bad sector.
#[derive(Debug)]
pub struct SourceGone(pub String);

impl std::fmt::Display for SourceGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SourceGone {}

pub fn is_gone(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<SourceGone>())
}

// ---------------------------------------------------------------- range lists

type Ranges = Vec<(u64, u64)>; // (start, end)

/// Sorted, with touching ranges joined.
fn merged(mut v: Ranges) -> Ranges {
    v.sort_unstable();
    let mut out: Ranges = Vec::new();
    for (a, b) in v {
        match out.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ if a < b => out.push((a, b)),
            _ => {}
        }
    }
    out
}

/// `v` cut into what lies inside `by` and what does not (both sorted and joined).
fn cut(v: &Ranges, by: &Ranges) -> (Ranges, Ranges) {
    let (mut inside, mut outside) = (Vec::new(), Vec::new());
    for &(a, b) in v {
        let mut at = a;
        let first = by.partition_point(|r| r.1 <= a);
        for &(x, y) in by[first..].iter().take_while(|r| r.0 < b) {
            let (x, y) = (x.max(a), y.min(b));
            if x > at {
                outside.push((at, x));
            }
            inside.push((x, y));
            at = y;
        }
        if at < b {
            outside.push((at, b));
        }
    }
    (inside, outside)
}

// ---------------------------------------------------------------- reading

struct Reader<'a> {
    src: &'a mut dyn BlockSource,
    d: &'a Damage,
    emit: &'a mut dyn FnMut(u64, &[u8]) -> io::Result<()>,
    buf: Vec<u8>,
    held: Vec<u8>,
    held_at: u64,
    good: (f64, f64), // bytes, seconds
}

/// The blocks of `ranges`, in order.
struct Blocks<'a> {
    ranges: &'a [(u64, u64)],
    block: u64,
    /// Range, and bytes of it that are done.
    at: (usize, u64),
}

impl Iterator for Blocks<'_> {
    type Item = (u64, usize);
    fn next(&mut self) -> Option<(u64, usize)> {
        loop {
            let &(start, len) = self.ranges.get(self.at.0)?;
            let n = (len - self.at.1).min(self.block);
            if n > 0 {
                self.at.1 += n;
                return Some((start + self.at.1 - n, n as usize));
            }
            self.at = (self.at.0 + 1, 0);
        }
    }
}

/// One read for a reader thread: offset, length, a buffer to use again.
type Order = (u64, usize, Vec<u8>);
type Answer = (Vec<u8>, io::Result<Duration>);

/// Reads the next blocks with one read per reader under way and passes them to `done` in order.
/// Ends after the last block, or at the first one that failed: `blocks` is then behind that one
/// and nothing after it was passed on.
fn read_together(
    readers: &mut [Box<dyn BlockSource>],
    blocks: &mut Blocks,
    damage: Option<&Damage>,
    done: &mut dyn FnMut(u64, &[u8], Duration) -> io::Result<()>,
) -> io::Result<Option<((u64, usize), io::Error)>> {
    let stop = AtomicBool::new(false);
    let many = readers.len() as u32;
    std::thread::scope(|sc| {
        let mut lanes: Vec<(Sender<Order>, Receiver<Answer>)> = Vec::new();
        for src in readers {
            let (tx, orders) = channel::<Order>();
            let (answers, rx) = channel::<Answer>();
            lanes.push((tx, rx));
            let stop = &stop;
            sc.spawn(move || {
                for (at, n, mut buf) in orders {
                    if stop.load(Relaxed) {
                        return;
                    }
                    buf.resize(n, 0);
                    let t = Instant::now();
                    let r = src.read_at(at, &mut buf).map(|_| t.elapsed());
                    if answers.send((buf, r)).is_err() {
                        return;
                    }
                }
            });
        }
        // Block k goes to reader k mod n, so the answers are taken in the order of the blocks.
        let ended = |_| io::Error::other("a reader thread ended");
        let mut ahead = Blocks { ..*blocks };
        for (k, (at, n)) in ahead.by_ref().take(lanes.len()).enumerate() {
            lanes[k % lanes.len()].0.send((at, n, Vec::new())).map_err(|_| ended(()))?;
        }
        let mut k = 0;
        while let Some((at, n)) = blocks.next() {
            let lane = &lanes[k % lanes.len()];
            let get = || lane.1.recv();
            let (buf, r) = match damage {
                Some(d) => d.waiting(get),
                None => get(),
            }
            .map_err(|_| ended(()))?;
            let r = match r {
                // They overlap: each one's share of the time.
                Ok(t) => done(at, &buf, t / many),
                Err(e) => {
                    stop.store(true, Relaxed);
                    // Reads still under way may take long on a failing disk.
                    let rest: Vec<_> = lanes.into_iter().map(|l| l.1).collect();
                    let drain = || rest.iter().for_each(|rx| while rx.recv().is_ok() {});
                    match damage {
                        Some(d) => d.waiting(drain),
                        None => drain(),
                    }
                    return Ok(Some(((at, n), e)));
                }
            };
            if let Err(e) = r {
                stop.store(true, Relaxed);
                return Err(e);
            }
            if let Some((at, n)) = ahead.next() {
                lane.0.send((at, n, buf)).map_err(|_| ended(()))?;
            }
            k += 1;
        }
        Ok(None)
    })
}

/// Reads `ranges` (offset, length; sorted, not overlapping) and passes everything readable to
/// `emit`, each byte once. In order and in blocks of `block` bytes on a healthy disk, with
/// several reads under way if the source has `readers`; after the first bad sector one read at a
/// time, in the order described above. What stays unreadable is in `Damage::lost`.
/// Without `damage` a bad sector is an error.
pub fn read_ranges(
    src: &mut dyn BlockSource,
    ranges: &[(u64, u64)],
    block: usize,
    damage: Option<&Damage>,
    emit: &mut dyn FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = vec![0u8; block.max(BIG as usize)];
    if let Some(d) = damage {
        d.total.store(ranges.iter().map(|r| r.1).sum(), Relaxed);
    }
    let mut good = (0f64, 0f64);
    let mut blocks = Blocks { ranges, block: block as u64, at: (0, 0) };
    let mut readers = src.readers();
    loop {
        let mut failed = None;
        let mut next = None;
        if !readers.is_empty() {
            let r = read_together(&mut readers, &mut blocks, damage, &mut |at, b, t| {
                good.0 += b.len() as f64;
                good.1 += t.as_secs_f64();
                if let Some(d) = damage {
                    d.saved.fetch_add(b.len() as u64, Relaxed);
                }
                emit(at, b)
            })?;
            let Some((at, e)) = r else { break };
            next = Some(at);
            readers.clear();
            // Any other error may come from reading so much at once: that block is read again.
            if is_bad_sector(&e) || is_gone(&e) {
                failed = Some(e);
            }
        }
        let Some((at, n)) = next.or_else(|| blocks.next()) else { break };
        let again = failed.as_ref().is_some_and(is_gone);
        match damage {
            None => match failed {
                Some(e) => return Err(e),
                None => src.read_at(at, &mut buf[..n])?,
            },
            Some(d) => match d.read(src, at, &mut buf[..n], false, failed)? {
                Got::Data(t) => {
                    good.0 += n as f64;
                    good.1 += t.as_secs_f64();
                    d.saved.fetch_add(n as u64, Relaxed);
                }
                _ => {
                    let (i, done) = blocks.at;
                    let end = ranges[i].0 + ranges[i].1;
                    let mut failed = Vec::new();
                    let mut todo = vec![(at, end)];
                    if n as u64 <= BIG {
                        failed.push((at, at + n as u64));
                        todo[0].0 = ranges[i].0 + done;
                    }
                    todo.extend(ranges[i + 1..].iter().map(|r| (r.0, r.0 + r.1)));
                    todo.retain(|r| r.0 < r.1);
                    let mut r = Reader { src, d, emit, buf, held: Vec::new(), held_at: 0, good };
                    return r.rescue(todo, failed);
                }
            },
        }
        emit(at, &buf[..n])?;
        // The disk is back: several reads again.
        if again {
            readers = src.readers();
        }
    }
    if let Some(d) = damage {
        d.set(Phase::Done);
    }
    Ok(())
}

impl Reader<'_> {
    fn flush(&mut self) -> io::Result<()> {
        if !self.held.is_empty() {
            (self.emit)(self.held_at, &self.held)?;
            self.held.clear();
        }
        Ok(())
    }

    /// Passes on `buf[..n]`, joined with its neighbours where possible.
    fn put(&mut self, at: u64, n: usize) -> io::Result<()> {
        self.d.saved.fetch_add(n as u64, Relaxed);
        if self.held.len() + n > GATHER || (at != self.held_at + self.held.len() as u64 && at + n as u64 != self.held_at) {
            self.flush()?;
        }
        if self.held.is_empty() {
            self.held_at = at;
            self.held.extend_from_slice(&self.buf[..n]);
        } else if at + n as u64 == self.held_at {
            self.held.splice(0..0, self.buf[..n].iter().copied());
            self.held_at = at;
        } else {
            self.held.extend_from_slice(&self.buf[..n]);
        }
        Ok(())
    }

    /// Reads one piece and passes it on. None = bad.
    fn piece(&mut self, at: u64, n: u64, late: bool) -> io::Result<Option<Got>> {
        Ok(match self.d.read(self.src, at, &mut self.buf[..n as usize], late, None)? {
            Got::Data(t) => {
                self.put(at, n as usize)?;
                Some(Got::Data(t))
            }
            Got::Bad => None,
            Got::GaveUp => Some(Got::GaveUp),
        })
    }

    fn rescue(&mut self, todo: Ranges, mut failed: Ranges) -> io::Result<()> {
        self.d.set(Phase::Good);
        let (first, rest) = cut(&todo, &merged(self.d.first.iter().map(|r| (r.0, r.0 + r.1)).collect()));
        let mut skipped = Vec::new();
        // The failed block at the start already counts as the first skip.
        let hurt = failed.last().map(|r| r.1);
        self.forward(&first, None, &mut skipped, &mut failed)?;
        self.forward(&rest, hurt, &mut skipped, &mut failed)?;
        let mut untried = self.backward(merged(skipped), &mut failed)?;
        self.flush()?;
        if !failed.is_empty() || !untried.is_empty() {
            self.d.healthy_saved.store(true, Relaxed);
            self.d.set(Phase::Damaged);
            failed.sort_unstable();
            let (mut inner, mut units) = (Vec::new(), Vec::new());
            let around = merged(failed.iter().chain(&untried).copied().collect());
            self.trim(&mut failed, &around, &mut inner, &mut units)?;
            self.sweep(&mut untried, &mut failed)?;
            let around = merged(failed.iter().chain(&untried).chain(&inner).chain(&units).copied().collect());
            self.trim(&mut failed, &around, &mut inner, &mut units)?;
            self.scrape(&mut inner, &mut units)?;
            // Old disks: the healthy small sectors around the bad one.
            if self.d.physical < UNIT {
                let mut bad = Vec::new();
                self.each(&mut units, self.d.physical, &mut bad)?;
                units.extend(bad);
            }
            for _ in 0..RETRIES {
                let mut bad = Vec::new();
                self.each(&mut units, self.d.physical.min(UNIT), &mut bad)?;
                units.extend(bad);
            }
            self.flush()?;
            let bad = merged(failed.iter().chain(&untried).chain(&inner).chain(&units).copied().collect());
            for &r in &bad {
                let (d, emit) = (self.d, &mut *self.emit);
                d.mend(self.src, r, &bad, &mut |at, b| {
                    d.saved.fetch_add(b.len() as u64, Relaxed);
                    emit(at, b)
                })?;
            }
        }
        self.flush()?;
        self.d.set(Phase::Done);
        Ok(())
    }

    /// Forward over `list`, jumping further ahead the more blocks in a row fail.
    fn forward(&mut self, list: &Ranges, hurt: Option<u64>, skipped: &mut Ranges, failed: &mut Ranges) -> io::Result<()> {
        let mut skip = if hurt.is_some() { BIG } else { 0 };
        let mut resume = hurt.map_or(0, |h| h + skip);
        for &(a, b) in list {
            let mut at = a;
            while at < b {
                if at < resume {
                    let to = resume.min(b);
                    skipped.push((at, to));
                    at = to;
                    continue;
                }
                let n = (b - at).min(BIG);
                let bad = match self.piece(at, n, false)? {
                    Some(Got::Data(t)) => {
                        let rate = n as f64 / t.as_secs_f64().max(1e-6);
                        let usual = self.good.0 / self.good.1.max(1e-6);
                        let slow = t.as_secs_f64() > 0.5 && rate < SLOW && rate < usual / 10.0;
                        if !slow {
                            self.good.0 += n as f64;
                            self.good.1 += t.as_secs_f64();
                        }
                        slow
                    }
                    _ => {
                        failed.push((at, at + n));
                        true
                    }
                };
                at += n;
                skip = if bad { (skip * 2).clamp(BIG, MAX_SKIP) } else { 0 };
                resume = at + skip;
            }
        }
        Ok(())
    }

    /// Backward into every skipped area up to its first bad block. Returns what is left.
    fn backward(&mut self, list: Ranges, failed: &mut Ranges) -> io::Result<Ranges> {
        let mut left = Vec::new();
        for &(a, b) in list.iter().rev() {
            let mut end = b;
            while end > a {
                let n = (end - a).min(BIG);
                end -= n;
                if self.piece(end, n, false)?.is_none() {
                    failed.push((end, end + n));
                    if end > a {
                        left.push((a, end));
                    }
                    break;
                }
            }
        }
        left.reverse();
        Ok(left)
    }

    /// From the healthy edges of failed blocks inwards, up to the first bad unit. `failed` keeps
    /// only what there was no time for.
    fn trim(&mut self, failed: &mut Ranges, around: &Ranges, inner: &mut Ranges, units: &mut Ranges) -> io::Result<()> {
        while let Some((mut a, mut b)) = failed.pop() {
            // An edge is healthy unless another damaged range touches it.
            let k = around.partition_point(|r| r.1 <= a);
            let (left, right) = around.get(k).map_or((true, true), |r| (r.0 == a, r.1 == b));
            for from_left in [true, false] {
                if !(if from_left { left } else { right }) {
                    continue;
                }
                while a < b {
                    if self.d.stop() {
                        failed.push((a, b));
                        return Ok(());
                    }
                    let (at, n) = if from_left { (a, (UNIT - a % UNIT).min(b - a)) } else { last_unit(a, b, UNIT) };
                    let got = self.piece(at, n, true)?;
                    if matches!(got, Some(Got::GaveUp)) {
                        failed.push((a, b));
                        return Ok(());
                    }
                    if from_left {
                        a += n;
                    } else {
                        b -= n;
                    }
                    if got.is_none() {
                        units.push((at, at + n));
                        break;
                    }
                }
            }
            if a < b {
                inner.push((a, b));
            }
        }
        Ok(())
    }

    /// The areas nobody read yet, in big blocks.
    fn sweep(&mut self, untried: &mut Ranges, failed: &mut Ranges) -> io::Result<()> {
        self.each(untried, BIG, failed)
    }

    fn scrape(&mut self, inner: &mut Ranges, units: &mut Ranges) -> io::Result<()> {
        inner.sort_unstable();
        self.each(inner, UNIT, units)
    }

    /// Reads all of `list` in aligned pieces of `step`; bad ones go to `bad`. `list` keeps only
    /// what there was no time for.
    fn each(&mut self, list: &mut Ranges, step: u64, bad: &mut Ranges) -> io::Result<()> {
        for i in 0..list.len() {
            let b = list[i].1;
            while list[i].0 < b {
                let at = list[i].0;
                let n = (step - at % step).min(b - at);
                if self.d.stop() {
                    list.retain(|r| r.0 < r.1);
                    return Ok(());
                }
                match self.piece(at, n, true)? {
                    Some(Got::GaveUp) => {
                        list.retain(|r| r.0 < r.1);
                        return Ok(());
                    }
                    Some(_) => {}
                    None => bad.push((at, at + n)),
                }
                list[i].0 += n;
            }
        }
        list.clear();
        Ok(())
    }
}

/// The last aligned piece of `[a, b)`: offset and length.
fn last_unit(a: u64, b: u64, unit: u64) -> (u64, u64) {
    let at = ((b - 1) / unit * unit).max(a);
    (at, b - at)
}

// ---------------------------------------------------------------- in place

/// For readers that need the data in order (Macrium images): a block with bad sectors is read in
/// small pieces on the spot, from both ends inwards first. What cannot be read is zero and listed
/// in `Damage::lost`. When the time is up, failed blocks are given up as a whole.
pub struct BadSectorSource<S: BlockSource> {
    inner: S,
    damage: Arc<Damage>,
}

impl<S: BlockSource> BadSectorSource<S> {
    pub fn new(inner: S, damage: Arc<Damage>) -> BadSectorSource<S> {
        damage.in_place.store(true, Relaxed);
        BadSectorSource { inner, damage }
    }

    /// Reads one unit into its place: read or not; None = no time left.
    fn unit(&mut self, off: u64, buf: &mut [u8], at: usize, n: usize) -> io::Result<Option<bool>> {
        let d = self.damage.clone();
        for _ in 0..=RETRIES {
            if d.stop() {
                return Ok(None);
            }
            match d.read(&mut self.inner, off + at as u64, &mut buf[at..at + n], true, None)? {
                Got::Data(_) => return Ok(Some(true)),
                Got::GaveUp => return Ok(None),
                Got::Bad => {}
            }
        }
        buf[at..at + n].fill(0);
        Ok(Some(false))
    }
}

impl<S: BlockSource> BlockSource for BadSectorSource<S> {
    fn size(&self) -> u64 {
        self.inner.size()
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let d = self.damage.clone();
        if matches!(d.read(&mut self.inner, off, buf, false, None)?, Got::Data(_)) {
            return Ok(());
        }
        let before = d.phase.swap(Phase::Damaged as u8, Relaxed);
        let step = UNIT.min(d.physical.max(512));
        let (mut a, mut b) = (0usize, buf.len());
        let mut time = true;
        'ends: for from_left in [true, false, true] {
            // The third round takes whatever is left in the middle.
            let middle = from_left && a > 0 && b < buf.len();
            while a < b {
                let (at, n) = if from_left {
                    (a, ((step - (off + a as u64) % step) as usize).min(b - a))
                } else {
                    let (at, n) = last_unit(off + a as u64, off + b as u64, step);
                    ((at - off) as usize, n as usize)
                };
                let Some(ok) = self.unit(off, buf, at, n)? else {
                    time = false;
                    break 'ends;
                };
                if from_left {
                    a += n;
                } else {
                    b -= n;
                }
                if !ok {
                    let r = (off + at as u64, off + (at + n) as u64);
                    d.mend(&mut self.inner, r, &vec![r], &mut |o, b| {
                        buf[(o - off) as usize..(o - off) as usize + b.len()].copy_from_slice(b);
                        Ok(())
                    })?;
                    if !middle {
                        break;
                    }
                }
            }
        }
        if !time || a < b {
            buf[a..b].fill(0);
            let r = (off + a as u64, off + b as u64);
            d.mend(&mut self.inner, r, &vec![r], &mut |o, b| {
                buf[(o - off) as usize..(o - off) as usize + b.len()].copy_from_slice(b);
                Ok(())
            })?;
        }
        d.phase.store(if before == Phase::Healthy as u8 { Phase::Good as u8 } else { before }, Relaxed);
        Ok(())
    }

    fn reopen(&mut self) -> io::Result<()> {
        self.inner.reopen()
    }
}
