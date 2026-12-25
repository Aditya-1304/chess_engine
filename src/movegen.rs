use crate::{
    board::Board,
    moves::{self, MoveList},
    types::{Bitboard, Color, PieceType, Square},
};
use std::ptr;

// --- Types & Statics ---

#[derive(Clone, Copy, Debug)]
struct Magic {
    mask: Bitboard,
    magic: u64,
    attacks_idx: usize, // Offset into the global attack buffer
    shift: u32,
}

const EMPTY_MAGIC: Magic = Magic {
    mask: 0,
    magic: 0,
    attacks_idx: 0,
    shift: 0,
};

// Global buffers using static mut (Ownership)
static mut BISHOP_ATTACKS_BUF: Vec<Bitboard> = Vec::new();
static mut ROOK_ATTACKS_BUF: Vec<Bitboard> = Vec::new();

// Raw pointers for hot-path access (Performance)
static mut BISHOP_ATTACKS_PTR: *const Bitboard = ptr::null();
static mut ROOK_ATTACKS_PTR: *const Bitboard = ptr::null();

static mut BISHOP_MAGICS: [Magic; 64] = [EMPTY_MAGIC; 64];
static mut ROOK_MAGICS: [Magic; 64] = [EMPTY_MAGIC; 64];

static PAWN_ATTACKS: [[Bitboard; 64]; 2] = precompute_pawn_attacks();
static KNIGHT_ATTACKS: [Bitboard; 64] = precompute_knight_attacks();
static KING_ATTACKS: [Bitboard; 64] = precompute_king_attacks();

// --- Initialization ---

static INIT: std::sync::Once = std::sync::Once::new();

pub fn init() {
    INIT.call_once(|| unsafe {

        // Initialize Bishops
        // Note: We use ptr::addr_of_mut! to avoid creating intermediate references
        // which triggers the static_mut_refs lint in Rust 2024.
        init_magics(
            ptr::addr_of_mut!(BISHOP_MAGICS).cast(), 
            ptr::addr_of_mut!(BISHOP_ATTACKS_BUF), 
            &BISHOP_MAGIC_NUMBERS, 
            bishop_mask, 
            bishop_attacks_slow
        );
        // Get pointer from the Vec (laundering through raw pointer)
        BISHOP_ATTACKS_PTR = (*ptr::addr_of!(BISHOP_ATTACKS_BUF)).as_ptr();

        // Initialize Rooks
        init_magics(
            ptr::addr_of_mut!(ROOK_MAGICS).cast(), 
            ptr::addr_of_mut!(ROOK_ATTACKS_BUF), 
            &ROOK_MAGIC_NUMBERS, 
            rook_mask, 
            rook_attacks_slow
        );
        ROOK_ATTACKS_PTR = (*ptr::addr_of!(ROOK_ATTACKS_BUF)).as_ptr();
    });
}

// --- Hot Path Attack Lookups (Optimized) ---

#[inline(always)]
pub fn pawn_attacks(color: Color, sq: Square) -> Bitboard {
    PAWN_ATTACKS[color as usize][sq as usize]
}

#[inline(always)]
pub fn knight_attacks(sq: Square) -> Bitboard {
    KNIGHT_ATTACKS[sq as usize]
}

#[inline(always)]
pub fn king_attacks(sq: Square) -> Bitboard {
    KING_ATTACKS[sq as usize]
}

#[inline(always)]
pub fn get_bishop_attacks(sq: Square, occupancy: Bitboard) -> Bitboard {
    unsafe {
        // We use addr_of! and direct pointer arithmetic to avoid creating 
        // a reference to the whole array or the static itself.
        let magic_ptr = ptr::addr_of!(BISHOP_MAGICS).cast::<Magic>().add(sq as usize);
        let m = &*magic_ptr; // Dereference just the single element
        
        let idx = ((occupancy & m.mask).wrapping_mul(m.magic)) >> m.shift;
        *BISHOP_ATTACKS_PTR.add(m.attacks_idx + idx as usize)
    }
}

#[inline(always)]
pub fn get_rook_attacks(sq: Square, occupancy: Bitboard) -> Bitboard {
    unsafe {
        let magic_ptr = ptr::addr_of!(ROOK_MAGICS).cast::<Magic>().add(sq as usize);
        let m = &*magic_ptr;
        
        let idx = ((occupancy & m.mask).wrapping_mul(m.magic)) >> m.shift;
        *ROOK_ATTACKS_PTR.add(m.attacks_idx + idx as usize)
    }
}

#[inline(always)]
pub fn is_square_attacked(board: &Board, sq: Square, attacker_color: Color) -> bool {
    let victim = if attacker_color == Color::White { Color::Black } else { Color::White };
    
    // 1. Pawns
    if (pawn_attacks(victim, sq) & board.pieces[PieceType::Pawn as usize][attacker_color as usize]) != 0 {
        return true;
    }

    // 2. Knights
    if (knight_attacks(sq) & board.pieces[PieceType::Knight as usize][attacker_color as usize]) != 0 {
        return true;
    }

    // 3. Kings
    if (king_attacks(sq) & board.pieces[PieceType::King as usize][attacker_color as usize]) != 0 {
        return true;
    }

    // 4. Sliding Pieces
    let occ = board.occupancy[2];
    let _attackers = board.occupancy[attacker_color as usize];

    // Bishops/Queens
    let bishop_like = board.pieces[PieceType::Bishop as usize][attacker_color as usize] 
                    | board.pieces[PieceType::Queen as usize][attacker_color as usize];
    
    if bishop_like != 0 {
        if (get_bishop_attacks(sq, occ) & bishop_like) != 0 {
            return true;
        }
    }

    // Rooks/Queens
    let rook_like = board.pieces[PieceType::Rook as usize][attacker_color as usize] 
                  | board.pieces[PieceType::Queen as usize][attacker_color as usize];
    
    if rook_like != 0 {
        if (get_rook_attacks(sq, occ) & rook_like) != 0 {
            return true;
        }
    }

    false
}

// --- Move Generation ---

#[inline(always)]
fn bits(mut bb: Bitboard) -> impl Iterator<Item = Square> {
    std::iter::from_fn(move || {
        if bb == 0 {
            return None;
        }
        let sq = bb.trailing_zeros() as Square;
        bb &= bb - 1;
        Some(sq)
    })
}

pub fn generate_pseudo_legal_moves(board: &Board, list: &mut MoveList) {
    generate_noisy(board, list);
    generate_quiets(board, list);
}

/// Captures (including en passant and all capture-promotions) and queen promotions.
pub fn generate_noisy(board: &Board, list: &mut MoveList) {
    let us = board.side_to_move;
    let occ = board.occupancy[2];
    let theirs = board.occupancy[us.flip() as usize];
    let pawns = board.pieces[PieceType::Pawn as usize][us as usize];
    let (seventh, up) = if us == Color::White { (0x00FF_0000_0000_0000u64, 8i8) } else { (0xFF00u64, -8) };

    for from in bits(pawns) {
        let attacks = pawn_attacks(us, from);
        if seventh >> from & 1 != 0 {
            for to in bits(attacks & theirs) {
                list.push(moves::new(from, to, moves::QUEEN_PROMOTION_CAPTURE_FLAG));
                list.push(moves::new(from, to, moves::KNIGHT_PROMOTION_CAPTURE_FLAG));
                list.push(moves::new(from, to, moves::ROOK_PROMOTION_CAPTURE_FLAG));
                list.push(moves::new(from, to, moves::BISHOP_PROMOTION_CAPTURE_FLAG));
            }
            let to = (from as i8 + up) as Square;
            if occ >> to & 1 == 0 {
                list.push(moves::new(from, to, moves::QUEEN_PROMOTION_FLAG));
            }
        } else {
            for to in bits(attacks & theirs) {
                list.push(moves::new(from, to, moves::CAPTURE_FLAG));
            }
            if let Some(ep) = board.en_passant {
                if attacks >> ep & 1 != 0 {
                    list.push(moves::new(from, ep, moves::EN_PASSANT_CAPTURE_FLAG));
                }
            }
        }
    }
    generate_piece_moves(board, theirs, moves::CAPTURE_FLAG, list);
}

/// Everything `generate_noisy` leaves out.
pub fn generate_quiets(board: &Board, list: &mut MoveList) {
    let us = board.side_to_move;
    let empty = !board.occupancy[2];
    let pawns = board.pieces[PieceType::Pawn as usize][us as usize];
    let white = us == Color::White;
    let shift = |bb: u64, n: u32| if white { bb << n } else { bb >> n };
    let back = |to: Square, n: u8| if white { to - n } else { to + n };
    let (last, third) = if white { (0xFF00_0000_0000_0000u64, 0xFF_0000u64) } else { (0xFFu64, 0xFF00_0000_0000u64) };

    let push = shift(pawns, 8) & empty;
    for to in bits(push & last) {
        for flag in [moves::KNIGHT_PROMOTION_FLAG, moves::ROOK_PROMOTION_FLAG, moves::BISHOP_PROMOTION_FLAG] {
            list.push(moves::new(back(to, 8), to, flag));
        }
    }
    for to in bits(push & !last) {
        list.push(moves::new(back(to, 8), to, moves::QUIET_MOVE_FLAG));
    }
    for to in bits(shift(push & third, 8) & empty) {
        list.push(moves::new(back(to, 16), to, moves::DOUBLE_PAWN_PUSH_FLAG));
    }

    generate_piece_moves(board, empty, moves::QUIET_MOVE_FLAG, list);

    let rights = if white { board.castling_rights & 3 } else { board.castling_rights >> 2 };
    if rights != 0 {
        for flag in [moves::KING_CASTLE_FLAG, moves::QUEEN_CASTLE_FLAG] {
            if can_castle(board, flag) {
                let k = board.king_sq[us as usize];
                let to = if flag == moves::KING_CASTLE_FLAG { k + 2 } else { k - 2 };
                list.push(moves::new(k, to, flag));
            }
        }
    }
}

#[inline(always)]
fn piece_attacks(pt: PieceType, sq: Square, occ: Bitboard) -> Bitboard {
    match pt {
        PieceType::Knight => knight_attacks(sq),
        PieceType::Bishop => get_bishop_attacks(sq, occ),
        PieceType::Rook => get_rook_attacks(sq, occ),
        PieceType::Queen => get_bishop_attacks(sq, occ) | get_rook_attacks(sq, occ),
        PieceType::King => king_attacks(sq),
        PieceType::Pawn => 0,
    }
}

#[inline(always)]
fn generate_piece_moves(board: &Board, targets: Bitboard, flag: u16, list: &mut MoveList) {
    let us = board.side_to_move as usize;
    let occ = board.occupancy[2];
    for pt in [PieceType::Knight, PieceType::Bishop, PieceType::Rook, PieceType::Queen, PieceType::King] {
        for from in bits(board.pieces[pt as usize][us]) {
            for to in bits(piece_attacks(pt, from, occ) & targets) {
                list.push(moves::new(from, to, flag));
            }
        }
    }
}

/// Rights, empty path, and no attacked square on the king's way.
fn can_castle(board: &Board, flag: u16) -> bool {
    let us = board.side_to_move;
    let them = us.flip();
    let base: Square = if us == Color::White { 0 } else { 56 };
    let king_side = flag == moves::KING_CASTLE_FLAG;
    let right = (if king_side { 1 } else { 2 }) << (2 * us as u8);
    let path: u64 = if king_side { 0x60 } else { 0x0E };
    let step = if king_side { [5, 6] } else { [3, 2] };
    board.castling_rights & right != 0
        && board.occupancy[2] & (path << base) == 0
        && !is_square_attacked(board, base + 4, them)
        && !is_square_attacked(board, base + step[0], them)
        && !is_square_attacked(board, base + step[1], them)
}

/// Whether `generate_pseudo_legal_moves` would produce `m`. Used to vet moves
/// that come from the transposition table.
pub fn is_pseudo_legal(board: &Board, m: moves::Move) -> bool {
    let (from, to, flag) = (moves::from_sq(m), moves::to_sq(m), moves::flag(m));
    let us = board.side_to_move;
    let them = us.flip();
    let occ = board.occupancy[2];
    if m == 0 || board.occupancy[us as usize] >> from & 1 == 0 {
        return false;
    }
    let hits_theirs = board.occupancy[them as usize] >> to & 1 != 0;
    let empty = occ >> to & 1 == 0;
    let pt = board.piece_type_on_unchecked(from);

    if pt == PieceType::Pawn {
        let up = if us == Color::White { 8i8 } else { -8 };
        let last_rank = if us == Color::White { 7 } else { 0 };
        if moves::is_promotion(m) != (to / 8 == last_rank) {
            return false;
        }
        let ahead = (from as i8 + up) as Square;
        let attacks = pawn_attacks(us, from) >> to & 1 != 0;
        return match flag {
            moves::EN_PASSANT_CAPTURE_FLAG => attacks && board.en_passant == Some(to),
            moves::DOUBLE_PAWN_PUSH_FLAG => {
                from / 8 == (if us == Color::White { 1 } else { 6 })
                    && to as i8 == from as i8 + 2 * up
                    && empty
                    && occ >> ahead & 1 == 0
            }
            _ if moves::is_capture(m) => attacks && hits_theirs,
            moves::KING_CASTLE_FLAG | moves::QUEEN_CASTLE_FLAG => false,
            _ => to == ahead && empty,
        };
    }
    match flag {
        moves::QUIET_MOVE_FLAG => empty && piece_attacks(pt, from, occ) >> to & 1 != 0,
        moves::CAPTURE_FLAG => hits_theirs && piece_attacks(pt, from, occ) >> to & 1 != 0,
        moves::KING_CASTLE_FLAG => pt == PieceType::King && to == from + 2 && can_castle(board, flag),
        moves::QUEEN_CASTLE_FLAG => pt == PieceType::King && to + 2 == from && can_castle(board, flag),
        _ => false,
    }
}

/// Every square attacked by pawns of color `c`.
#[inline(always)]
pub fn pawn_attack_span(board: &Board, c: Color) -> Bitboard {
    const NOT_A: u64 = 0xFEFE_FEFE_FEFE_FEFE;
    const NOT_H: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    let p = board.pieces[PieceType::Pawn as usize][c as usize];
    if c == Color::White {
        (p & NOT_A) << 7 | (p & NOT_H) << 9
    } else {
        (p & NOT_A) >> 9 | (p & NOT_H) >> 7
    }
}

/// Squares attacked by one side, grouped by the cheapest attackers.
#[derive(Clone, Copy, Default)]
pub struct Threats {
    pub pawn: Bitboard,
    /// Attacked by a pawn, knight or bishop.
    pub minor: Bitboard,
    /// Attacked by a pawn, knight, bishop or rook.
    pub rook: Bitboard,
    pub all: Bitboard,
}

pub fn threats(board: &Board, c: Color) -> Threats {
    let occ = board.occupancy[2];
    let of = |pt: PieceType| bits(board.pieces[pt as usize][c as usize]);
    let mut t = Threats { pawn: pawn_attack_span(board, c), ..Default::default() };
    t.minor = t.pawn;
    for sq in of(PieceType::Knight) {
        t.minor |= knight_attacks(sq);
    }
    for sq in of(PieceType::Bishop) {
        t.minor |= get_bishop_attacks(sq, occ);
    }
    t.rook = t.minor;
    for sq in of(PieceType::Rook) {
        t.rook |= get_rook_attacks(sq, occ);
    }
    t.all = t.rook | king_attacks(board.king_sq[c as usize]);
    for sq in of(PieceType::Queen) {
        t.all |= get_bishop_attacks(sq, occ) | get_rook_attacks(sq, occ);
    }
    t
}

/// Whether the piece on `m`'s destination would attack the enemy king.
/// Discovered checks are deliberately not detected; this feeds heuristics only.
#[inline(always)]
pub fn gives_direct_check(board: &Board, m: moves::Move) -> bool {
    let us = board.side_to_move;
    let k = board.king_sq[us.flip() as usize];
    let (from, to) = (moves::from_sq(m), moves::to_sq(m));
    let pt = if moves::is_promotion(m) { moves::promotion_piece(m) } else { board.piece_type_on_unchecked(from) };
    let attacks = match pt {
        PieceType::Pawn => pawn_attacks(us, to),
        PieceType::King => 0,
        _ => piece_attacks(pt, to, board.occupancy[2] ^ (1 << from)),
    };
    attacks >> k & 1 != 0
}

/// Squares from which each piece type would attack the enemy king. Answers
/// `gives_direct_check` for many moves of one position.
pub struct CheckSquares([Bitboard; 6]);

impl CheckSquares {
    #[inline(always)]
    pub fn new(board: &Board) -> Self {
        let them = board.side_to_move.flip();
        let k = board.king_sq[them as usize];
        let diagonal = get_bishop_attacks(k, board.occupancy[2]);
        let straight = get_rook_attacks(k, board.occupancy[2]);
        let mut s = [0; 6];
        s[PieceType::Pawn as usize] = pawn_attacks(them, k);
        s[PieceType::Knight as usize] = knight_attacks(k);
        s[PieceType::Bishop as usize] = diagonal;
        s[PieceType::Rook as usize] = straight;
        s[PieceType::Queen as usize] = diagonal | straight;
        CheckSquares(s)
    }

    #[inline(always)]
    pub fn given_by(&self, board: &Board, m: moves::Move) -> bool {
        if moves::is_promotion(m) {
            return gives_direct_check(board, m); // the pawn may uncover the line
        }
        self.0[board.piece_type_on_unchecked(moves::from_sq(m)) as usize] >> moves::to_sq(m) & 1 != 0
    }
}

// --- Initialization Helpers ---

// NOTE: We take *mut pointers to avoid creating references to static muts
unsafe fn init_magics(
    table_ptr: *mut Magic,
    attack_buf_ptr: *mut Vec<Bitboard>,
    magics: &[u64; 64],
    mask_fn: fn(Square) -> Bitboard,
    attack_fn: fn(Square, Bitboard) -> Bitboard,
) {
    // Launder pointer to reference locally for ease of use
    let attack_buf = unsafe {
      &mut *attack_buf_ptr
    };
    let table_base = table_ptr;

    if attack_buf.capacity() == 0 { attack_buf.reserve(100_000); }

    for sq in 0..64 {
        let mask = mask_fn(sq as Square);
        let bits = mask.count_ones();
        let size = 1 << bits;
        let shift = 64 - bits;
        
        let start_idx = attack_buf.len();
        
        for _ in 0..size { attack_buf.push(0); }
        
        for i in 0..size {
            let occ = occupancy_from_index(i, mask);
            let att = attack_fn(sq as Square, occ);
           let magic_idx = ((occ.wrapping_mul(magics[sq])).wrapping_shr(shift)) as usize;
            // Use pointer offset to write to buffer to avoid bounds checks
           unsafe {
             *attack_buf.as_mut_ptr().add(start_idx + magic_idx) = att;
           } 
        }

        // Write directly to pointer offset
        let entry = Magic {
            mask,
            magic: magics[sq],
            attacks_idx: start_idx,
            shift,
        };
        unsafe {
          *table_base.add(sq) = entry;
        }
    }
}

// --- Mask & Slow Attack Generators ---

fn occupancy_from_index(index: usize, mut mask: Bitboard) -> Bitboard {
  let mut occupancy = 0;
  for i in 0..mask.count_ones() {
    let square = mask.trailing_zeros();
    mask &= !(1 << square);
    if (index & (1 << i)) != 0 {
      occupancy |= 1 << square;
    }
  }
  occupancy
}

fn bishop_mask(sq: Square) -> Bitboard {
    let mut result = 0;
    let r = (sq / 8) as i8;
    let f = (sq % 8) as i8;
    for (dr, df) in &[(-1, -1), (-1, 1), (1, -1), (1, 1)] {
        let mut nr = r + dr;
        let mut nf = f + df;
        while nr > 0 && nr < 7 && nf > 0 && nf < 7 {
            result |= 1 << (nr * 8 + nf);
            nr += dr;
            nf += df;
        }
    }
    result
}

fn rook_mask(sq: Square) -> Bitboard {
    let mut result = 0;
    let r = (sq / 8) as i8;
    let f = (sq % 8) as i8;
    for nr in (r + 1)..7 { result |= 1 << (nr * 8 + f); }
    for nr in 1..r { result |= 1 << (nr * 8 + f); }
    for nf in (f + 1)..7 { result |= 1 << (r * 8 + nf); }
    for nf in 1..f { result |= 1 << (r * 8 + nf); }
    result
}

fn bishop_attacks_slow(sq: Square, occupancy: Bitboard) -> Bitboard {
    let mut attacks = 0;
    let r = (sq / 8) as i8;
    let f = (sq % 8) as i8;
    for (dr, df) in &[(-1, -1), (-1, 1), (1, -1), (1, 1)] {
        let mut nr = r + dr;
        let mut nf = f + df;
        while nr >= 0 && nr < 8 && nf >= 0 && nf < 8 {
            let bit = 1 << (nr * 8 + nf);
            attacks |= bit;
            if (occupancy & bit) != 0 { break; }
            nr += dr;
            nf += df;
        }
    }
    attacks
}

fn rook_attacks_slow(sq: Square, occupancy: Bitboard) -> Bitboard {
    let mut attacks = 0;
    let r = (sq / 8) as i8;
    let f = (sq % 8) as i8;
    for (dr, df) in &[(1, 0), (-1, 0), (0, 1), (0, -1)] {
        let mut nr = r + dr;
        let mut nf = f + df;
        while nr >= 0 && nr < 8 && nf >= 0 && nf < 8 {
            let bit = 1 << (nr * 8 + nf);
            attacks |= bit;
            if (occupancy & bit) != 0 { break; }
            nr += dr;
            nf += df;
        }
    }
    attacks
}

// --- Precomputed Tables ---

const fn precompute_pawn_attacks() -> [[Bitboard; 64]; 2] {
  let mut attacks = [[0; 64]; 2];
  let mut sq = 0;
  while sq < 64 {
    let mut bb = 0;
    if (sq / 8) < 7 {
      if (sq % 8) > 0 { bb |= 1 << (sq + 7); }
      if (sq % 8) < 7 { bb |= 1 << (sq + 9); }
    }
    attacks[Color::White as usize][sq] = bb;
    bb = 0;
    if (sq / 8) > 0 {
      if (sq % 8) > 0 { bb |= 1 << (sq - 9); }
      if (sq % 8) < 7 { bb |= 1 << (sq - 7); }
    }
    attacks[Color::Black as usize][sq] = bb;
    sq += 1;
  }
  attacks
}

const fn precompute_knight_attacks() -> [Bitboard; 64] {
  let mut attacks = [0; 64];
  let mut sq = 0;
  while sq < 64 {
    let mut bb = 0;
    let r = sq / 8;
    let f = sq % 8;
    if r < 6 && f < 7 { bb |= 1 << (sq + 17); }
    if r < 6 && f > 0 { bb |= 1 << (sq + 15); }
    if r < 7 && f < 6 { bb |= 1 << (sq + 10); }
    if r < 7 && f > 1 { bb |= 1 << (sq + 6); }
    if r > 1 && f < 7 { bb |= 1 << (sq - 15); }
    if r > 1 && f > 0 { bb |= 1 << (sq - 17); }
    if r > 0 && f < 6 { bb |= 1 << (sq - 6); }
    if r > 0 && f > 1 { bb |= 1 << (sq - 10); }
    attacks[sq] = bb;
    sq += 1;
  }
  attacks
}

const fn precompute_king_attacks() -> [Bitboard; 64] {
  let mut attacks = [0; 64];
  let mut sq = 0;
  while sq < 64 {
    let mut bb = 0;
    let r = sq / 8;
    let f = sq % 8;
    if r < 7 { bb |= 1 << (sq + 8); }
    if r > 0 { bb |= 1 << (sq - 8); }
    if f < 7 { bb |= 1 << (sq + 1); }
    if f > 0 { bb |= 1 << (sq - 1); }
    if r < 7 && f < 7 { bb |= 1 << (sq + 9); }
    if r < 7 && f > 0 { bb |= 1 << (sq + 7); }
    if r > 0 && f < 7 { bb |= 1 << (sq - 7); }
    if r > 0 && f > 0 { bb |= 1 << (sq - 9); }
    attacks[sq] = bb;
    sq += 1;
  }
  attacks
}


// BISHOP MAGIC NUMBERS
static BISHOP_MAGIC_NUMBERS: [u64; 64] = [
    0x40440080810102,
    0x4831011a0a001e,
    0x206800840080a050,
    0x4040080008200,
    0x8484011850200,
    0x13c300828004800,
    0x1000808818c12488,
    0x4200809148200408,
    0x82098088100,
    0x108002022c010200,
    0x882800c08880,
    0xaa4081008000,
    0x200841c20802000,
    0x20020104204001,
    0xc1000c01093050e1,
    0x600360342082440,
    0x1002090a080818,
    0x2180410021208,
    0x4108000102040054,
    0x1cc8000404208c02,
    0x4001211200008,
    0x2924084200920810,
    0x400a20404010815,
    0x380400200421808,
    0x1520082810100104,
    0x21380210901100,
    0x6080820010041090,
    0x480004021020,
    0x9000840022020202,
    0x4024460013010302,
    0x6204008200a208,
    0x618020010c0600,
    0x26086020c42000,
    0x888029000028400,
    0x840201000800d0,
    0x420600800010104,
    0x40010100004440,
    0x6810245200104104,
    0x1220081062801,
    0x30c61020000a081,
    0x8012c2082000c046,
    0x214240208000200,
    0x1202820082084040,
    0x202013020800,
    0x840080100410407,
    0x5200283000082,
    0x44810204000200,
    0x5810018091140281,
    0xc140402184050,
    0x8001118801084002,
    0x8003908080418,
    0x408000406088008c,
    0x410001002020118,
    0x14231622020088,
    0x1020d181020060,
    0x4220041340450100,
    0x4002008401411000,
    0x2080010101108200,
    0xac49000020841000,
    0x9040040113840401,
    0x5010c40128a00,
    0x11801220090100,
    0x10428300c0080,
    0xc028814408020021,
];

// ROOK MAGIC NUMBERS (CORRECTED)
static ROOK_MAGIC_NUMBERS: [u64; 64] = [
    0x4680002330804004,
    0x100106040008500,
    0x80200188100081,
    0x208010000e802800,
    0x22000a0120045008,
    0x6100040081002802,
    0x80020000801100,
    0x118008688000c100,
    0x40800a60814004,
    0x3000808040002000,
    0x91007041002000,
    0x2001000900201001,
    0xa001000500100800,
    0x11020008a200300c,
    0x401006600210004,
    0x8402000043042082,
    0x2004208002824002,
    0x1196808040002000,
    0x30008020008131,
    0x4900220042000810,
    0x1008010005001810,
    0x4400808002000401,
    0x802a010100040200,
    0x220004440081,
    0x1804410100218000,
    0x8400a00040045000,
    0x62001c040300800,
    0x1c01002100081000,
    0x80c008080080086,
    0x10060002002490c8,
    0x80d0080400020110,
    0x500800080004100,
    0x1408800443002302,
    0x21a0003000c00140,
    0x200088801000,
    0x9212100080800800,
    0xa002052001488,
    0x114810c00800200,
    0x400200a302000804,
    0x401028042000504,
    0x6084822040108000,
    0x460008040008030,
    0x8001001020050040,
    0x128005000818029,
    0x111000408010010,
    0x400100080401000e,
    0xb05000600090004,
    0x1060010448820004,
    0x4080118040002080,
    0x5000e001400140,
    0x9880100020028080,
    0x400100008048180,
    0x24900101c080100,
    0x8028040042008080,
    0x2021100288010400,
    0x8100144400930200,
    0x8800401025008009,
    0x50110200244086,
    0x400b02004400901,
    0x2600408100101,
    0x22000820055002,
    0x192001001044802,
    0x1089000400860001,
    0x4100089020c201,
];
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threats_match_is_square_attacked() {
        init();
        for fen in [
            crate::START_FEN,
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "4rrk1/pp1n3p/3q2pQ/2p1pb2/2PP4/2P3N1/P2B2PP/4RRK1 b - - 7 19",
        ] {
            let b = Board::from_fen(fen).unwrap();
            for c in [Color::White, Color::Black] {
                let t = threats(&b, c);
                for sq in 0..64 {
                    assert_eq!(t.all >> sq & 1 != 0, is_square_attacked(&b, sq, c), "{fen} {sq}");
                }
                assert!(t.pawn & !t.minor == 0 && t.minor & !t.rook == 0 && t.rook & !t.all == 0);
            }
        }
    }

    #[test]
    fn check_squares_match_direct_checks() {
        init();
        for fen in [
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1",
            "3r4/4P3/4k3/8/8/2B2N2/1Q6/K2R4 w - - 0 1",
        ] {
            let b = Board::from_fen(fen).unwrap();
            let c = CheckSquares::new(&b);
            let mut list = MoveList::new();
            generate_pseudo_legal_moves(&b, &mut list);
            for &m in list.iter() {
                assert_eq!(c.given_by(&b, m), gives_direct_check(&b, m), "{fen} {}", moves::format(m));
            }
        }
    }
}
