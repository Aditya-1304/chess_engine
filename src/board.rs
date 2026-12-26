use std::fmt;

use crate::{
  movegen,
  moves::{self, Move, MoveList},
  nnue,
  types::{Bitboard, Color, PieceType, Square},
  zobrist,
};

pub type ZHash = u64;

#[derive(Clone, Debug, Copy)]
pub struct UndoInfo {
  pub old_castling_rights: u8,
  pub old_en_passant: Option<Square>,
  pub old_halfmove_clock: u8,
  pub captured_piece: u8,
  pub old_zobrist_hash: ZHash,
  pub old_keys: PartialKeys,
}

/// Hashes of parts of the position, used to index correction and pawn history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PartialKeys {
  pub pawn: ZHash,
  pub minor: ZHash,
  pub non_pawn: [ZHash; 2],
}

impl PartialKeys {
  #[inline(always)]
  fn toggle(&mut self, pt: PieceType, c: Color, key: ZHash) {
    match pt {
      PieceType::Pawn => self.pawn ^= key,
      _ => {
        self.non_pawn[c as usize] ^= key;
        if matches!(pt, PieceType::Knight | PieceType::Bishop | PieceType::King) {
          self.minor ^= key;
        }
      }
    }
  }
}

#[derive(Clone)]
pub struct Board {
  pub pieces: [[Bitboard; 2]; 6],
  pub occupancy: [Bitboard; 3],
  pub side_to_move: Color,
  pub castling_rights: u8,
  pub en_passant: Option<Square>,
  pub halfmove_clock: u8,
  pub fullmove_number: u32,
  pub zobrist_hash: ZHash,
  pub history: Vec<UndoInfo>,
  pub keys: PartialKeys,
  /// Plies since the last null move; repetitions can not reach across one.
  pub plies_from_null: u32,
  pub nnue: nnue::NnueState,
  pub king_sq: [Square; 2],
  pub piece_on: [u8; 64],
  pub castling: Castling,
}

const EMPTY_PIECE: u8 = 0xFF;

#[inline(always)]
fn encode_piece(pt: PieceType, c: Color) -> u8 {
    (c as u8) * 6 + (pt as u8)
}

#[inline(always)]
fn decode_piece_type(encoded: u8) -> PieceType {
    let pt = if encoded < 6 { encoded } else { encoded - 6 };
    PieceType::from(pt as usize)
}

/// How each side castles; fixed for the whole game. Indexed like the bits of
/// `castling_rights`: white king side, white queen side, then black.
#[derive(Clone, Copy)]
pub struct Castling {
    /// Where the rook starts.
    pub rook: [Square; 4],
    /// Squares that must be empty, and that must not be attacked.
    pub empty: [Bitboard; 4],
    pub safe: [Bitboard; 4],
    /// Rights that end when a piece leaves or enters a square.
    lost: [u8; 64],
    /// Write castling as the king taking its own rook.
    pub chess960: bool,
}

impl Castling {
    fn new(kings: [Square; 2], rook: [Square; 4], chess960: bool) -> Self {
        let span = |a: Square, b: Square| (a.min(b)..=a.max(b)).fold(0u64, |s, sq| s | 1 << sq);
        let mut c = Castling { rook, empty: [0; 4], safe: [0; 4], lost: [0; 64], chess960 };
        for i in 0..4 {
            let (king, base) = (kings[i / 2], 56 * (i / 2) as Square);
            let (king_to, rook_to) = if i % 2 == 0 { (base + 6, base + 5) } else { (base + 2, base + 3) };
            c.safe[i] = span(king, king_to);
            c.empty[i] = (c.safe[i] | span(rook[i], rook_to)) & !(1 << king) & !(1 << rook[i]);
        }
        c
    }

    /// From and to squares of the rook in castling move `m`.
    #[inline(always)]
    pub fn rook_move(&self, m: Move) -> (Square, Square) {
        let base = moves::to_sq(m) & 56;
        let queen_side = moves::flag(m) == moves::QUEEN_CASTLE_FLAG;
        let rook = self.rook[2 * (base != 0) as usize + queen_side as usize];
        (rook, base + if queen_side { 3 } else { 5 })
    }

    /// `m` as text for the user interface.
    pub fn format(&self, m: Move) -> String {
        if self.chess960 && moves::is_castle(m) {
            return moves::format_square(moves::from_sq(m)) + &moves::format_square(self.rook_move(m).0);
        }
        moves::format(m)
    }
}

impl Board {

    pub fn from_fen(fen: &str) -> Result<Board, &'static str> {
        Self::parse_fen(fen, false)
    }

    /// Accepts any castling set-up, given as `KQkq` (the outermost rook) or as
    /// the files of the rooks. Moves are then written the Chess960 way.
    pub fn from_fen_960(fen: &str) -> Result<Board, &'static str> {
        Self::parse_fen(fen, true)
    }

    fn parse_fen(fen: &str, chess960: bool) -> Result<Board, &'static str> {
        let mut board = Board::default();
        let parts: Vec<&str> = fen.split_whitespace().collect();
        if parts.len() < 4 {
          return Err("Invalid FEN: must have at least 4 fields");
        }

        let piece_placement = parts[0];
        let mut rank = 7i8;
        let mut file = 0u8;
        for ch in piece_placement.chars() {
            if ch == '/' {
                rank -= 1;
                file = 0;
            } else if let Some(digit) = ch.to_digit(10) {
                file += digit as u8;
            } else {
                if file > 7 || rank < 0 {
                    return Err("Invalid FEN: piece placement");
                }
                let square = rank as u8 * 8 + file;
                let color = if ch.is_uppercase() {
                    Color::White
                } else {
                    Color::Black
                };
                let piece_type = match ch.to_ascii_lowercase() {
                    'p' => PieceType::Pawn,
                    'n' => PieceType::Knight,
                    'b' => PieceType::Bishop,
                    'r' => PieceType::Rook,
                    'q' => PieceType::Queen,
                    'k' => PieceType::King,
                    _ => return Err("Invalid FEN: Unknown piece"),
                };
                board.add_piece(piece_type, color, square);
                file += 1;
            }
        }

        board.side_to_move = match parts[1] {
            "w" => Color::White,
            "b" => Color::Black,
            _ => return Err("Invalid side"),
        };

        board.en_passant = if parts[3] == "-" {
            None
        } else {
            match parts[3].as_bytes() {
                [f @ b'a'..=b'h', r @ (b'3' | b'6')] => Some((r - b'1') * 8 + (f - b'a')),
                _ => return Err("Invalid FEN: en passant square"),
            }
        };

        board.halfmove_clock = parts.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
        board.fullmove_number = parts.get(5).and_then(|v| v.parse().ok()).unwrap_or(1);

        if board.pieces[PieceType::King as usize].iter().any(|k| k.count_ones() != 1) {
            return Err("Invalid FEN: each side needs exactly one king");
        }
        board.king_sq[Color::White as usize] = 
            board.pieces[PieceType::King as usize][Color::White as usize].trailing_zeros() as Square;
        board.king_sq[Color::Black as usize] = 
            board.pieces[PieceType::King as usize][Color::Black as usize].trailing_zeros() as Square;

        board.read_castling(parts[2], chess960);

        movegen::init();
        if board.was_illegal() {
            return Err("Invalid FEN: the side not to move is in check");
        }

        board.zobrist_hash = board.calculate_zobrist_hash();

        board.keys = board.calculate_partial_keys();

        Ok(board)
    }

    /// Rights that the piece placement does not support are dropped.
    fn read_castling(&mut self, field: &str, chess960: bool) {
        let mut rooks = [0; 4];
        for ch in field.chars() {
            let c = if ch.is_ascii_uppercase() { Color::White } else { Color::Black };
            let base = 56 * c as Square;
            let king = self.king_sq[c as usize];
            if king / 8 != base / 8 {
                continue;
            }
            let is_rook = |sq: &Square| self.pieces[PieceType::Rook as usize][c as usize] >> *sq & 1 != 0;
            let rook = match ch.to_ascii_lowercase() {
                'k' if chess960 => (king + 1..base + 8).rev().find(is_rook),
                'q' if chess960 => (base..king).find(is_rook),
                'k' if king == base + 4 => Some(base + 7).filter(is_rook),
                'q' if king == base + 4 => Some(base).filter(is_rook),
                f @ 'a'..='h' if chess960 => Some(base + f as u8 - b'a').filter(is_rook),
                _ => None,
            };
            if let Some(rook) = rook {
                let i = 2 * c as usize + (rook < king) as usize;
                self.castling_rights |= 1 << i;
                rooks[i] = rook;
            }
        }
        let mut c = Castling::new(self.king_sq, rooks, chess960);
        for i in 0..4 {
            if self.castling_rights >> i & 1 != 0 {
                c.lost[rooks[i] as usize] |= 1 << i;
                c.lost[self.king_sq[i / 2] as usize] |= 1 << i;
            }
        }
        self.castling = c;
    }

    pub fn to_fen(&self) -> String {
        let mut fen = String::with_capacity(90);
        for rank in (0..8).rev() {
            let mut empty_squares = 0;
            for file in 0..8 {
                let square = rank * 8 + file;
                let bit = 1 << square;
                let mut piece_char = None;
                for pt_idx in 0..6 {
                    if (self.pieces[pt_idx][Color::White as usize] & bit) != 0 {
                        piece_char = Some(match pt_idx.into() {
                            PieceType::Pawn => 'P',
                            PieceType::Knight => 'N',
                            PieceType::Bishop => 'B',
                            PieceType::Rook => 'R',
                            PieceType::Queen => 'Q',
                            PieceType::King => 'K',
                        });
                        break;
                    }
                    if (self.pieces[pt_idx][Color::Black as usize] & bit) != 0 {
                        piece_char = Some(match pt_idx.into() {
                            PieceType::Pawn => 'p',
                            PieceType::Knight => 'n',
                            PieceType::Bishop => 'b',
                            PieceType::Rook => 'r',
                            PieceType::Queen => 'q',
                            PieceType::King => 'k',
                        });
                        break;
                    }
                }
                if let Some(pc) = piece_char {
                    if empty_squares > 0 {
                        fen.push_str(&empty_squares.to_string());
                        empty_squares = 0;
                    }
                    fen.push(pc);
                } else {
                    empty_squares += 1;
                }
            }
            if empty_squares > 0 {
                fen.push_str(&empty_squares.to_string());
            }
            if rank > 0 {
                fen.push('/');
            }
        }
        fen.push(' ');
        fen.push(match self.side_to_move {
            Color::White => 'w',
            Color::Black => 'b',
        });
        fen.push(' ');
        let mut castling_str = String::new();
        for (i, letter) in ['K', 'Q', 'k', 'q'].into_iter().enumerate() {
            if self.castling_rights >> i & 1 != 0 {
                castling_str.push(match (self.castling.chess960, i) {
                    (false, _) => letter,
                    (true, 0 | 1) => (b'A' + self.castling.rook[i] % 8) as char,
                    (true, _) => (b'a' + self.castling.rook[i] % 8) as char,
                });
            }
        }
        if castling_str.is_empty() {
            fen.push('-');
        } else {
            fen.push_str(&castling_str);
        }
        fen.push(' ');
        if let Some(sq) = self.en_passant {
            let file = (sq % 8) as u8 + b'a';
            let rank = (sq / 8) as u8 + b'1';
            fen.push(file as char);
            fen.push(rank as char);
        } else {
            fen.push('-');
        }
        fen.push(' ');
        fen.push_str(&self.halfmove_clock.to_string());
        fen.push(' ');
        fen.push_str(&self.fullmove_number.to_string());
        fen
    }

   #[inline(always)]
    pub fn piece_type_on(&self, sq: Square) -> Option<PieceType> {
        let v = self.piece_on[sq as usize];
        if v == EMPTY_PIECE {
            None
        } else {
            Some(decode_piece_type(v))
        }
    }

    #[inline(always)]
    pub fn piece_type_on_unchecked(&self, sq: Square) -> PieceType {
        let v = self.piece_on[sq as usize];
        debug_assert!(v != EMPTY_PIECE);
        decode_piece_type(v)
    }



    fn move_piece(&mut self, pt: PieceType, c: Color, from: Square, to: Square) {
        let from_to_bb = (1 << from) | (1 << to);
        self.pieces[pt as usize][c as usize] ^= from_to_bb;
        self.occupancy[c as usize] ^= from_to_bb;
        self.occupancy[2] ^= from_to_bb;

        self.piece_on[from as usize] = EMPTY_PIECE;
        self.piece_on[to as usize] = encode_piece(pt, c);
    }

    /// Castling: in Chess960 king and rook may trade squares or stay put.
    fn move_both(&mut self, c: Color, king: (Square, Square), rook: (Square, Square)) {
        self.remove_piece(PieceType::King, c, king.0);
        self.remove_piece(PieceType::Rook, c, rook.0);
        self.add_piece(PieceType::King, c, king.1);
        self.add_piece(PieceType::Rook, c, rook.1);
    }

    fn add_piece(&mut self, pt: PieceType, c: Color, sq: Square) {
        let bit = 1 << sq;
        self.pieces[pt as usize][c as usize] |= bit;
        self.occupancy[c as usize] |= bit;
        self.occupancy[2] |= bit;
        self.piece_on[sq as usize] = encode_piece(pt, c);
    }


    fn remove_piece(&mut self, pt: PieceType, c: Color, sq: Square) {
        let bit = 1 << sq;
        self.pieces[pt as usize][c as usize] &= !bit;
        self.occupancy[c as usize] &= !bit;
        self.occupancy[2] &= !bit;
        self.piece_on[sq as usize] = EMPTY_PIECE;
    }


    fn calculate_partial_keys(&self) -> PartialKeys {
        let mut keys = PartialKeys::default();
        for sq in 0..64u8 {
            let v = self.piece_on[sq as usize];
            if v != EMPTY_PIECE {
                let (pt, c) = (decode_piece_type(v), if v < 6 { Color::White } else { Color::Black });
                keys.toggle(pt, c, zobrist::keys().pieces[pt as usize][c as usize][sq as usize]);
            }
        }
        keys
    }

    fn calculate_zobrist_hash(&self) -> ZHash {
        let keys = zobrist::keys();
        let mut hash: ZHash = 0;
        for pt_idx in 0..6 {
            for c_idx in 0..2 {
                let mut bb = self.pieces[pt_idx][c_idx];
                while bb != 0 {
                    let sq = bb.trailing_zeros() as Square;
                    hash ^= keys.pieces[pt_idx][c_idx][sq as usize];
                    bb &= bb - 1;
                }
            }
        }
        hash ^= keys.castling[self.castling_rights as usize];
        if let Some(sq) = self.en_passant {
            let us = self.side_to_move;
            let our_pawns = self.pieces[PieceType::Pawn as usize][us as usize];
            let them = if us == Color::White {
                Color::Black
            } else {
                Color::White
            };
            let potential_attackers = movegen::pawn_attacks(them, sq);
            if (potential_attackers & our_pawns) != 0 {
                let file = (sq % 8) as usize;
                hash ^= keys.en_passant_file[file];
            }
        }
        if self.side_to_move == Color::White {
            hash ^= keys.side_to_move;
        }
        hash
    }

    pub fn make_move(&mut self, m: Move) {
        let keys = zobrist::keys();
        let mut hash = self.zobrist_hash;
        let from = moves::from_sq(m);
        let to = moves::to_sq(m);
        let flag = moves::flag(m);
        let us = self.side_to_move;
        let them = if us == Color::White {
            Color::Black
        } else {
            Color::White
        };
        let moving_piece = self.piece_type_on_unchecked(from);
        let captured = if moves::is_capture(m) {
            if flag == moves::EN_PASSANT_CAPTURE_FLAG {
                Some(PieceType::Pawn)
            } else {
                Some(self.piece_type_on_unchecked(to))
            }
        } else {
            None
        };
        let captured_byte = if let Some(pt) = captured { pt as u8 } else { 6 }; // 6 = None

        let undo = UndoInfo {
        old_castling_rights: self.castling_rights,
        old_en_passant: self.en_passant,
        old_halfmove_clock: self.halfmove_clock,
        captured_piece: captured_byte,
        old_zobrist_hash: self.zobrist_hash,
        old_keys: self.keys,
        };
        self.history.push(undo);

        self.plies_from_null += 1;
        let mut dirty = nnue::Dirty::NONE;
        if moving_piece == PieceType::King {
            dirty.king_moved = 1 << us as u8;
        }

        // Update Board State
        hash ^= keys.side_to_move;
        if let Some(sq) = self.en_passant {
            let capturers = self.pieces[PieceType::Pawn as usize][us as usize];
            if (movegen::pawn_attacks(them, sq) & capturers) != 0 {
                hash ^= keys.en_passant_file[(sq % 8) as usize];
            }
        }
        hash ^= keys.castling[self.castling_rights as usize];

        if let Some(cap_pt) = captured {
            if flag == moves::EN_PASSANT_CAPTURE_FLAG {
                let captured_sq = if us == Color::White { to - 8 } else { to + 8 };
                self.remove_piece(PieceType::Pawn, them, captured_sq);
                let key = keys.pieces[PieceType::Pawn as usize][them as usize][captured_sq as usize];
                hash ^= key;
                self.keys.toggle(PieceType::Pawn, them, key);
                dirty.sub[1] = (encode_piece(PieceType::Pawn, them), captured_sq);
            } else {
                self.remove_piece(cap_pt, them, to);
                let key = keys.pieces[cap_pt as usize][them as usize][to as usize];
                hash ^= key;
                self.keys.toggle(cap_pt, them, key);
                dirty.sub[1] = (encode_piece(cap_pt, them), to);
            }
        }

        let castle = moves::is_castle(m).then(|| self.castling.rook_move(m));
        if let Some((rf, rt)) = castle {
            self.move_both(us, (from, to), (rf, rt));
        } else {
            self.move_piece(moving_piece, us, from, to);
        }
        if moving_piece == PieceType::King {
            self.king_sq[us as usize] = to;
        }

        let key = keys.pieces[moving_piece as usize][us as usize][from as usize]
            ^ keys.pieces[moving_piece as usize][us as usize][to as usize];
        hash ^= key;
        self.keys.toggle(moving_piece, us, key);
        if moving_piece != PieceType::King {
            dirty.sub[0] = (encode_piece(moving_piece, us), from);
            dirty.add = (encode_piece(moving_piece, us), to);
        } else {
            // Kings are not features: a captured piece becomes the only removal.
            dirty.sub.swap(0, 1);
        }

        if moves::is_promotion(m) {
            let promo = moves::promotion_piece(m);
            self.remove_piece(PieceType::Pawn, us, to);
            self.add_piece(promo, us, to);
            let pawn_key = keys.pieces[PieceType::Pawn as usize][us as usize][to as usize];
            let promo_key = keys.pieces[promo as usize][us as usize][to as usize];
            hash ^= pawn_key ^ promo_key;
            self.keys.toggle(PieceType::Pawn, us, pawn_key);
            self.keys.toggle(promo, us, promo_key);
            dirty.add = (encode_piece(promo, us), to);
        } else if let Some((rf, rt)) = castle {
            let key = keys.pieces[PieceType::Rook as usize][us as usize][rf as usize]
                ^ keys.pieces[PieceType::Rook as usize][us as usize][rt as usize];
            hash ^= key;
            self.keys.toggle(PieceType::Rook, us, key);
            dirty.sub[0] = (encode_piece(PieceType::Rook, us), rf);
            dirty.add = (encode_piece(PieceType::Rook, us), rt);
        }

        self.en_passant = if flag == moves::DOUBLE_PAWN_PUSH_FLAG {
            let ep_sq = if us == Color::White {
                from + 8
            } else {
                from - 8
            };
            // Hashed only if a pawn of theirs stands where it could capture.
            if (movegen::pawn_attacks(us, ep_sq)
                & self.pieces[PieceType::Pawn as usize][them as usize])
                != 0
            {
                hash ^= keys.en_passant_file[(ep_sq % 8) as usize];
            }
            Some(ep_sq)
        } else {
            None
        };

        if moving_piece == PieceType::Pawn || captured.is_some() {
            self.halfmove_clock = 0;
        } else {
            self.halfmove_clock = self.halfmove_clock.saturating_add(1);
        }
        if us == Color::Black {
            self.fullmove_number += 1;
        }

        self.castling_rights &= !(self.castling.lost[from as usize] | self.castling.lost[to as usize]);
        hash ^= keys.castling[self.castling_rights as usize];

        self.side_to_move = them;
        self.zobrist_hash = hash;

        self.nnue.push(dirty);
    }

    pub fn unmake_move(&mut self, m: Move) {
        let undo = self.history.pop().expect("unmake_move called with empty history");
        self.zobrist_hash = undo.old_zobrist_hash;
        self.keys = undo.old_keys;
        self.plies_from_null = self.plies_from_null.saturating_sub(1);
        self.nnue.pop();


        let from = moves::from_sq(m);
        let to = moves::to_sq(m);
        let flag = moves::flag(m);
        let them = self.side_to_move;
        let us = if them == Color::White {
            Color::Black
        } else {
            Color::White
        };

        self.castling_rights = undo.old_castling_rights;
        self.en_passant = undo.old_en_passant;
        self.halfmove_clock = undo.old_halfmove_clock;
        if us == Color::Black {
            self.fullmove_number -= 1;
        }
        self.side_to_move = us;

        let mut moving_piece = self.piece_type_on_unchecked(to);
        if moves::is_promotion(m) {
            self.remove_piece(moving_piece, us, to);
            self.add_piece(PieceType::Pawn, us, to);
            moving_piece = PieceType::Pawn;
        }

        if moves::is_castle(m) {
            let (rf, rt) = self.castling.rook_move(m);
            self.move_both(us, (to, from), (rt, rf));
        } else {
            self.move_piece(moving_piece, us, to, from);
        }

        if moving_piece == PieceType::King {
            self.king_sq[us as usize] = from;
        }

        let captured_piece_type = if undo.captured_piece == 6 { None } else { Some(PieceType::from(undo.captured_piece as usize)) };

        if let Some(cap_pt) = captured_piece_type {
            if flag == moves::EN_PASSANT_CAPTURE_FLAG {
                let cap_sq = if us == Color::White { to - 8 } else { to + 8 };
                self.add_piece(PieceType::Pawn, them, cap_sq);
            } else {
                self.add_piece(cap_pt, them, to);
            }
        }

    }

    pub fn generate_pseudo_legal_moves(&self, list: &mut MoveList) {
        movegen::generate_pseudo_legal_moves(self, list);
    }

    pub fn is_square_attacked(&self, sq: Square, attacker_color: Color) -> bool {
        movegen::is_square_attacked(self, sq, attacker_color)
    }

    pub fn perft(&mut self, depth: u8) -> u64 {
        if depth == 0 {
            return 1;
        }

        let mut nodes = 0;
        let mut move_list = MoveList::new();
        self.generate_pseudo_legal_moves(&mut move_list);

        for &m in move_list.iter() {
            self.make_move(m);

            let us = if self.side_to_move == Color::White {
                Color::Black
            } else {
                Color::White
            };
            let king_sq = self.king_sq[us as usize];

            if !self.is_square_attacked(king_sq, self.side_to_move) {
                nodes += self.perft(depth - 1);
            }
            self.unmake_move(m);
        }
        nodes
    }

    /// True if the side that just moved left its own king in check.
    #[inline(always)]
    pub fn was_illegal(&self) -> bool {
        let mover = self.side_to_move.flip();
        self.is_square_attacked(self.king_sq[mover as usize], self.side_to_move)
    }

    #[inline(always)]
    pub fn in_check(&self) -> bool {
        self.is_square_attacked(self.king_sq[self.side_to_move as usize], self.side_to_move.flip())
    }

    /// Repetition test for a node `ply` moves below the search root. Repeating a
    /// position that occurred inside the search tree counts immediately; one from
    /// the game history needs to have occurred twice.
    pub fn is_repetition(&self, ply: usize) -> bool {
        let window = (self.halfmove_clock as usize).min(self.plies_from_null as usize);
        let n = self.history.len();
        let mut seen = false;
        let mut back = 4;
        while back <= window && back <= n {
            if self.history[n - back].old_zobrist_hash == self.zobrist_hash {
                if back < ply || seen {
                    return true;
                }
                seen = true;
            }
            back += 2;
        }
        false
    }

    #[inline(always)]
    pub fn has_non_pawn_material(&self, c: Color) -> bool {
        let c = c as usize;
        self.occupancy[c] & !(self.pieces[PieceType::Pawn as usize][c] | self.pieces[PieceType::King as usize][c]) != 0
    }

    /// Passes the turn. Undo with `unmake_null_move`, giving back the return value.
    pub fn make_null_move(&mut self) -> u32 {
        let keys = zobrist::keys();
        self.history.push(UndoInfo {
            old_castling_rights: self.castling_rights,
            old_en_passant: self.en_passant,
            old_halfmove_clock: self.halfmove_clock,
            captured_piece: 6,
            old_zobrist_hash: self.zobrist_hash,
            old_keys: self.keys,
        });
        let us = self.side_to_move;
        if let Some(ep) = self.en_passant.take() {
            if movegen::pawn_attacks(us.flip(), ep) & self.pieces[PieceType::Pawn as usize][us as usize] != 0 {
                self.zobrist_hash ^= keys.en_passant_file[(ep % 8) as usize];
            }
        }
        self.zobrist_hash ^= keys.side_to_move;
        self.side_to_move = us.flip();
        self.halfmove_clock = self.halfmove_clock.saturating_add(1);
        std::mem::replace(&mut self.plies_from_null, 0)
    }

    pub fn unmake_null_move(&mut self, plies_from_null: u32) {
        let undo = self.history.pop().expect("unmake_null_move called with empty history");
        self.side_to_move = self.side_to_move.flip();
        self.en_passant = undo.old_en_passant;
        self.halfmove_clock = undo.old_halfmove_clock;
        self.zobrist_hash = undo.old_zobrist_hash;
        self.plies_from_null = plies_from_null;
    }
}

impl fmt::Display for Board {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut output = String::new();
        for rank in (0..8).rev() {
            output.push_str(&format!("{} ", rank + 1));
            for file in 0..8 {
                let square = rank * 8 + file;
                let bit = 1 << square;
                let mut piece_char = '.';

                for pt_idx in 0..6 {
                    if (self.pieces[pt_idx][Color::White as usize] & bit) != 0 {
                        piece_char = match pt_idx.into() {
                            PieceType::Pawn => 'P',
                            PieceType::Knight => 'N',
                            PieceType::Bishop => 'B',
                            PieceType::Rook => 'R',
                            PieceType::Queen => 'Q',
                            PieceType::King => 'K',
                        };
                        break;
                    }

                    if (self.pieces[pt_idx][Color::Black as usize] & bit) != 0 {
                        piece_char = match pt_idx.into() {
                            PieceType::Pawn => 'p',
                            PieceType::Knight => 'n',
                            PieceType::Bishop => 'b',
                            PieceType::Rook => 'r',
                            PieceType::Queen => 'q',
                            PieceType::King => 'k',
                        };
                        break;
                    }
                }
                output.push_str(&format!("{} ", piece_char));
            }
            output.push('\n');
        }
        output.push_str("  a b c d e f g h");
        writeln!(f, "{}", output)?;
        writeln!(f, "Side to move: {:?}", self.side_to_move)?;
        writeln!(
            f,
            "Castling: {}{}{}{}",
            if self.castling_rights & 0b1 > 0 {
                "K"
            } else {
                ""
            },
            if self.castling_rights & 0b10 > 0 {
                "Q"
            } else {
                ""
            },
            if self.castling_rights & 0b100 > 0 {
                "k"
            } else {
                ""
            },
            if self.castling_rights & 0b1000 > 0 {
                "q"
            } else {
                ""
            }
        )?;
        Ok(())
    }
}

impl Default for Board {
    fn default() -> Self {
        Board {
            pieces: [[0; 2]; 6],
            occupancy: [0; 3],
            side_to_move: Color::White,
            castling_rights: 0,
            en_passant: None,
            halfmove_clock: 0,
            fullmove_number: 1,
            zobrist_hash: 0,
            history: Vec::new(),
            keys: PartialKeys::default(),
            plies_from_null: 0,
            nnue: nnue::NnueState::new(),
            king_sq: [4, 60],
            piece_on: [EMPTY_PIECE; 64],
            castling: Castling::new([4, 60], [0; 4], false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movegen;

    #[test]
    fn fen_round_trip() {
        let fens = [
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1",
            "rnbq1k1r/pp1Pbppp/2p5/8/2B5/8/PPP1NnPP/RNBQK2R w KQ - 1 8",
        ];
        for fen_str in fens.iter() {
            let board = Board::from_fen(fen_str).expect("Failed to parse FEN");
            assert_eq!(board.to_fen(), *fen_str);
        }
    }

    #[test]
    fn rejects_bad_fens() {
        for fen in [
            "8/8/8/3k4/8/8/1r6/K2Q4 w - - 0 1", // black in check, white to move
            "8/8/8/8/8/8/8/K7 w - - 0 1",
            "rnbqkbnr/ppppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "",
        ] {
            assert!(Board::from_fen(fen).is_err(), "{fen}");
        }
    }

    #[test]
    fn make_unmake_move() {
        let fen = "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1";
        let mut board = Board::from_fen(fen).unwrap();
        let original_fen = board.to_fen();
        let original_hash = board.zobrist_hash;

        let m = moves::new(36, 26, moves::QUIET_MOVE_FLAG);
        board.make_move(m);
        board.unmake_move(m);

        assert_eq!(original_fen, board.to_fen());
        assert_eq!(original_hash, board.zobrist_hash);
    }

    /// Incremental hashes must equal the from-scratch ones at every node, and
    /// `is_pseudo_legal` must accept exactly the generated moves.
    #[test]
    fn keys_and_pseudo_legality() {
        fn walk(b: &mut Board, depth: u32, pool: &mut Vec<Move>) {
            assert_eq!(b.zobrist_hash, b.calculate_zobrist_hash());
            assert_eq!(b.keys, b.calculate_partial_keys());
            let mut list = MoveList::new();
            b.generate_pseudo_legal_moves(&mut list);
            let (mut noisy, mut quiet) = (MoveList::new(), MoveList::new());
            movegen::generate_noisy(b, &mut noisy);
            movegen::generate_quiets(b, &mut quiet);
            assert_eq!(noisy.len() + quiet.len(), list.len());
            for &m in list.iter() {
                assert!(movegen::is_pseudo_legal(b, m));
            }
            for &m in pool.iter() {
                assert_eq!(movegen::is_pseudo_legal(b, m), list.iter().any(|&x| x == m), "{} {}", b.to_fen(), moves::format(m));
            }
            if depth == 0 { return; }
            for &m in list.iter() {
                if !pool.contains(&m) && pool.len() < 400 { pool.push(m); }
                b.make_move(m);
                if !b.was_illegal() { walk(b, depth - 1, pool); }
                b.unmake_move(m);
            }
        }
        movegen::init();
        for fen in [
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1",
            "r3k2r/Pppp1ppp/1b3nbN/nP6/BBP1P3/q4N2/Pp1P2PP/R2Q1RK1 w kq - 0 1",
            "1rk1r3/8/8/8/8/8/8/1RK3R1 w GBeb - 0 1",
            "5kr1/5p2/8/8/8/8/8/3RKR2 w FDg - 0 1",
        ] {
            walk(&mut Board::from_fen_960(fen).unwrap(), 2, &mut Vec::new());
        }
    }

    /// Known node counts of Chess960 positions, and hashes along the way.
    #[test]
    fn perft_chess960() {
        for (fen, counts) in [
            ("bqnb1rkr/pp3ppp/3ppn2/2p5/5P2/P2P4/NPP1P1PP/BQ1BNRKR w HFhf - 2 9", [21, 528, 12189]),
            ("2nnrbkr/p1qppppp/8/1ppb4/6PP/3PP3/PPP2P2/BQNNRBKR w HEhe - 1 9", [21, 807, 18002]),
            ("b1q1rrkb/pppppppp/3nn3/8/P7/1PPP4/4PPPP/BQNNRKRB w GE - 1 9", [20, 479, 10471]),
        ] {
            let mut b = Board::from_fen_960(fen).unwrap();
            assert_eq!(b.to_fen(), fen);
            for (d, n) in counts.into_iter().enumerate() {
                assert_eq!(b.perft(d as u8 + 1), n, "{fen}");
            }
            assert_eq!((b.to_fen().as_str(), b.zobrist_hash), (fen, b.calculate_zobrist_hash()));
        }
    }

    #[test]
    fn chess960_castling() {
        let castles = |fen: &str| {
            let mut b = Board::from_fen_960(fen).unwrap();
            let l = crate::search::legal_moves(&mut b);
            l.into_iter().filter(|&m| moves::is_castle(m)).map(|m| {
                b.make_move(m);
                let s = (b.castling.format(m), b.to_fen().split(' ').next().unwrap().to_string());
                b.unmake_move(m);
                assert_eq!(b.to_fen().split(' ').next(), fen.split(' ').next());
                s
            }).collect::<Vec<_>>()
        };
        let one = |m: &str, p: &str| vec![(m.to_string(), p.to_string())];
        // King and rook trade places; the king stays; the rook stays.
        assert_eq!(castles("4k3/8/8/8/8/8/8/5KR1 w G - 0 1"), one("f1g1", "4k3/8/8/8/8/8/8/5RK1"));
        assert_eq!(castles("4k3/8/8/8/8/8/8/6KR w H - 0 1"), one("g1h1", "4k3/8/8/8/8/8/8/5RK1"));
        assert_eq!(castles("4k3/8/8/8/8/8/8/3RK3 w D - 0 1"), one("e1d1", "4k3/8/8/8/8/8/8/2KR4"));
        // The rook shields its king from a1, so it may not leave.
        assert_eq!(castles("4k3/8/8/8/8/8/8/rRK5 w B - 0 1"), vec![]);
        // Something in the way, or an attacked square on the king's path.
        assert_eq!(castles("4k3/8/8/8/8/8/8/1K1N1R2 w F - 0 1"), vec![]);
        assert_eq!(castles("3rk3/8/8/8/8/8/8/1K3R2 w F - 0 1"), vec![]);
    }

    #[test]
    fn perft_startpos() {
        movegen::init();
        let mut board =
            Board::from_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1").unwrap();
        assert_eq!(board.perft(1), 20);
        assert_eq!(board.perft(2), 400);
    }

    #[test]
    fn perft_kiwi() {
        movegen::init();
        let mut board =
            Board::from_fen("r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1")
                .unwrap();
        assert_eq!(board.perft(1), 48);
        assert_eq!(board.perft(2), 2039);
        assert_eq!(board.perft(3), 97862);
    }

    #[test]
    fn perft_position_3() {
        movegen::init();
        let mut board = Board::from_fen("8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1").unwrap();
        assert_eq!(board.perft(1), 14);
        assert_eq!(board.perft(2), 191);
        assert_eq!(board.perft(3), 2812);
    }
}
