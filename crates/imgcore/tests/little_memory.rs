//! A PC with little memory: a file must not be able to end the program by asking for a lot.
//! Its own program, because the limit holds for every thread.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Seek, SeekFrom, Write};

struct Little;
const MOST: usize = 4 << 20;

// SAFETY: every call goes to `System` unchanged, or fails as a full memory does.
unsafe impl GlobalAlloc for Little {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if l.size() > MOST { std::ptr::null_mut() } else { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static LITTLE: Little = Little;

/// The end of the file says its index begins near the start, and the 4 bytes there are right. The
/// search for images opens every such file.
#[test]
fn a_macrium_index_that_does_not_fit_is_an_error() {
    let p = tempfile::tempdir().unwrap().keep().join("x.mrimg");
    let len = 2 * MOST as u64;
    let mut f = std::fs::File::create(&p).unwrap();
    f.set_len(len).unwrap();
    f.write_all(b"mrbm").unwrap();
    let mut tail = [0u8; 48];
    tail[..8].copy_from_slice(&512u64.to_le_bytes());
    tail[8..29].copy_from_slice(b"__79241006_2651_11D4_");
    tail[30] = 7;
    f.seek(SeekFrom::Start(len - 48)).unwrap();
    f.write_all(&tail).unwrap();
    drop(f);
    let r = imgcore::mrimg::MrImage::open(&p);
    std::fs::remove_dir_all(p.parent().unwrap()).unwrap();
    let e = r.map(|_| ()).unwrap_err().to_string();
    assert!(e.contains("not enough memory for its index"), "{e}");
}
