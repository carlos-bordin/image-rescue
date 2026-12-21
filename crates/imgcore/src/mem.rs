//! Free memory, to size worker pools: Windows PE has no page file, so running out ends the job.

/// Physical memory free right now (`None` when unknown).
#[cfg(windows)]
pub fn available() -> Option<u64> {
    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        load: u32,
        total_phys: u64,
        avail_phys: u64,
        rest: [u64; 5],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(m: *mut MemoryStatusEx) -> i32;
    }
    let mut m = MemoryStatusEx { length: std::mem::size_of::<MemoryStatusEx>() as u32, load: 0, total_phys: 0, avail_phys: 0, rest: [0; 5] };
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m.avail_phys)
}

#[cfg(not(windows))]
pub fn available() -> Option<u64> {
    None
}

/// Workers that fit in half of `free` bytes at `per_worker` bytes each: 1..=`want`.
pub fn cap_workers(want: usize, per_worker: u64, free: Option<u64>) -> usize {
    let want = want.max(1);
    match free {
        Some(f) => want.min((f / 2 / per_worker.max(1)) as usize).max(1),
        None => want,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_follow_free_memory() {
        const G: u64 = 1 << 30;
        assert_eq!(cap_workers(16, G / 4, Some(8 * G)), 16);
        assert_eq!(cap_workers(16, G / 4, Some(2 * G)), 4);
        assert_eq!(cap_workers(16, G / 4, Some(1 << 20)), 1);
        assert_eq!(cap_workers(0, G, None), 1);
        #[cfg(windows)]
        assert!(available().unwrap() > 0);
    }
}
