//! Free memory, to size worker pools: Windows PE has no page file, so running out ends the job.

use std::sync::{Condvar, Mutex};

/// Memory this process can still use without paging (`None` when unknown): free physical memory,
/// or what is left of the commit limit (`rest[1]`, ullAvailPageFile) when that is less.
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
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m.avail_phys.min(m.rest[1]))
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

/// Lets a fixed amount (bytes or items) into a pipeline at a time.
pub struct Gate {
    /// Amount inside, closed.
    state: Mutex<(u64, bool)>,
    cv: Condvar,
    limit: u64,
}

impl Gate {
    pub fn new(limit: u64) -> Gate {
        Gate { state: Mutex::new((0, false)), cv: Condvar::new(), limit }
    }

    /// Waits until `n` fits (anything fits when nothing else is inside); false once closed.
    pub fn acquire(&self, n: u64) -> bool {
        let mut g = self.state.lock().unwrap();
        while g.0 > 0 && g.0 + n > self.limit && !g.1 {
            g = self.cv.wait(g).unwrap();
        }
        if !g.1 {
            g.0 += n;
        }
        !g.1
    }

    pub fn release(&self, n: u64) {
        self.state.lock().unwrap().0 -= n;
        self.cv.notify_all();
    }

    /// Nobody waits any more, and nothing is let in.
    pub fn close(&self) {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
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

    #[test]
    fn gate_lets_in_up_to_its_limit() {
        let g = Gate::new(10);
        assert!(g.acquire(50), "more than the limit, but nothing else is inside");
        g.release(50);
        assert!(g.acquire(6) && g.acquire(4));
        std::thread::scope(|s| {
            let waits = s.spawn(|| g.acquire(1));
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!waits.is_finished());
            g.release(4);
            assert!(waits.join().unwrap());
            let waits = s.spawn(|| g.acquire(9));
            g.close();
            assert!(!waits.join().unwrap());
        });
    }
}
