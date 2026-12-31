//! Staged move ordering: moves are generated and scored only when needed.
use crate::board::Board;
use crate::history::{piece_to, Histories, PieceTo};
use crate::movegen::{self, Threats};
use crate::params as p;
use crate::moves::{self, Move, MoveList};
use crate::see::{see_ge, PIECE_VALUE};
use crate::types::PieceType;
use std::mem::MaybeUninit;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    TTMove,
    GenNoisy,
    GoodNoisy,
    GenQuiet,
    Quiet,
    BadNoisy,
    Done,
}

const LANES: usize = 8;

/// Index of the first highest score. At least `LANES` more entries must be
/// readable after the last one, and be i32::MIN.
#[inline(always)]
fn first_best(scores: *const i32, n: usize) -> usize {
    // SAFETY: vectors start below `n`, so they end within the padding.
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    unsafe {
        use std::arch::x86_64::*;
        let load = |i: usize| _mm256_loadu_si256(scores.add(i).cast());
        let mut top = load(0);
        for i in (LANES..n).step_by(LANES) {
            top = _mm256_max_epi32(top, load(i));
        }
        let m = _mm_max_epi32(_mm256_castsi256_si128(top), _mm256_extracti128_si256(top, 1));
        let m = _mm_max_epi32(m, _mm_shuffle_epi32(m, 0b01_00_11_10));
        let top = _mm256_broadcastd_epi32(_mm_max_epi32(m, _mm_shuffle_epi32(m, 0b10_11_00_01)));
        let mut i = 0;
        loop {
            let hit = _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(top, load(i))));
            if hit != 0 {
                return i + hit.trailing_zeros() as usize;
            }
            i += LANES;
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    {
        let scores = unsafe { std::slice::from_raw_parts(scores, n) };
        let top = scores.iter().fold(i32::MIN, |a, &s| a.max(s));
        scores.iter().position(|&s| s == top).unwrap_or(0)
    }
}

pub struct MovePicker {
    tt_move: Move,
    pub stage: Stage,
    // Kept apart so that finding the best score vectorises.
    // Followed by LANES entries of i32::MIN, so that whole vectors can be read.
    scores: [MaybeUninit<i32>; 256 + LANES],
    moves: [MaybeUninit<Move>; 256],
    len: usize,
    cur: usize,
    bad: [MaybeUninit<Move>; 64],
    bad_len: usize,
    bad_cur: usize,
    /// Noisy moves must win at least this much to be "good".
    threshold: i32,
    noisy_only: bool,
    pub skip_quiets: bool,
    prev: [PieceTo; 4],
    /// Computed on demand when the caller has none.
    threats: Option<Threats>,
    ply: usize,
}

impl MovePicker {
    /// `threats` are the squares the opponent attacks.
    pub fn new(b: &Board, tt_move: Move, prev: [PieceTo; 4], threats: Threats, ply: usize) -> Self {
        Self::build(b, tt_move, prev, Some(threats), ply, 0, false)
    }

    /// Only captures and queen promotions that win at least `threshold`.
    pub fn noisy(b: &Board, tt_move: Move, threats: Option<Threats>, threshold: i32) -> Self {
        let tt = if moves::is_noisy(tt_move) { tt_move } else { 0 };
        Self::build(b, tt, [0; 4], threats, 0, threshold, true)
    }

    fn build(
        b: &Board,
        tt_move: Move,
        prev: [PieceTo; 4],
        threats: Option<Threats>,
        ply: usize,
        threshold: i32,
        noisy_only: bool,
    ) -> Self {
        let tt_move = if movegen::is_pseudo_legal(b, tt_move) { tt_move } else { 0 };
        MovePicker {
            tt_move,
            stage: if tt_move != 0 { Stage::TTMove } else { Stage::GenNoisy },
            scores: [const { MaybeUninit::uninit() }; 256 + LANES],
            moves: [const { MaybeUninit::uninit() }; 256],
            len: 0,
            cur: 0,
            bad: [const { MaybeUninit::uninit() }; 64],
            bad_len: 0,
            bad_cur: 0,
            threshold,
            noisy_only,
            skip_quiets: false,
            prev,
            threats,
            ply,
        }
    }

    /// Squares the opponent attacks.
    #[inline(always)]
    fn threats(&mut self, b: &Board) -> Threats {
        *self.threats.get_or_insert_with(|| movegen::threats(b, b.side_to_move.flip()))
    }

    /// Best remaining scored move (selection sort step).
    #[inline(always)]
    fn select(&mut self) -> Option<(i32, Move)> {
        if self.cur >= self.len {
            return None;
        }
        // SAFETY: entries below `len`, and the padding after them, are initialised by fill().
        unsafe {
            let scores = self.scores.as_mut_ptr().add(self.cur).cast::<i32>();
            let moves = self.moves.as_mut_ptr().add(self.cur).cast::<Move>();
            let best = first_best(scores, self.len - self.cur);
            std::ptr::swap(scores, scores.add(best));
            std::ptr::swap(moves, moves.add(best));
            self.cur += 1;
            Some((*scores, *moves))
        }
    }

    #[inline(always)]
    fn fill(&mut self, list: &MoveList, score: impl Fn(Move) -> i32) {
        self.len = 0;
        self.cur = 0;
        for &m in list.iter() {
            if m != self.tt_move {
                self.scores[self.len].write(score(m));
                self.moves[self.len].write(m);
                self.len += 1;
            }
        }
        self.scores[self.len..self.len + LANES].fill(MaybeUninit::new(i32::MIN));
    }

    pub fn next(&mut self, b: &Board, h: &Histories) -> Option<Move> {
        loop {
            match self.stage {
                Stage::TTMove => {
                    self.stage = Stage::GenNoisy;
                    return Some(self.tt_move);
                }
                Stage::GenNoisy => {
                    let mut list = MoveList::new();
                    movegen::generate_noisy(b, &mut list);
                    if !list.is_empty() {
                        let t = self.threats(b).all;
                        self.fill(&list, |m| p::order_gain() * crate::see::gain(b, m) + h.capture(b, m, t));
                    }
                    self.stage = Stage::GoodNoisy;
                }
                Stage::GoodNoisy => match self.select() {
                    Some((score, m)) => {
                        let threshold =
                            if self.noisy_only { self.threshold } else { -score / p::good_div() };
                        if see_ge(b, m, threshold) {
                            return Some(m);
                        }
                        if !self.noisy_only && self.bad_len < self.bad.len() {
                            self.bad[self.bad_len].write(m);
                            self.bad_len += 1;
                        }
                    }
                    None => self.stage = if self.noisy_only { Stage::Done } else { Stage::GenQuiet },
                },
                Stage::GenQuiet => {
                    self.stage = Stage::Quiet;
                    self.len = 0;
                    self.cur = 0;
                    if !self.skip_quiets {
                        let mut list = MoveList::new();
                        movegen::generate_quiets(b, &mut list);
                        let (t, ply) = (self.threats(b), self.ply);
                        let rows = h.quiet_rows(b, &self.prev, t.all);
                        let checks = movegen::CheckSquares::new(b);
                        self.fill(&list, |m| {
                            let pt = piece_to(b, m);
                            let mut s = rows.order(m, pt) + h.low_ply(ply, m);
                            let piece = b.piece_type_on_unchecked(moves::from_sq(m));
                            if piece != PieceType::Pawn && piece != PieceType::King {
                                // Attacked by something cheaper than itself.
                                let danger = match piece {
                                    PieceType::Queen => t.rook,
                                    PieceType::Rook => t.minor,
                                    _ => t.pawn,
                                };
                                let v = PIECE_VALUE[piece as usize] * p::order_danger();
                                if danger >> moves::from_sq(m) & 1 != 0 {
                                    s += v;
                                }
                                if danger >> moves::to_sq(m) & 1 != 0 {
                                    s -= v;
                                }
                            }
                            // A check is worth trying early unless it just loses material.
                            if checks.given_by(b, m) && see_ge(b, m, -75) {
                                s += p::order_check();
                            }
                            s
                        });
                    }
                }
                Stage::Quiet => {
                    if !self.skip_quiets {
                        if let Some((_, m)) = self.select() {
                            return Some(m);
                        }
                    }
                    self.stage = Stage::BadNoisy;
                }
                Stage::BadNoisy => {
                    if self.bad_cur < self.bad_len {
                        self.bad_cur += 1;
                        // SAFETY: entries below bad_len were written above.
                        return Some(unsafe { self.bad[self.bad_cur - 1].assume_init() });
                    }
                    self.stage = Stage::Done;
                }
                Stage::Done => return None,
            }
        }
    }
}
