//! Lock-free shared transposition table.
use crate::moves::Move;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Bound {
    None = 0,
    /// The true score is at most the stored one (fail low).
    Upper = 1,
    /// The true score is at least the stored one (fail high).
    Lower = 2,
    Exact = 3,
}

impl Bound {
    #[inline(always)]
    pub fn is_lower(self) -> bool {
        self as u8 & 2 != 0
    }
    #[inline(always)]
    pub fn is_upper(self) -> bool {
        self as u8 & 1 != 0
    }
}

#[derive(Clone, Copy)]
pub struct TTData {
    pub mv: Move,
    pub score: i32,
    /// Uncorrected static evaluation, or `search::NONE`.
    pub eval: i32,
    pub depth: i32,
    pub bound: Bound,
    pub pv: bool,
}

/// `data`: move 16 | score 16 | eval 16 | depth 8 | generation 5, pv 1, bound 2.
/// `keys` packs a 21-bit check per entry, made from hash and data together: an
/// entry torn by a concurrent write from another thread most likely fails it
/// instead of returning a mix of two positions.
#[repr(C, align(32))]
struct Cluster {
    keys: AtomicU64,
    data: [AtomicU64; ENTRIES],
}

const ENTRIES: usize = 3;
const KEY_BITS: usize = 21;
const KEY_MASK: u64 = (1 << KEY_BITS) - 1;
const _: () = assert!(std::mem::size_of::<Cluster>() == 32);

/// The low hash bits, as the high ones choose the cluster.
#[inline(always)]
fn check(hash: u64, data: u64) -> u64 {
    (hash ^ data ^ data >> 21 ^ data >> 42) & KEY_MASK
}

impl Cluster {
    /// Whether `data`, found in slot `i`, belongs to `hash`.
    #[inline(always)]
    fn matches(keys: u64, i: usize, hash: u64, data: u64) -> bool {
        data != 0 && keys >> (i * KEY_BITS) & KEY_MASK == check(hash, data)
    }
}

const GENERATIONS: u8 = 32;

pub struct TranspositionTable {
    table: Vec<Cluster>,
    generation: AtomicU8,
}

#[inline(always)]
fn age(data: u64, generation: u8) -> i32 {
    ((GENERATIONS + generation - (data >> 59) as u8) % GENERATIONS) as i32
}

#[inline(always)]
fn depth_of(data: u64) -> i32 {
    (data >> 48) as u8 as i32
}

impl TranspositionTable {
    pub fn new(mb: usize) -> Self {
        let clusters = (mb.max(1) << 20) / std::mem::size_of::<Cluster>();
        // SAFETY: all-zero is a valid Cluster. Zeroed pages are mapped lazily, so
        // large tables are created instantly.
        let table = unsafe {
            let mut b = Box::<[Cluster]>::new_zeroed_slice(clusters).assume_init().into_vec();
            b.shrink_to_fit();
            b
        };
        Self { table, generation: AtomicU8::new(0) }
    }

    #[inline(always)]
    fn cluster(&self, hash: u64) -> &Cluster {
        let i = ((hash as u128 * self.table.len() as u128) >> 64) as usize;
        // SAFETY: the multiply-shift maps every hash below len().
        unsafe { self.table.get_unchecked(i) }
    }

    #[inline(always)]
    pub fn prefetch(&self, hash: u64) {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
            _mm_prefetch(self.cluster(hash) as *const _ as *const i8, _MM_HINT_T0);
        }
    }

    pub fn new_search(&self) {
        self.generation.store((self.generation.load(Relaxed) + 1) % GENERATIONS, Relaxed);
    }

    #[inline]
    pub fn probe(&self, hash: u64) -> Option<TTData> {
        let cluster = self.cluster(hash);
        let keys = cluster.keys.load(Relaxed);
        for (i, e) in cluster.data.iter().enumerate() {
            let data = e.load(Relaxed);
            if Cluster::matches(keys, i, hash, data) {
                return Some(TTData {
                    mv: data as u16,
                    score: (data >> 16) as i16 as i32,
                    eval: (data >> 32) as i16 as i32,
                    depth: depth_of(data),
                    bound: match data >> 56 & 3 {
                        0 => Bound::None,
                        1 => Bound::Upper,
                        2 => Bound::Lower,
                        _ => Bound::Exact,
                    },
                    pv: data >> 58 & 1 != 0,
                });
            }
        }
        None
    }

    pub fn store(&self, hash: u64, mut d: TTData) {
        let generation = self.generation.load(Relaxed);
        let cluster = self.cluster(hash);
        let keys = cluster.keys.load(Relaxed);
        let mut slot = 0;
        let mut worst = i32::MAX;
        for (i, e) in cluster.data.iter().enumerate() {
            let data = e.load(Relaxed);
            if data == 0 {
                slot = i;
                break;
            }
            if Cluster::matches(keys, i, hash, data) {
                if d.mv == 0 {
                    d.mv = data as u16;
                }
                // Keep a clearly deeper result for the same position.
                if d.bound != Bound::Exact
                    && age(data, generation) == 0
                    && d.depth + 4 + 2 * (d.pv as i32) <= depth_of(data)
                {
                    return;
                }
                slot = i;
                break;
            }
            let worth = depth_of(data) - 8 * age(data, generation);
            if worth < worst {
                worst = worth;
                slot = i;
            }
        }
        let data = d.mv as u64
            | (d.score as i16 as u16 as u64) << 16
            | (d.eval as i16 as u16 as u64) << 32
            | (d.depth.clamp(0, 255) as u64) << 48
            | (d.bound as u64) << 56
            | (d.pv as u64) << 58
            | (generation as u64) << 59;
        let shift = slot * KEY_BITS;
        cluster.keys.store(keys & !(KEY_MASK << shift) | check(hash, data) << shift, Relaxed);
        cluster.data[slot].store(data, Relaxed);
    }

    pub fn clear(&self) {
        for c in &self.table {
            c.keys.store(0, Relaxed);
            for e in &c.data {
                e.store(0, Relaxed);
            }
        }
        self.generation.store(0, Relaxed);
    }

    /// Permille of sampled entries written during the current search.
    pub fn hashfull(&self) -> usize {
        let g = self.generation.load(Relaxed);
        let sample = &self.table[..1000];
        let used = sample
            .iter()
            .flat_map(|c| &c.data)
            .filter(|e| {
                let d = e.load(Relaxed);
                d != 0 && age(d, g) == 0
            })
            .count();
        used / ENTRIES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_finds() {
        let tt = TranspositionTable::new(1);
        // Same cluster, different low bits: all three fit side by side.
        for i in 1..=3u64 {
            let d = TTData { mv: i as u16, score: -(i as i32) * 100, eval: 7, depth: i as i32, bound: Bound::Lower, pv: i == 2 };
            tt.store(0xABCD << 48 | i, d);
        }
        for i in 1..=3u64 {
            let d = tt.probe(0xABCD << 48 | i).unwrap();
            assert_eq!((d.mv, d.score, d.eval, d.depth), (i as u16, -(i as i32) * 100, 7, i as i32));
            assert!(d.bound == Bound::Lower && d.pv == (i == 2));
        }
        // A fourth replaces the shallowest.
        tt.store(0xABCD << 48 | 9, TTData { mv: 9, score: 0, eval: 0, depth: 5, bound: Bound::Exact, pv: false });
        assert!(tt.probe(0xABCD << 48 | 1).is_none());
        assert!(tt.probe(0xABCD << 48 | 2).is_some() && tt.probe(0xABCD << 48 | 9).is_some());
        tt.clear();
        assert!(tt.probe(0xABCD << 48 | 9).is_none());
    }
}
