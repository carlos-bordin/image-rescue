//! Thin Win32 handle and IOCTL helpers.

use std::io;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, OVERLAPPED};

pub const GENERIC_READ: u32 = 0x8000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const FILE_READ_ATTRIBUTES: u32 = 0x0080;
pub const FLAG_NO_BUFFERING: u32 = 0x2000_0000;
pub const ERROR_MORE_DATA: u32 = 234;

pub struct Handle(pub HANDLE);

unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn last_error() -> io::Error {
    io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
}

/// Opens a device, volume or file. `access` is a GENERIC_* / FILE_* mask, `flags` extra attribute flags.
pub fn open(path: &str, access: u32, flags: u32) -> io::Result<Handle> {
    let w = wide(path);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | flags,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(last_error())
    } else {
        Ok(Handle(h))
    }
}

/// DeviceIoControl; returns bytes written to `out`. ERROR_MORE_DATA is returned as an error
/// carrying that code, with `out` filled as far as it goes.
pub fn ioctl(h: &Handle, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut ret = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            if input.is_empty() { null() } else { input.as_ptr() as *const _ },
            input.len() as u32,
            if out.is_empty() { null_mut() } else { out.as_mut_ptr() as *mut _ },
            out.len() as u32,
            &mut ret,
            null_mut(),
        )
    };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(ret as usize)
    }
}

pub fn read_at(h: &Handle, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    let mut n = 0u32;
    let ok = unsafe { ReadFile(h.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut n, &mut ov) };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(n as usize)
    }
}

pub fn write_at(h: &Handle, offset: u64, buf: &[u8]) -> io::Result<usize> {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    let mut n = 0u32;
    let ok = unsafe { WriteFile(h.0, buf.as_ptr() as *const _, buf.len() as u32, &mut n, &mut ov) };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(n as usize)
    }
}

/// A heap buffer whose usable slice starts on a 4096-byte boundary (needed for unbuffered I/O).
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
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.raw[self.start..self.start + self.len]
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.raw[self.start..self.start + self.len]
    }
}
