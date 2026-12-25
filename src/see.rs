//! Static exchange evaluation.
use crate::board::Board;
use crate::movegen;
use crate::moves::{self, Move};
use crate::types::PieceType;

/// Exchange values, on the same scale as the network output.
pub const PIECE_VALUE: [i32; 6] = [208, 781, 825, 1276, 2538, 0];

/// Value of whatever `m` captures, plus the promotion gain.
#[inline(always)]
pub fn gain(board: &Board, m: Move) -> i32 {
    let mut v = if moves::flag(m) == moves::EN_PASSANT_CAPTURE_FLAG {
        PIECE_VALUE[0]
    } else if moves::is_capture(m) {
        PIECE_VALUE[board.piece_type_on_unchecked(moves::to_sq(m)) as usize]
    } else {
        0
    };
    if moves::is_promotion(m) {
        v += PIECE_VALUE[moves::promotion_piece(m) as usize] - PIECE_VALUE[0];
    }
    v
}

/// Whether the capture sequence started by `m` nets at least `threshold` with
/// best play from both sides. Pins are ignored.
pub fn see_ge(board: &Board, m: Move, threshold: i32) -> bool {
    let (from, to) = (moves::from_sq(m), moves::to_sq(m));
    let mut swap = gain(board, m) - threshold;
    if swap < 0 {
        return false;
    }
    let moved = if moves::is_promotion(m) { moves::promotion_piece(m) } else { board.piece_type_on_unchecked(from) };
    // A king can only capture if nothing can recapture, which move legality covers.
    swap = PIECE_VALUE[moved as usize] - swap;
    if swap <= 0 {
        return true;
    }

    let mut occ = board.occupancy[2] & !(1 << from) | 1 << to;
    if moves::flag(m) == moves::EN_PASSANT_CAPTURE_FLAG {
        occ &= !(1u64 << (to ^ 8));
    }
    let by_type = |pt: PieceType| board.pieces[pt as usize][0] | board.pieces[pt as usize][1];
    let diagonal = by_type(PieceType::Bishop) | by_type(PieceType::Queen);
    let straight = by_type(PieceType::Rook) | by_type(PieceType::Queen);
    let pawns = board.pieces[PieceType::Pawn as usize];
    use crate::types::Color::{Black, White};
    let mut attackers = movegen::pawn_attacks(Black, to) & pawns[0]
        | movegen::pawn_attacks(White, to) & pawns[1]
        | movegen::knight_attacks(to) & by_type(PieceType::Knight)
        | movegen::king_attacks(to) & by_type(PieceType::King)
        | movegen::get_bishop_attacks(to, occ) & diagonal
        | movegen::get_rook_attacks(to, occ) & straight;

    let mut side = board.side_to_move;
    let mut winning = true;
    loop {
        side = side.flip();
        attackers &= occ;
        let ours = attackers & board.occupancy[side as usize];
        if ours == 0 {
            return winning;
        }
        winning = !winning;
        let mut pt = 0;
        while ours & board.pieces[pt][side as usize] == 0 {
            pt += 1;
        }
        if pt == PieceType::King as usize {
            // Capturing with the king is illegal if the opponent can still recapture.
            let recapture = attackers & board.occupancy[side.flip() as usize] != 0;
            return winning != recapture;
        }
        swap = PIECE_VALUE[pt] - swap;
        if swap < winning as i32 {
            return winning;
        }
        let b = ours & board.pieces[pt][side as usize];
        occ ^= b & b.wrapping_neg();
        if matches!(pt, 0 | 2 | 4) {
            attackers |= movegen::get_bishop_attacks(to, occ) & diagonal;
        }
        if matches!(pt, 3 | 4) {
            attackers |= movegen::get_rook_attacks(to, occ) & straight;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact value by plain recursion on the board: capture with each legal
    /// attacker on the target square, or stop.
    fn exact(b: &mut Board, m: Move) -> i32 {
        fn best_reply(b: &mut Board, to: u8) -> i32 {
            let mut list = moves::MoveList::new();
            movegen::generate_noisy(b, &mut list);
            let mut least = None;
            for &m in list.iter() {
                if moves::to_sq(m) != to || !moves::is_capture(m) || moves::is_promotion(m) {
                    continue;
                }
                let attacker = b.piece_type_on_unchecked(moves::from_sq(m)) as u8;
                b.make_move(m);
                let ok = attacker != PieceType::King as u8 || !b.was_illegal();
                b.unmake_move(m);
                if ok && least.is_none_or(|(a, _)| attacker < a) {
                    least = Some((attacker, m));
                }
            }
            match least {
                Some((_, m)) => exact(b, m).max(0),
                None => 0,
            }
        }
        let g = gain(b, m);
        b.make_move(m);
        let v = g - best_reply(b, moves::to_sq(m));
        b.unmake_move(m);
        v
    }

    #[test]
    fn matches_exact_exchange() {
        movegen::init();
        let mut checked = 0;
        for fen in [
            "4k3/8/8/3p4/4P3/8/8/4K3 w - - 0 1",
            "4k3/8/4p3/3p4/8/8/3Q4/4K3 w - - 0 1",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "r4rk1/1pp1qppp/p1np1n2/2b1p1B1/2B1P1b1/P1NP1N2/1PP1QPPP/R4RK1 w - - 0 10",
            "1k1r3q/1ppn3p/p4b2/4p3/8/P2N2P1/1PP1R1BP/2K1Q3 w - - 0 1",
            "r1bq1rk1/ppp1bppp/2n1pn2/3p4/2PP4/2N1PN2/PP2BPPP/R1BQ1RK1 b - - 0 1",
        ] {
            let mut b = Board::from_fen(fen).unwrap();
            let mut list = moves::MoveList::new();
            b.generate_pseudo_legal_moves(&mut list);
            for &m in list.iter() {
                b.make_move(m);
                let legal = !b.was_illegal();
                b.unmake_move(m);
                let castle = matches!(moves::flag(m), moves::KING_CASTLE_FLAG | moves::QUEEN_CASTLE_FLAG);
                if !legal || castle {
                    continue;
                }
                let v = exact(&mut b, m);
                assert!(see_ge(&b, m, v), "{fen} {} exact {v}", moves::format(m));
                assert!(!see_ge(&b, m, v + 1), "{fen} {} exact {v}", moves::format(m));
                checked += 1;
            }
        }
        assert!(checked > 150);
    }
}
