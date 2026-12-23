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
            if i.is_multiple_of(8) && byte == 0 {
                i += 8;
                continue;
            }
            if i.is_multiple_of(8) && byte == 0xFF && i + 8 <= avail_bits {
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

/// Enables SeBackupPrivilege for this process (administrators hold it, disabled by default),
/// so `System Volume Information` can be listed with backup semantics. Best effort.
pub fn enable_backup_privilege() -> bool {
    enable_privilege("SeBackupPrivilege")
}

/// Enables privilege `name` (e.g. "SeRestorePrivilege") for this process. Best effort.
pub fn enable_privilege(name: &str) -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let tok = Handle(tok);
        let mut luid = LUID { LowPart: 0, HighPart: 0 };
        let name = wide(name);
        if LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) == 0 {
            return false;
        }
        let tp = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }] };
        AdjustTokenPrivileges(tok.0, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut()) != 0 && GetLastError() == 0
    }
}

/// Names of the entries of directory `dir` (any namespace, including a snapshot device),
/// opened with backup semantics.
pub fn list_dir(dir: &str) -> io::Result<Vec<String>> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileFullDirectoryInfo, FileFullDirectoryRestartInfo, GetFileInformationByHandleEx, FILE_LIST_DIRECTORY,
    };
    const ERROR_NO_MORE_FILES: i32 = 18;
    let h = open(dir, FILE_LIST_DIRECTORY, 0)?;
    let mut names = Vec::new();
    let mut buf = vec![0u64; 8192]; // 64 KiB, 8-byte aligned
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        let ok = unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32) };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
                break;
            }
            return Err(e);
        }
        class = FileFullDirectoryInfo;
        let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), buf.len() * 8) };
        let mut at = 0usize;
        loop {
            let next = u32le(b, at) as usize;
            let nlen = u32le(b, at + 60) as usize;
            let name: Vec<u16> = (0..nlen / 2).map(|i| u16::from_le_bytes([b[at + 68 + 2 * i], b[at + 69 + 2 * i]])).collect();
            names.push(String::from_utf16_lossy(&name));
            if next == 0 {
                break;
            }
            at += next;
        }
    }
    Ok(names)
}
