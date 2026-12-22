//! Puts similar chunks next to each other, so that they share a pack and compress against each
//! other (several versions of one program, for example). Unique chunks wait in a window; a pack
//! takes the oldest group first, whole where it fits.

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
}

pub struct Grouper {
    pack: usize,
    window: usize,
    threads: usize,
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
    pub fn new(pack: usize, window: usize, threads: usize) -> Grouper {
        Grouper { pack, window: window.max(pack), threads: threads.max(1), fresh: Vec::new(), groups: BTreeMap::new(), owner: HashMap::new(), bytes: 0, joined: 0 }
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
    pub fn next_pack(&mut self, end: bool) -> Option<Vec<Waiting>> {
        if self.bytes == 0 || (!end && self.bytes < self.window) {
            return None;
        }
        self.sort_in();
        let mut out = Vec::new();
        let mut n = 0;
        while n < self.pack {
            let Some(mut g) = self.groups.first_entry() else { break };
            let id = *g.key();
            while n < self.pack {
                let Some(m) = g.get_mut().pop_front() else { break };
                // Only what still waits can be joined; this also keeps the table small.
                for (j, &f) in m.sketch.iter().enumerate() {
                    if self.owner.get(&(j as u8, f)) == Some(&id) {
                        self.owner.remove(&(j as u8, f));
                    }
                }
                n += m.w.data.len();
                out.push(m.w);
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
        }
        self.bytes -= n;
        Some(out)
    }

    fn sort_in(&mut self) {
        let fresh = std::mem::take(&mut self.fresh);
        // More would never find a partner: everything leaves with the next pack.
        let useful = self.window > self.pack;
        let mut sketches = vec![[u64::MAX; FEATURES]; fresh.len()];
        if useful && !fresh.is_empty() {
            let part = fresh.len().div_ceil(self.threads);
            std::thread::scope(|s| {
                for (f, o) in fresh.chunks(part).zip(sketches.chunks_mut(part)) {
                    s.spawn(move || {
                        for (w, k) in f.iter().zip(o) {
                            *k = sketch(&w.data);
                        }
                    });
                }
            });
        }
        for (w, sketch) in fresh.into_iter().zip(sketches) {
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
            self.groups.entry(g).or_default().push_back(Member { w, sketch });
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
        let mut g = Grouper::new(pack, window, 3);
        let mut out = Vec::new();
        for w in chunks(n) {
            g.push(w);
            while let Some(p) = g.next_pack(false) {
                out.push(p);
            }
            assert!(g.waiting() < window.max(pack));
        }
        while let Some(p) = g.next_pack(true) {
            out.push(p);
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
        let mut g = Grouper::new(200_000, 2_000_000, 2);
        for id in 0..10 {
            let mut data = noise(5, 90_000);
            data[id as usize * 100] ^= 1;
            g.push(Waiting { id, hash: [0; 32], data });
        }
        let mut n = Vec::new();
        while let Some(p) = g.next_pack(true) {
            n.push(p.len());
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
}
