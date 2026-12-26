//! Lazy SMP: all threads search the same root and share the transposition table.
use crate::board::Board;
use crate::history::{Histories, SharedHistories};
use crate::moves::Move;
use crate::search::{SearchResult, SearchThread, Wants, FULL_SKILL, WIN_BOUND};
use crate::timeman::TimeManager;
use crate::tt::TranspositionTable;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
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
    pub histories: Arc<SharedHistories>,
    pub stop: Arc<AtomicBool>,
    pub nodes: Padded<AtomicU64>,
    /// Threads that currently think enough time has been spent.
    pub stop_votes: Padded<AtomicUsize>,
    threads: usize,
}

impl SharedState {
    fn new(threads: usize, hash_mb: usize, stop: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(SharedState {
            tt: TranspositionTable::new(hash_mb),
            histories: Arc::new(SharedHistories::new(threads)),
            stop,
            nodes: Padded(AtomicU64::new(0)),
            stop_votes: Padded(AtomicUsize::new(0)),
            threads,
        })
    }

    /// Votes needed to end the search: 65% of the threads, rounded up.
    pub fn stop_majority(&self) -> usize {
        (self.threads * 65).div_ceil(100)
    }
}

/// Picks the thread whose move to play. Each thread votes for its move, with more
/// weight the deeper it searched and the better the score it found.
fn elect(results: &[SearchResult]) -> usize {
    let top = results.iter().map(|r| r.score).max().unwrap_or(0);
    if top >= WIN_BOUND {
        // A proven win needs no vote; take the fastest one.
        return results.iter().position(|r| r.score == top).unwrap_or(0);
    }
    // One wildly pessimistic thread must not flatten everyone else's weight.
    let lowest = results.iter().map(|r| r.score).min().unwrap_or(0).max(results[0].score - 200);
    let weight = |r: &SearchResult| (r.score.max(lowest) - lowest + 14) as i64 * r.depth as i64;
    let votes = |m: Option<&Move>| -> i64 { results.iter().filter(|r| r.pv.first() == m).map(weight).sum() };
    let mut best = 0;
    for i in 1..results.len() {
        let key = |i: usize| (votes(results[i].pv.first()), weight(&results[i]));
        if key(i) > key(best) {
            best = i;
        }
    }
    best
}

/// Lets a weak player overrate some moves: each line gets a random bonus, larger
/// for lower skill, and the best sum is played. Returns whether that changed it.
fn misjudge(r: &mut SearchResult, skill: i32, mut random: impl FnMut() -> f64) -> bool {
    // Up to a pawn and a half.
    let error = (FULL_SKILL - skill) as f64 * 16.0;
    let mut top = r.score as f64 + error * random();
    let mut pick = None;
    for (i, l) in r.others.iter().enumerate() {
        let v = l.score as f64 + error * random();
        if v > top {
            (top, pick) = (v, Some(i));
        }
    }
    let Some(i) = pick else { return false };
    let l = &mut r.others[i];
    std::mem::swap(&mut r.score, &mut l.score);
    std::mem::swap(&mut r.depth, &mut l.depth);
    std::mem::swap(&mut r.pv, &mut l.pv);
    true
}

pub struct ThreadPool {
    pub shared: Arc<SharedState>,
    threads: Vec<SearchThread>,
    /// Applies to every search from now on.
    pub wants: Wants,
    hash_mb: usize,
}

impl ThreadPool {
    /// `stop` is shared with the UCI input loop.
    pub fn new(threads: usize, hash_mb: usize, stop: Arc<AtomicBool>) -> Self {
        let shared = SharedState::new(threads, hash_mb, stop);
        let threads = (0..threads).map(|id| SearchThread::new(id, Arc::clone(&shared))).collect();
        ThreadPool { shared, threads, wants: Wants::default(), hash_mb }
    }

    pub fn resize(&mut self, threads: usize, hash_mb: usize) {
        if threads == self.threads.len() && hash_mb == self.hash_mb {
            return;
        }
        let stop = Arc::clone(&self.shared.stop);
        // Free the old table first so both never exist at once.
        self.threads.clear();
        self.shared = SharedState::new(1, 1, Arc::clone(&stop));
        let wants = std::mem::take(&mut self.wants);
        *self = ThreadPool { wants, ..ThreadPool::new(threads, hash_mb, stop) };
    }

    pub fn num_threads(&self) -> usize {
        self.threads.len()
    }

    pub fn hash_mb(&self) -> usize {
        self.hash_mb
    }

    pub fn search(&mut self, board: &Board, depth: i32, tm: TimeManager, silent: bool) -> SearchResult {
        self.shared.nodes.store(0, Relaxed);
        self.shared.stop_votes.store(0, Relaxed);
        self.shared.tt.new_search();
        // A weaker player sees less far and chooses among more moves.
        let skill = self.wants.skill;
        let weak = skill < FULL_SKILL;
        let depth = if weak { depth.min(skill + 1) } else { depth };
        let lines = if weak { self.wants.lines.max(4) } else { self.wants.lines };
        for t in &mut self.threads {
            t.tm = tm.clone();
            t.silent = silent;
            t.wants = Wants { lines, shown: self.wants.lines, ..self.wants.clone() };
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

        let best = elect(&results);
        let mut unreported = best != 0 || results[0].unreported;
        let mut result = results.into_iter().nth(best).unwrap();
        if weak {
            unreported |= misjudge(&mut result, skill, || rand::random::<f64>());
        }
        if unreported && !silent {
            // Keep the last line shown consistent with the move played.
            self.threads[0].report(&result);
        }
        result
    }

    pub fn clear(&mut self) {
        self.shared.tt.clear();
        self.shared.histories.clear();
        for t in &mut self.threads {
            t.hist = Histories::new(Arc::clone(&self.shared.histories));
            t.last_score = crate::search::NONE;
            t.tt_trust = 0;
        }
    }

    pub fn total_nodes(&self) -> u64 {
        self.shared.nodes.load(Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(mv: Move, score: i32, depth: i32) -> SearchResult {
        SearchResult { score, depth, pv: vec![mv], ..Default::default() }
    }

    #[test]
    fn weak_players_err_within_limits() {
        let line = |mv, score| crate::search::Line { score, depth: 5, pv: vec![mv] };
        let make = || SearchResult { others: vec![line(2, 90), line(3, -900)], ..result(1, 100, 5) };
        let mut r = make();
        let mut rolls = [0.0, 1.0, 1.0].into_iter();
        assert!(misjudge(&mut r, 0, || rolls.next().unwrap()));
        assert_eq!((r.pv[0], r.score, r.others[0].pv[0], r.others[0].score), (2, 90, 1, 100));
        // A blunder this large is seen even at the lowest level.
        let mut rolls = [0.0, 0.0, 1.0].into_iter();
        assert!(!misjudge(&mut make(), 0, || rolls.next().unwrap()));
    }

    #[test]
    fn threads_vote_on_the_move() {
        // Agreement beats a single slightly more optimistic thread.
        let r = [result(1, 20, 20), result(2, 30, 20), result(1, 22, 21), result(1, 21, 20)];
        assert_eq!(elect(&r), 2);
        // A proven win is always played, the fastest first.
        let r = [result(1, 500, 30), result(2, WIN_BOUND + 5, 12), result(3, WIN_BOUND + 9, 11)];
        assert_eq!(elect(&r), 2);
        // A lone thread that sees a loss does not decide for the others.
        let r = [result(1, 10, 20), result(2, -WIN_BOUND, 20), result(1, 5, 20)];
        assert_eq!(elect(&r), 0);
        assert_eq!(elect(&[result(1, -WIN_BOUND, 9)]), 0);
    }
}
