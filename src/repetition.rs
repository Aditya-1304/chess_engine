//! Finds moves that would repeat an earlier position, without making them.
//!
//! Two positions that differ by one reversible move differ in hash by a value
//! that depends only on that move, so all such values are listed in a table.
use crate::board::Board;
use crate::movegen;
use crate::types::{Bitboard, Square};
use crate::zobrist;
use std::sync::LazyLock;

/// A power of two; 3668 slots are used.
const SLOTS: usize = 8192;

#[derive(Clone, Copy)]
struct Slot {
    /// Hash difference made by the move, zero if the slot is empty.
    key: u64,
    /// Squares that must be empty between the two ends.
    path: Bitboard,
}

static TABLE: LazyLock<Box<[Slot; SLOTS]>> = LazyLock::new(|| {
    movegen::init();
    let keys = zobrist::keys();
    let mut table = Box::new([Slot { key: 0, path: 0 }; SLOTS]);
    for a in 0..64 as Square {
        for b in a + 1..64 {
            let end = 1u64 << b;
            let knight = movegen::knight_attacks(a) & end != 0;
            let king = movegen::king_attacks(a) & end != 0;
            let diagonal = movegen::get_bishop_attacks(a, 0) & end != 0;
            let straight = movegen::get_rook_attacks(a, 0) & end != 0;
            let path = if diagonal {
                movegen::get_bishop_attacks(a, end) & movegen::get_bishop_attacks(b, 1 << a)
            } else if straight {
                movegen::get_rook_attacks(a, end) & movegen::get_rook_attacks(b, 1 << a)
            } else {
                0
            };
            // Knight, bishop, rook, queen, king. Pawn moves can not be reversed.
            for (pt, moves) in [knight, diagonal, straight, diagonal || straight, king].into_iter().enumerate() {
                for color in 0..2 {
                    if moves {
                        let squares = &keys.pieces[pt + 1][color];
                        let key = squares[a as usize] ^ squares[b as usize] ^ keys.side_to_move;
                        let mut i = key as usize % SLOTS;
                        while table[i].key != 0 {
                            i = (i + 1) % SLOTS;
                        }
                        table[i] = Slot { key, path };
                    }
                }
            }
        }
    }
    table
});

fn path_of(key: u64) -> Option<Bitboard> {
    let mut i = key as usize % SLOTS;
    while TABLE[i].key != 0 {
        if TABLE[i].key == key {
            return Some(TABLE[i].path);
        }
        i = (i + 1) % SLOTS;
    }
    None
}

impl Board {
    /// Whether the side to move has a move after which `is_repetition` holds.
    /// `ply` is the distance of the current position from the search root.
    pub fn upcoming_repetition(&self, ply: usize) -> bool {
        let n = self.history.len();
        let window = (self.halfmove_clock as usize).min(self.plies_from_null as usize).min(n);
        if window < 3 {
            return false;
        }
        let hash = |back: usize| self.history[n - back].old_zobrist_hash;
        let side = zobrist::keys().side_to_move;
        // Net effect of the opponent's moves since then; zero if they cancel out.
        let mut other = self.zobrist_hash ^ hash(1) ^ side;
        for back in (3..=window).step_by(2) {
            other ^= hash(back - 1) ^ hash(back) ^ side;
            if other != 0 {
                continue;
            }
            let Some(path) = path_of(self.zobrist_hash ^ hash(back)) else { continue };
            if path & self.occupancy[2] == 0
                // From the game before the search, it must have occurred twice.
                && (back < ply || (back + 4..=window).step_by(2).any(|b| hash(b) == hash(back)))
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::legal_moves;

    #[test]
    fn matches_trying_every_move() {
        assert_eq!(TABLE.iter().filter(|s| s.key != 0).count(), 3668);
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let mut found = [0; 2];
        for fen in [
            "4k3/8/8/8/8/8/8/R3K2R w KQ - 0 1",
            "8/8/3k4/8/2n5/8/3K4/8 w - - 0 1",
            "8/8/3kb3/8/8/2QK4/8/8 b - - 0 1",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            crate::START_FEN,
        ] {
            for _ in 0..60 {
                let mut b = Board::from_fen(fen).unwrap();
                for _ in 0..60 {
                    let moves = legal_moves(&mut b);
                    if moves.is_empty() || b.halfmove_clock > 98 {
                        break;
                    }
                    for ply in [1, 4, 6, 100] {
                        let tried = moves.iter().any(|&m| {
                            b.make_move(m);
                            let r = b.is_repetition(ply + 1);
                            b.unmake_move(m);
                            r
                        });
                        assert_eq!(b.upcoming_repetition(ply), tried, "{} ply {ply}", b.to_fen());
                        found[tried as usize] += 1;
                    }
                    // Often go straight back, so that repetitions are common.
                    let n = b.history.len();
                    let back = (n >= 2 && random(3) > 0).then(|| {
                        moves.iter().copied().find(|&m| {
                            b.make_move(m);
                            let same = b.history[..n].iter().any(|u| u.old_zobrist_hash == b.zobrist_hash);
                            b.unmake_move(m);
                            same
                        })
                    });
                    b.make_move(back.flatten().unwrap_or(moves[random(moves.len())]));
                }
            }
        }
        assert!(found[0] > 5000 && found[1] > 5000, "{found:?}");
    }
}
