//! Reading a file while bypassing the OS cache, so verification touches the real drive
//! (a USB disk behind a flaky adapter) instead of RAM that was just written.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

pub fn open_reader(path: &Path, uncached: bool) -> io::Result<Box<dyn Read + Send>> {
    #[cfg(windows)]
    if uncached {
        return Ok(Box::new(windows_impl::UncachedReader::open(path)?));
    }
    let _ = uncached;
    Ok(Box::new(io::BufReader::with_capacity(4 << 20, File::open(path)?)))
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const ALIGN: usize = 4096;
    const BUF: usize = 4 << 20; // multiple of any sector size we care about

    pub struct UncachedReader {
        file: File,
        raw: Vec<u8>,
        start: usize,
        filled: usize,
        pos: usize,
        eof: bool,
    }

    impl UncachedReader {
        pub fn open(path: &Path) -> io::Result<Self> {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_NO_BUFFERING)
                .open(path)?;
            let raw = vec![0u8; BUF + ALIGN];
            let start = raw.as_ptr().align_offset(ALIGN);
            Ok(UncachedReader {
                file,
                raw,
                start,
                filled: 0,
                pos: 0,
                eof: false,
            })
        }
    }

    impl Read for UncachedReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if out.is_empty() {
                return Ok(0);
            }
            if self.pos == self.filled {
                if self.eof {
                    return Ok(0);
                }
                let (s, e) = (self.start, self.start + BUF);
                let n = self.file.read(&mut self.raw[s..e])?;
                if n == 0 {
                    self.eof = true;
                    return Ok(0);
                }
                // A short read means the end of the file (unbuffered reads are sector-sized).
                if n < BUF {
                    self.eof = true;
                }
                self.filled = n;
                self.pos = 0;
            }
            let n = (self.filled - self.pos).min(out.len());
            let s = self.start + self.pos;
            out[..n].copy_from_slice(&self.raw[s..s + n]);
            self.pos += n;
            Ok(n)
        }
    }
}
