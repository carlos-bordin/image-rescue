use crate::error::{Error, Result};
use crate::format::Codec;

/// Compression settings for a pack. Defaults aim at maximum ratio; the benchmark
/// phase decides the final numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct Compression {
    pub level: i32,
    /// zstd window log (<= 27 so every decoder accepts it without opt-in).
    pub window_log: u32,
    pub long_distance: bool,
}

impl Compression {
    /// Slowest, smallest (benchmark #1: ~13 MB/s on 6 cores, 3.16x on Windows files).
    pub fn ultra() -> Self {
        Compression {
            level: 19,
            window_log: 27,
            long_distance: true,
        }
    }
    /// Default. With 4 MiB packs of grouped chunks as small as level 17 with 64 MiB packs, and
    /// about 1.7 times faster (2 GiB of a real disk, 2026-12-22).
    pub fn max() -> Self {
        Compression {
            level: 18,
            window_log: 27,
            long_distance: true,
        }
    }
    /// ~111 MB/s on 6 cores, 2.82x.
    pub fn balanced() -> Self {
        Compression {
            level: 9,
            window_log: 25,
            long_distance: true,
        }
    }
    /// Pack size that goes with these settings. Small packs make browsing fast.
    pub fn pack_bytes(&self) -> usize {
        if *self == Compression::max() { 4 << 20 } else { 64 << 20 }
    }
    /// Memory one compression worker needs for packs of `pack` bytes: the encoder's tables plus
    /// the packs queued for, held by and coming out of the worker.
    pub fn worker_bytes(&self, pack: usize) -> u64 {
        let pack = pack as u64;
        let tables = if self.level >= 13 { (2 * pack).clamp(48 << 20, 160 << 20) } else { pack.clamp(8 << 20, 48 << 20) };
        4 * pack + tables
    }
    /// The "fast" preset (benchmark #1: level 3).
    pub fn quick() -> Self {
        Compression {
            level: 3,
            window_log: 25,
            long_distance: true,
        }
    }
    /// For tests and tiny inputs.
    pub fn fast() -> Self {
        Compression {
            level: 1,
            window_log: 20,
            long_distance: false,
        }
    }
}

/// Finds data that hardly compresses (photos, video, archives) with a quick level 1 try.
pub struct Probe {
    z: zstd::bulk::Compressor<'static>,
    out: Vec<u8>,
}

impl Probe {
    pub fn new() -> Result<Probe> {
        Ok(Probe { z: zstd::bulk::Compressor::new(1)?, out: Vec::new() })
    }

    /// True when `d` gets less than 2 % smaller. (At 3 % images grew by 0.1 % more, for 3 % less work.)
    pub fn dense(&mut self, d: &[u8]) -> bool {
        self.out.clear();
        self.out.reserve(zstd::zstd_safe::compress_bound(d.len()));
        self.z.compress_to_buffer(d, &mut self.out).is_ok_and(|n| n as u64 * 100 > d.len() as u64 * 98)
    }
}

/// Compresses one pack. Falls back to stored when compression does not help.
pub fn compress(data: &[u8], c: &Compression) -> Result<(Codec, Vec<u8>)> {
    use zstd::zstd_safe::CParameter;
    let mut z = zstd::bulk::Compressor::new(c.level)?;
    z.set_parameter(CParameter::WindowLog(c.window_log))?;
    if c.long_distance {
        z.set_parameter(CParameter::EnableLongDistanceMatching(true))?;
    }
    let mut out = z.compress(data)?;
    if out.len() >= data.len() {
        Ok((Codec::Stored, data.to_vec()))
    } else {
        // The buffer was made for the worst case; packs may wait long for a slow destination.
        out.shrink_to_fit();
        Ok((Codec::Zstd, out))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_compressed_pack_holds_only_its_own_bytes() {
        let d: Vec<u8> = (0..4u32 << 20).map(|i| (i / 1000) as u8).collect();
        let (c, out) = super::compress(&d, &super::Compression::fast()).unwrap();
        assert_eq!(c, crate::format::Codec::Zstd);
        assert!(out.capacity() <= out.len() + 64, "{} held for {}", out.capacity(), out.len());
    }
}

pub fn decompress(codec: Codec, data: &[u8], uncompressed_len: usize) -> Result<Vec<u8>> {
    match codec {
        Codec::Stored => {
            if data.len() != uncompressed_len {
                return Err(Error::Corrupt("stored pack has the wrong length".into()));
            }
            Ok(data.to_vec())
        }
        Codec::Zstd => {
            let mut d = zstd::bulk::Decompressor::new()?;
            let out = d
                .decompress(data, uncompressed_len)
                .map_err(|e| Error::Corrupt(format!("zstd decompression failed: {e}")))?;
            if out.len() != uncompressed_len {
                return Err(Error::Corrupt("pack decompressed to the wrong length".into()));
            }
            Ok(out)
        }
    }
}
