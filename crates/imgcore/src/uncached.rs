//! Reading a file while bypassing the OS cache, so verification touches the real drive
//! (a USB disk behind a flaky adapter) instead of RAM that was just written.

use std::io::{self, Read};
#[cfg(windows)]
use std::io::{Seek, SeekFrom};
use std::path::Path;

pub fn open_reader(path: &Path, uncached: bool) -> io::Result<Box<dyn Read + Send>> {
    #[cfg(windows)]
    if uncached {
        return Ok(Box::new(windows_impl::UncachedReader::open(path)?));
    }
    let _ = uncached;
    Ok(Box::new(io::BufReader::with_capacity(4 << 20, crate::retry::RetryFile::open(path, 0)?)))
}

#[cfg(windows)]
mod windows_impl {
    use super::*;

    const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
    const ALIGN: usize = 4096;
    const BUF: usize = 4 << 20; // multiple of any sector size we care about

    pub struct UncachedReader<F> {
        file: F,
        raw: Vec<u8>,
        start: usize,
        filled: usize,
        pos: usize,
        /// Where the buffered bytes end in the file.
        at: u64,
        /// Length of the file. A network share may answer with less than was asked for, so a
        /// short read alone does not mean the end.
        len: u64,
    }

    impl UncachedReader<crate::retry::RetryFile> {
        pub fn open(path: &Path) -> io::Result<Self> {
            let file = crate::retry::RetryFile::open(path, FILE_FLAG_NO_BUFFERING)?;
            let len = file.file().metadata()?.len();
            Ok(UncachedReader::new(file, len))
        }
    }

    impl<F> UncachedReader<F> {
        fn new(file: F, len: u64) -> Self {
            let raw = vec![0u8; BUF + ALIGN];
            let start = raw.as_ptr().align_offset(ALIGN);
            UncachedReader { file, raw, start, filled: 0, pos: 0, at: 0, len }
        }
    }

    impl<F: Read + Seek> Read for UncachedReader<F> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if out.is_empty() {
                return Ok(0);
            }
            if self.pos == self.filled {
                if self.at >= self.len {
                    return Ok(0);
                }
                // Unbuffered reads must start at a multiple of the sector size: after a piece of
                // odd length, its last bytes are read once more.
                let skip = (self.at % ALIGN as u64) as usize;
                if skip > 0 {
                    self.file.seek(SeekFrom::Start(self.at - skip as u64))?;
                }
                let (s, e) = (self.start, self.start + BUF);
                let n = self.file.read(&mut self.raw[s..e])?;
                if n <= skip {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("no more data after {} of {} bytes", self.at, self.len),
                    ));
                }
                self.at += (n - skip) as u64;
                self.filled = n;
                self.pos = skip;
            }
            let n = (self.filled - self.pos).min(out.len());
            let s = self.start + self.pos;
            out[..n].copy_from_slice(&self.raw[s..s + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Answers with at most `max` bytes per read, and like an unbuffered handle takes only
        /// aligned offsets, lengths and addresses.
        struct Short {
            data: Vec<u8>,
            pos: usize,
            max: usize,
        }
        impl Read for Short {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert_eq!((self.pos % 512, buf.len() % 512, buf.as_ptr() as usize % 512), (0, 0, 0), "unaligned read");
                let n = buf.len().min(self.max).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }
        impl Seek for Short {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                let SeekFrom::Start(p) = to else { panic!("only from the start") };
                self.pos = p as usize;
                Ok(p)
            }
        }

        #[test]
        fn a_short_read_is_not_the_end_of_the_file() {
            let data: Vec<u8> = (0..BUF + 12_345).map(|i| (i % 251) as u8).collect();
            for max in [BUF, 1 << 20, 65536, 60_000, 4097] {
                let mut r = UncachedReader::new(Short { data: data.clone(), pos: 0, max }, data.len() as u64);
                let mut got = Vec::new();
                r.read_to_end(&mut got).unwrap();
                assert!(got == data, "pieces of {max}: {} of {} bytes", got.len(), data.len());
            }
        }

        #[test]
        fn a_file_that_ends_too_early_is_an_error() {
            let mut r = UncachedReader::new(Short { data: vec![1; 8192], pos: 0, max: BUF }, 10_000);
            let e = r.read_to_end(&mut Vec::new()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        }
    }
}
