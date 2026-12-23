//! Puts similar chunks next to each other, so that they share a pack and compress against each
//! other (several versions of one program, for example). Unique chunks wait in a window; a pack
//! takes the oldest group first, whole where it fits. Groups that hardly compress get packs of
//! their own, so that no time is spent on trying hard.

use crate::codec::Probe;
use std::collections::{BTreeMap, HashMap, VecDeque};

const FEATURES: usize = 12;
/// Features two chunks must share.
const SHARED: usize = 2;

/// Smallest hashes over the content at places the content itself chooses: similar chunks have
/// many of them in common.
pub type Sketch = [u64; FEATURES];

const GEAR: [u64; 256] = {
    let mut g = [0u64; 256];
    let mut x = 0x1234567u64;
    let mut i = 0;
    while i < 256 {
        x = x.wrapping_mul(0x5851F42D4C957F2D).wrapping_add(0x14057B7EF767814F);
        g[i] = x ^ (x >> 31);
        i += 1;
    }
    g
};

pub fn sketch(d: &[u8]) -> Sketch {
    let mut m = [u64::MAX; FEATURES];
    let mut h = 0u64;
    // Two bits per byte: the hash covers the last 32 bytes.
    for (i, &c) in d.iter().enumerate() {
        h = (h << 2).wrapping_add(GEAR[c as usize]);
        if i < 32 || h >> 57 != 0 {
            continue;
        }
        let mut y = h;
        for (j, m) in m.iter_mut().enumerate() {
            y = y.wrapping_mul(0xD6E8FEB86659FD93).wrapping_add(j as u64 * 77 + 1);
            *m = (*m).min(y ^ (y >> 32));
        }
    }
    m
}

/// A chunk that waits for its pack.
pub struct Waiting {
    /// Number in the order of the stream.
    pub id: u64,
    pub hash: [u8; 32],
    pub data: Vec<u8>,
}

struct Member {
    w: Waiting,
    sketch: Sketch,
    dense: bool,
}

/// Chunks of one pack, in order.
#[derive(Default)]
pub struct Pack {
    pub chunks: Vec<Waiting>,
    pub bytes: usize,
    /// Everything in it hardly compresses.
    pub dense: bool,
}

pub struct Grouper {
    pack: usize,
    window: usize,
    threads: usize,
    /// Whether dense chunks get their own packs.
    split: bool,
    /// The packs being filled: normal, dense.
    open: [Pack; 2],
    /// Arrived since the last pack; their sketches are made together, on several threads.
    fresh: Vec<Waiting>,
    /// Groups by the number of their first chunk.
    groups: BTreeMap<u64, VecDeque<Member>>,
    /// Group of the last chunk with this feature.
    owner: HashMap<(u8, u64), u64>,
    bytes: usize,
    /// Chunks that joined an earlier one.
    pub joined: u64,
}

impl Grouper {
    /// `window`: bytes that may wait. Without room for more than a pack the order stays as it is.
    /// `split`: dense chunks get their own packs; up to about two packs may then wait even if
    /// `window` is smaller.
    pub fn new(pack: usize, window: usize, threads: usize, split: bool) -> Grouper {
        let open = [Pack::default(), Pack { dense: true, ..Pack::default() }];
        Grouper { pack, window: window.max(pack), threads: threads.max(1), split, open, fresh: Vec::new(), groups: BTreeMap::new(), owner: HashMap::new(), bytes: 0, joined: 0 }
    }

    /// Bytes waiting.
    pub fn waiting(&self) -> usize {
        self.bytes
    }

    pub fn push(&mut self, w: Waiting) {
        self.bytes += w.data.len();
        self.fresh.push(w);
    }

    /// The next pack once the window is full (`end`: also when it is not).
    pub fn next_pack(&mut self, end: bool) -> Option<Pack> {
        let held = self.open[0].bytes + self.open[1].bytes;
        // Not for every single chunk when the window is hardly larger than the open packs.
        if self.bytes == 0 || (!end && self.bytes - held < (self.window.saturating_sub(held)).max(self.pack / 4)) {
            return None;
        }
        self.sort_in();
        while let Some(mut g) = self.groups.first_entry() {
            let id = *g.key();
            let dense = g.get().iter().all(|m| m.dense);
            let out = &mut self.open[dense as usize];
            while out.bytes < self.pack {
                let Some(m) = g.get_mut().pop_front() else { break };
                // Only what still waits can be joined; this also keeps the table small.
                for (j, &f) in m.sketch.iter().enumerate() {
                    if self.owner.get(&(j as u8, f)) == Some(&id) {
                        self.owner.remove(&(j as u8, f));
                    }
                }
                out.bytes += m.w.data.len();
                out.chunks.push(m.w);
            }
            if g.get().is_empty() {
                g.remove();
            } else {
                // Those that stay can still be joined.
                for m in g.get() {
                    for (j, &f) in m.sketch.iter().enumerate().filter(|f| *f.1 != u64::MAX) {
                        self.owner.insert((j as u8, f), id);
                    }
                }
            }
            if self.open[dense as usize].bytes >= self.pack {
                return Some(self.take(dense));
            }
        }
        // What is left at the end: one pack of each kind, not full.
        let dense = self.open[0].chunks.is_empty();
        (end && !self.open[dense as usize].chunks.is_empty()).then(|| self.take(dense))
    }

    fn take(&mut self, dense: bool) -> Pack {
        let p = std::mem::replace(&mut self.open[dense as usize], Pack { dense, ..Pack::default() });
        self.bytes -= p.bytes;
        p
    }

    fn sort_in(&mut self) {
        let fresh = std::mem::take(&mut self.fresh);
        // More would never find a partner: everything leaves with the next pack.
        let useful = self.window > self.pack;
        let split = self.split;
        let mut found = vec![([u64::MAX; FEATURES], false); fresh.len()];
        if (useful || split) && !fresh.is_empty() {
            let part = fresh.len().div_ceil(self.threads);
            std::thread::scope(|s| {
                for (f, o) in fresh.chunks(part).zip(found.chunks_mut(part)) {
                    s.spawn(move || {
                        let mut probe = if split { Probe::new().ok() } else { None };
                        for (w, (k, dense)) in f.iter().zip(o) {
                            if useful {
                                *k = sketch(&w.data);
                            }
                            *dense = probe.as_mut().is_some_and(|p| p.dense(&w.data));
                        }
                    });
                }
            });
        }
        for (w, (sketch, dense)) in fresh.into_iter().zip(found) {
            let known = |(j, f): (usize, &u64)| if *f == u64::MAX { None } else { self.owner.get(&(j as u8, *f)).copied() };
            let owners: Vec<u64> = sketch.iter().enumerate().filter_map(known).collect();
            // Most votes; the older group when equal.
            let best = owners.iter().map(|g| (owners.iter().filter(|x| *x == g).count(), std::cmp::Reverse(*g))).max().filter(|b| b.0 >= SHARED).map(|b| b.1 .0).filter(|g| self.groups.contains_key(g));
            self.joined += best.is_some() as u64;
            let g = best.unwrap_or(w.id);
            for (j, &f) in sketch.iter().enumerate() {
                if f != u64::MAX {
                    self.owner.insert((j as u8, f), g);
                }
            }
            self.groups.entry(g).or_default().push_back(Member { w, sketch, dense });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect()
    }

    /// `n` chunks; every tenth is a slightly changed version of one of three originals.
    fn chunks(n: u64) -> Vec<Waiting> {
        (0..n)
            .map(|i| {
                let mut data = noise(if i % 10 == 0 { 7_000 + i / 10 % 3 } else { i + 1 }, 40_000 + (i as usize * 977) % 60_000);
                for k in 0..5 {
                    data[(i as usize * 131 + k * 7919) % 40_000] ^= 0x55;
                }
                Waiting { id: i, hash: [i as u8; 32], data }
            })
            .collect()
    }

    fn run(pack: usize, window: usize, n: u64) -> (Vec<Vec<Waiting>>, Grouper) {
        let mut g = Grouper::new(pack, window, 3, false);
        let mut out = Vec::new();
        for w in chunks(n) {
            g.push(w);
            while let Some(p) = g.next_pack(false) {
                out.push(p.chunks);
            }
            assert!(g.waiting() < window.max(pack));
        }
        while let Some(p) = g.next_pack(true) {
            out.push(p.chunks);
        }
        (out, g)
    }

    #[test]
    fn similar_chunks_share_a_pack_and_none_is_lost() {
        let (packs, g) = run(1 << 20, 8 << 20, 400);
        let mut ids: Vec<u64> = packs.iter().flatten().map(|w| w.id).collect();
        // Neighbours in the packs that belong to the same original.
        let near = ids.windows(2).filter(|w| w[0] % 10 == 0 && w[1] % 10 == 0 && w[0] / 10 % 3 == w[1] / 10 % 3).count();
        assert!(near >= 24, "{near}");
        assert!(g.joined >= 24 && g.joined < 40, "{}", g.joined);
        ids.sort_unstable();
        assert_eq!(ids, (0..400).collect::<Vec<_>>());
        let sizes: Vec<usize> = packs.iter().map(|p| p.iter().map(|w| w.data.len()).sum()).collect();
        assert!(sizes[..sizes.len() - 1].iter().all(|s| (1 << 20..(1 << 20) + 100_000).contains(s)), "{sizes:?}");
        // Nothing is remembered about chunks that are gone.
        assert!(g.owner.is_empty() && g.groups.is_empty() && g.waiting() == 0);
    }

    #[test]
    fn a_window_of_one_pack_keeps_the_order() {
        let (packs, g) = run(1 << 20, 0, 120);
        assert_eq!(packs.iter().flatten().map(|w| w.id).collect::<Vec<_>>(), (0..120).collect::<Vec<_>>());
        assert_eq!(g.joined, 0);
    }

    #[test]
    fn a_group_larger_than_a_pack_is_split() {
        let mut g = Grouper::new(200_000, 2_000_000, 2, false);
        for id in 0..10 {
            let mut data = noise(5, 90_000);
            data[id as usize * 100] ^= 1;
            g.push(Waiting { id, hash: [0; 32], data });
        }
        let mut n = Vec::new();
        while let Some(p) = g.next_pack(true) {
            n.push(p.chunks.len());
        }
        assert_eq!(n, [3, 3, 3, 1]);
        assert!(g.owner.is_empty());
        // One that comes after the first pack still finds the rest of its group.
        for id in 10..15 {
            g.push(Waiting { id, hash: [0; 32], data: noise(5, 90_000) });
        }
        g.next_pack(true);
        g.push(Waiting { id: 15, hash: [0; 32], data: noise(5, 90_000) });
        g.push(Waiting { id: 16, hash: [0; 32], data: noise(6, 90_000) });
        g.sort_in();
        assert_eq!(g.groups.values().map(|v| v.len()).collect::<Vec<_>>(), [3, 1]);
    }

    /// Text-like chunks between chunks of noise; also with a window of one pack.
    #[test]
    fn dense_chunks_get_packs_of_their_own() {
        for window in [0, 4 << 20] {
            let mut g = Grouper::new(1 << 20, window, 3, true);
            let mut out = Vec::new();
            let mut most = 0;
            for id in 0..300u64 {
                let mut data = noise(id + 1, 60_000);
                if id % 3 == 0 {
                    data.iter_mut().for_each(|b| *b &= 15);
                }
                // Two versions of one dense chunk.
                if id == 100 || id == 101 {
                    data = noise(5, 60_000);
                    data[id as usize] ^= 1;
                }
                g.push(Waiting { id, hash: [0; 32], data });
                while let Some(p) = g.next_pack(false) {
                    out.push(p);
                }
                most = most.max(g.waiting());
            }
            assert!(most < window.max(9 << 18) + 60_000, "{most}");
            while let Some(p) = g.next_pack(true) {
                out.push(p);
            }
            assert!(out.iter().all(|p| p.chunks.iter().all(|w| (w.id % 3 != 0) == p.dense)));
            assert!(out.iter().all(|p| p.bytes == p.chunks.iter().map(|w| w.data.len()).sum::<usize>()));
            // Only the last one of each kind is not full.
            assert!(out.iter().filter(|p| p.bytes < 1 << 20).count() <= 2);
            let mut ids: Vec<u64> = out.iter().flat_map(|p| &p.chunks).map(|w| w.id).collect();
            ids.sort_unstable();
            assert_eq!(ids, (0..300).collect::<Vec<_>>());
            assert!(g.owner.is_empty() && g.groups.is_empty() && g.waiting() == 0);
        }
    }
}
