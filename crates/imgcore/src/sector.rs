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

/// Holds back everything written to the first MiB of the target (partition table) until all
/// other data is written and flushed. The first two sectors (MBR, GPT header) are cleared at
/// the start, so an interrupted job leaves a disk that shows no partitions, never one that
/// looks complete.
pub struct TableLast<'a> {
    inner: &'a mut dyn BlockSink,
    head: Vec<u8>,
    set: RangeSet,
    clear: usize,
    started: bool,
}

pub const TABLE_AREA: usize = 1 << 20;

impl<'a> TableLast<'a> {
    pub fn new(inner: &'a mut dyn BlockSink, sector: usize, target_size: u64) -> TableLast<'a> {
        let head = vec![0u8; (TABLE_AREA as u64).min(target_size) as usize];
        TableLast { inner, clear: (2 * sector).min(head.len()), head, set: RangeSet::default(), started: false }
    }
}

impl BlockSink for TableLast<'_> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if !self.started {
            self.started = true;
            self.inner.write_at(0, &vec![0u8; self.clear])?;
        }
        let held = (self.head.len() as u64).saturating_sub(offset).min(data.len() as u64) as usize;
        if held > 0 {
            let at = offset as usize;
            self.head[at..at + held].copy_from_slice(&data[..held]);
            self.set.add(offset, offset + held as u64);
        }
        if held < data.len() {
            self.inner.write_at(offset + held as u64, &data[held..])?;
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.inner.finish()?;
        self.set.normalize();
        // The two sectors that make the disk valid go last of all.
        let clear = self.clear as u64;
        for first in [false, true] {
            for &(a, b) in &self.set.v {
                let (a, b) = if first { (a, b.min(clear)) } else { (a.max(clear), b) };
                if a < b {
                    self.inner.write_at(a, &self.head[a as usize..b as usize])?;
                }
            }
            self.inner.finish()?;
        }
        Ok(())
    }
}

/// Read-back check: a `BlockSink` that, instead of writing, reads the same bytes from the
/// device and compares them. Feeding it the exact write stream of a restore (same remap)
/// proves the disk holds what was written. Contiguous writes are combined into runs of up to
/// `buf_bytes`; every device read is sector-aligned in offset, length and memory. The first
/// difference is an error naming the disk offset. `finish` does not flush the device.
pub struct CompareSink<D: SectorDevice> {
    dev: D,
    want: Vec<u8>,
    buf: AlignedBuf,
    start: u64,
    cap: usize,
    s: u64,
    compared: u64,
}

impl<D: SectorDevice> CompareSink<D> {
    pub fn new(dev: D, buf_bytes: usize) -> CompareSink<D> {
        let s = dev.sector_size();
        assert!(s > 0 && s.is_power_of_two() && s <= 4096, "unsupported sector size {s}");
        let cap = buf_bytes.max(s).div_ceil(s) * s;
        CompareSink { dev, want: Vec::with_capacity(cap), buf: AlignedBuf::new(cap + 2 * s), start: 0, cap, s: s as u64, compared: 0 }
    }

    /// Bytes compared so far (all equal, or `write_at`/`finish` would have failed).
    pub fn compared(&self) -> u64 {
        self.compared
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    fn check_run(&mut self) -> io::Result<()> {
        if self.want.is_empty() {
            return Ok(());
        }
        let a = self.start / self.s * self.s;
        let end = self.start + self.want.len() as u64;
        let b = end.div_ceil(self.s) * self.s;
        let n = (b - a) as usize;
        self.dev.read_sectors(a, &mut self.buf.as_mut_slice()[..n])?;
        let skip = (self.start - a) as usize;
        let got = &self.buf.as_slice()[skip..skip + self.want.len()];
        if got != self.want.as_slice() {
            let i = got.iter().zip(&self.want).position(|(x, y)| x != y).unwrap_or(0);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("read-back mismatch at disk offset {}: the disk does not hold what was written", self.start + i as u64),
            ));
        }
        self.compared += self.want.len() as u64;
        self.want.clear();
        Ok(())
    }
}

impl<D: SectorDevice> BlockSink for CompareSink<D> {
    fn write_at(&mut self, mut off: u64, mut data: &[u8]) -> io::Result<()> {
        let end = off.checked_add(data.len() as u64);
        if end.is_none_or(|e| e > self.dev.size()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "read-back past end of target"));
        }
        while !data.is_empty() {
            let contiguous = !self.want.is_empty() && off == self.start + self.want.len() as u64;
            if !contiguous || self.want.len() == self.cap {
                self.check_run()?;
                self.start = off;
            }
            let k = (self.cap - self.want.len()).min(data.len());
            self.want.extend_from_slice(&data[..k]);
            off += k as u64;
            data = &data[k..];
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<()> {
        self.check_run()
    }
}

/// Delta write: before each write, reads the same range from the device and writes only the
/// granules (64 KiB, or the rest of the range) that differ. The result on the device is the
/// same as a plain write; unchanged areas are not rewritten (slow disks, SSD wear). A granule
/// that cannot be read is written. With `enabled == false` every write passes straight on.
/// When most of what was compared differed (the disk holds something else), comparing stops
/// and the rest is written plainly (`stopped`): reading first would only double the I/O.
pub struct DeltaDevice<D: SectorDevice> {
    dev: D,
    enabled: bool,
    buf: AlignedBuf,
    /// Bytes compared / bytes written while comparing (both 0 when disabled).
    pub compared: u64,
    pub written: u64,
    /// Comparing stopped because most of the disk differed.
    pub stopped: bool,
    give_up_after: u64,
    /// Ranges found identical on the device (not rewritten) / ranges written, while
    /// enabled. A read-back may skip bytes that are in `equal` and not in `wrote`.
    pub equal: RangeSet,
    pub wrote: RangeSet,
}

pub const DELTA_GRANULE: usize = 64 << 10;

/// Bytes compared before deciding whether delta pays off.
pub const DELTA_GIVE_UP_AFTER: u64 = 1 << 30;

impl<D: SectorDevice> DeltaDevice<D> {
    pub fn new(dev: D, enabled: bool) -> DeltaDevice<D> {
        DeltaDevice {
            dev,
            enabled,
            buf: AlignedBuf::new(0),
            compared: 0,
            written: 0,
            stopped: false,
            give_up_after: DELTA_GIVE_UP_AFTER,
            equal: RangeSet::default(),
            wrote: RangeSet::default(),
        }
    }

    /// Changes the amount compared before the give-up check (tests).
    pub fn give_up_after(mut self, bytes: u64) -> DeltaDevice<D> {
        self.give_up_after = bytes;
        self
    }

    /// Delta was requested (it may have stopped since, see `stopped`).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn inner(&self) -> &D {
        &self.dev
    }

    pub fn into_inner(self) -> D {
        self.dev
    }

    /// Reads `off..off+len` into `self.buf`; per granule on error. Returns, per granule,
    /// whether it was read.
    fn read_old(&mut self, off: u64, len: usize) -> Vec<bool> {
        if self.buf.len < len {
            self.buf = AlignedBuf::new(len);
        }
        let n = len.div_ceil(DELTA_GRANULE);
        if self.dev.read_sectors(off, &mut self.buf.as_mut_slice()[..len]).is_ok() {
            return vec![true; n];
        }
        (0..n)
            .map(|g| {
                let a = g * DELTA_GRANULE;
                let b = (a + DELTA_GRANULE).min(len);
                self.dev.read_sectors(off + a as u64, &mut self.buf.as_mut_slice()[a..b]).is_ok()
            })
            .collect()
    }
}

impl<D: SectorDevice> SectorDevice for DeltaDevice<D> {
    fn sector_size(&self) -> usize {
        self.dev.sector_size()
    }
    fn size(&self) -> u64 {
        self.dev.size()
    }
    fn read_sectors(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.dev.read_sectors(offset, buf)
    }
    fn write_sectors(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.enabled {
            return self.dev.write_sectors(offset, buf);
        }
        // Checked once: past the threshold, more than half differed -> stop comparing.
        if !self.stopped && self.compared >= self.give_up_after && self.written * 2 > self.compared {
            self.stopped = true;
        }
        if self.stopped {
            self.wrote.add(offset, offset + buf.len() as u64);
            return self.dev.write_sectors(offset, buf);
        }
        let len = buf.len();
        let ok = self.read_old(offset, len);
        self.compared += len as u64;
        // Runs of differing granules, each written with one call. Granule starts are
        // multiples of 64 KiB from `buf`, so every slice keeps the buffer's alignment.
        let mut run: Option<usize> = None;
        for g in 0..=ok.len() {
            let differs = g < ok.len() && {
                let a = g * DELTA_GRANULE;
                let b = (a + DELTA_GRANULE).min(len);
                !ok[g] || self.buf.as_slice()[a..b] != buf[a..b]
            };
            if g < ok.len() && !differs {
                let a = g * DELTA_GRANULE;
                let b = (a + DELTA_GRANULE).min(len);
                self.equal.add(offset + a as u64, offset + b as u64);
            }
            match (differs, run) {
                (true, None) => run = Some(g),
                (false, Some(r)) => {
                    let a = r * DELTA_GRANULE;
                    let b = (g * DELTA_GRANULE).min(len);
                    self.dev.write_sectors(offset + a as u64, &buf[a..b])?;
                    self.wrote.add(offset + a as u64, offset + b as u64);
                    self.written += (b - a) as u64;
                    run = None;
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.dev.flush()
    }
}

/// A set of byte ranges `[a, b)`. Adding is cheap (touching ranges added in order merge on the
/// fly); `covers` / `intersects` work after `normalize`.
#[derive(Clone, Debug, Default)]
pub struct RangeSet {
    v: Vec<(u64, u64)>,
    sorted: bool,
}

impl RangeSet {
    pub fn add(&mut self, a: u64, b: u64) {
        if a >= b {
            return;
        }
        if let Some(last) = self.v.last_mut() {
            if last.1 == a {
                last.1 = b;
                return;
            }
        }
        self.v.push((a, b));
        self.sorted = false;
    }

    /// Sorts and merges overlapping / touching ranges.
    pub fn normalize(&mut self) {
        self.v.sort_unstable();
        let mut out: Vec<(u64, u64)> = Vec::with_capacity(self.v.len());
        for &(a, b) in &self.v {
            match out.last_mut() {
                Some(l) if a <= l.1 => l.1 = l.1.max(b),
                _ => out.push((a, b)),
            }
        }
        self.v = out;
        self.sorted = true;
    }

    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }

    /// `[a, b)` lies inside one range (call `normalize` first).
    pub fn covers(&self, a: u64, b: u64) -> bool {
        debug_assert!(self.sorted || self.v.len() < 2);
        let i = self.v.partition_point(|r| r.1 <= a);
        self.v.get(i).is_some_and(|r| r.0 <= a && b <= r.1)
    }

    /// `[a, b)` overlaps some range (call `normalize` first).
    pub fn intersects(&self, a: u64, b: u64) -> bool {
        debug_assert!(self.sorted || self.v.len() < 2);
        let i = self.v.partition_point(|r| r.1 <= a);
        self.v.get(i).is_some_and(|r| r.0 < b)
    }
}

/// One logical write: where, how long, first 16 bytes of its BLAKE3.
#[derive(Clone, Copy, Debug)]
pub struct WriteRec {
    pub off: u64,
    pub len: u32,
    pub hash: [u8; 16],
}

/// Largest piece one record covers (long writes are split, so read-back runs stay small).
const REC_MAX: usize = 1 << 20;

fn hash16(data: &[u8]) -> [u8; 16] {
    blake3::hash(data).as_bytes()[..16].try_into().unwrap()
}

/// Passes writes on and records a hash of each (`WriteRec`), so the disk can later be read
/// back and checked without producing the data again (no second decode of the image, no
/// second read of a clone source). Expects every target byte to be written once (feed it from
/// a masked `RemapSink`); overlapping writes make `verify_written` fail.
pub struct HashLog<'a> {
    inner: &'a mut dyn BlockSink,
    on: bool,
    pub recs: Vec<WriteRec>,
}

impl<'a> HashLog<'a> {
    pub fn new(inner: &'a mut dyn BlockSink) -> HashLog<'a> {
        HashLog { inner, on: true, recs: Vec::new() }
    }
    /// Passes writes on without recording anything (no read-back wanted).
    pub fn passthrough(inner: &'a mut dyn BlockSink) -> HashLog<'a> {
        HashLog { inner, on: false, recs: Vec::new() }
    }
}

impl BlockSink for HashLog<'_> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.inner.write_at(offset, data)?;
        let mut at = 0usize;
        while self.on && at < data.len() {
            let n = (data.len() - at).min(REC_MAX);
            self.recs.push(WriteRec { off: offset + at as u64, len: n as u32, hash: hash16(&data[at..at + n]) });
            at += n;
        }
        Ok(())
    }
    fn finish(&mut self) -> io::Result<()> {
        self.inner.finish()
    }
}

/// Outcome of `verify_written`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadBackStats {
    /// Bytes read from the device and found identical to what was written.
    pub compared: u64,
    /// Bytes not read again because delta write had just read and compared them.
    pub skipped: u64,
}

/// Reads back every recorded write from `dev` (sector-aligned, unbuffered runs of up to
/// `run_bytes`) and checks its hash. Records lying fully in `skip_equal` and not touching
/// `skip_wrote` are skipped (delta write found them identical and never wrote there). The
/// first mismatch is an error naming the disk range. `progress(done, total)`; `stop()` true =
/// cancelled (error `Interrupted`).
pub fn verify_written<D: SectorDevice>(
    dev: &mut D,
    mut recs: Vec<WriteRec>,
    skip_equal: Option<&RangeSet>,
    skip_wrote: Option<&RangeSet>,
    run_bytes: usize,
    progress: &mut dyn FnMut(u64, u64),
    stop: &dyn Fn() -> bool,
) -> io::Result<ReadBackStats> {
    recs.sort_unstable_by_key(|r| r.off);
    let mut end = 0u64;
    for r in &recs {
        if r.off < end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("internal: two writes overlap at disk offset {}; the read-back cannot check them", r.off),
            ));
        }
        end = r.off + r.len as u64;
    }
    let mut st = ReadBackStats::default();
    let skippable = |r: &WriteRec| {
        let (a, b) = (r.off, r.off + r.len as u64);
        skip_equal.is_some_and(|e| e.covers(a, b)) && !skip_wrote.is_some_and(|w| w.intersects(a, b))
    };
    let todo: Vec<WriteRec> = recs
        .into_iter()
        .filter(|r| {
            let s = skippable(r);
            if s {
                st.skipped += r.len as u64;
            }
            !s
        })
        .collect();
    let total: u64 = todo.iter().map(|r| r.len as u64).sum();
    let s = dev.sector_size() as u64;
    let cap = (run_bytes.max(REC_MAX) as u64).div_ceil(s) * s + 2 * s;
    let mut buf = AlignedBuf::new(cap as usize);
    let mut i = 0usize;
    while i < todo.len() {
        if stop() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        // One run: records that are close together and fit the buffer.
        let a = todo[i].off / s * s;
        let mut j = i;
        let mut b = a;
        while j < todo.len() {
            let r = &todo[j];
            let rb = (r.off + r.len as u64).div_ceil(s) * s;
            if j > i && (r.off > b + (64 << 10) || rb - a > cap) {
                break;
            }
            b = b.max(rb);
            j += 1;
        }
        let n = (b - a) as usize;
        dev.read_sectors(a, &mut buf.as_mut_slice()[..n])?;
        for r in &todo[i..j] {
            let k = (r.off - a) as usize;
            if hash16(&buf.as_slice()[k..k + r.len as usize]) != r.hash {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "read-back mismatch in disk range {}..{}: the disk does not hold what was written",
                        r.off,
                        r.off + r.len as u64
                    ),
                ));
            }
            st.compared += r.len as u64;
        }
        progress(st.compared, total);
        i = j;
    }
    Ok(st)
}
