//! Reading the source disk: the `BlockSource` abstraction and the extent stream that
//! turns Data extents into the used stream S while detecting long runs of zeros.

use crate::damaged::{read_ranges, Damage, Phase};
use crate::error::{Error, Result};
use crate::format::{Extent, ExtentKind};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};

pub trait BlockSource: Send {
    fn size(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Opens the source again after it went away (`damaged::SourceGone`). `Unsupported` = it
    /// will never come back, `Interrupted` = cancelled; other errors = not back yet.
    fn reopen(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// More readers of the same source, to have several reads under way (`damaged::read_ranges`).
    /// Empty = one read at a time, which suits hard disks.
    fn readers(&self) -> Vec<Box<dyn BlockSource>> {
        Vec::new()
    }
}

impl BlockSource for Box<dyn BlockSource> {
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_at(offset, buf)
    }
    fn reopen(&mut self) -> io::Result<()> {
        (**self).reopen()
    }
    fn readers(&self) -> Vec<Box<dyn BlockSource>> {
        (**self).readers()
    }
}

/// A plain file (raw image, VHD-style flat file) used as a source.
pub struct FileSource {
    f: File,
    size: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> io::Result<FileSource> {
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        Ok(FileSource { f, size })
    }
}

impl BlockSource for FileSource {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.f.seek(SeekFrom::Start(offset))?;
        self.f.read_exact(buf)
    }
}

/// In-memory source, mostly for tests.
pub struct MemSource(pub Vec<u8>);

impl BlockSource for MemSource {
    fn size(&self) -> u64 {
        self.0.len() as u64
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let o = offset as usize;
        let end = o
            .checked_add(buf.len())
            .filter(|&e| e <= self.0.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "read past end"))?;
        buf.copy_from_slice(&self.0[o..end]);
        Ok(())
    }
}

/// Checks that extents are non-empty, contiguous from 0 and end exactly at `disk_size`.
pub fn validate_extents(extents: &[Extent], disk_size: u64) -> Result<()> {
    let mut at = 0u64;
    for e in extents {
        if e.len == 0 {
            return Err(Error::Invalid("zero-length extent".into()));
        }
        if e.offset != at {
            return Err(Error::Invalid(format!(
                "extents are not contiguous at offset {at} (next starts at {})",
                e.offset
            )));
        }
        at = e
            .offset
            .checked_add(e.len)
            .ok_or_else(|| Error::Invalid("extent overflows".into()))?;
    }
    if at != disk_size {
        return Err(Error::Invalid(format!(
            "extents cover {at} bytes but the disk has {disk_size}"
        )));
    }
    Ok(())
}

const SEGMENT: usize = 1 << 20;
const BLOCK: usize = 4096;
/// Zero runs at least this long inside Data become Zero extents.
pub const ZERO_RUN_MIN: u64 = 64 * 1024;

static ZEROS: [u8; BLOCK] = [0u8; BLOCK];

fn push_extent(out: &mut Vec<Extent>, offset: u64, len: u64, kind: ExtentKind) {
    if len == 0 {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.kind == kind && last.end() == offset {
            last.len += len;
            return;
        }
    }
    out.push(Extent { offset, len, kind });
}

/// Turns what is read into the used stream S: long zero runs become Zero extents, the rest is
/// data. Works on one stretch of adjoining pieces at a time.
struct ZeroFilter {
    next: u64,
    run: u64,
    run_off: u64,
    run_known: bool,
    ready: Vec<u8>,
    extents: Vec<Extent>,
    /// Bytes in long zero runs so far.
    zeros: Arc<AtomicU64>,
}

impl ZeroFilter {
    /// Ends a stretch: a zero run too short for a Zero extent is data.
    fn end(&mut self) {
        if self.run > 0 && !self.run_known {
            self.ready.resize(self.ready.len() + self.run as usize, 0);
            push_extent(&mut self.extents, self.run_off, self.run, ExtentKind::Data);
        }
        self.run = 0;
        self.run_known = false;
    }

    fn push(&mut self, mut off: u64, data: &[u8]) {
        for b in data.chunks(BLOCK) {
            let n = b.len() as u64;
            if *b == ZEROS[..b.len()] {
                if self.run == 0 {
                    self.run_off = off;
                }
                self.run += n;
                if self.run_known {
                    push_extent(&mut self.extents, off, n, ExtentKind::Zero);
                    self.zeros.fetch_add(n, Relaxed);
                } else if self.run >= ZERO_RUN_MIN {
                    self.zeros.fetch_add(self.run, Relaxed);
                    self.run_known = true;
                    push_extent(&mut self.extents, self.run_off, self.run, ExtentKind::Zero);
                }
            } else {
                self.end();
                self.ready.extend_from_slice(b);
                push_extent(&mut self.extents, off, n, ExtentKind::Data);
            }
            off += n;
        }
        self.next = off;
    }
}

struct Piece {
    /// Disk offset of a new segment that starts with this piece.
    segment: Option<u64>,
    data: Vec<u8>,
}

/// `Read` over the used stream S, read ahead on its own thread. A healthy disk gives one segment
/// with everything in disk order. After a bad sector, areas arrive out of order: each one is a
/// segment of its own (`next_segment`), to be put in disk order by its offset at the end.
/// Dropping it stops and joins the thread, so the source is closed afterwards.
pub(crate) struct UsedStream {
    rx: Option<Receiver<io::Result<Piece>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    damage: Option<Arc<Damage>>,
    cur: Vec<u8>,
    pos: usize,
    next: Option<Piece>,
    found: Arc<Mutex<Vec<Extent>>>,
    other: Vec<Extent>,
    /// Bytes read that are not in S because they became Zero extents (for the progress).
    pub zeros: Arc<AtomicU64>,
}

impl UsedStream {
    /// Reads up to `depth` pieces ahead.
    pub fn new(mut src: Box<dyn BlockSource>, extents: Vec<Extent>, damage: Option<Arc<Damage>>, depth: usize) -> UsedStream {
        let (tx, rx) = sync_channel(depth);
        let found: Arc<Mutex<Vec<Extent>>> = Arc::default();
        let (data, other): (Vec<Extent>, Vec<Extent>) = extents.into_iter().partition(|e| e.kind == ExtentKind::Data);
        let ranges: Vec<(u64, u64)> = data.iter().map(|e| (e.offset, e.len)).collect();
        let zeros: Arc<AtomicU64> = Arc::default();
        let (d, f, zc) = (damage.clone(), found.clone(), zeros.clone());
        let thread = std::thread::spawn(move || {
            let mut z = ZeroFilter { next: 0, run: 0, run_off: 0, run_known: false, ready: Vec::new(), extents: Vec::new(), zeros: zc };
            let mut segment = Some(0);
            let stopped = || io::Error::from(io::ErrorKind::BrokenPipe);
            let r = read_ranges(&mut *src, &ranges, SEGMENT, d.as_deref(), &mut |at, b| {
                if at != z.next {
                    z.end();
                    if d.as_ref().is_some_and(|d| d.status().phase != Phase::Healthy) {
                        if !z.ready.is_empty() {
                            tx.send(Ok(Piece { segment: segment.take(), data: std::mem::take(&mut z.ready) })).map_err(|_| stopped())?;
                        }
                        segment = Some(at);
                    }
                }
                z.push(at, b);
                // Small extents are collected: each piece costs a buffer and a thread hand-over.
                if z.ready.len() >= SEGMENT / 2 {
                    let data = std::mem::replace(&mut z.ready, Vec::with_capacity(SEGMENT));
                    tx.send(Ok(Piece { segment: segment.take(), data })).map_err(|_| stopped())?;
                }
                Ok(())
            });
            z.end();
            *f.lock().unwrap() = z.extents;
            let last = match r {
                Ok(()) if z.ready.is_empty() => return,
                Ok(()) => Ok(Piece { segment: segment.take(), data: z.ready }),
                Err(e) => Err(e),
            };
            let _ = tx.send(last);
        });
        UsedStream { rx: Some(rx), thread: Some(thread), damage, cur: Vec::new(), pos: 0, next: None, found, other, zeros }
    }

    fn receive(&mut self) -> io::Result<Option<Piece>> {
        self.rx.as_ref().and_then(|rx| rx.recv().ok()).transpose()
    }

    /// Goes to the next segment (the current one must be read to its end): its disk offset, or
    /// None when all is read.
    pub fn next_segment(&mut self) -> io::Result<Option<u64>> {
        if self.next.is_none() {
            self.next = self.receive()?;
        }
        Ok(self.next.take().map(|p| {
            self.cur = p.data;
            self.pos = 0;
            p.segment.unwrap_or(0)
        }))
    }

    /// The final extent list, once everything is read: unreadable ranges are Zero.
    pub fn extents(mut self) -> Vec<Extent> {
        self.join();
        let mut all = std::mem::take(&mut self.other);
        all.append(&mut self.found.lock().unwrap());
        if let Some(d) = &self.damage {
            all.extend(d.lost().into_iter().map(|(o, l)| Extent::new(o, l, ExtentKind::Zero)));
        }
        all.sort_unstable_by_key(|e| e.offset);
        let mut out = Vec::with_capacity(all.len());
        for e in all {
            push_extent(&mut out, e.offset, e.len, e.kind);
        }
        out
    }

    fn join(&mut self) {
        self.rx = None;
        if let Some(d) = &self.damage {
            d.abort();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Read for UsedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.next.is_some() {
            return Ok(0);
        }
        while self.pos == self.cur.len() {
            match self.receive()? {
                Some(p) if p.segment.is_some() => {
                    self.next = Some(p);
                    return Ok(0);
                }
                Some(p) => {
                    self.cur = p.data;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
        let n = (self.cur.len() - self.pos).min(buf.len());
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Drop for UsedStream {
    fn drop(&mut self) {
        self.join();
    }
}

/// Errors that mean the medium could not be read at that place: 23 CRC, 27 sector not found,
/// 30 read fault, 121 timeout, 483 device hardware error, 1117 I/O device error. The last
/// three also come from a disk that is going away: the caller checks that it still answers.
pub fn is_bad_sector(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(23 | 27 | 30 | 121 | 483 | 1117)) || e.get_ref().is_some_and(|i| i.is::<BadSector>())
}

/// Marks a wrapped error as "bad sector" when the original code is lost in a longer message.
#[derive(Debug)]
pub struct BadSector(pub String);

impl std::fmt::Display for BadSector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadSector {}
