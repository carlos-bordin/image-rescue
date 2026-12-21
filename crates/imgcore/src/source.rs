//! Reading the source disk: the `BlockSource` abstraction and the extent stream that
//! turns Data extents into the used stream S while detecting long runs of zeros.

use crate::error::{Error, Result};
use crate::format::{Extent, ExtentKind};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};

pub trait BlockSource: Send {
    fn size(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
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

/// Shared handle to the final extent list the stream builds as it reads.
pub type SharedExtents = Arc<Mutex<Vec<Extent>>>;

/// `Read` over the used stream S. Reads every Data extent from the source in order,
/// removes long zero runs (recording them as Zero extents) and records the final
/// extent list in `out`.
pub struct ExtentStream {
    src: Box<dyn BlockSource>,
    input: std::vec::IntoIter<Extent>,
    cur: Option<(u64, u64)>, // (next offset to read, remaining bytes)
    zero_run: u64,
    zero_run_off: u64,
    zero_emitted: bool,
    seg: Vec<u8>,
    ready: Vec<u8>,
    ready_pos: usize,
    out: SharedExtents,
    done: bool,
}

impl ExtentStream {
    pub fn new(src: Box<dyn BlockSource>, extents: Vec<Extent>) -> (ExtentStream, SharedExtents) {
        let out: SharedExtents = Arc::new(Mutex::new(Vec::new()));
        (
            ExtentStream {
                src,
                input: extents.into_iter(),
                cur: None,
                zero_run: 0,
                zero_run_off: 0,
                zero_emitted: false,
                seg: vec![0u8; SEGMENT],
                ready: Vec::with_capacity(SEGMENT),
                ready_pos: 0,
                out: out.clone(),
                done: false,
            },
            out,
        )
    }

    fn flush_pending_zeros_as_data(&mut self) {
        if self.zero_run > 0 && !self.zero_emitted {
            let n = self.zero_run as usize;
            self.ready.resize(self.ready.len() + n, 0);
            push_extent(
                &mut self.out.lock().unwrap(),
                self.zero_run_off,
                self.zero_run,
                ExtentKind::Data,
            );
        }
        self.zero_run = 0;
        self.zero_emitted = false;
    }

    /// Produces more data into `ready`. Returns false when the input is exhausted.
    fn fill(&mut self) -> io::Result<bool> {
        self.ready.clear();
        self.ready_pos = 0;
        loop {
            let (pos, remaining) = match self.cur {
                Some(c) => c,
                None => match self.input.next() {
                    None => return Ok(false),
                    Some(e) if e.kind != ExtentKind::Data => {
                        push_extent(&mut self.out.lock().unwrap(), e.offset, e.len, e.kind);
                        continue;
                    }
                    Some(e) => {
                        self.cur = Some((e.offset, e.len));
                        self.zero_run = 0;
                        self.zero_emitted = false;
                        (e.offset, e.len)
                    }
                },
            };
            let take = (remaining as usize).min(SEGMENT);
            self.src.read_at(pos, &mut self.seg[..take])?;
            let mut at = 0usize;
            while at < take {
                let n = BLOCK.min(take - at);
                let is_zero = self.seg[at..at + n] == ZEROS[..n];
                let disk_off = pos + at as u64;
                if is_zero {
                    if self.zero_run == 0 {
                        self.zero_run_off = disk_off;
                    }
                    self.zero_run += n as u64;
                    if self.zero_emitted {
                        push_extent(&mut self.out.lock().unwrap(), disk_off, n as u64, ExtentKind::Zero);
                    } else if self.zero_run >= ZERO_RUN_MIN {
                        self.zero_emitted = true;
                        push_extent(
                            &mut self.out.lock().unwrap(),
                            self.zero_run_off,
                            self.zero_run,
                            ExtentKind::Zero,
                        );
                    }
                } else {
                    self.flush_pending_zeros_as_data();
                    self.ready.extend_from_slice(&self.seg[at..at + n]);
                    push_extent(&mut self.out.lock().unwrap(), disk_off, n as u64, ExtentKind::Data);
                }
                at += n;
            }
            let remaining = remaining - take as u64;
            if remaining == 0 {
                self.flush_pending_zeros_as_data();
                self.cur = None;
            } else {
                self.cur = Some((pos + take as u64, remaining));
            }
            if !self.ready.is_empty() {
                return Ok(true);
            }
            // Segment was all zero-run: keep going.
        }
    }
}

/// Runs an `ExtentStream` on its own thread, up to `depth` blocks (1 MiB) ahead of the reader.
/// Dropping it stops and joins the thread, so the source is closed afterwards.
pub struct ReadAhead {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    cur: Vec<u8>,
    pos: usize,
}

impl ReadAhead {
    pub fn new(mut stream: ExtentStream, depth: usize) -> ReadAhead {
        let (tx, rx) = sync_channel(depth);
        let thread = std::thread::spawn(move || loop {
            let item = match stream.fill() {
                Ok(true) => Ok(std::mem::replace(&mut stream.ready, Vec::with_capacity(SEGMENT))),
                Ok(false) => return,
                Err(e) => Err(e),
            };
            let failed = item.is_err();
            if tx.send(item).is_err() || failed {
                return;
            }
        });
        ReadAhead { rx: Some(rx), thread: Some(thread), cur: Vec::new(), pos: 0 }
    }
}

impl Read for ReadAhead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos == self.cur.len() {
            match self.rx.as_ref().and_then(|rx| rx.recv().ok()) {
                Some(b) => {
                    self.cur = b?;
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

impl Drop for ReadAhead {
    fn drop(&mut self) {
        self.rx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Unreadable ranges of the source `(offset, length)`, in the order found.
pub type BadRanges = Arc<Mutex<Vec<(u64, u64)>>>;

/// Wraps a source with bad sectors: a failed read is repeated in smaller and smaller pieces, so
/// only the sectors that really cannot be read are lost. They read as zeros and are recorded.
/// Only errors that mean "bad sector" are handled; a source that went away, or more than
/// `limit` unreadable bytes, still fails.
pub struct BadSectorSource<S: BlockSource> {
    inner: S,
    sector: usize,
    limit: u64,
    bad: BadRanges,
    lost: u64,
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

impl<S: BlockSource> BadSectorSource<S> {
    pub fn new(inner: S, sector: u32, limit: u64) -> (BadSectorSource<S>, BadRanges) {
        let bad = BadRanges::default();
        (BadSectorSource { inner, sector: sector.max(512) as usize, limit, bad: bad.clone(), lost: 0 }, bad)
    }

    fn read_split(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let e = match self.inner.read_at(offset, buf) {
            Ok(()) => return Ok(()),
            Err(e) if is_bad_sector(&e) => e,
            Err(e) => return Err(e),
        };
        let step = match buf.len() {
            n if n > 64 << 10 => 64 << 10,
            n if n > self.sector => self.sector,
            n => {
                // One sector: two more tries, then it is lost.
                for _ in 0..2 {
                    if self.inner.read_at(offset, buf).is_ok() {
                        return Ok(());
                    }
                }
                buf.fill(0);
                self.lost += n as u64;
                let mut g = self.bad.lock().unwrap();
                match g.last_mut() {
                    Some(l) if l.0 + l.1 == offset => l.1 += n as u64,
                    _ => g.push((offset, n as u64)),
                }
                if self.lost > self.limit {
                    return Err(io::Error::other(format!("too much of the disk is unreadable (more than {} bytes): {e}", self.limit)));
                }
                return Ok(());
            }
        };
        // Pieces start on multiples of `step`.
        let mut at = 0usize;
        while at < buf.len() {
            let to_edge = step - (offset + at as u64) as usize % step;
            let n = to_edge.min(buf.len() - at);
            self.read_split(offset + at as u64, &mut buf[at..at + n])?;
            at += n;
        }
        Ok(())
    }
}

impl<S: BlockSource> BlockSource for BadSectorSource<S> {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_split(offset, buf)
    }
}

impl Read for ExtentStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.ready_pos < self.ready.len() {
                let n = (self.ready.len() - self.ready_pos).min(buf.len());
                buf[..n].copy_from_slice(&self.ready[self.ready_pos..self.ready_pos + n]);
                self.ready_pos += n;
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            if !self.fill()? {
                self.done = true;
                return Ok(0);
            }
        }
    }
}
