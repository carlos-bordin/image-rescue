//! NTFS volume queries: cluster bitmap and file extents (via FSCTLs on a volume or snapshot handle).

use crate::handle::*;
use std::io;
use windows_sys::Win32::System::Ioctl::*;

#[derive(Clone, Debug)]
pub struct NtfsData {
    pub bytes_per_sector: u32,
    pub bytes_per_cluster: u32,
    pub total_clusters: u64,
    pub total_sectors: u64,
}

fn i64le(b: &[u8], o: usize) -> i64 {
    i64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

pub fn volume_data(h: &Handle) -> io::Result<NtfsData> {
    let mut b = vec![0u8; 256];
    ioctl(h, FSCTL_GET_NTFS_VOLUME_DATA, &[], &mut b)?;
    Ok(NtfsData {
        total_sectors: i64le(&b, 8) as u64,
        total_clusters: i64le(&b, 16) as u64,
        bytes_per_sector: u32le(&b, 40),
        bytes_per_cluster: u32le(&b, 44),
    })
}

/// Runs of allocated clusters `(start_lcn, count)` in ascending order.
pub fn used_cluster_runs(h: &Handle, total_clusters: u64) -> io::Result<Vec<(u64, u64)>> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let mut lcn = 0u64;
    let mut out = vec![0u8; 1 << 20];
    while lcn < total_clusters {
        let input = (lcn as i64).to_le_bytes();
        let r = ioctl(h, FSCTL_GET_VOLUME_BITMAP, &input, &mut out);
        let more = match r {
            Ok(_) => false,
            Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA as i32) => true,
            Err(e) => return Err(e),
        };
        let start = i64le(&out, 0) as u64;
        let bits = i64le(&out, 8) as u64;
        let bitmap = &out[16..];
        let avail_bits = (bitmap.len() as u64 * 8).min(bits);
        let mut i = 0u64;
        while i < avail_bits {
            let cl = start + i;
            if cl >= total_clusters {
                break;
            }
            let byte = bitmap[(i / 8) as usize];
            if i % 8 == 0 && byte == 0 {
                i += 8;
                continue;
            }
            if i % 8 == 0 && byte == 0xFF && i + 8 <= avail_bits {
                push_run(&mut runs, cl, 8.min(total_clusters - cl));
                i += 8;
                continue;
            }
            if byte >> (i % 8) & 1 == 1 {
                push_run(&mut runs, cl, 1);
            }
            i += 1;
        }
        let next = start + avail_bits;
        if next <= lcn && !more {
            break;
        }
        lcn = next.max(lcn + 1);
        if !more && lcn >= start + bits {
            break;
        }
    }
    Ok(runs)
}

fn push_run(runs: &mut Vec<(u64, u64)>, lcn: u64, n: u64) {
    if let Some(last) = runs.last_mut() {
        if last.0 + last.1 == lcn {
            last.1 += n;
            return;
        }
    }
    runs.push((lcn, n));
}

/// Cluster runs `(lcn, count)` that back a file (sparse holes skipped). `path` may be a file in a
/// volume or snapshot namespace. Only attribute access is requested, so locked files such as
/// pagefile.sys are still readable here.
pub fn file_extents(path: &str) -> io::Result<Vec<(u64, u64)>> {
    let h = open(path, FILE_READ_ATTRIBUTES, 0)?;
    let mut runs = Vec::new();
    let mut vcn = 0i64;
    let mut out = vec![0u8; 64 * 1024];
    loop {
        let input = vcn.to_le_bytes();
        let r = ioctl(&h, FSCTL_GET_RETRIEVAL_POINTERS, &input, &mut out);
        let more = match r {
            Ok(_) => false,
            Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA as i32) => true,
            Err(e) if e.raw_os_error() == Some(38) /*EOF: empty file*/ => return Ok(runs),
            Err(e) => return Err(e),
        };
        let count = u32le(&out, 0) as usize;
        let mut prev = i64le(&out, 8); // StartingVcn
        for i in 0..count {
            let o = 16 + i * 16;
            let next_vcn = i64le(&out, o);
            let lcn = i64le(&out, o + 8);
            if lcn != -1 {
                runs.push((lcn as u64, (next_vcn - prev) as u64));
            }
            prev = next_vcn;
        }
        if !more {
            break;
        }
        vcn = prev;
    }
    Ok(runs)
}
