//! Move-ordering and evaluation-correction statistics gathered during search.
use crate::board::Board;
use crate::moves::{self, Move};
use crate::types::{Color, PieceType};

const MAX_HISTORY: i32 = 16384;
const PAWN_SLOTS: usize = 1024;
const CORR_SLOTS: usize = 16384;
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

pub struct Histories {
    main: [[i16; 4096]; 2],
    capture: [[i16; 6]; PIECE_TO],
    pawn: [[i16; PIECE_TO]; PAWN_SLOTS],
    cont: [[i16; PIECE_TO]; PIECE_TO + 1],
    corr_pawn: [[i16; CORR_SLOTS]; 2],
    corr_minor: [[i16; CORR_SLOTS]; 2],
    corr_non_pawn: [[[i16; CORR_SLOTS]; 2]; 2],
    corr_cont: [[i16; PIECE_TO]; PIECE_TO + 1],
}

#[inline(always)]
pub fn piece_to(b: &Board, m: Move) -> PieceTo {
    b.piece_on[moves::from_sq(m) as usize] as usize * 64 + moves::to_sq(m) as usize
}

#[inline(always)]
fn victim(b: &Board, m: Move) -> usize {
    // Queen promotions and en passant share the pawn slot.
    b.piece_type_on(moves::to_sq(m)).unwrap_or(PieceType::Pawn) as usize
}

impl Histories {
    pub fn new() -> Box<Self> {
        // SAFETY: all fields are integers; zero is valid. Boxed directly because
        // the struct is far too large for the stack.
        unsafe { Box::new_zeroed().assume_init() }
    }

    #[inline(always)]
    pub fn capture(&self, b: &Board, m: Move) -> i32 {
        self.capture[piece_to(b, m)][victim(b, m)] as i32
    }

    #[inline(always)]
    pub fn main(&self, b: &Board, m: Move) -> i32 {
        self.main[b.side_to_move as usize][(m & 0xFFF) as usize] as i32
    }

    #[inline(always)]
    pub fn cont(&self, prev: PieceTo, pt: PieceTo) -> i32 {
        self.cont[prev][pt] as i32
    }

    #[inline(always)]
    pub fn pawn(&self, b: &Board, pt: PieceTo) -> i32 {
        self.pawn[b.keys.pawn as usize % PAWN_SLOTS][pt] as i32
    }

    pub fn update_capture(&mut self, b: &Board, m: Move, bonus: i32) {
        gravity(&mut self.capture[piece_to(b, m)][victim(b, m)], bonus, MAX_HISTORY);
    }

    /// Butterfly update for a move `c` has already made on the board.
    pub fn update_main_for(&mut self, c: Color, m: Move, bonus: i32) {
        gravity(&mut self.main[c as usize][(m & 0xFFF) as usize], bonus, MAX_HISTORY);
    }

    /// `prev` holds the moves made 1, 2, 4 and 6 plies ago.
    pub fn update_quiet(&mut self, b: &Board, m: Move, prev: &[PieceTo; 4], bonus: i32) {
        let pt = piece_to(b, m);
        gravity(&mut self.main[b.side_to_move as usize][(m & 0xFFF) as usize], bonus, MAX_HISTORY);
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
    pub fn correction(&self, b: &Board, last: PieceTo, prev2: PieceTo, prev4: PieceTo) -> i32 {
        let us = b.side_to_move as usize;
        let slot = |k: u64| k as usize % CORR_SLOTS;
        let mut v = 12 * self.corr_pawn[us][slot(b.keys.pawn)] as i32
            + 8 * self.corr_minor[us][slot(b.keys.minor)] as i32
            + 11 * self.corr_non_pawn[us][0][slot(b.keys.non_pawn[0])] as i32
            + 11 * self.corr_non_pawn[us][1][slot(b.keys.non_pawn[1])] as i32;
        if last != NO_MOVE {
            v += 8 * (self.corr_cont[prev2][last] as i32 + self.corr_cont[prev4][last] as i32);
        }
        v / 128
    }

    pub fn update_correction(&mut self, b: &Board, last: PieceTo, prev2: PieceTo, prev4: PieceTo, bonus: i32) {
        let us = b.side_to_move as usize;
        let slot = |k: u64| k as usize % CORR_SLOTS;
        let bonus = bonus.clamp(-CORR_LIMIT / 4, CORR_LIMIT / 4);
        gravity(&mut self.corr_pawn[us][slot(b.keys.pawn)], bonus, CORR_LIMIT);
        gravity(&mut self.corr_minor[us][slot(b.keys.minor)], bonus, CORR_LIMIT);
        for c in 0..2 {
            gravity(&mut self.corr_non_pawn[us][c][slot(b.keys.non_pawn[c])], bonus, CORR_LIMIT);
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
