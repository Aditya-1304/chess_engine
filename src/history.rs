//! Move-ordering and evaluation-correction statistics gathered during search.
use crate::board::Board;
use crate::params as p;
use crate::moves::{self, Move};
use crate::types::{Bitboard, Color, PieceType};
use std::sync::atomic::{AtomicI16, Ordering::Relaxed};
use std::sync::Arc;

const MAX_HISTORY: i32 = 16384;
/// Pawn-history slots per thread; a power of two.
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

/// Statistics all threads learn into together, so that what one of them finds
/// out helps every other.
pub struct SharedHistories {
    /// Evaluation errors by position structure.
    corrections: Box<[Corrections]>,
    pawn: Box<[[AtomicI16; PIECE_TO]]>,
    cont: Box<[[AtomicI16; PIECE_TO]; PIECE_TO + 1]>,
}

/// One slot; each field is looked up with its own hash. Indexed by side to move.
struct Corrections {
    /// Also split by whether queens are on the board.
    pawn: [[AtomicI16; 2]; 2],
    minor: [AtomicI16; 2],
    non_pawn: [[AtomicI16; 2]; 2],
}

impl SharedHistories {
    /// Grows with the thread count, so that sharing does not mean more collisions.
    pub fn new(threads: usize) -> Self {
        let n = threads.max(1).next_power_of_two();
        // SAFETY: atomic integers, for which zero is valid. Allocated directly
        // because the tables are too large for the stack.
        unsafe {
            SharedHistories {
                corrections: Box::new_zeroed_slice(CORR_SLOTS * n).assume_init(),
                pawn: Box::new_zeroed_slice(PAWN_SLOTS * n).assume_init(),
                cont: Box::new_zeroed().assume_init(),
            }
        }
    }

    #[inline(always)]
    fn at(&self, key: u64) -> &Corrections {
        &self.corrections[key as usize & (self.corrections.len() - 1)]
    }

    #[inline(always)]
    fn pawn_row(&self, b: &Board) -> &[AtomicI16; PIECE_TO] {
        &self.pawn[b.keys.pawn as usize & (self.pawn.len() - 1)]
    }

    pub fn clear(&self) {
        for c in &self.corrections {
            for e in c.pawn.iter().flatten().chain(&c.minor).chain(c.non_pawn.iter().flatten()) {
                e.store(0, Relaxed);
            }
        }
        for e in self.pawn.iter().chain(self.cont.iter()).flatten() {
            e.store(0, Relaxed);
        }
    }
}

/// The statistics one thread searches with: its own and the shared ones.
pub struct Histories {
    own: Box<Own>,
    shared: Arc<SharedHistories>,
}

struct Own {
    /// Indexed by colour, then by whether the from/to squares are attacked.
    main: [[[i16; 4096]; 4]; 2],
    /// Quiet moves near the root; forgotten at the start of every search.
    low_ply: [[i16; 4096]; LOW_PLIES],
    /// Indexed by whether the target is defended, then by the captured piece.
    capture: [[[i16; 6]; 2]; PIECE_TO],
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

#[inline(always)]
fn has_queens(b: &Board) -> usize {
    let queens = &b.pieces[PieceType::Queen as usize];
    (queens[0] | queens[1] != 0) as usize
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

/// The table rows that apply to every quiet move of one position, looked up once.
pub struct QuietRows<'a> {
    main: &'a [[i16; 4096]; 4],
    pawn: &'a [AtomicI16; PIECE_TO],
    cont: [&'a [AtomicI16; PIECE_TO]; 4],
    threats: Bitboard,
}

impl QuietRows<'_> {
    /// Ordering score of a quiet move, near-root statistics aside.
    #[inline(always)]
    pub fn order(&self, m: Move, pt: PieceTo) -> i32 {
        let cont = |i: usize| self.cont[i][pt].load(Relaxed) as i32;
        (p::order_main() * self.main(m)
            + p::order_pawn() * self.pawn(pt)
            + p::order_cont1() * cont(0)
            + p::order_cont2() * cont(1)
            + p::order_cont4() * cont(2)
            + p::order_cont6() * cont(3))
            / 64
    }

    #[inline(always)]
    fn main(&self, m: Move) -> i32 {
        self.main[danger(m, self.threats)][(m & 0xFFF) as usize] as i32
    }

    #[inline(always)]
    fn pawn(&self, pt: PieceTo) -> i32 {
        self.pawn[pt].load(Relaxed) as i32
    }
}

impl Histories {
    /// `prev` holds the moves made 1, 2, 4 and 6 plies ago.
    #[inline(always)]
    pub fn quiet_rows(&self, b: &Board, prev: &[PieceTo; 4], threats: Bitboard) -> QuietRows<'_> {
        let cont = &self.shared.cont;
        QuietRows {
            main: &self.own.main[b.side_to_move as usize],
            pawn: self.shared.pawn_row(b),
            cont: [&cont[prev[0]], &cont[prev[1]], &cont[prev[2]], &cont[prev[3]]],
            threats,
        }
    }

    pub fn new(shared: Arc<SharedHistories>) -> Self {
        // SAFETY: all fields are integers; zero is valid. Boxed directly because
        // the struct is far too large for the stack.
        Histories { own: unsafe { Box::new_zeroed().assume_init() }, shared }
    }

    pub fn new_search(&mut self) {
        self.own.low_ply = [[0; 4096]; LOW_PLIES];
    }

    /// Ordering score for a quiet move `ply` plies from the root, zero further down.
    #[inline(always)]
    pub fn low_ply(&self, ply: usize, m: Move) -> i32 {
        // Fixed-point reciprocal of ply + 1; dividing here is measurably slow.
        const WEIGHT: [i32; LOW_PLIES] = [6 * 1024, 3 * 1024, 2 * 1024, 1536, 1229];
        if ply < LOW_PLIES { self.own.low_ply[ply][(m & 0xFFF) as usize] as i32 * WEIGHT[ply] / 1024 * p::low_mul() / 1024 } else { 0 }
    }

    pub fn update_low_ply(&mut self, ply: usize, m: Move, bonus: i32) {
        if ply < LOW_PLIES {
            gravity(&mut self.own.low_ply[ply][(m & 0xFFF) as usize], bonus, MAX_HISTORY);
        }
    }

    #[inline(always)]
    pub fn capture(&self, b: &Board, m: Move, threats: Bitboard) -> i32 {
        self.own.capture[piece_to(b, m)][defended(m, threats)][victim(b, m)] as i32
    }

    #[inline(always)]
    pub fn main(&self, b: &Board, m: Move, threats: Bitboard) -> i32 {
        self.own.main[b.side_to_move as usize][danger(m, threats)][(m & 0xFFF) as usize] as i32
    }

    #[inline(always)]
    pub fn cont(&self, prev: PieceTo, pt: PieceTo) -> i32 {
        self.shared.cont[prev][pt].load(Relaxed) as i32
    }

    #[inline(always)]
    pub fn pawn(&self, b: &Board, pt: PieceTo) -> i32 {
        self.shared.pawn_row(b)[pt].load(Relaxed) as i32
    }

    pub fn update_capture(&mut self, b: &Board, m: Move, threats: Bitboard, bonus: i32) {
        self.update_capture_for(piece_to(b, m), victim(b, m), m, threats, bonus);
    }

    /// Capture update for a move already made on the board; the other arguments
    /// describe the position before it.
    pub fn update_capture_for(&mut self, pt: PieceTo, victim: usize, m: Move, threats: Bitboard, bonus: i32) {
        gravity(&mut self.own.capture[pt][defended(m, threats)][victim], bonus, MAX_HISTORY);
    }

    /// Butterfly update for a move `c` has already made on the board; `threats`
    /// are the attacks it faced beforehand.
    pub fn update_main_for(&mut self, c: Color, m: Move, threats: Bitboard, bonus: i32) {
        gravity(&mut self.own.main[c as usize][danger(m, threats)][(m & 0xFFF) as usize], bonus, MAX_HISTORY);
    }

    /// `prev` holds the moves made 1, 2, 4 and 6 plies ago.
    pub fn update_quiet(&mut self, b: &Board, m: Move, prev: &[PieceTo; 4], threats: Bitboard, bonus: i32) {
        let pt = piece_to(b, m);
        self.update_main_for(b.side_to_move, m, threats, bonus);
        shared_gravity(&self.shared.pawn_row(b)[pt], bonus, MAX_HISTORY);
        self.update_cont(prev, pt, bonus);
    }

    pub fn update_cont(&mut self, prev: &[PieceTo; 4], pt: PieceTo, bonus: i32) {
        for (i, &p) in prev.iter().enumerate() {
            if p != NO_MOVE {
                shared_gravity(&self.shared.cont[p][pt], if i < 2 { bonus } else { bonus * p::cont_far() / 1024 }, MAX_HISTORY);
            }
        }
    }

    /// Learned error of the static evaluation in positions like this one.
    #[inline(always)]
    pub fn correction(&self, b: &Board, last: PieceTo, prev2: PieceTo, prev4: PieceTo) -> i32 {
        let us = b.side_to_move as usize;
        let shared = &self.shared;
        let mut v = p::corr_pawn() * shared.at(b.keys.pawn).pawn[has_queens(b)][us].load(Relaxed) as i32
            + p::corr_minor() * shared.at(b.keys.minor).minor[us].load(Relaxed) as i32
            + p::corr_non_pawn() * shared.at(b.keys.non_pawn[0]).non_pawn[0][us].load(Relaxed) as i32
            + p::corr_non_pawn() * shared.at(b.keys.non_pawn[1]).non_pawn[1][us].load(Relaxed) as i32;
        if last != NO_MOVE {
            v += p::corr_cont() * (self.own.corr_cont[prev2][last] as i32 + self.own.corr_cont[prev4][last] as i32);
        }
        v / 1024
    }

    pub fn update_correction(
        &mut self,
        b: &Board,
        last: PieceTo,
        prev2: PieceTo,
        prev4: PieceTo,
        bonus: i32,
    ) {
        let us = b.side_to_move as usize;
        let shared = &self.shared;
        let bonus = bonus.clamp(-CORR_LIMIT / 4, CORR_LIMIT / 4);
        shared_gravity(&shared.at(b.keys.pawn).pawn[has_queens(b)][us], bonus, CORR_LIMIT);
        shared_gravity(&shared.at(b.keys.minor).minor[us], bonus, CORR_LIMIT);
        for c in 0..2 {
            shared_gravity(&shared.at(b.keys.non_pawn[c]).non_pawn[c][us], bonus, CORR_LIMIT);
        }
        if last != NO_MOVE {
            for p in [prev2, prev4] {
                if p != NO_MOVE {
                    gravity(&mut self.own.corr_cont[p][last], bonus, CORR_LIMIT);
                }
            }
        }
    }
}
