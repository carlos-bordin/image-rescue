//! A disk's partition list as Windows gives it and takes it: a head and as many entries as the
//! disk has. The buffer is aligned for both, and the entries are reached through the whole buffer
//! (not through the one-element array at the end of the head).

use crate::handle::{ioctl, Handle};
use std::io;
use std::mem::{align_of, offset_of, size_of};
use windows_sys::Win32::System::Ioctl::{DRIVE_LAYOUT_INFORMATION_EX, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, PARTITION_INFORMATION_EX};

const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: u32 = 0x0007_0050;
const HEAD: usize = offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
const ENTRY: usize = size_of::<PARTITION_INFORMATION_EX>();
const _: () = assert!(align_of::<DRIVE_LAYOUT_INFORMATION_EX>() <= align_of::<u64>() && HEAD.is_multiple_of(align_of::<PARTITION_INFORMATION_EX>()));

pub(crate) struct DriveLayout {
    /// Holds the head and `count` entries, at least one.
    buf: Vec<u64>,
    count: usize,
}

impl DriveLayout {
    /// Asks Windows, with room for `cap` bytes.
    pub fn read(h: &Handle, cap: usize) -> io::Result<DriveLayout> {
        let mut buf = vec![0u64; cap.max(HEAD + ENTRY).div_ceil(8)];
        // SAFETY: the same memory as bytes; any bytes are a valid `u64`.
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 8) };
        ioctl(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], bytes)?;
        Ok(DriveLayout::from_answer(buf))
    }

    fn from_answer(buf: Vec<u64>) -> DriveLayout {
        let room = (buf.len() * 8 - HEAD) / ENTRY;
        let mut l = DriveLayout { buf, count: 0 };
        l.count = (l.head().PartitionCount as usize).min(room);
        l
    }

    /// A list of `count` entries, all zero, to be filled in.
    pub fn new(style: i32, count: usize) -> DriveLayout {
        let mut l = DriveLayout { buf: vec![0u64; (HEAD + ENTRY * count.max(1)).div_ceil(8)], count };
        l.head_mut().PartitionStyle = style as u32;
        l.head_mut().PartitionCount = count as u32;
        l
    }

    /// Everything but the entries (the one inside is the first of `entries`).
    pub fn head(&self) -> &DRIVE_LAYOUT_INFORMATION_EX {
        // SAFETY: the buffer is aligned and holds at least a head with one entry; any bytes are
        // valid for these fields (numbers only).
        unsafe { &*self.buf.as_ptr().cast() }
    }

    pub fn head_mut(&mut self) -> &mut DRIVE_LAYOUT_INFORMATION_EX {
        // SAFETY: as in `head`.
        unsafe { &mut *self.buf.as_mut_ptr().cast() }
    }

    pub fn style(&self) -> i32 {
        self.head().PartitionStyle as i32
    }

    pub fn entries(&self) -> &[PARTITION_INFORMATION_EX] {
        // SAFETY: `count` entries lie in the buffer from `HEAD` on, aligned (checked above).
        unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>().add(HEAD).cast(), self.count) }
    }

    pub fn entries_mut(&mut self) -> &mut [PARTITION_INFORMATION_EX] {
        // SAFETY: as in `entries`.
        unsafe { std::slice::from_raw_parts_mut(self.buf.as_mut_ptr().cast::<u8>().add(HEAD).cast(), self.count) }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the start of the buffer as bytes; `new` and `from_answer` made room for that many.
        unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast(), HEAD + ENTRY * self.count) }
    }

    /// Makes this the disk's partition list.
    pub fn write(&self, h: &Handle) -> io::Result<()> {
        ioctl(h, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, self.bytes(), &mut []).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Ioctl::PARTITION_STYLE_GPT;

    #[test]
    fn entries_are_read_and_written_where_windows_has_them() {
        let mut l = DriveLayout::new(PARTITION_STYLE_GPT, 3);
        for (i, e) in l.entries_mut().iter_mut().enumerate() {
            e.StartingOffset = 1000 + i as i64;
            e.PartitionNumber = i as u32 + 1;
        }
        let b = l.bytes().to_vec();
        assert_eq!(b.len(), 48 + 3 * 144, "sizes from winioctl.h");
        assert_eq!((b[0], b[4]), (PARTITION_STYLE_GPT as u8, 3));
        for i in 0..3 {
            assert_eq!(b[48 + i * 144 + 8..][..8], (1000 + i as i64).to_le_bytes(), "StartingOffset of entry {i}");
        }
        // The same bytes as an answer of Windows, in a larger buffer.
        let mut buf = vec![0u64; 2048];
        for (w, c) in buf.iter_mut().zip(b.chunks_exact(8)) {
            *w = u64::from_le_bytes(c.try_into().unwrap());
        }
        let l = DriveLayout::from_answer(buf);
        assert_eq!(l.style(), PARTITION_STYLE_GPT);
        assert_eq!(l.entries().iter().map(|e| (e.StartingOffset, e.PartitionNumber)).collect::<Vec<_>>(), [(1000, 1), (1001, 2), (1002, 3)]);
    }

    #[test]
    fn a_count_that_does_not_fit_is_cut() {
        let mut buf = vec![0u64; (HEAD + 2 * ENTRY) / 8];
        buf[0] = 9 << 32; // PartitionCount
        assert_eq!(DriveLayout::from_answer(buf).entries().len(), 2);
    }
}
