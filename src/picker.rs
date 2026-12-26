//! Staged move ordering: moves are generated and scored only when needed.
use crate::board::Board;
use crate::history::{piece_to, Histories, PieceTo};
use crate::movegen::{self, Threats};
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

pub struct MovePicker {
    tt_move: Move,
    pub stage: Stage,
    // Kept apart so that finding the best score vectorises.
    scores: [MaybeUninit<i32>; 256],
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
            scores: [const { MaybeUninit::uninit() }; 256],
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
        // SAFETY: entries below `len` are initialised by fill().
        let (scores, moves) = unsafe {
            let n = self.len - self.cur;
            (
                std::slice::from_raw_parts_mut(self.scores.as_mut_ptr().add(self.cur).cast::<i32>(), n),
                std::slice::from_raw_parts_mut(self.moves.as_mut_ptr().add(self.cur).cast::<Move>(), n),
            )
        };
        let top = scores.iter().fold(i32::MIN, |a, &s| a.max(s));
        let best = scores.iter().position(|&s| s == top).unwrap_or(0);
        scores.swap(0, best);
        moves.swap(0, best);
        self.cur += 1;
        Some((scores[0], moves[0]))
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
                        self.fill(&list, |m| 16 * crate::see::gain(b, m) + h.capture(b, m, t));
                    }
                    self.stage = Stage::GoodNoisy;
                }
                Stage::GoodNoisy => match self.select() {
                    Some((score, m)) => {
                        let threshold =
                            if self.noisy_only { self.threshold } else { -score / 36 };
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
                        let prev = self.prev;
                        let checks = movegen::CheckSquares::new(b);
                        self.fill(&list, |m| {
                            let pt = piece_to(b, m);
                            let mut s = 2 * h.main(b, m, t.all)
                                + 2 * h.pawn(b, pt)
                                + 2 * h.cont(prev[0], pt)
                                + 2 * h.cont(prev[1], pt)
                                + h.cont(prev[2], pt)
                                + h.cont(prev[3], pt)
                                + h.low_ply(ply, m);
                            let piece = b.piece_type_on_unchecked(moves::from_sq(m));
                            if piece != PieceType::Pawn && piece != PieceType::King {
                                // Attacked by something cheaper than itself.
                                let danger = match piece {
                                    PieceType::Queen => t.rook,
                                    PieceType::Rook => t.minor,
                                    _ => t.pawn,
                                };
                                let v = PIECE_VALUE[piece as usize] * 12;
                                if danger >> moves::from_sq(m) & 1 != 0 {
                                    s += v;
                                }
                                if danger >> moves::to_sq(m) & 1 != 0 {
                                    s -= v;
                                }
                            }
                            // A check is worth trying early unless it just loses material.
                            if checks.given_by(b, m) && see_ge(b, m, -75) {
                                s += 10000;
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
