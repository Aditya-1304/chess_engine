//! Move-ordering and evaluation-correction statistics gathered during search.
use crate::board::Board;
use crate::moves::{self, Move};
use crate::types::{Bitboard, Color, PieceType};
use std::sync::atomic::{AtomicI16, Ordering::Relaxed};

const MAX_HISTORY: i32 = 16384;
const PAWN_SLOTS: usize = 1024;
/// Plies from the root that have their own butterfly table.
pub const LOW_PLIES: usize = 5;
/// Correction slots per thread; a power of two.
const CORR_SLOTS: usize = 65536;
const CORR_LIMIT: i32 = 1024;

/// Index of a (piece, destination) pair: piece * 64 + square.
pub type PieceTo = usize;
pub const PIECE_TO: usize = 12 * 64;
/// Row used when there is no previous move; never written to.
pub const NO_MOVE: PieceTo = PIECE_TO;

#[inline(always)]
fn gravity(entry: &mut i16, bonus: i32, max: i32) {
    let b = bonus.clamp(-max, max);
    let e = *entry as i32;
    *entry = (e + b - e * b.abs() / max) as i16;
}

/// `gravity` for an entry other threads may be updating. A lost update is harmless.
#[inline(always)]
fn shared_gravity(entry: &AtomicI16, bonus: i32, max: i32) {
    let mut e = entry.load(Relaxed);
    gravity(&mut e, bonus, max);
    entry.store(e, Relaxed);
}

/// Evaluation errors by position structure. All threads learn into one copy, so
/// what one of them finds out improves the evaluation of every other.
pub struct SharedCorrections {
    slots: Box<[Corrections]>,
}

/// One slot; each field is looked up with its own hash. Indexed by side to move.
#[derive(Default)]
struct Corrections {
    pawn: [AtomicI16; 2],
    minor: [AtomicI16; 2],
    non_pawn: [[AtomicI16; 2]; 2],
}

impl SharedCorrections {
    /// Grows with the thread count, so that sharing does not mean more collisions.
    pub fn new(threads: usize) -> Self {
        let n = CORR_SLOTS * threads.max(1).next_power_of_two();
        SharedCorrections { slots: (0..n).map(|_| Corrections::default()).collect() }
    }

    #[inline(always)]
    fn at(&self, key: u64) -> &Corrections {
        &self.slots[key as usize & (self.slots.len() - 1)]
    }

    pub fn clear(&self) {
        for c in &self.slots {
            for e in c.pawn.iter().chain(&c.minor).chain(c.non_pawn.iter().flatten()) {
                e.store(0, Relaxed);
            }
        }
    }
}

pub struct Histories {
    /// Indexed by colour, then by whether the from/to squares are attacked.
    main: [[[i16; 4096]; 4]; 2],
    /// Quiet moves near the root; forgotten at the start of every search.
    low_ply: [[i16; 4096]; LOW_PLIES],
    /// Indexed by whether the target is defended, then by the captured piece.
    capture: [[[i16; 6]; 2]; PIECE_TO],
    pawn: [[i16; PIECE_TO]; PAWN_SLOTS],
    cont: [[i16; PIECE_TO]; PIECE_TO + 1],
    corr_cont: [[i16; PIECE_TO]; PIECE_TO + 1],
}

#[inline(always)]
pub fn piece_to(b: &Board, m: Move) -> PieceTo {
    b.piece_on[moves::from_sq(m) as usize] as usize * 64 + moves::to_sq(m) as usize
}

/// Which quadrant of the butterfly table `m` uses, given the enemy's attacks.
#[inline(always)]
fn danger(m: Move, threats: Bitboard) -> usize {
    ((threats >> moves::from_sq(m) & 1) << 1 | threats >> moves::to_sq(m) & 1) as usize
}

/// Whether the enemy can recapture on the destination of `m`.
#[inline(always)]
fn defended(m: Move, threats: Bitboard) -> usize {
    (threats >> moves::to_sq(m) & 1) as usize
}

/// Index of the captured piece type in the capture table.
#[inline(always)]
pub fn victim(b: &Board, m: Move) -> usize {
    // Queen promotions and en passant share the pawn slot.
    b.piece_type_on(moves::to_sq(m)).unwrap_or(PieceType::Pawn) as usize
}

impl Histories {
    pub fn new() -> Box<Self> {
        // SAFETY: all fields are integers; zero is valid. Boxed directly because
        // the struct is far too large for the stack.
        unsafe { Box::new_zeroed().assume_init() }
    }

    pub fn new_search(&mut self) {
        self.low_ply = [[0; 4096]; LOW_PLIES];
    }

    /// Ordering score for a quiet move `ply` plies from the root, zero further down.
    #[inline(always)]
    pub fn low_ply(&self, ply: usize, m: Move) -> i32 {
        // Fixed-point reciprocal of ply + 1; dividing here is measurably slow.
        const WEIGHT: [i32; LOW_PLIES] = [6 * 1024, 3 * 1024, 2 * 1024, 1536, 1229];
        if ply < LOW_PLIES { self.low_ply[ply][(m & 0xFFF) as usize] as i32 * WEIGHT[ply] / 1024 } else { 0 }
    }

    pub fn update_low_ply(&mut self, ply: usize, m: Move, bonus: i32) {
        if ply < LOW_PLIES {
            gravity(&mut self.low_ply[ply][(m & 0xFFF) as usize], bonus, MAX_HISTORY);
        }
    }

    #[inline(always)]
    pub fn capture(&self, b: &Board, m: Move, threats: Bitboard) -> i32 {
        self.capture[piece_to(b, m)][defended(m, threats)][victim(b, m)] as i32
    }

    #[inline(always)]
    pub fn main(&self, b: &Board, m: Move, threats: Bitboard) -> i32 {
        self.main[b.side_to_move as usize][danger(m, threats)][(m & 0xFFF) as usize] as i32
    }

    #[inline(always)]
    pub fn cont(&self, prev: PieceTo, pt: PieceTo) -> i32 {
        self.cont[prev][pt] as i32
    }

    #[inline(always)]
    pub fn pawn(&self, b: &Board, pt: PieceTo) -> i32 {
        self.pawn[b.keys.pawn as usize % PAWN_SLOTS][pt] as i32
    }

    pub fn update_capture(&mut self, b: &Board, m: Move, threats: Bitboard, bonus: i32) {
        self.update_capture_for(piece_to(b, m), victim(b, m), m, threats, bonus);
    }

    /// Capture update for a move already made on the board; the other arguments
    /// describe the position before it.
    pub fn update_capture_for(&mut self, pt: PieceTo, victim: usize, m: Move, threats: Bitboard, bonus: i32) {
        gravity(&mut self.capture[pt][defended(m, threats)][victim], bonus, MAX_HISTORY);
    }

    /// Butterfly update for a move `c` has already made on the board; `threats`
    /// are the attacks it faced beforehand.
    pub fn update_main_for(&mut self, c: Color, m: Move, threats: Bitboard, bonus: i32) {
        gravity(&mut self.main[c as usize][danger(m, threats)][(m & 0xFFF) as usize], bonus, MAX_HISTORY);
    }

    /// `prev` holds the moves made 1, 2, 4 and 6 plies ago.
    pub fn update_quiet(&mut self, b: &Board, m: Move, prev: &[PieceTo; 4], threats: Bitboard, bonus: i32) {
        let pt = piece_to(b, m);
        self.update_main_for(b.side_to_move, m, threats, bonus);
        gravity(&mut self.pawn[b.keys.pawn as usize % PAWN_SLOTS][pt], bonus, MAX_HISTORY);
        self.update_cont(prev, pt, bonus);
    }

    pub fn update_cont(&mut self, prev: &[PieceTo; 4], pt: PieceTo, bonus: i32) {
        for (i, &p) in prev.iter().enumerate() {
            if p != NO_MOVE {
                gravity(&mut self.cont[p][pt], if i < 2 { bonus } else { bonus / 2 }, MAX_HISTORY);
            }
        }
    }

    /// Learned error of the static evaluation in positions like this one.
    #[inline(always)]
    pub fn correction(&self, shared: &SharedCorrections, b: &Board, last: PieceTo, prev2: PieceTo, prev4: PieceTo) -> i32 {
        let us = b.side_to_move as usize;
        let mut v = 12 * shared.at(b.keys.pawn).pawn[us].load(Relaxed) as i32
            + 8 * shared.at(b.keys.minor).minor[us].load(Relaxed) as i32
            + 11 * shared.at(b.keys.non_pawn[0]).non_pawn[0][us].load(Relaxed) as i32
            + 11 * shared.at(b.keys.non_pawn[1]).non_pawn[1][us].load(Relaxed) as i32;
        if last != NO_MOVE {
            v += 8 * (self.corr_cont[prev2][last] as i32 + self.corr_cont[prev4][last] as i32);
        }
        v / 128
    }

    pub fn update_correction(
        &mut self,
        shared: &SharedCorrections,
        b: &Board,
        last: PieceTo,
        prev2: PieceTo,
        prev4: PieceTo,
        bonus: i32,
    ) {
        let us = b.side_to_move as usize;
        let bonus = bonus.clamp(-CORR_LIMIT / 4, CORR_LIMIT / 4);
        shared_gravity(&shared.at(b.keys.pawn).pawn[us], bonus, CORR_LIMIT);
        shared_gravity(&shared.at(b.keys.minor).minor[us], bonus, CORR_LIMIT);
        for c in 0..2 {
            shared_gravity(&shared.at(b.keys.non_pawn[c]).non_pawn[c][us], bonus, CORR_LIMIT);
        }
        if last != NO_MOVE {
            for p in [prev2, prev4] {
                if p != NO_MOVE {
                    gravity(&mut self.corr_cont[p][last], bonus, CORR_LIMIT);
                }
            }
        }
    }
}
