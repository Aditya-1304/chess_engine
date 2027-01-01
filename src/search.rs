//! Iterative-deepening principal variation search.
//!
//! Scores and margins use the network's internal units (a pawn is about 200);
//! they are converted to centipawns only when printed.
use crate::board::{Board, Castling};
use crate::eval;
use crate::history::{piece_to, victim, Histories, PieceTo, NO_MOVE};
use crate::movegen;
use crate::moves::{self, Move, MoveList};
use crate::params as p;
use crate::picker::{MovePicker, Stage};
use crate::see::{see_ge, PIECE_VALUE};
use crate::syzygy::{self, SyzygyTB};
use crate::thread::SharedState;
use crate::timeman::{Settled, TimeManager};
use crate::tt::{Bound, TTData};
use pyrrhic_rs::WdlProbeResult;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, LazyLock};

pub const MAX_PLY: usize = 200;
pub const INF: i32 = 32001;
pub const NONE: i32 = 32002;
pub const MATE: i32 = 32000;
/// Scores at or beyond this are proven mates.
pub const MATE_BOUND: i32 = MATE - 2 * MAX_PLY as i32;
const TB_WIN: i32 = 31000;
/// Scores at or beyond this are proven wins (mate or tablebase).
pub const WIN_BOUND: i32 = TB_WIN - 2 * MAX_PLY as i32;

const TRUST_MAX: i32 = 8192;

/// Entries kept below ply 0 so that `ply - 6` lookups need no bounds logic.
const OFFSET: usize = 6;

static LMR: LazyLock<[[i32; 64]; 64]> = LazyLock::new(|| {
    let mut t = [[0; 64]; 64];
    for d in 1..64 {
        for m in 1..64 {
            let r = (d as f64).ln() * (m as f64).ln() * 100.0 / p::lmr_div() as f64;
            t[d][m] = (p::lmr_base() as f64 + 1024.0 * r) as i32;
        }
    }
    t
});

#[derive(Clone, Copy)]
struct Frame {
    static_eval: i32,
    mv: Move,
    piece_to: PieceTo,
    /// Legal moves tried here so far, `mv` included.
    count: usize,
    /// What `mv` captured, as an index into the capture history.
    victim: usize,
    excluded: Move,
    cutoffs: u32,
    double_ext: i32,
    /// Plies by which the search of `mv` now running was shortened.
    reduction: i32,
    /// Squares the opponent of the side to move attacks.
    threats: u64,
    tt_pv: bool,
    in_check: bool,
}

const FRAME: Frame = Frame {
    static_eval: NONE,
    mv: 0,
    piece_to: NO_MOVE,
    count: 0,
    victim: 0,
    excluded: 0,
    cutoffs: 0,
    double_ext: 0,
    reduction: 0,
    threats: 0,
    tt_pv: false,
    in_check: false,
};

#[derive(Clone)]
pub struct RootMove {
    pub mv: Move,
    pub nodes: u64,
}

/// What a search is asked for, besides its limits.
#[derive(Clone)]
pub struct Wants {
    /// Best lines to find, and how many of them to show.
    pub lines: usize,
    pub shown: usize,
    /// Root moves to consider; empty for all.
    pub only: Vec<Move>,
    /// Stop once a mate in this many moves is found; zero if not looking for one.
    pub mate: i32,
    /// From 0 to `FULL_SKILL`.
    pub skill: i32,
    pub show_wdl: bool,
    /// How much the side to play dislikes a draw, in centipawns. It also
    /// favours positions with many pieces left.
    pub contempt: i32,
}

pub const FULL_SKILL: i32 = 20;

impl Default for Wants {
    fn default() -> Self {
        Wants { lines: 1, shown: 1, only: Vec::new(), mate: 0, skill: FULL_SKILL, show_wdl: false, contempt: 0 }
    }
}

/// A line other than the best one.
#[derive(Clone, Default)]
pub struct Line {
    pub score: i32,
    pub depth: i32,
    pub pv: Vec<Move>,
}

#[derive(Clone, Default)]
pub struct SearchResult {
    pub score: i32,
    pub depth: i32,
    pub pv: Vec<Move>,
    /// The next best lines, if more than one was asked for.
    pub others: Vec<Line>,
    /// Changed after the last completed iteration, so not yet reported.
    pub unreported: bool,
}

/// Search state owned by one thread. Histories persist between searches.
pub struct SearchThread {
    pub id: usize,
    pub shared: Arc<SharedState>,
    pub nodes: u64,
    flushed: u64,
    tb_hits: u64,
    pub hist: Histories,
    stack: Box<[Frame; MAX_PLY + OFFSET + 4]>,
    pv: Box<[[Move; MAX_PLY + 1]; MAX_PLY + 1]>,
    pv_len: [usize; MAX_PLY + 1],
    root_moves: Vec<RootMove>,
    sel_depth: usize,
    /// Null move is disabled below this ply while verifying a null-move cutoff.
    nmp_min_ply: usize,
    root_depth: i32,
    /// This thread's best move so far, searched first at the root.
    root_best: Move,
    /// Latest score of the best root move in this window, or `NONE` before the
    /// first root move is finished.
    root_score: i32,
    /// How often the best move changed lately; older changes count for less.
    best_changes: f64,
    /// Width of the window the root is searched with.
    root_delta: i32,
    /// Added to the evaluation, by side to move: whoever stands better at the
    /// root should look for a fight, the other side for calm.
    optimism: [i32; 2],
    /// What a draw is worth, by side to move: below zero for the side at the root
    /// when it plays with contempt.
    draw: [i32; 2],
    /// How often stored moves turn out best lately, up to `TRUST_MAX` either way.
    pub tt_trust: i32,
    /// Score of the previous search of this game, or `NONE`.
    pub last_score: i32,
    stopped: bool,
    tb: Option<SyzygyTB>,
    pub tm: TimeManager,
    pub silent: bool,
    pub wants: Wants,
    /// Root moves whose lines are already known in this iteration.
    done: Vec<Move>,
    /// Of the position being searched; for output only.
    castling: Castling,
    material: i32,
}

#[inline(always)]
fn is_win(s: i32) -> bool {
    s >= WIN_BOUND
}
#[inline(always)]
fn is_loss(s: i32) -> bool {
    s <= -WIN_BOUND
}
#[inline(always)]
fn is_decisive(s: i32) -> bool {
    s.abs() >= WIN_BOUND
}

fn score_to_tt(s: i32, ply: usize) -> i32 {
    match s {
        _ if s == NONE => NONE,
        _ if is_win(s) => s + ply as i32,
        _ if is_loss(s) => s - ply as i32,
        _ => s,
    }
}

/// `clock` is the number of plies since the last capture or pawn move. A win too
/// far away to arrive before the fifty-move rule is not taken as proven.
fn score_from_tt(s: i32, ply: usize, clock: u8) -> i32 {
    let far = |s: i32| (if s >= MATE_BOUND { MATE } else { TB_WIN }) - s > 100 - clock as i32;
    match s {
        _ if s == NONE => NONE,
        _ if is_win(s) && far(s) => WIN_BOUND - 1,
        _ if is_loss(s) && far(-s) => -WIN_BOUND + 1,
        _ if is_win(s) => s - ply as i32,
        _ if is_loss(s) => s + ply as i32,
        _ => s,
    }
}

pub fn format_score(s: i32) -> String {
    if s >= MATE_BOUND {
        format!("mate {}", (MATE - s + 1) / 2)
    } else if s <= -MATE_BOUND {
        format!("mate -{}", (MATE + s + 1) / 2)
    } else if is_decisive(s) {
        format!("cp {}", s.signum() * (20000 - (TB_WIN - s.abs())))
    } else {
        format!("cp {}", s * 100 / PIECE_VALUE[0])
    }
}

/// Material on the board in pawns.
pub fn material(b: &Board) -> i32 {
    b.pieces.iter().zip([1, 3, 3, 5, 9, 0]).map(|(p, v)| v * (p[0] | p[1]).count_ones() as i32).sum()
}

/// Chances of a win, draw and loss out of 1000. Fitted to the engine's own games.
pub fn wdl(score: i32, material: i32) -> [i32; 3] {
    if is_decisive(score) {
        return if score > 0 { [1000, 0, 0] } else { [0, 0, 1000] };
    }
    let m = material.clamp(10, 78) as f64 / 58.0;
    let half = WDL_HALF[0] + m * (WDL_HALF[1] + m * WDL_HALF[2]);
    let slope = WDL_SLOPE[0] + m * (WDL_SLOPE[1] + m * WDL_SLOPE[2]);
    let win = |s: i32| (1000.0 / (1.0 + ((half - s as f64) / slope).exp())).round() as i32;
    let (w, l) = (win(score), win(-score));
    [w, 1000 - w - l, l]
}

/// The score that wins half of the games, and how gradual the change is around
/// it, as polynomials of the material.
const WDL_HALF: [f64; 3] = [348.0, -165.0, 64.5];
const WDL_SLOPE: [f64; 3] = [77.5, -4.0, 43.0];

pub fn legal_moves(b: &mut Board) -> Vec<Move> {
    let mut list = MoveList::new();
    b.generate_pseudo_legal_moves(&mut list);
    list.iter()
        .copied()
        .filter(|&m| {
            b.make_move(m);
            let ok = !b.was_illegal();
            b.unmake_move(m);
            ok
        })
        .collect()
}

impl SearchThread {
    pub fn new(id: usize, shared: Arc<SharedState>) -> Self {
        SearchThread {
            id,
            hist: Histories::new(Arc::clone(&shared.histories)),
            shared,
            nodes: 0,
            flushed: 0,
            tb_hits: 0,
            stack: Box::new([FRAME; MAX_PLY + OFFSET + 4]),
            pv: vec![[0; MAX_PLY + 1]; MAX_PLY + 1].into_boxed_slice().try_into().unwrap(),
            pv_len: [0; MAX_PLY + 1],
            root_moves: Vec::new(),
            sel_depth: 0,
            nmp_min_ply: 0,
            root_depth: 0,
            root_best: 0,
            root_score: NONE,
            best_changes: 0.0,
            root_delta: INF,
            optimism: [0; 2],
            draw: [0; 2],
            tt_trust: 0,
            last_score: NONE,
            stopped: false,
            tb: None,
            tm: TimeManager::unlimited(),
            silent: false,
            wants: Wants::default(),
            done: Vec::new(),
            castling: Board::default().castling,
            material: 0,
        }
    }

    fn check_stop(&mut self) {
        // Exact node limits are honoured by the main thread only.
        if self.id == 0 && self.nodes >= self.tm.node_limit {
            self.shared.stop.store(true, Relaxed);
        }
        if self.nodes & 1023 == 0 {
            self.shared.nodes.fetch_add(self.nodes - self.flushed, Relaxed);
            self.flushed = self.nodes;
            // While pondering the clock is not ours. The time already spent
            // counts once the opponent plays the expected move.
            if self.id == 0
                && !crate::HOLD.load(Relaxed)
                && (self.tm.hard_limit_reached()
                    || self.shared.stop_votes.load(Relaxed) >= self.shared.stop_majority())
            {
                self.shared.stop.store(true, Relaxed);
            }
        }
        // The first iteration always completes so that there is a move to play.
        if self.root_depth > 1 && self.shared.stop.load(Relaxed) {
            self.stopped = true;
        }
    }

    pub fn think(&mut self, board: &mut Board, max_depth: i32) -> SearchResult {
        self.nodes = 0;
        self.flushed = 0;
        self.tb_hits = 0;
        self.stopped = false;
        self.nmp_min_ply = 0;
        self.best_changes = 0.0;
        self.stack.fill(FRAME);
        self.hist.new_search();
        self.tb = syzygy::get_global_syzygy();
        board.nnue.reset();
        self.castling = board.castling;
        self.material = material(board);
        let contempt = self.wants.contempt * PIECE_VALUE[0] / 100;
        self.draw[board.side_to_move as usize] = -contempt;
        self.draw[board.side_to_move.flip() as usize] = contempt;
        self.done.clear();
        self.root_moves = legal_moves(board).into_iter().map(|mv| RootMove { mv, nodes: 0 }).collect();
        let only = &self.wants.only;
        if self.root_moves.iter().any(|r| only.contains(&r.mv)) {
            self.root_moves.retain(|r| only.contains(&r.mv));
        }
        let lines = self.wants.lines.clamp(1, self.root_moves.len().max(1));

        let mut best = SearchResult::default();
        if self.root_moves.is_empty() {
            best.score = if board.in_check() { -MATE } else { 0 };
            return best;
        }
        best.pv.push(self.root_moves[0].mv);

        let mut stability = 0;
        let mut voted = false;
        let mut avg_score = 0;
        // Nodes spent on the best line rather than on the others.
        let mut main_nodes = 0;
        for depth in 1..=max_depth.clamp(1, MAX_PLY as i32 - 1) {
            self.root_depth = depth;
            self.sel_depth = 0;
            let prev_score = best.score;
            self.best_changes /= 2.0;

            let lean = p::optimism() * avg_score / (avg_score.abs() + p::opt_half());
            let us = board.side_to_move as usize;
            self.optimism[us] = lean;
            self.optimism[1 - us] = -lean;
            let old = Line { score: prev_score, depth: depth - 1, pv: best.pv.clone() };
            let before = self.nodes;
            let score = self.search_window(board, depth, avg_score, &mut best);
            main_nodes += self.nodes - before;

            if self.stopped {
                // Root moves finished before the clock ran out still count: the
                // old best move came first, so a new one has beaten it. A loss is
                // not trusted, as an unsearched move might avoid it.
                if self.root_score != NONE && !is_loss(self.root_score) {
                    best.score = self.root_score;
                    best.unreported = true;
                    if self.pv_len[0] > 0 {
                        best.pv = self.pv[0][..self.pv_len[0]].to_vec();
                    }
                }
                if lines > 1 && best.pv[0] != old.pv[0] {
                    best.others.retain(|l| l.pv[0] != best.pv[0]);
                    best.others.insert(0, old);
                }
                break;
            }
            let old_move = old.pv[0];
            if self.pv_len[0] > 0 {
                best.pv = self.pv[0][..self.pv_len[0]].to_vec();
            }
            best.score = score;
            best.depth = depth;
            best.unreported = false;
            avg_score = if depth == 1 { score } else { (avg_score + score) / 2 }.clamp(-600, 600);
            if lines > 1 {
                self.search_others(board, depth, lines, old, &mut best);
            }
            stability = if best.pv[0] == old_move { stability + 1 } else { 0 };
            if self.stopped {
                break;
            }

            if self.id == 0 {
                self.shared.nodes.fetch_add(self.nodes - self.flushed, Relaxed);
                self.flushed = self.nodes;
                if !self.silent {
                    self.report(&best);
                }
            }
            if self.wants.mate > 0 && best.score.abs() >= MATE - 2 * self.wants.mate {
                self.shared.stop.store(true, Relaxed);
                break;
            }
            // Every thread judges the time from its own search; the majority decides.
            let spent = self.root_moves.iter().find(|r| r.mv == best.pv[0]).map_or(0, |r| r.nodes);
            let effort = spent as f64 / main_nodes.max(1) as f64;
            let drop = if depth > 5 { prev_score - best.score } else { 0 };
            let trend = if self.last_score == NONE { 0 } else { self.last_score - best.score };
            let settled = Settled { stability, effort, drop, trend, changes: self.best_changes };
            let enough = self.tm.should_stop(depth, &settled, self.root_moves.len());
            if enough != voted {
                voted = enough;
                let votes = &self.shared.stop_votes;
                if !enough {
                    votes.fetch_sub(1, Relaxed);
                } else if votes.fetch_add(1, Relaxed) + 1 >= self.shared.stop_majority() && !crate::HOLD.load(Relaxed) {
                    self.shared.stop.store(true, Relaxed);
                    break;
                }
            }
        }
        self.shared.nodes.fetch_add(self.nodes - self.flushed, Relaxed);
        self.flushed = self.nodes;
        self.last_score = best.score;
        self.tb = None; // root probing needs the only handle
        best
    }

    /// Searches the root with a window around the last score, widened until the
    /// new one fits. `best` always holds the latest usable line.
    fn search_window(&mut self, board: &mut Board, depth: i32, avg: i32, best: &mut SearchResult) -> i32 {
        let prev_score = best.score;
        let mut delta = p::asp_delta() + avg * avg / 16000;
        let (mut alpha, mut beta) = (-INF, INF);
        if depth >= 4 && !is_decisive(prev_score) {
            alpha = (prev_score - delta).max(-INF);
            beta = (prev_score + delta).min(INF);
        }
        let mut fail_highs = 0;
        loop {
            let d = (depth - fail_highs).max(1);
            self.root_best = if depth > 1 { best.pv[0] } else { 0 };
            self.root_score = NONE;
            self.root_delta = beta - alpha;
            let s = self.search::<true>(board, alpha, beta, d, 0, false);
            if self.stopped {
                break s;
            }
            // Kept in case time runs out during the re-search.
            best.score = s;
            best.unreported = true;
            if s <= alpha {
                beta = (alpha + beta) / 2;
                alpha = (s - delta).max(-INF);
                fail_highs = 0;
            } else if s >= beta {
                beta = (s + delta).min(INF);
                fail_highs = (fail_highs + 1).min(3);
                if self.pv_len[0] > 0 {
                    best.pv = self.pv[0][..self.pv_len[0]].to_vec();
                }
            } else {
                break s;
            }
            delta += delta / 2;
            if delta > 1500 {
                (alpha, beta) = (-INF, INF);
            }
        }
    }

    /// Finds the lines after the best one by leaving out the moves already
    /// covered. Afterwards `best` is the best of them all.
    fn search_others(&mut self, board: &mut Board, depth: i32, lines: usize, old_best: Line, best: &mut SearchResult) {
        let mut old = std::mem::take(&mut best.others);
        old.insert(0, old_best);
        let mut found = vec![Line { score: best.score, depth, pv: best.pv.clone() }];
        let changes = self.best_changes;
        while found.len() < lines && !self.stopped {
            self.done.push(found.last().unwrap().pv[0]);
            let start = old.iter().find(|l| !self.done.contains(&l.pv[0]));
            let start = start.cloned().unwrap_or_else(|| {
                let free = self.root_moves.iter().find(|r| !self.done.contains(&r.mv));
                Line { pv: vec![free.unwrap().mv], ..Line::default() }
            });
            let mut r = SearchResult { score: start.score, pv: start.pv, ..SearchResult::default() };
            let score = self.search_window(board, depth, start.score.clamp(-600, 600), &mut r);
            if !self.stopped {
                let pv = if self.pv_len[0] > 0 { self.pv[0][..self.pv_len[0]].to_vec() } else { r.pv };
                found.push(Line { score, depth, pv });
            }
        }
        self.done.clear();
        self.best_changes = changes;
        found.sort_by_key(|l| std::cmp::Reverse(l.score));
        // Out of time: the last iteration fills in for what is missing.
        for l in old {
            if found.len() < lines && l.depth > 0 && found.iter().all(|f| f.pv[0] != l.pv[0]) {
                found.push(l);
            }
        }
        let first = found.remove(0);
        found.sort_by_key(|l| std::cmp::Reverse(l.score));
        (best.score, best.pv, best.others) = (first.score, first.pv, found);
        best.unreported = self.stopped;
    }

    pub fn report(&self, r: &SearchResult) {
        let ms = self.tm.elapsed_ms().max(1);
        let nodes = self.shared.nodes.load(Relaxed);
        let best = Line { score: r.score, depth: r.depth, pv: r.pv.clone() };
        for (i, l) in std::iter::once(&best).chain(&r.others).take(self.wants.shown).enumerate() {
            let pv: Vec<String> = l.pv.iter().map(|&m| self.castling.format(m)).collect();
            let wdl = if self.wants.show_wdl {
                let [w, d, l] = wdl(l.score, self.material);
                format!(" wdl {w} {d} {l}")
            } else {
                String::new()
            };
            println!(
                "info depth {} seldepth {} multipv {} score {}{wdl} nodes {} nps {} hashfull {} tbhits {} time {} pv {}",
                l.depth,
                self.sel_depth,
                i + 1,
                format_score(l.score),
                nodes,
                nodes * 1000 / ms,
                self.shared.tt.hashfull(),
                self.tb_hits,
                ms,
                pv.join(" ")
            );
        }
    }

    #[inline(always)]
    fn prev_moves(&self, i: usize) -> [PieceTo; 4] {
        [
            self.stack[i - 1].piece_to,
            self.stack[i - 2].piece_to,
            self.stack[i - 4].piece_to,
            self.stack[i - 6].piece_to,
        ]
    }

    #[inline(always)]
    fn correction(&self, b: &Board, i: usize) -> i32 {
        self.hist.correction(
            b,
            self.stack[i - 1].piece_to,
            self.stack[i - 2].piece_to,
            self.stack[i - 4].piece_to,
        )
    }

    /// Applies optimism and history correction, and fades towards a draw as the 50-move rule nears.
    #[inline(always)]
    fn adjust_eval(&self, b: &Board, raw: i32, correction: i32) -> i32 {
        let us = b.side_to_move as usize;
        let men = b.occupancy[2].count_ones() as i32;
        let lean = self.optimism[us] * (8 + men) / 100;
        // With contempt, every position with much left to play for is worth
        // more, so that pieces stay on long before a draw is in sight.
        let draw = self.draw[us];
        let fight = -draw * p::contempt_eval() * men / 3200;
        let v = draw + (raw + lean + fight - draw) * (220 - b.halfmove_clock.min(100) as i32) / 220;
        (v + correction).clamp(-WIN_BOUND + 1, WIN_BOUND - 1)
    }

    /// The opponent's last move was a quiet one, among the first `early` tried,
    /// and we have a strong reply: make it less attractive as a follow-up.
    fn punish_refuted(&mut self, i: usize, depth: i32, early: usize) {
        let last = self.stack[i - 1];
        if last.mv != 0 && last.count <= early && !moves::is_noisy(last.mv) {
            let before = if i > OFFSET + 1 { self.prev_moves(i - 1) } else { [NO_MOVE; 4] };
            self.hist.update_cont(&before, last.piece_to, -stat_bonus(depth) * p::refuted_mul() / 1024);
        }
    }

    /// Whether root move `m` belongs to the line now being looked for.
    fn wanted(&self, m: Move) -> bool {
        !self.done.contains(&m) && (self.wants.only.is_empty() || self.root_moves.iter().any(|r| r.mv == m))
    }

    fn trust_tt(&mut self, bonus: i32) {
        let b = bonus.clamp(-TRUST_MAX, TRUST_MAX);
        self.tt_trust += b - self.tt_trust * b.abs() / TRUST_MAX;
    }

    /// Whether what is stored for the position after `m` supports a cutoff based
    /// on `score`. Nothing stored counts as agreement.
    fn next_agrees(&self, b: &mut Board, m: Move, score: i32, beta: i32) -> bool {
        if m == 0 || is_decisive(score) || !movegen::is_pseudo_legal(b, m) {
            return true;
        }
        b.make_move(m);
        let next = if b.was_illegal() { None } else { self.shared.tt.probe(b.zobrist_hash) };
        b.unmake_move(m);
        next.is_none_or(|t| t.score == NONE || (score >= beta) == (-t.score >= beta))
    }

    fn update_pv(&mut self, ply: usize, m: Move) {
        let (head, tail) = self.pv.split_at_mut(ply + 1);
        let n = self.pv_len[ply + 1];
        head[ply][0] = m;
        head[ply][1..=n].copy_from_slice(&tail[0][..n]);
        self.pv_len[ply] = n + 1;
    }

    /// `make_move` plus the bookkeeping every caller needs. Returns false, with
    /// the move already undone, if it was illegal.
    #[inline(always)]
    fn make(&mut self, b: &mut Board, m: Move, i: usize) -> bool {
        let (pt, victim) = (piece_to(b, m), victim(b, m));
        self.shared.tt.prefetch(b.likely_key_after(m));
        b.make_move(m);
        if b.was_illegal() {
            b.unmake_move(m);
            return false;
        }
        self.shared.tt.prefetch(b.zobrist_hash);
        self.stack[i].mv = m;
        self.stack[i].piece_to = pt;
        self.stack[i].victim = victim;
        self.nodes += 1;
        true
    }

    fn search<const PV: bool>(
        &mut self,
        b: &mut Board,
        mut alpha: i32,
        mut beta: i32,
        mut depth: i32,
        ply: usize,
        cut_node: bool,
    ) -> i32 {
        if depth <= 0 {
            return self.qsearch::<PV>(b, alpha, beta, ply);
        }
        let i = ply + OFFSET;
        let root = ply == 0;
        self.pv_len[ply] = 0;
        self.check_stop();
        if self.stopped {
            return 0;
        }
        if PV {
            self.sel_depth = self.sel_depth.max(ply + 1);
        }

        let in_check = b.in_check();
        if !root {
            let draw = self.draw[b.side_to_move as usize];
            if b.is_repetition(ply) {
                return draw;
            }
            if b.halfmove_clock >= 100 {
                // Checkmate on the hundredth ply takes precedence over the draw.
                return if in_check && legal_moves(b).is_empty() { -MATE + ply as i32 } else { draw };
            }
            if ply >= MAX_PLY - 1 {
                return if in_check { 0 } else { eval::evaluate(b) };
            }
            // A repetition is there for the taking, so we have at least a draw.
            if alpha < draw && b.upcoming_repetition(ply) {
                alpha = draw;
                if alpha >= beta {
                    return alpha;
                }
            }
            // Mate distance pruning.
            alpha = alpha.max(-MATE + ply as i32);
            beta = beta.min(MATE - ply as i32 - 1);
            if alpha >= beta {
                return alpha;
            }
        }

        let excluded = self.stack[i].excluded;
        let hash = b.zobrist_hash;
        let tt = if excluded == 0 { self.shared.tt.probe(hash) } else { None };
        // Other threads overwrite the root's entry, so the root uses its own move.
        let tt_move = if root && self.root_best != 0 { self.root_best } else { tt.map_or(0, |t| t.mv) };
        let tt_score = tt.map_or(NONE, |t| score_from_tt(t.score, ply, b.halfmove_clock));
        let tt_bound = tt.map_or(Bound::None, |t| t.bound);
        let tt_depth = tt.map_or(-1, |t| t.depth);
        let tt_noisy = tt_move != 0 && moves::is_noisy(tt_move);
        if excluded == 0 {
            self.stack[i].tt_pv = PV || tt.is_some_and(|t| t.pv);
        }
        let tt_pv = self.stack[i].tt_pv;

        if !PV
            && excluded == 0
            && tt_score != NONE
            && tt_depth >= depth + (tt_score > beta) as i32
            && b.halfmove_clock < 90
            && (if tt_score >= beta { tt_bound.is_lower() } else { tt_bound.is_upper() })
            // At low depth, a result that goes against expectations is not trusted.
            && (cut_node == (tt_score >= beta) || depth > 4)
        {
            if tt_score >= beta && tt_move != 0 && !tt_noisy && movegen::is_pseudo_legal(b, tt_move) {
                let prev = self.prev_moves(i);
                let threats = movegen::threats(b, b.side_to_move.flip()).all;
                self.hist.update_quiet(b, tt_move, &prev, threats, (p::tt_bonus() * depth).min(1200));
                self.punish_refuted(i, depth, 3);
            }
            if depth < 7 || self.next_agrees(b, tt_move, tt_score, beta) {
                return tt_score;
            }
        }

        // Tablebases. Results are exact only right after a zeroing move.
        let mut max_score = INF;
        let mut best = -INF;
        if !root && excluded == 0 && b.halfmove_clock == 0 && b.castling_rights == 0 {
            if let Some(tb) = &self.tb {
                let (pieces, max) = (b.occupancy[2].count_ones(), syzygy::max_pieces());
                if pieces < max || (pieces == max && depth >= 2) {
                    if let Some(wdl) = syzygy::probe_wdl(b, tb) {
                        self.tb_hits += 1;
                        let (s, bound) = match wdl {
                            WdlProbeResult::Win => (TB_WIN - ply as i32, Bound::Lower),
                            WdlProbeResult::Loss => (-TB_WIN + ply as i32, Bound::Upper),
                            _ => (self.draw[b.side_to_move as usize], Bound::Exact),
                        };
                        if bound == Bound::Exact
                            || (bound == Bound::Lower && s >= beta)
                            || (bound == Bound::Upper && s <= alpha)
                        {
                            self.shared.tt.store(hash, TTData {
                                mv: 0,
                                score: score_to_tt(s, ply),
                                eval: NONE,
                                depth: (depth + 6).min(MAX_PLY as i32),
                                bound,
                                pv: tt_pv,
                            });
                            return s;
                        }
                        if PV {
                            if bound == Bound::Lower {
                                best = s;
                                alpha = alpha.max(s);
                            } else {
                                max_score = s;
                            }
                        }
                    }
                }
            }
        }

        let threats = movegen::threats(b, b.side_to_move.flip());
        self.stack[i].threats = threats.all;

        // Static evaluation.
        let correction = if in_check { 0 } else { self.correction(b, i) };
        let mut raw_eval = NONE;
        let mut eval = NONE; // static eval, refined by the TT score when that is tighter
        if in_check {
            self.stack[i].static_eval = NONE;
        } else if excluded != 0 {
            eval = self.stack[i].static_eval;
        } else {
            raw_eval = match tt {
                Some(t) if t.eval != NONE => t.eval,
                _ => eval::evaluate(b),
            };
            let s = self.adjust_eval(b, raw_eval, correction);
            self.stack[i].static_eval = s;
            eval = s;
            if tt.is_none() {
                self.shared.tt.store(hash, TTData {
                    mv: 0,
                    score: NONE,
                    eval: raw_eval,
                    depth: 0,
                    bound: Bound::None,
                    pv: tt_pv,
                });
            } else if tt_score != NONE
                && (if tt_score > s { tt_bound.is_lower() } else { tt_bound.is_upper() })
            {
                eval = tt_score;
            }
        }
        let static_eval = self.stack[i].static_eval;
        self.stack[i].in_check = in_check;
        self.stack[i + 1].excluded = 0;
        self.stack[i + 1].cutoffs = 0;
        self.stack[i].double_ext = if root { 0 } else { self.stack[i - 1].double_ext };

        // Is our position better than it was at our previous turn?
        let (improving, improvement) = {
            let before = if self.stack[i - 2].static_eval != NONE {
                self.stack[i - 2].static_eval
            } else {
                self.stack[i - 4].static_eval
            };
            if in_check {
                (false, 0)
            } else if before == NONE {
                (true, 0)
            } else {
                (static_eval > before, static_eval - before)
            }
        };

        if !in_check && excluded == 0 {
            // The opponent's last quiet move is as good as the eval swing it caused.
            let last = self.stack[i - 1];
            if last.mv != 0 && last.static_eval != NONE && !moves::is_noisy(last.mv) {
                let swing = -(last.static_eval + static_eval);
                self.hist.update_main_for(b.side_to_move.flip(), last.mv, last.threats, (swing * p::swing_mul()).clamp(-900, 900));
            }
        }

        // Second look at the reduction that led here, now that the evaluation
        // shows what the opponent's move did. Taken, so that a repeated search of
        // this node does not apply it again.
        let reduction = if root { 0 } else { std::mem::take(&mut self.stack[i - 1].reduction) };
        if reduction > 0 && !in_check && excluded == 0 && self.stack[i - 1].static_eval != NONE {
            // Positive if we are better off than before the move.
            let swing = self.stack[i - 1].static_eval + static_eval;
            if reduction >= 3 && swing <= p::hind_up() {
                depth += 1;
            } else if reduction >= 2 && depth >= 2 && swing > p::hind_down() {
                depth -= 1;
            }
        }

        // Whole-node pruning.
        // A sacrifice that mates looks bad until the end, so none of this helps when
        // looking for one.
        let mating = self.wants.mate > 0;
        if !PV && !in_check && excluded == 0 && !mating {
            // Razoring: hopeless even with a quiet move; let captures decide.
            if depth <= 4 && eval + p::razor_base() + p::razor_mul() * depth * depth < alpha {
                let s = self.qsearch::<false>(b, alpha, alpha + 1, ply);
                if s <= alpha && !is_decisive(s) {
                    return s;
                }
            }

            // Reverse futility: so far ahead that the opponent will avoid this.
            if depth <= p::rfp_depth()
                && !tt_pv
                && !is_decisive(eval)
                && !is_loss(beta)
                && (tt_move == 0 || tt_noisy)
            {
                let margin = p::rfp_mul() * (depth - improving as i32) + correction.abs() / 2;
                if eval - margin.max(20) >= beta {
                    return beta + (eval - beta) / 3;
                }
            }

            // Null move: if passing still beats beta, a real move will too. Only
            // worth trying where a cutoff is expected.
            if cut_node
                && self.stack[i - 1].mv != 0
                && depth >= 3
                && eval >= beta
                && static_eval >= beta - p::nmp_depth() * depth + p::nmp_off()
                && !is_loss(beta)
                && ply >= self.nmp_min_ply
                && b.has_non_pawn_material(b.side_to_move)
            {
                let r = p::nmp_base() / 1024 + depth / 3 + ((eval - beta) / p::nmp_eval_div()).min(3);
                self.stack[i].mv = 0;
                self.stack[i].piece_to = NO_MOVE;
                let undo = b.make_null_move();
                self.shared.tt.prefetch(b.zobrist_hash);
                let s = -self.search::<false>(b, -beta, -beta + 1, depth - r, ply + 1, !cut_node);
                b.unmake_null_move(undo);
                if self.stopped {
                    return 0;
                }
                if s >= beta {
                    let s = if is_win(s) { beta } else { s };
                    if self.nmp_min_ply != 0 || depth < 14 {
                        return s;
                    }
                    // Guard against zugzwang at high depth.
                    self.nmp_min_ply = ply + 3 * (depth - r) as usize / 4;
                    let v = self.search::<false>(b, beta - 1, beta, depth - r, ply, false);
                    self.nmp_min_ply = 0;
                    if v >= beta {
                        return s;
                    }
                } else if s >= beta - p::nmp_near() {
                    // Passing almost holds, so a real move most likely does.
                    depth -= 1;
                }
            }

            // ProbCut: a capture that beats beta by a margin at reduced depth
            // will almost surely beat beta at full depth.
            let pc_beta = beta + p::probcut() - p::probcut_imp() * improving as i32;
            if depth >= 5
                && !is_decisive(beta)
                && !(tt_score != NONE && tt_depth >= depth - 3 && tt_score < pc_beta)
            {
                let mut picker = MovePicker::noisy(b, tt_move, Some(threats), pc_beta - static_eval);
                while let Some(m) = picker.next(b, &self.hist) {
                    if !self.make(b, m, i) {
                        continue;
                    }
                    let mut s = -self.qsearch::<false>(b, -pc_beta, -pc_beta + 1, ply + 1);
                    // The more the capture wins, the less depth it takes to believe
                    // it, provided it also beats a higher bar.
                    let full = depth - 4 - improving as i32;
                    let mut d = full;
                    let mut bar = pc_beta;
                    if s >= pc_beta && full > 0 {
                        d = (full - (s - pc_beta) / p::pc_step()).max(0);
                        if d > 0 && d < full && !is_decisive(s) {
                            bar = pc_beta + p::pc_step() * 2 / 3 * (full - d);
                            s = -self.search::<false>(b, -bar, -bar + 1, d, ply + 1, !cut_node);
                        }
                        if d == full || s < bar {
                            (d, bar) = (full, pc_beta);
                            s = -self.search::<false>(b, -bar, -bar + 1, d, ply + 1, !cut_node);
                        }
                    }
                    b.unmake_move(m);
                    if self.stopped {
                        return 0;
                    }
                    if s >= bar {
                        self.shared.tt.store(hash, TTData {
                            mv: m,
                            score: score_to_tt(s, ply),
                            eval: raw_eval,
                            depth: d.max(0) + 1,
                            bound: Bound::Lower,
                            pv: tt_pv,
                        });
                        return if is_decisive(s) { s } else { s - (bar - beta) };
                    }
                }
            }
        }

        // Already good enough counts as improving from here on.
        let improving = improving || !in_check && static_eval >= beta;

        // Internal iterative reduction: without a TT move this node is either
        // unimportant or will be revisited with one.
        if (PV || cut_node) && depth >= 5 && tt_move == 0 && excluded == 0 {
            depth -= 1;
        }

        // An earlier, slightly shallower search already found us far ahead.
        let far = beta + p::small_probcut();
        if !PV
            && tt_score != NONE
            && tt_score >= far
            && tt_bound.is_lower()
            && tt_depth >= depth - 4
            && !is_decisive(beta)
            && !is_decisive(tt_score)
        {
            return far;
        }

        let prev = self.prev_moves(i);
        let mut picker = MovePicker::new(b, tt_move, prev, threats, ply);
        let mut best_move = 0;
        let mut count = 0;
        let alpha_orig = alpha;
        let mut quiets = Tried::new();
        let mut noisies = Tried::new();
        // Best score without the stored move, and the score of that move.
        let (mut others, mut tt_result) = (NONE, NONE);
        let us = b.side_to_move;
        let has_pieces = b.has_non_pawn_material(us);

        let checks = movegen::CheckSquares::new(b);
        while let Some(m) = picker.next(b, &self.hist) {
            if m == excluded || root && !self.wanted(m) {
                continue;
            }
            let noisy = moves::is_noisy(m);
            let pt = piece_to(b, m);
            let check = checks.given_by(b, m);
            let history = if noisy {
                self.hist.capture(b, m, threats.all)
            } else {
                self.hist.main(b, m, threats.all)
                    + self.hist.cont(prev[0], pt)
                    + self.hist.cont(prev[1], pt)
                    + self.hist.pawn(b, pt) / 2
            };
            let mut r = LMR[depth.min(63) as usize][(count + 1).min(63)];

            // Per-move pruning, once a non-losing line exists.
            if !root && has_pieces && !is_loss(best) && !mating {
                let lmr_depth = (depth - 1 - (r - history * 16 / p::prune_hist()) / 1024).max(0);
                if !noisy {
                    if count as i32 >= (4 + depth * depth) / (2 - improving as i32) {
                        picker.skip_quiets = true;
                    }
                    let hope = static_eval + p::fut_base() + p::fut_mul() * lmr_depth;
                    if !in_check && !check && lmr_depth <= 9 && hope <= alpha && !is_win(alpha) {
                        // The skipped moves might have scored this much.
                        if !is_decisive(best) {
                            best = best.max(hope);
                        }
                        picker.skip_quiets = true;
                        continue;
                    }
                    if depth <= 5 && history < -p::hist_prune() * depth {
                        continue;
                    }
                    if !see_ge(b, m, -p::see_quiet() * lmr_depth * lmr_depth) {
                        continue;
                    }
                } else if picker.stage != Stage::GoodNoisy || depth <= 7 {
                    if !in_check
                        && !check
                        && lmr_depth <= 6
                        && moves::is_capture(m)
                        && static_eval + p::capfut_base() + p::capfut_mul() * lmr_depth + crate::see::gain(b, m) + history / 9 <= alpha
                        && !is_win(alpha)
                    {
                        continue;
                    }
                    if !see_ge(b, m, -(p::see_noisy() * depth + history / 30).max(0)) {
                        continue;
                    }
                }
            }

            // Singular extension: search this node without the TT move. If
            // nothing else comes close, the TT move is forced and worth more depth.
            let mut ext = 0;
            if !root
                && m == tt_move
                && excluded == 0
                && depth >= 7
                && tt_bound.is_lower()
                && tt_depth >= depth - 3
                && !is_decisive(tt_score)
                && ply < 2 * self.root_depth as usize
            {
                let s_beta = tt_score - depth * (p::se_margin() + 32 * (tt_pv && !PV) as i32) / 32;
                self.stack[i].excluded = m;
                let s = self.search::<false>(b, s_beta - 1, s_beta, (depth - 1) / 2, ply, cut_node);
                self.stack[i].excluded = 0;
                if self.stopped {
                    return 0;
                }
                others = s;
                if s < s_beta {
                    ext = 1;
                    let double = p::se_double() - p::se_trust() * self.tt_trust / TRUST_MAX;
                    if !PV && s < s_beta - double && self.stack[i].double_ext < 12 {
                        ext = 2 + (!noisy && s < s_beta - p::se_triple()) as i32;
                        self.stack[i].double_ext += 1;
                    }
                } else if s >= beta && !is_decisive(s) {
                    // Several moves beat beta: multi-cut.
                    self.trust_tt(-400 - 100 * depth);
                    return s;
                } else if tt_score >= beta {
                    ext = -2 - !PV as i32;
                } else if cut_node {
                    ext = -2;
                }
            } else if !root
                && m == tt_move
                && excluded == 0
                && depth < 7
                && cut_node
                && !in_check
                && eval <= alpha - p::ldse_margin()
                && ply < 2 * self.root_depth as usize
            {
                // A stored move expected to turn a bad position around.
                ext = 1;
            }

            let nodes_before = self.nodes;
            if !self.make(b, m, i) {
                continue;
            }
            count += 1;
            self.stack[i].count = count;
            let mut new_depth = depth - 1 + ext;

            let mut s = NONE;
            if depth >= 2 && count > 1 + root as usize {
                r += p::lmr_off();
                if PV {
                    // Wide windows matter more than those left after a good move.
                    r -= p::lmr_pv() + p::lmr_window() * (beta - alpha).min(self.root_delta) / self.root_delta;
                }
                r -= (p::lmr_gain() * improvement.clamp(-1000, 1000) / 128).clamp(-240, 1100);
                if others != NONE && tt_result != NONE {
                    // The stored move is far ahead of the rest.
                    r += (p::lmr_forced() * (tt_result - others - 185).clamp(0, 1000) / 128).min(2000);
                }
                r += p::lmr_cut() * cut_node as i32 + p::lmr_no_move() * (cut_node && tt_move == 0) as i32;
                if tt_pv {
                    r -= p::lmr_ttpv();
                    r -= p::lmr_pv_deep() * (tt_score != NONE && tt_depth >= depth) as i32;
                    r -= p::lmr_pv_high() * (tt_score != NONE && tt_score > alpha) as i32;
                }
                // The stored result says little good about this node, or little at all.
                r += p::lmr_tt_low() * (tt_score != NONE && tt_score <= alpha) as i32;
                r += p::lmr_tt_shallow() * (tt_score != NONE && tt_depth < depth) as i32;
                if !noisy && !in_check && !is_decisive(alpha) {
                    // The further behind, the less a quiet move will help.
                    r += p::lmr_behind() * (alpha - eval).clamp(-64, 96) / 16;
                }
                r += p::lmr_ttcap() * (tt_noisy && !noisy) as i32;
                r += p::lmr_imp() * !improving as i32;
                r += p::lmr_cutoff() * (self.stack[i + 1].cutoffs > 2) as i32;
                r -= p::lmr_check() * b.in_check() as i32;
                r -= correction.abs() * p::lmr_corr();
                r -= history * 16 / p::lmr_hist() + p::lmr_noisy() * noisy as i32;

                if !PV && !cut_node {
                    r += r * p::lmr_all() / (256 * depth + 286);
                }

                let d = (new_depth - r / 1024).clamp(1, new_depth.max(1) + (PV || cut_node) as i32 * (r < -1024) as i32);
                self.stack[i].reduction = new_depth - d;
                s = -self.search::<false>(b, -alpha - 1, -alpha, d, ply + 1, true);
                self.stack[i].reduction = 0;
                if s > alpha && d < new_depth {
                    new_depth += (s > best + p::deeper()) as i32;
                    new_depth -= (s < best + p::shallower()) as i32;
                    if d < new_depth {
                        s = -self.search::<false>(b, -alpha - 1, -alpha, new_depth, ply + 1, !cut_node);
                    }
                    if !noisy {
                        let bonus = if s <= alpha { -stat_bonus(new_depth) } else { stat_bonus(new_depth) };
                        self.hist.update_cont(&prev, pt, bonus);
                    }
                }
            } else if !PV || count > 1 {
                // No stored move, and other signs that this node matters little.
                r += p::lmr_cut() * cut_node as i32 + p::lmr_no_move() * (cut_node && tt_move == 0) as i32;
                r += p::lmr_imp() * !improving as i32;
                r += p::lmr_cutoff() * (self.stack[i + 1].cutoffs > 2) as i32;
                r -= p::lmr_ttpv() * tt_pv as i32;
                let less = (tt_move == 0 && r > p::full_reduce()) as i32;
                s = -self.search::<false>(b, -alpha - 1, -alpha, new_depth - less, ply + 1, !cut_node);
            }
            if PV && (count == 1 || s > alpha) {
                s = -self.search::<true>(b, -beta, -alpha, new_depth, ply + 1, false);
            }
            b.unmake_move(m);
            if self.stopped {
                return 0;
            }

            if m == tt_move {
                tt_result = s;
            }
            if root {
                let spent = self.nodes - nodes_before;
                if let Some(rm) = self.root_moves.iter_mut().find(|rm| rm.mv == m) {
                    rm.nodes += spent;
                }
                if count == 1 || s > alpha {
                    self.best_changes += (count > 1) as i32 as f64;
                    self.root_score = s;
                }
            }

            if s > best {
                best = s;
                if s > alpha {
                    best_move = m;
                    if PV {
                        self.update_pv(ply, m);
                    }
                    if s >= beta {
                        self.stack[i].cutoffs += (ext < 2) as u32;
                        break;
                    }
                    alpha = s;
                    // Later moves only have to be refuted.
                    if depth > 3 && depth < 12 && !is_decisive(s) {
                        depth -= p::raise_cut();
                    }
                }
            }
            if m != best_move {
                if noisy { noisies.push(m) } else { quiets.push(m) }
            }
        }

        if count == 0 {
            // Every move may have been pruned rather than illegal, but pruning
            // requires a searched move first, so this is mate or stalemate.
            return if excluded != 0 {
                alpha
            } else if in_check {
                -MATE + ply as i32
            } else {
                self.draw[b.side_to_move as usize]
            };
        }

        if !PV && best_move != 0 && tt_move != 0 && excluded == 0 {
            self.trust_tt(if best_move == tt_move { 800 } else { -800 });
        }
        // A move that only raised alpha is worth remembering too.
        if best_move != 0 {
            let bonus = stat_bonus(depth + (best > beta + 100) as i32);
            let malus = -stat_bonus(depth) * p::malus_mul() / 1024;
            if moves::is_noisy(best_move) {
                self.hist.update_capture(b, best_move, threats.all, bonus);
            } else {
                self.hist.update_quiet(b, best_move, &prev, threats.all, bonus);
                self.hist.update_low_ply(ply, best_move, bonus);
                for (n, &m) in quiets.as_slice().iter().enumerate() {
                    // The later a move was tried, the less there is to learn.
                    let malus = malus * 12 / (12 + n as i32);
                    self.hist.update_quiet(b, m, &prev, threats.all, malus);
                    self.hist.update_low_ply(ply, m, malus);
                }
            }
            if !root && best >= beta {
                self.punish_refuted(i, depth, 1);
            }
            for &m in noisies.as_slice() {
                self.hist.update_capture(b, m, threats.all, malus);
            }
        } else if !root {
            // Everything failed low: the opponent's last move was a good one.
            let last = self.stack[i - 1];
            if moves::is_noisy(last.mv) {
                self.hist.update_capture_for(last.piece_to, last.victim, last.mv, last.threats, stat_bonus(depth) * p::capture_mul() / 1024);
            } else if last.mv != 0 {
                let before = if ply >= 2 { self.prev_moves(i - 1) } else { [NO_MOVE; 4] };
                self.hist.update_cont(&before, last.piece_to, stat_bonus(depth));
                self.hist.update_main_for(us.flip(), last.mv, last.threats, stat_bonus(depth) * p::prior_main() / 1024);
            }
        }

        if best >= beta && !is_decisive(best) && !is_decisive(beta) {
            best = (best * depth + beta) / (depth + 1);
        }
        if PV {
            best = best.min(max_score);
        }

        // Without all its moves, the root says nothing about the position.
        if excluded == 0 && !(root && !self.done.is_empty()) {
            let bound = if best >= beta {
                Bound::Lower
            } else if PV && best > alpha_orig && best_move != 0 {
                Bound::Exact
            } else {
                Bound::Upper
            };
            self.shared.tt.store(hash, TTData {
                mv: best_move,
                score: score_to_tt(best, ply),
                eval: raw_eval,
                depth,
                bound,
                pv: tt_pv,
            });
            if !in_check
                && !(best_move != 0 && moves::is_noisy(best_move))
                && !is_decisive(best)
                && !(bound == Bound::Lower && best <= static_eval)
                && !(bound == Bound::Upper && best >= static_eval)
            {
                self.hist.update_correction(
                    b,
                    self.stack[i - 1].piece_to,
                    self.stack[i - 2].piece_to,
                    self.stack[i - 4].piece_to,
                    (best - static_eval) * depth * p::corr_rate() / 128,
                );
            }
        }
        best
    }

    fn qsearch<const PV: bool>(&mut self, b: &mut Board, mut alpha: i32, beta: i32, ply: usize) -> i32 {
        let i = ply + OFFSET;
        self.pv_len[ply] = 0;
        self.check_stop();
        if self.stopped {
            return 0;
        }
        if PV {
            self.sel_depth = self.sel_depth.max(ply + 1);
        }
        let draw = self.draw[b.side_to_move as usize];
        if b.is_repetition(ply) || b.halfmove_clock >= 100 {
            return draw;
        }
        let in_check = b.in_check();
        if ply >= MAX_PLY - 1 {
            return if in_check { 0 } else { eval::evaluate(b) };
        }
        if alpha < draw && b.upcoming_repetition(ply) {
            alpha = draw;
            if alpha >= beta {
                return alpha;
            }
        }

        let hash = b.zobrist_hash;
        let tt = self.shared.tt.probe(hash);
        let tt_score = tt.map_or(NONE, |t| score_from_tt(t.score, ply, b.halfmove_clock));
        let tt_bound = tt.map_or(Bound::None, |t| t.bound);
        let tt_move = tt.map_or(0, |t| t.mv);
        let tt_pv = PV || tt.is_some_and(|t| t.pv);
        if !PV
            && tt_score != NONE
            && (if tt_score >= beta { tt_bound.is_lower() } else { tt_bound.is_upper() })
        {
            return tt_score;
        }

        let mut raw_eval = NONE;
        let mut best = -INF;
        let mut futility = -INF;
        if !in_check {
            raw_eval = match tt {
                Some(t) if t.eval != NONE => t.eval,
                _ => eval::evaluate(b),
            };
            let s = self.adjust_eval(b, raw_eval, self.correction(b, i));
            self.stack[i].static_eval = s;
            best = s;
            if tt_score != NONE
                && !is_decisive(tt_score)
                && (if tt_score > s { tt_bound.is_lower() } else { tt_bound.is_upper() })
            {
                best = tt_score;
            }
            if best >= beta {
                if tt.is_none() {
                    self.shared.tt.store(hash, TTData {
                        mv: 0,
                        score: NONE,
                        eval: raw_eval,
                        depth: 0,
                        bound: Bound::None,
                        pv: tt_pv,
                    });
                }
                return if is_decisive(best) || is_decisive(beta) { best } else { (best + beta) / 2 };
            }
            alpha = alpha.max(best);
            futility = s + p::qs_fut();
        } else {
            self.stack[i].static_eval = NONE;
        }

        let recapture = if self.stack[i - 1].mv != 0 { moves::to_sq(self.stack[i - 1].mv) } else { 64 };
        let mut tried = 0;
        let mut picker = if in_check {
            MovePicker::new(b, tt_move, self.prev_moves(i), movegen::threats(b, b.side_to_move.flip()), ply)
        } else {
            MovePicker::noisy(b, tt_move, None, -p::qs_see())
        };
        let mut best_move = 0;
        let mut count = 0;
        while let Some(m) = picker.next(b, &self.hist) {
            if !is_loss(best) {
                if in_check {
                    // One evasion holds; only look at captures for something better.
                    picker.skip_quiets = true;
                    if !moves::is_noisy(m) {
                        continue;
                    }
                } else if !movegen::gives_direct_check(b, m) {
                    // Only the most promising captures, and recaptures, are tried.
                    tried += 1;
                    if tried > p::qs_moves() && moves::to_sq(m) != recapture {
                        continue;
                    }
                    if futility + crate::see::gain(b, m) <= alpha {
                        best = best.max(futility + crate::see::gain(b, m));
                        continue;
                    }
                    if futility <= alpha && !see_ge(b, m, 1) {
                        best = best.max(futility);
                        continue;
                    }
                }
            }
            if !self.make(b, m, i) {
                continue;
            }
            count += 1;
            let s = -self.qsearch::<PV>(b, -beta, -alpha, ply + 1);
            b.unmake_move(m);
            if self.stopped {
                return 0;
            }
            if s > best {
                best = s;
                if s > alpha {
                    best_move = m;
                    if PV {
                        self.update_pv(ply, m);
                    }
                    if s >= beta {
                        break;
                    }
                    alpha = s;
                }
            }
        }

        if in_check && count == 0 {
            return -MATE + ply as i32;
        }
        if best > beta && !is_decisive(best) && !is_decisive(beta) {
            best = (best + beta) / 2;
        }
        self.shared.tt.store(hash, TTData {
            mv: best_move,
            score: score_to_tt(best, ply),
            eval: raw_eval,
            depth: 0,
            bound: if best >= beta { Bound::Lower } else { Bound::Upper },
            pv: tt_pv,
        });
        best
    }
}

#[inline(always)]
fn stat_bonus(depth: i32) -> i32 {
    (p::bonus_mul() * depth - 60).clamp(0, p::bonus_max())
}

/// Moves already searched at a node, for history penalties.
struct Tried {
    moves: [Move; 32],
    len: usize,
}

impl Tried {
    #[inline(always)]
    fn new() -> Self {
        Tried { moves: [0; 32], len: 0 }
    }
    #[inline(always)]
    fn push(&mut self, m: Move) {
        if self.len < 32 {
            self.moves[self.len] = m;
            self.len += 1;
        }
    }
    fn as_slice(&self) -> &[Move] {
        &self.moves[..self.len]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// White is a queen down and can only give perpetual check.
    #[test]
    fn contempt_makes_draws_worse_but_still_takes_them() {
        use crate::thread::ThreadPool;
        use std::sync::atomic::AtomicBool;
        let _turn = syzygy::TEST_LOCK.lock();
        let board = Board::from_fen("5rk1/5p1p/5Q2/8/8/1q5P/r4PP1/6K1 w - - 0 1").unwrap();
        for contempt in [0, 20, 50] {
            let mut pool = ThreadPool::new(1, 16, Arc::new(AtomicBool::new(false)));
            pool.wants.contempt = contempt;
            let r = pool.search(&board, 10, TimeManager::unlimited(), true);
            assert_eq!(r.score, -contempt * PIECE_VALUE[0] / 100);
            assert_eq!(moves::format(r.pv[0]), "f6g5");
        }
    }

    #[test]
    fn chances_add_up() {
        for m in 0..=100 {
            let mut last = 0;
            for s in -3000..=3000 {
                let [w, d, l] = wdl(s, m);
                assert!(w + d + l == 1000 && w >= last && d >= 0 && l >= 0);
                assert_eq!([l, d, w], wdl(-s, m));
                last = w;
            }
        }
        assert_eq!(wdl(MATE - 3, 40), [1000, 0, 0]);
        assert_eq!(wdl(-MATE + 3, 40), [0, 0, 1000]);
    }
}
