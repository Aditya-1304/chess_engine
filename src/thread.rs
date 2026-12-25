//! Lazy SMP: all threads search the same root and share the transposition table.
use crate::board::Board;
use crate::search::{SearchResult, SearchThread, WIN_BOUND};
use crate::timeman::TimeManager;
use crate::tt::TranspositionTable;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;

/// Keeps independently written fields on separate cache lines.
#[repr(align(128))]
pub struct Padded<T>(T);

impl<T> std::ops::Deref for Padded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

pub struct SharedState {
    pub tt: TranspositionTable,
    pub stop: Arc<AtomicBool>,
    pub nodes: Padded<AtomicU64>,
}

pub struct ThreadPool {
    pub shared: Arc<SharedState>,
    threads: Vec<SearchThread>,
    hash_mb: usize,
}

impl ThreadPool {
    /// `stop` is shared with the UCI input loop.
    pub fn new(threads: usize, hash_mb: usize, stop: Arc<AtomicBool>) -> Self {
        let shared = Arc::new(SharedState {
            tt: TranspositionTable::new(hash_mb),
            stop,
            nodes: Padded(AtomicU64::new(0)),
        });
        let threads = (0..threads).map(|id| SearchThread::new(id, Arc::clone(&shared))).collect();
        ThreadPool { shared, threads, hash_mb }
    }

    pub fn resize(&mut self, threads: usize, hash_mb: usize) {
        if threads == self.threads.len() && hash_mb == self.hash_mb {
            return;
        }
        let stop = Arc::clone(&self.shared.stop);
        // Free the old table first so both never exist at once.
        self.threads.clear();
        self.shared = Arc::new(SharedState {
            tt: TranspositionTable::new(1),
            stop: Arc::clone(&stop),
            nodes: Padded(AtomicU64::new(0)),
        });
        *self = ThreadPool::new(threads, hash_mb, stop);
    }

    pub fn num_threads(&self) -> usize {
        self.threads.len()
    }

    pub fn hash_mb(&self) -> usize {
        self.hash_mb
    }

    pub fn search(&mut self, board: &Board, depth: i32, tm: TimeManager, silent: bool) -> SearchResult {
        self.shared.nodes.store(0, Relaxed);
        self.shared.tt.new_search();
        for t in &mut self.threads {
            t.tm = tm.clone();
            t.silent = silent;
        }
        let stop = Arc::clone(&self.shared.stop);
        let results: Vec<SearchResult> = std::thread::scope(|s| {
            let handles: Vec<_> = self
                .threads
                .iter_mut()
                .map(|t| {
                    let mut b = board.clone();
                    let stop = &stop;
                    std::thread::Builder::new()
                        .stack_size(16 << 20)
                        .spawn_scoped(s, move || {
                            let r = t.think(&mut b, depth);
                            if t.id == 0 {
                                stop.store(true, Relaxed);
                            }
                            r
                        })
                        .expect("failed to spawn search thread")
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("search thread panicked")).collect()
        });

        // Prefer a helper only if it is at least as deep and more optimistic,
        // or found a proven win the main thread did not.
        let mut best = 0;
        for i in 1..results.len() {
            let (a, r) = (&results[best], &results[i]);
            if (r.depth >= a.depth && r.score > a.score && r.depth > 0)
                || (r.score >= WIN_BOUND && r.score > a.score)
            {
                best = i;
            }
        }
        results.into_iter().nth(best).unwrap()
    }

    pub fn clear(&mut self) {
        self.shared.tt.clear();
        for t in &mut self.threads {
            t.hist = crate::history::Histories::new();
        }
    }

    pub fn total_nodes(&self) -> u64 {
        self.shared.nodes.load(Relaxed)
    }
}
