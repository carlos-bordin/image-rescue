//! Reading the source disk: the `BlockSource` abstraction and the extent stream that
//! turns Data extents into the used stream S while detecting long runs of zeros.

use crate::error::{Error, Result};
use crate::format::{Extent, ExtentKind};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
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
