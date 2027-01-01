use crate::board::Board;
use crate::movegen;
use crate::types::{Color, PieceType, Square};
use pyrrhic_rs::{EngineAdapter, TableBases, WdlProbeResult, DtzProbeValue};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::RwLock;

#[derive(Clone)]
pub struct SyzygyAdapter;

impl EngineAdapter for SyzygyAdapter {
    fn pawn_attacks(color: pyrrhic_rs::Color, square: u64) -> u64 {
        let c = match color {
            pyrrhic_rs::Color::White => Color::White,
            pyrrhic_rs::Color::Black => Color::Black,
        };
        movegen::pawn_attacks(c, square as Square)
    }

    fn knight_attacks(square: u64) -> u64 {
        movegen::knight_attacks(square as Square)
    }

    fn bishop_attacks(square: u64, occupied: u64) -> u64 {
        movegen::get_bishop_attacks(square as Square, occupied)
    }

    fn rook_attacks(square: u64, occupied: u64) -> u64 {
        movegen::get_rook_attacks(square as Square, occupied)
    }

    fn queen_attacks(square: u64, occupied: u64) -> u64 {
        movegen::get_bishop_attacks(square as Square, occupied)
            | movegen::get_rook_attacks(square as Square, occupied)
    }

    fn king_attacks(square: u64) -> u64 {
        movegen::king_attacks(square as Square)
    }
}

pub type SyzygyTB = TableBases<SyzygyAdapter>;

static MAX_PIECES: AtomicU32 = AtomicU32::new(0);

// Global storage for TableBases
pub static SYZYGY_TB: RwLock<Option<SyzygyTB>> = RwLock::new(None);

pub fn init_global_syzygy(path: &str) {
    let mut lock = SYZYGY_TB.write().unwrap();
    // The library allows one live instance, so drop the old one first.
    *lock = None;
    MAX_PIECES.store(0, Relaxed);
    match TableBases::<SyzygyAdapter>::new(path) {
        Ok(tb) => {
            let pieces = largest_table(path);
            MAX_PIECES.store(pieces, Relaxed);
            println!("info string Syzygy: up to {pieces} pieces from {path}");
            *lock = Some(tb);
        }
        Err(e) => println!("info string Syzygy init failed for {path}: {e:?}"),
    }
}

/// Piece count of the largest WDL table actually present. The library's own
/// `max_pieces` can report its compile-time limit instead.
fn largest_table(paths: &str) -> u32 {
    paths
        .split(if cfg!(windows) { ';' } else { ':' })
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .filter_map(|e| Some(e.file_name().to_str()?.strip_suffix(".rtbw")?.len() as u32 - 1))
        .max()
        .unwrap_or(0)
}

pub fn max_pieces() -> u32 {
    MAX_PIECES.load(Relaxed)
}

/// Uses $SYZYGY_PATH, or a `syzygy` folder found next to the engine's other files.
pub fn auto_load() {
    let path = std::env::var("SYZYGY_PATH").unwrap_or_else(|_| crate::find_resource("syzygy"));
    if Path::new(&path).exists() {
        init_global_syzygy(&path);
    }
}

/// Tablebase move for the current position, with its result (-1, 0, 1).
pub fn root_move(board: &mut Board) -> Option<(crate::moves::Move, i32)> {
    // Root probing is not thread safe: the library refuses it while any clone of
    // the handle is alive, so borrow it here instead of cloning.
    let lock = SYZYGY_TB.write().unwrap();
    let tb = lock.as_ref()?;
    if board.castling_rights != 0 || board.occupancy[2].count_ones() > max_pieces() {
        return None;
    }
    let (from, to, promo, wdl) = probe_root(board, tb)?;
    let m = crate::search::legal_moves(board).into_iter().find(|&m| {
        let p = if crate::moves::is_promotion(m) { crate::moves::promotion_piece(m) as u8 } else { 0 };
        crate::moves::from_sq(m) == from && crate::moves::to_sq(m) == to && p == promo
    })?;
    Some((m, wdl))
}

pub fn get_global_syzygy() -> Option<SyzygyTB> {
    let lock = SYZYGY_TB.read().unwrap();
    lock.clone()
}

pub fn probe_wdl(board: &Board, tb: &SyzygyTB) -> Option<WdlProbeResult> {
    let white = board.occupancy[Color::White as usize];
    let black = board.occupancy[Color::Black as usize];

    let kings =
        board.pieces[PieceType::King as usize][0] | board.pieces[PieceType::King as usize][1];
    let queens =
        board.pieces[PieceType::Queen as usize][0] | board.pieces[PieceType::Queen as usize][1];
    let rooks =
        board.pieces[PieceType::Rook as usize][0] | board.pieces[PieceType::Rook as usize][1];
    let bishops =
        board.pieces[PieceType::Bishop as usize][0] | board.pieces[PieceType::Bishop as usize][1];
    let knights =
        board.pieces[PieceType::Knight as usize][0] | board.pieces[PieceType::Knight as usize][1];
    let pawns =
        board.pieces[PieceType::Pawn as usize][0] | board.pieces[PieceType::Pawn as usize][1];

    let ep = if let Some(sq) = board.en_passant {
        sq as u32
    } else {
        0
    };

    let turn = board.side_to_move == Color::White;

    match tb.probe_wdl(
        white, black, kings, queens, rooks, bishops, knights, pawns, ep, turn,
    ) {
        Ok(res) => Some(res),
        Err(_) => None,
    }
}

/// Probe DTZ at root and return the best move info (from_sq, to_sq, promo, wdl_score)
pub fn probe_root(board: &Board, tb: &SyzygyTB) -> Option<(u8, u8, u8, i32)> {
    let white = board.occupancy[Color::White as usize];
    let black = board.occupancy[Color::Black as usize];

    let kings = board.pieces[PieceType::King as usize][0] | board.pieces[PieceType::King as usize][1];
    let queens = board.pieces[PieceType::Queen as usize][0] | board.pieces[PieceType::Queen as usize][1];
    let rooks = board.pieces[PieceType::Rook as usize][0] | board.pieces[PieceType::Rook as usize][1];
    let bishops = board.pieces[PieceType::Bishop as usize][0] | board.pieces[PieceType::Bishop as usize][1];
    let knights = board.pieces[PieceType::Knight as usize][0] | board.pieces[PieceType::Knight as usize][1];
    let pawns = board.pieces[PieceType::Pawn as usize][0] | board.pieces[PieceType::Pawn as usize][1];

    let ep = board.en_passant.map(|sq| sq as u32).unwrap_or(0);
    let turn = board.side_to_move == Color::White;
    let rule50 = board.halfmove_clock as u32;

    match tb.probe_root(white, black, kings, queens, rooks, bishops, knights, pawns, rule50, ep, turn) {
        Ok(result) => {
            // Extract from root field
            match result.root {
                DtzProbeValue::DtzResult(dtz_result) => {
                    let from = dtz_result.from_square;
                    let to = dtz_result.to_square;
                    let promo = match dtz_result.promotion {
                        pyrrhic_rs::Piece::Queen => 4,
                        pyrrhic_rs::Piece::Rook => 3,
                        pyrrhic_rs::Piece::Bishop => 2,
                        pyrrhic_rs::Piece::Knight => 1,
                        _ => 0,
                    };
                    let wdl_score = match dtz_result.wdl {
                        WdlProbeResult::Win => 1,
                        WdlProbeResult::CursedWin => 0,
                        WdlProbeResult::Loss => -1,
                        WdlProbeResult::BlessedLoss => 0,
                        WdlProbeResult::Draw => 0,
                    };
                    Some((from, to, promo, wdl_score))
                }
                DtzProbeValue::Checkmate => None, 
                DtzProbeValue::Stalemate => None, 
                DtzProbeValue::Failed => None,
            }
        }
        Err(_) => None,
    }
}

/// Held by tests that search or probe the root, which cannot be done at the same time.
#[cfg(test)]
pub static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::format;

    /// Plays both sides from tablebase probes alone; skipped without tables.
    #[test]
    fn root_probe_converts() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/syzygy");
        if largest_table(dir) < 5 {
            return;
        }
        let _turn = TEST_LOCK.lock();
        init_global_syzygy(dir);
        for (fen, expected) in [
            ("8/8/8/3k4/8/8/1r6/K3Q3 w - - 0 1", 1),
            ("8/8/8/3k4/8/8/3KBN2/8 w - - 0 1", 1),
            ("8/8/3k4/8/3P4/3K4/8/8 b - - 0 1", 0),
            ("8/5P2/8/8/8/2k5/8/K7 w - - 0 1", 1),
        ] {
            let mut b = Board::from_fen(fen).unwrap();
            let (mut plies, mut sign) = (0, 1);
            while let Some((m, wdl)) = root_move(&mut b) {
                assert_eq!(wdl * sign, expected, "{fen} -> {} {}", b.to_fen(), format(m));
                b.make_move(m);
                sign = -sign;
                plies += 1;
                if b.halfmove_clock >= 100 || plies > 300 || b.occupancy[2].count_ones() == 2 {
                    break;
                }
            }
            let mated = b.in_check() && crate::search::legal_moves(&mut b).is_empty();
            assert_eq!(mated, expected != 0, "{fen} ended at {}", b.to_fen());
        }
    }
}
