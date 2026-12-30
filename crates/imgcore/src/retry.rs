//! A file that survives short network (SMB) drops and a USB drive being replugged: when a
//! read or write fails with a transient error, it waits, reopens the file by its path, seeks
//! back to where it was and repeats the operation (about two minutes in total before giving
//! up). Used for image files, which often live on a NAS or a USB drive.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Notify = Arc<dyn Fn(&str) + Send + Sync>;

static NOTIFY: Mutex<Option<Notify>> = Mutex::new(None);

/// Where "connection lost, retrying" messages go (the GUI log, the console).
pub fn set_notifier(f: Notify) {
    *NOTIFY.lock().unwrap() = Some(f);
}

static CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// The running job's cancel flag: waiting for the network stops as soon as it is set.
pub fn set_cancel(flag: Arc<AtomicBool>) {
    *CANCEL.lock().unwrap() = Some(flag);
}

fn cancelled() -> bool {
    CANCEL.lock().unwrap().as_ref().is_some_and(|f| f.load(Ordering::Relaxed))
}

fn notify(text: &str) {
    let f = NOTIFY.lock().unwrap().clone();
    match f {
        Some(f) => f(text),
        None => eprintln!("{text}"),
    }
}

/// Seconds to wait before each new attempt (about 2 minutes in total).
const WAITS: &[u64] = &[2, 3, 5, 10, 15, 25, 30, 30];

/// Errors worth waiting for: the network share or the drive went away for a moment.
pub fn transient(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    if matches!(e.kind(), ConnectionReset | ConnectionAborted | NotConnected | TimedOut | BrokenPipe) {
        return true;
    }
    // Windows: 21 not ready, 53 bad netpath, 54 network busy, 55 device gone, 59 unexpected
    // network error, 64 netname deleted, 67 bad net name, 121 semaphore timeout, 1167 device
    // not connected, 1225 refused, 1231/1232 unreachable, 1236 aborted, 2250 not connected,
    // 6 invalid handle (the handle died with the connection).
    matches!(e.raw_os_error(), Some(6 | 21 | 53 | 54 | 55 | 59 | 64 | 67 | 121 | 1167 | 1225 | 1231 | 1232 | 1236 | 2250))
}

pub struct RetryFile {
    path: PathBuf,
    f: File,
    pos: u64,
    write: bool,
    flags: u32,
    /// How to wait between attempts (tests replace it).
    sleeper: fn(u64),
    /// The last wait was in vain.
    gave_up: bool,
    /// Opened again while writing.
    reopened: bool,
}

/// Waits `s` seconds in short slices; returns early when the job is cancelled.
fn sleep_secs(s: u64) {
    for _ in 0..s * 4 {
        if cancelled() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

impl RetryFile {
    fn open_with(path: &Path, write: bool, create: bool, flags: u32) -> io::Result<File> {
        let mut o = std::fs::OpenOptions::new();
        o.read(true);
        if write {
            o.write(true);
            if create {
                o.create(true).truncate(true);
            }
        }
        #[cfg(windows)]
        if flags != 0 {
            use std::os::windows::fs::OpenOptionsExt;
            o.custom_flags(flags);
        }
        let _ = flags;
        o.open(path)
    }

    /// Opens for reading. `flags`: extra Windows open flags (e.g. no buffering), 0 = none.
    pub fn open(path: &Path, flags: u32) -> io::Result<RetryFile> {
        Ok(RetryFile { path: path.to_path_buf(), f: Self::open_with(path, false, false, flags)?, pos: 0, write: false, flags, sleeper: sleep_secs, gave_up: false, reopened: false })
    }

    /// Creates (truncates) for writing.
    pub fn create(path: &Path) -> io::Result<RetryFile> {
        Ok(RetryFile { path: path.to_path_buf(), f: Self::open_with(path, true, true, 0)?, pos: 0, write: true, flags: 0, sleeper: sleep_secs, gave_up: false, reopened: false })
    }

    /// Test hook: replaces the waiting.
    #[doc(hidden)]
    pub fn with_sleeper(mut self, f: fn(u64)) -> RetryFile {
        self.sleeper = f;
        self
    }

    /// Was the file opened again while it was written? What Windows had accepted before, but not yet
    /// written, can then be missing without any error: only reading the file back shows it.
    pub fn reopened(&self) -> bool {
        self.reopened
    }

    pub fn file(&self) -> &File {
        &self.f
    }

    fn again<T>(&mut self, what: &str, mut op: impl FnMut(&mut File) -> io::Result<T>) -> io::Result<T> {
        let mut tries = 0usize;
        // Waited in vain before (BufWriter writes once more when dropped): one try, no waiting.
        let limit = if self.gave_up { 0 } else { WAITS.len() };
        loop {
            let e = match op(&mut self.f) {
                Ok(v) => {
                    self.gave_up = false;
                    return Ok(v);
                }
                Err(e) if !transient(&e) || tries >= limit || cancelled() => {
                    self.gave_up |= transient(&e) && tries >= limit;
                    return Err(e);
                }
                Err(e) => e,
            };
            let wait = WAITS[tries];
            tries += 1;
            notify(&format!(
                "{} {}: {e}; waiting {wait} s and trying again ({tries} of {})",
                what,
                self.path.display(),
                WAITS.len()
            ));
            (self.sleeper)(wait);
            // Reopen (the old handle may be dead) and go back to where we were. A failure
            // here just counts as another failed attempt.
            if let Ok(mut f) = Self::open_with(&self.path, self.write, false, self.flags) {
                if f.seek(SeekFrom::Start(self.pos)).is_ok() {
                    self.f = f;
                    self.reopened |= self.write;
                }
            }
        }
    }

    pub fn sync_all(&mut self) -> io::Result<()> {
        self.again("flushing", |f| f.sync_all())
    }
}

impl Read for RetryFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.again("reading", |f| f.read(buf))?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for RetryFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.again("writing", |f| f.write(buf))?;
        self.pos += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.again("writing", |f| f.flush())
    }
}

impl Seek for RetryFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = self.again("seeking in", |f| f.seek(to))?;
        self.pos = p;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_network_errors() {
        assert!(transient(&io::Error::from_raw_os_error(64)));
        assert!(transient(&io::Error::from_raw_os_error(1231)));
        assert!(transient(&io::Error::new(io::ErrorKind::ConnectionReset, "x")));
        assert!(!transient(&io::Error::from_raw_os_error(5))); // access denied
        assert!(!transient(&io::Error::from_raw_os_error(112))); // disk full
        assert!(!transient(&io::Error::new(io::ErrorKind::InvalidData, "x")));
    }

    #[test]
    fn reads_and_writes_like_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        let mut w = RetryFile::create(&p).unwrap();
        w.write_all(b"hello world").unwrap();
        w.sync_all().unwrap();
        drop(w);
        let mut r = RetryFile::open(&p, 0).unwrap();
        r.seek(SeekFrom::Start(6)).unwrap();
        let mut s = String::new();
        r.read_to_string(&mut s).unwrap();
        assert_eq!(s, "world");
    }

    /// The drive drops out and what it had not written yet is gone: every call succeeds, the file has a hole.
    #[test]
    fn a_dropout_while_writing_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        let mut w = RetryFile::create(&p).unwrap().with_sleeper(|_| {});
        w.write_all(&[7; 1000]).unwrap();
        assert!(!w.reopened());
        let mut dead = true;
        w.again("writing", |f| {
            if std::mem::take(&mut dead) {
                f.set_len(600)?;
                return Err(io::Error::from_raw_os_error(1167));
            }
            Ok(())
        })
        .unwrap();
        w.write_all(&[7; 1000]).unwrap();
        w.sync_all().unwrap();
        assert!(w.reopened());
        assert_eq!(std::fs::read(&p).unwrap().iter().filter(|b| **b == 0).count(), 400);
    }

    /// A failing operation is retried after a reopen at the same position.
    #[test]
    fn retries_after_a_transient_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        std::fs::write(&p, b"0123456789").unwrap();
        let mut r = RetryFile::open(&p, 0).unwrap().with_sleeper(|_| {});
        let mut b = [0u8; 4];
        r.read_exact(&mut b).unwrap();
        let mut fails = 2;
        let got = r
            .again("reading", |f| {
                if fails > 0 {
                    fails -= 1;
                    return Err(io::Error::from_raw_os_error(64));
                }
                let mut b = [0u8; 3];
                f.read_exact(&mut b)?;
                Ok(b)
            })
            .unwrap();
        assert_eq!(&got, b"456", "reopened at the old position");
        let e = r.again("reading", |_| -> io::Result<()> { Err(io::Error::from_raw_os_error(64)) }).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(64), "gives up after the last wait");
        let mut calls = 0;
        let _ = r.again("reading", |_| -> io::Result<()> {
            calls += 1;
            Err(io::Error::from_raw_os_error(64))
        });
        assert_eq!(calls, 1, "does not wait a second time");
        let e = r.again("reading", |_| -> io::Result<()> { Err(io::Error::from_raw_os_error(5)) }).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(5), "other errors are not retried");
    }
}
