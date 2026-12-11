//! Byte-granular `BlockSink` over a device that only accepts sector-aligned I/O.
//!
//! Restore placements follow CDC chunk boundaries, so writes start and end anywhere.
//! `AlignedSink` combines contiguous writes in an aligned buffer and does
//! read-modify-write for partial head/tail sectors. Every device read/write it
//! issues is sector-aligned in offset, length and memory address (4096).

use crate::reader::BlockSink;
use std::io;

/// A device addressed in whole sectors (raw disk opened unbuffered, etc).
pub trait SectorDevice {
    fn sector_size(&self) -> usize;
    fn size(&self) -> u64;
    /// `offset` and `buf.len()` are multiples of `sector_size()`.
    fn read_sectors(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// `offset` and `buf.len()` are multiples of `sector_size()`.
    fn write_sectors(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    /// Make everything durable (called once from `BlockSink::finish`).
    fn flush(&mut self) -> io::Result<()>;
}

/// A zeroed heap buffer whose slice starts on a 4096-byte boundary.
pub struct AlignedBuf {
    raw: Vec<u8>,
    start: usize,
    len: usize,
}

impl AlignedBuf {
    pub fn new(len: usize) -> AlignedBuf {
        let raw = vec![0u8; len + 4096];
        let start = raw.as_ptr().align_offset(4096);
        AlignedBuf { raw, start, len }
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.raw[self.start..self.start + self.len]
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.raw[self.start..self.start + self.len]
    }
}

pub struct AlignedSink<D: SectorDevice> {
    dev: D,
    buf: AlignedBuf,
    tmp: AlignedBuf,
    s: u64,
    /// Sector-aligned disk offset of `buf[0]` while a run is pending.
    base: u64,
    /// Valid bytes in `buf` (pending run ends at `base + fill`).
    fill: usize,
    active: bool,
}

impl<D: SectorDevice> AlignedSink<D> {
    /// `buf_bytes` is rounded up to a whole number of sectors (min one sector).
    pub fn new(dev: D, buf_bytes: usize) -> AlignedSink<D> {
        let s = dev.sector_size();
        assert!(s > 0 && s.is_power_of_two() && s <= 4096, "unsupported sector size {s}");
        let cap = buf_bytes.max(s).div_ceil(s) * s;
        AlignedSink {
            buf: AlignedBuf::new(cap),
            tmp: AlignedBuf::new(s),
            s: s as u64,
            dev,
            base: 0,
            fill: 0,
            active: false,
        }
    }

    pub fn device(&self) -> &D {
        &self.dev
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    fn cap(&self) -> usize {
        self.buf.len
    }

    fn start_run(&mut self, off: u64) -> io::Result<()> {
        self.base = off / self.s * self.s;
        self.fill = (off - self.base) as usize;
        if self.fill > 0 {
            let s = self.s as usize;
            self.dev.read_sectors(self.base, &mut self.buf.as_mut_slice()[..s])?;
        }
        self.active = true;
        Ok(())
    }

    /// Writes the pending run (tail sector via read-modify-write) and ends it.
    fn flush_run(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let s = self.s as usize;
        let full = self.fill / s * s;
        let rem = self.fill - full;
        let total = if rem > 0 {
            self.dev.read_sectors(self.base + full as u64, self.tmp.as_mut_slice())?;
            let t = &self.tmp.as_slice()[rem..s];
            self.buf.as_mut_slice()[full + rem..full + s].copy_from_slice(t);
            full + s
        } else {
            full
        };
        if total > 0 {
            self.dev.write_sectors(self.base, &self.buf.as_slice()[..total])?;
        }
        Ok(())
    }
}

impl<D: SectorDevice> BlockSink for AlignedSink<D> {
    fn write_at(&mut self, mut off: u64, mut data: &[u8]) -> io::Result<()> {
        let end = off.checked_add(data.len() as u64);
        if end.is_none_or(|e| e > self.dev.size()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "write past end of target"));
        }
        while !data.is_empty() {
            if !(self.active && off == self.base + self.fill as u64) {
                self.flush_run()?;
                self.start_run(off)?;
            }
            let n = (self.cap() - self.fill).min(data.len());
            self.buf.as_mut_slice()[self.fill..self.fill + n].copy_from_slice(&data[..n]);
            self.fill += n;
            off += n as u64;
            data = &data[n..];
            if self.fill == self.cap() {
                // Whole buffer is aligned and complete: write it, keep the run open.
                self.dev.write_sectors(self.base, self.buf.as_slice())?;
                self.base += self.cap() as u64;
                self.fill = 0;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.flush_run()?;
        self.dev.flush()
    }
}
