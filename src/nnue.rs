//! Runs the Stockfish 19 network (architecture "SFNNv16").
//!
//! Inputs, seen from each side with that side's king on files e-h (pieces) or
//! a-d (the rest):
//!  * pieces: which piece stands where, for each of 32 king squares;
//!  * threats: which piece attacks which other piece;
//!  * pawn pairs: every two pawns on the same or neighbouring files.
//!
//! Each side sums the weights of its active inputs in an accumulator, which then
//! feeds one of 8 small networks chosen by the number of pieces.
//!
//! Accumulators live on a stack that mirrors make/unmake. A move only pushes an
//! empty entry. When a node is evaluated, the board is compared with the nearest
//! evaluated ancestor and just the inputs that differ are updated, so nodes that
//! are never evaluated cost nothing.
use std::io;
use std::sync::OnceLock;

use crate::board::Board;
use crate::movegen;
use crate::types::{Bitboard, Color, Square};

pub const FILE_NAME: &str = "nn-1a298aa575a0.nnue";

const FILE_VERSION: u32 = 0x6A44_8AFA;
/// Accumulator width per side.
const WIDTH: usize = 1024;
const HALF: usize = WIDTH / 2;
/// Material part of the evaluation: one value per piece-count bucket.
const BUCKETS: usize = 8;
const KING_BUCKET_SIZE: usize = 11 * 64;
const PIECE_INPUTS: usize = 32 * KING_BUCKET_SIZE;
const THREAT_INPUTS: usize = 59808;
const PAIR_INPUTS: usize = 96 * 95 / 2;
/// Threats and pawn pairs share one table, pairs last.
const RELATION_INPUTS: usize = THREAT_INPUTS + PAIR_INPUTS;
const L2: usize = 32;
const L3: usize = 32;
const OUTPUT_SCALE: i32 = 16;

const PAWN: usize = 0;
const KNIGHT: usize = 1;
const BISHOP: usize = 2;
const ROOK: usize = 3;
const QUEEN: usize = 4;
const KING: usize = 5;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Aligned<T>(T);

/// Dense weights are stored per group of 4 inputs: `[input / 4][output * 4 + input % 4]`,
/// which lets inference skip input groups that are entirely zero.
#[repr(C, align(64))]
struct Layers {
    l1_weights: [[i8; L2 * 4]; WIDTH / 4],
    l2_weights: [[i8; L3 * 4]; L2 * 2 / 4],
    l3_weights: [i8; L2 * 2 + L3 * 2],
    l1_biases: [i32; L2],
    l2_biases: [i32; L3],
    l3_bias: i32,
}

#[repr(C, align(64))]
pub struct Network {
    biases: [i16; WIDTH],
    piece_weights: [[i16; WIDTH]; PIECE_INPUTS],
    relation_weights: [[u8; WIDTH]; RELATION_INPUTS],
    piece_psqt: [[i32; BUCKETS]; PIECE_INPUTS],
    relation_psqt: [[i32; BUCKETS]; RELATION_INPUTS],
    layers: [Layers; BUCKETS],
    threats: ThreatIndex,
}

pub static NETWORK: OnceLock<Box<Network>> = OnceLock::new();

#[inline(always)]
fn network() -> &'static Network {
    NETWORK.get().expect("NNUE network not loaded")
}

#[inline(always)]
pub fn is_enabled() -> bool {
    NETWORK.get().is_some()
}

// ---------------------------------------------------------------- loading

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n).ok_or(io::ErrorKind::UnexpectedEof)?;
        self.0 = tail;
        Ok(head)
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn i32s(&mut self, out: &mut [i32]) -> io::Result<()> {
        for v in out {
            *v = self.u32()? as i32;
        }
        Ok(())
    }

    /// A block of signed LEB128 numbers: 7 bits per byte, lowest first.
    fn leb128(&mut self, count: usize, mut store: impl FnMut(usize, i32)) -> io::Result<()> {
        if self.take(17)? != b"COMPRESSED_LEB128" {
            return Err(bad("damaged NNUE file"));
        }
        let len = self.u32()? as usize;
        let mut bytes = self.take(len)?.iter();
        for i in 0..count {
            let mut byte = *bytes.next().ok_or(io::ErrorKind::UnexpectedEof)?;
            // Most numbers take one byte, of which bit 6 is the sign.
            let mut value = ((byte as i8) << 1 >> 1) as i32;
            let mut shift = 7;
            if byte & 0x80 != 0 {
                value = (byte & 0x7F) as i32;
                while byte & 0x80 != 0 {
                    byte = *bytes.next().ok_or(io::ErrorKind::UnexpectedEof)?;
                    if shift > 28 {
                        return Err(bad("damaged NNUE file"));
                    }
                    // Only the last byte holds the sign, so drop what the one
                    // before it filled in above its seven bits.
                    let low = value & ((1 << shift) - 1);
                    value = (((byte as i8) << 1 >> 1) as i32) << shift | low;
                    shift += 7;
                }
            }
            store(i, value);
        }
        if bytes.next().is_some() { Err(bad("damaged NNUE file")) } else { Ok(()) }
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Accumulator columns are stored in the order in which AVX2 packing of 16-bit
/// values into bytes gives the original order back: of every four blocks of 8
/// values the middle two are swapped. Applying this twice changes nothing.
#[inline(always)]
const fn column(i: usize) -> usize {
    match i / 8 % 4 {
        1 => i + 8,
        2 => i - 8,
        _ => i,
    }
}

/// Where a relation weight for accumulator column `c` is stored in its row. Bytes
/// 2i and 2i + 1 of every 32 belong to columns i and 16 + i, and even bytes have
/// their top bit flipped. A 16-bit word of a row is then `256 * odd + even + 128`,
/// and sums of whole words can be taken apart again; see `update_avx2`.
#[inline(always)]
const fn relation_byte(c: usize) -> usize {
    c / 32 * 32 + c % 16 * 2 + c % 32 / 16
}

const EVEN_FLIP: u8 = 0x80;

impl Network {
    pub fn load(path: &str) -> io::Result<Box<Self>> {
        let file = std::fs::read(path)?;
        let mut r = Reader(&file);
        if r.u32()? != FILE_VERSION {
            return Err(bad("unsupported NNUE file version"));
        }
        let _hash = r.u32()?;
        let description = r.u32()? as usize;
        r.take(description)?;

        // SAFETY: every field is a plain integer array, for which zero is valid.
        let mut net: Box<Network> = unsafe { Box::new_zeroed().assume_init() };
        use_huge_pages(&mut *net);
        net.threats = ThreatIndex::new();

        let _hash = r.u32()?;
        r.leb128(WIDTH, |i, v| net.biases[column(i)] = v as i16)?;
        let places: Vec<(usize, u8)> = (0..WIDTH)
            .map(|i| relation_byte(column(i)))
            .map(|at| (at, if at % 2 == 0 { EVEN_FLIP } else { 0 }))
            .collect();
        for part in [0..THREAT_INPUTS, THREAT_INPUTS..RELATION_INPUTS] {
            for row in &mut net.relation_weights[part.clone()] {
                for (&b, &(at, flip)) in r.take(WIDTH)?.iter().zip(&places) {
                    row[at] = b ^ flip;
                }
            }
            let psqt = &mut net.relation_psqt[part];
            r.leb128(psqt.len() * BUCKETS, |i, v| psqt[i / BUCKETS][i % BUCKETS] = v)?;
        }
        r.leb128(PIECE_INPUTS * WIDTH, |i, v| net.piece_weights[i / WIDTH][column(i % WIDTH)] = v as i16)?;
        r.leb128(PIECE_INPUTS * BUCKETS, |i, v| net.piece_psqt[i / BUCKETS][i % BUCKETS] = v)?;

        for l in &mut net.layers {
            let _hash = r.u32()?;
            r.i32s(&mut l.l1_biases)?;
            read_dense(&mut r, &mut l.l1_weights)?;
            r.i32s(&mut l.l2_biases)?;
            read_dense(&mut r, &mut l.l2_weights)?;
            r.i32s(std::slice::from_mut(&mut l.l3_bias))?;
            for (w, &b) in l.l3_weights.iter_mut().zip(r.take(L2 * 2 + L3 * 2)?) {
                *w = b as i8;
            }
        }
        if !r.0.is_empty() {
            return Err(bad("trailing data: not a network of the expected size"));
        }
        Ok(net)
    }
}

fn read_dense(r: &mut Reader, weights: &mut [[i8; 128]]) -> io::Result<()> {
    let inputs = weights.len() * 4;
    for out in 0..32 {
        for (i, &b) in r.take(inputs)?.iter().enumerate() {
            weights[i / 4][out * 4 + i % 4] = b as i8;
        }
    }
    Ok(())
}

/// The weights are read all over the place; bigger memory pages save lookups.
fn use_huge_pages(net: &mut Network) {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
        }
        const MADV_HUGEPAGE: i32 = 14;
        let start = (net as *mut Network as usize).next_multiple_of(4096);
        let end = net as *mut Network as usize + size_of::<Network>();
        // SAFETY: only a hint about memory that we own; failure is harmless.
        unsafe { madvise(start as *mut u8, (end - start) & !4095, MADV_HUGEPAGE) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = net;
}

// ---------------------------------------------------------------- inputs

/// Pieces are encoded as `color * 6 + type`, like `Board::piece_on`.
#[inline(always)]
fn seen_by(side: usize, piece: u8) -> usize {
    const SEEN: [[u8; 16]; 2] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0, 0, 0, 0],
        [6, 7, 8, 9, 10, 11, 0, 1, 2, 3, 4, 5, 0, 0, 0, 0],
    ];
    SEEN[side][(piece & 15) as usize] as usize
}

/// XOR mask that turns squares to `side`'s view, with its king on files a-d.
#[inline(always)]
fn orientation(side: usize, king: Square) -> u8 {
    (side as u8 * 56) ^ if king & 4 != 0 { 7 } else { 0 }
}

#[inline(always)]
fn piece_index(side: usize, king: Square, sq: Square, piece: u8) -> usize {
    // This input set wants the king on files e-h instead.
    let flip = orientation(side, king) ^ 7;
    let k = (king ^ flip) as usize;
    let bucket = (7 - k / 8) * 4 + (7 - k % 8);
    // Ours and theirs alternate, except that all kings share one kind.
    const KIND: [u8; 16] = [0, 2, 4, 6, 8, 10, 1, 3, 5, 7, 9, 10, 0, 0, 0, 0];
    let kind = KIND[seen_by(side, piece)] as usize;
    bucket * KING_BUCKET_SIZE + kind * 64 + (sq ^ flip) as usize
}

#[inline(always)]
fn pair_index(side: usize, orient: u8, a: (Square, usize), b: (Square, usize)) -> usize {
    let id = |(sq, color): (Square, usize)| (color ^ side) * 48 + (sq ^ orient) as usize - 8;
    let (a, b) = (id(a), id(b));
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    THREAT_INPUTS + hi * (hi - 1) / 2 + lo
}

/// Squares where a pawn forms a pair with a pawn on `sq`.
#[inline(always)]
fn pair_squares(sq: Square) -> Bitboard {
    const FILE_A: u64 = 0x0101_0101_0101_0101;
    const PAWN_RANKS: u64 = 0x00FF_FFFF_FFFF_FF00;
    let file = FILE_A << (sq & 7);
    let sides = (file & !FILE_A) >> 1 | (file & !(FILE_A << 7)) << 1;
    (file | sides) & PAWN_RANKS & !(1 << sq)
}

const EXCLUDED: u32 = 1 << 20;

/// Numbering of the threat inputs: by attacker, attacked piece, the attacker's
/// square, and finally the attacked square among those it reaches on an empty board.
struct ThreatIndex {
    /// `[attacker][attacked][from < to]`
    base: [[[u32; 2]; 12]; 12],
    from: [[u32; 64]; 12],
    reach: [[Bitboard; 64]; 12],
}

impl ThreatIndex {
    fn new() -> Self {
        // Rank of each target type for each attacker, -1 if there is no such input.
        const TARGETS: [[i32; 6]; 6] = [
            [-1, 0, -1, 1, -1, -1],
            [0, 1, 2, 3, 4, -1],
            [0, 1, 2, 3, -1, -1],
            [0, 1, 2, 3, -1, -1],
            [0, 1, 2, 3, 4, -1],
            [-1; 6],
        ];
        let mut t = ThreatIndex { base: [[[EXCLUDED; 2]; 12]; 12], from: [[0; 64]; 12], reach: [[0; 64]; 12] };
        let mut total = 0;
        for attacker in 0..12 {
            let pt = attacker % 6;
            let mut moves = 0;
            for sq in 0..64u8 {
                let reach = match pt {
                    PAWN if !(8..56).contains(&sq) => 0,
                    _ => attacks(attacker as u8, sq, 0),
                };
                t.reach[attacker][sq as usize] = reach;
                t.from[attacker][sq as usize] = moves;
                moves += reach.count_ones();
            }
            let kinds = TARGETS[pt].iter().filter(|&&k| k >= 0).count() as u32;
            for attacked in 0..12 {
                let kind = TARGETS[pt][attacked % 6];
                if kind < 0 {
                    continue;
                }
                let base = total + ((attacked / 6) as u32 * kinds + kind as u32) * moves;
                // Two pieces of one type attack each other: that is counted once.
                let mutual = pt == attacked % 6;
                t.base[attacker][attacked] = [base, if mutual { EXCLUDED } else { base }];
            }
            total += 2 * kinds * moves;
        }
        assert_eq!(total as usize, THREAT_INPUTS);
        t
    }

    #[inline(always)]
    fn index(&self, side: usize, orient: u8, e: &Threat) -> usize {
        let attacker = seen_by(side, e.attacker);
        let attacked = seen_by(side, e.attacked);
        let (from, to) = ((e.from ^ orient) as usize, (e.to ^ orient) as usize);
        let reach = self.reach[attacker][from];
        (self.base[attacker][attacked][(from < to) as usize]
            + self.from[attacker][from]
            + (reach & ((1 << to) - 1)).count_ones()) as usize
    }
}

#[inline(always)]
fn attacks(piece: u8, sq: Square, occupied: Bitboard) -> Bitboard {
    match (piece % 6) as usize {
        PAWN => movegen::pawn_attacks(if piece < 6 { Color::White } else { Color::Black }, sq),
        KNIGHT => movegen::knight_attacks(sq),
        BISHOP => movegen::get_bishop_attacks(sq, occupied),
        ROOK => movegen::get_rook_attacks(sq, occupied),
        QUEEN => movegen::get_bishop_attacks(sq, occupied) | movegen::get_rook_attacks(sq, occupied),
        _ => movegen::king_attacks(sq),
    }
}

/// One piece attacking another.
#[derive(Clone, Copy)]
struct Threat {
    attacker: u8,
    from: Square,
    attacked: u8,
    to: Square,
}

type Pieces = [[Bitboard; 2]; 6];

/// What the inputs depend on, kept with every accumulator.
#[derive(Clone)]
struct Position {
    pieces: Pieces,
    piece_on: [u8; 64],
    kings: [Square; 2],
}

impl Position {
    /// Copies field by field, straight to its place.
    #[inline(always)]
    fn set(&mut self, pieces: &Pieces, piece_on: &[u8; 64], kings: &[Square; 2]) {
        self.pieces = *pieces;
        self.piece_on = *piece_on;
        self.kings = *kings;
    }

    #[inline(always)]
    fn both(&self, pt: usize) -> Bitboard {
        self.pieces[pt][0] | self.pieces[pt][1]
    }

    #[inline(always)]
    fn occupied(&self) -> Bitboard {
        (0..6).fold(0, |all, pt| all | self.both(pt))
    }

    /// Pieces that count when attacked, for attackers of each type.
    #[inline(always)]
    fn targets(&self) -> [Bitboard; 6] {
        let knights_rooks = self.both(KNIGHT) | self.both(ROOK);
        let no_queens = knights_rooks | self.both(PAWN) | self.both(BISHOP);
        let all = no_queens | self.both(QUEEN);
        [knights_rooks, all, no_queens, no_queens, all, 0]
    }
}

struct Bits(Bitboard);

impl Iterator for Bits {
    type Item = Square;
    #[inline(always)]
    fn next(&mut self) -> Option<Square> {
        if self.0 == 0 {
            return None;
        }
        let sq = self.0.trailing_zeros() as Square;
        self.0 &= self.0 - 1;
        Some(sq)
    }
}

/// A list that is never cleared to zero. Pushing is unchecked: even on a board full
/// of pieces, 64 squares give at most 512 threats and 48 pawns at most 408 pairs.
#[derive(Clone)]
struct List<T, const N: usize> {
    len: usize,
    items: [T; N],
}

impl<T: Copy, const N: usize> List<T, N> {
    const fn new(fill: T) -> Self {
        List { len: 0, items: [fill; N] }
    }
    #[inline(always)]
    fn push(&mut self, item: T) {
        self.push_if(true, item);
    }
    /// Without a branch, as `keep` is hard to predict.
    #[inline(always)]
    fn push_if(&mut self, keep: bool, item: T) {
        debug_assert!(self.len < N);
        // SAFETY: see above, no list gets near its capacity.
        unsafe { *self.items.get_unchecked_mut(self.len) = item };
        self.len += keep as usize;
    }
    #[inline(always)]
    fn as_slice(&self) -> &[T] {
        // SAFETY: as above.
        unsafe { self.items.get_unchecked(..self.len) }
    }
}

type Threats = List<Threat, 1024>;
/// Removed inputs in `[0]`, added ones in `[1]`.
type Changes<const N: usize> = [List<u16, N>; 2];

const NO_THREAT: Threat = Threat { attacker: 0, from: 0, attacked: 0, to: 0 };

/// Working memory for one update.
#[derive(Clone)]
struct Scratch {
    /// Gone and new threats.
    threats: [Threats; 2],
    /// Every threat on the board, for starting from scratch.
    all_threats: Threats,
    /// Per side.
    relations: [Changes<1024>; 2],
    pieces: [Changes<64>; 2],
    /// For bringing the cache up to date.
    cached: Changes<64>,
}

fn list_threats(pos: &Position, out: &mut Threats) {
    let occupied = pos.occupied();
    let targets = pos.targets();
    for pt in PAWN..KING {
        for color in 0..2 {
            for from in Bits(pos.pieces[pt][color]) {
                push_threats(pos, from, attacks((color * 6 + pt) as u8, from, occupied) & targets[pt], out);
            }
        }
    }
}

#[inline(always)]
fn push_threats(pos: &Position, from: Square, to: Bitboard, out: &mut Threats) {
    let attacker = pos.piece_on[from as usize];
    for to in Bits(to) {
        out.push(Threat { attacker, from, attacked: pos.piece_on[to as usize], to });
    }
}

/// Lists the threats that exist only in `old` and only in `new`. `changed` are the
/// squares whose contents differ.
fn changed_threats(old: &Position, new: &Position, changed: Bitboard, out: &mut [Threats; 2]) {
    let occupied = [old.occupied(), new.occupied()];
    let targets = [old.targets(), new.targets()];

    // Threats by unchanged pawns and knights differ only on the changed squares.
    let still = !changed;
    for sq in Bits(changed) {
        for (i, pos) in [old, new].into_iter().enumerate() {
            let seen = |pt: usize| (targets[i][pt] >> sq & 1).wrapping_neg();
            let mut from = movegen::knight_attacks(sq) & new.both(KNIGHT) & seen(KNIGHT);
            from |= movegen::pawn_attacks(Color::Black, sq) & new.pieces[PAWN][0] & seen(PAWN);
            from |= movegen::pawn_attacks(Color::White, sq) & new.pieces[PAWN][1] & seen(PAWN);
            for from in Bits(from & still) {
                let attacker = new.piece_on[from as usize];
                out[i].push(Threat { attacker, from, attacked: pos.piece_on[sq as usize], to: sq });
            }
        }
    }

    // Unchanged sliders can also look further, or less far, than before. That
    // takes a changed square in sight.
    let (mut diagonal, mut straight) = (0, 0);
    for sq in Bits(changed) {
        for occ in occupied {
            diagonal |= movegen::get_bishop_attacks(sq, occ);
            straight |= movegen::get_rook_attacks(sq, occ);
        }
    }
    let mut compare = |from: Square, reach: [Bitboard; 2], pt: usize| {
        let (before, after) = (reach[0] & targets[0][pt], reach[1] & targets[1][pt]);
        let same = before & after & still;
        push_threats(old, from, before ^ same, &mut out[0]);
        push_threats(new, from, after ^ same, &mut out[1]);
    };
    for from in Bits(diagonal & new.both(BISHOP) & still) {
        compare(from, occupied.map(|occ| movegen::get_bishop_attacks(from, occ)), BISHOP);
    }
    for from in Bits(straight & new.both(ROOK) & still) {
        compare(from, occupied.map(|occ| movegen::get_rook_attacks(from, occ)), ROOK);
    }
    for from in Bits((diagonal | straight) & new.both(QUEEN) & still) {
        compare(from, occupied.map(|occ| attacks(QUEEN as u8, from, occ)), QUEEN);
    }

    // Changed squares: everything the old piece did is gone, all of the new one is new.
    for (i, pos) in [old, new].into_iter().enumerate() {
        for from in Bits(changed & occupied[i]) {
            let piece = pos.piece_on[from as usize];
            let to = attacks(piece, from, occupied[i]) & targets[i][(piece % 6) as usize];
            push_threats(pos, from, to, &mut out[i]);
        }
    }
}

/// Pairs in which at least one pawn is in `subject`.
fn push_pairs(side: usize, orient: u8, pawns: &[Bitboard; 2], subject: Bitboard, out: &mut List<u16, 1024>) {
    let mut partners = pawns[0] | pawns[1];
    for a in Bits(subject) {
        partners &= !(1 << a);
        let color = |sq: Square| (pawns[1] >> sq & 1) as usize;
        for b in Bits(partners & pair_squares(a)) {
            out.push(pair_index(side, orient, (a, color(a)), (b, color(b))) as u16);
        }
    }
}

// ---------------------------------------------------------------- accumulators

#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Accumulator {
    values: [i16; WIDTH],
    psqt: [i32; BUCKETS],
}

impl Accumulator {
    const ZERO: Self = Accumulator { values: [0; WIDTH], psqt: [0; BUCKETS] };
}

#[derive(Clone)]
struct Entry {
    acc: [Accumulator; 2],
    pos: Position,
    computed: bool,
}

impl Entry {
    fn new() -> Self {
        Entry {
            acc: [Accumulator::ZERO; 2],
            pos: Position { pieces: [[0; 2]; 6], piece_on: [0; 64], kings: [0; 2] },
            computed: false,
        }
    }
}

/// Accumulator of the piece inputs alone, as last seen with the king on one square.
#[derive(Clone)]
struct CacheEntry {
    acc: Accumulator,
    pieces: Pieces,
    valid: bool,
}

#[derive(Clone)]
pub struct NnueState {
    stack: Vec<Entry>,
    top: usize,
    cache: Vec<CacheEntry>, // [side * 64 + king square]
    scratch: Box<Scratch>,
}

impl Default for NnueState {
    fn default() -> Self {
        Self::new()
    }
}

impl NnueState {
    pub fn new() -> Self {
        NnueState {
            stack: vec![Entry::new()],
            top: 0,
            cache: Vec::new(),
            scratch: Box::new(Scratch {
                threats: [List::new(NO_THREAT), List::new(NO_THREAT)],
                all_threats: List::new(NO_THREAT),
                relations: [[const { List::new(0) }; 2], [const { List::new(0) }; 2]],
                pieces: [[const { List::new(0) }; 2], [const { List::new(0) }; 2]],
                cached: [const { List::new(0) }; 2],
            }),
        }
    }

    /// Forget all history; the current position will be refreshed on demand.
    pub fn reset(&mut self) {
        self.top = 0;
        self.stack[0].computed = false;
    }

    #[inline(always)]
    pub fn push(&mut self, pieces: &[[Bitboard; 2]; 6], piece_on: &[u8; 64], kings: &[Square; 2]) {
        self.top += 1;
        if self.top == self.stack.len() {
            self.stack.push(Entry::new());
        }
        let e = &mut self.stack[self.top];
        e.pos.set(pieces, piece_on, kings);
        e.computed = false;
    }

    #[inline(always)]
    pub fn pop(&mut self) {
        // Moves made before the last reset() can not be popped back to; the base
        // entry is simply recomputed from the board in that case.
        if self.top == 0 {
            self.stack[0].computed = false;
        } else {
            self.top -= 1;
        }
    }

    /// Computes the accumulators of the current position, and those of the moves
    /// leading to it, which its siblings will start from.
    fn compute(&mut self) {
        let top = self.top;
        match (0..top).rev().find(|&i| self.stack[i].computed) {
            None => self.compute_from(None, top),
            Some(base) => (base..top).for_each(|i| self.compute_from(Some(i), i + 1)),
        }
    }

    /// Computes entry `top` from entry `base`, or from scratch.
    fn compute_from(&mut self, base: Option<usize>, top: usize) {
        let net = network();
        let NnueState { stack, cache, scratch, .. } = self;
        let Scratch { threats, all_threats, relations, pieces, cached } = &mut **scratch;
        let (older, rest) = stack.split_at_mut(top);
        let Entry { acc, pos, computed } = &mut rest[0];
        let pos = &*pos;
        let base = base.map(|i| &older[i]);

        // A side can go on from `base` unless its king changed wings since.
        let orient = [0, 1].map(|side| orientation(side, pos.kings[side]));
        let from = [0, 1].map(|side| base.filter(|b| orientation(side, b.pos.kings[side]) == orient[side]));
        let mut changed = 0;
        if let Some(old) = base.map(|b| &b.pos) {
            for pt in 0..6 {
                for color in 0..2 {
                    changed |= old.pieces[pt][color] ^ pos.pieces[pt][color];
                }
            }
            for l in threats.iter_mut() {
                l.len = 0;
            }
            changed_threats(old, pos, changed, threats);
        }

        // First list all changes, so that the weights can be on their way.
        for side in 0..2 {
            let (orient, relations) = (orient[side], &mut relations[side]);
            for l in relations.iter_mut() {
                l.len = 0;
            }
            let Some(Entry { pos: old, .. }) = from[side] else {
                if side == 0 || from[0].is_some() {
                    all_threats.len = 0;
                    list_threats(pos, all_threats);
                }
                push_threat_indices(net, side, orient, all_threats.as_slice(), &mut relations[1]);
                push_pairs(side, orient, &pos.pieces[PAWN], pos.both(PAWN), &mut relations[1]);
                continue;
            };
            let king = pos.kings[side];
            for (i, (p, other)) in [(old, pos), (pos, old)].into_iter().enumerate() {
                pieces[side][i].len = 0;
                if old.kings[side] == king {
                    for sq in Bits(changed & p.occupied()) {
                        pieces[side][i].push(piece_index(side, king, sq, p.piece_on[sq as usize]) as u16);
                    }
                }
                push_threat_indices(net, side, orient, threats[i].as_slice(), &mut relations[i]);
                let pawns = &p.pieces[PAWN];
                let moved = pawns[0] & !other.pieces[PAWN][0] | pawns[1] & !other.pieces[PAWN][1];
                push_pairs(side, orient, pawns, moved, &mut relations[i]);
            }
        }

        for side in 0..2 {
            let king = pos.kings[side];
            let acc = &mut acc[side];
            let relations = [relations[side][0].as_slice(), relations[side][1].as_slice()];
            match from[side] {
                Some(old) if old.pos.kings[side] == king => {
                    let pieces = [pieces[side][0].as_slice(), pieces[side][1].as_slice()];
                    // SAFETY: valid and distinct.
                    unsafe { update(&old.acc[side], acc, pieces, relations) };
                }
                old => {
                    // All piece inputs depend on the king's square: exchange that part.
                    *acc = *bring_up(cache, cached, side, king, pos);
                    if let Some(old) = old {
                        combine(acc, &old.acc[side], i16::wrapping_add, i32::wrapping_add);
                        let gone = bring_up(cache, cached, side, old.pos.kings[side], &old.pos);
                        combine(acc, gone, i16::wrapping_sub, i32::wrapping_sub);
                    }
                    let acc: *mut Accumulator = acc;
                    // SAFETY: source and target may be the same accumulator.
                    unsafe { update(acc, acc, [&[], &[]], relations) };
                }
            }
        }
        *computed = true;
    }
}

/// Updates the cached piece accumulator for this king square to `pos`.
fn bring_up<'a>(
    cache: &'a mut Vec<CacheEntry>,
    [sub, add]: &mut Changes<64>,
    side: usize,
    king: Square,
    pos: &Position,
) -> &'a Accumulator {
    if cache.is_empty() {
        let empty = CacheEntry { acc: Accumulator::ZERO, pieces: [[0; 2]; 6], valid: false };
        *cache = vec![empty; 128];
    }
    let c = &mut cache[side * 64 + king as usize];
    if !c.valid {
        c.acc.values = network().biases;
        c.valid = true;
    }
    (sub.len, add.len) = (0, 0);
    for piece in 0..12u8 {
        let (pt, color) = ((piece % 6) as usize, (piece / 6) as usize);
        let (old, new) = (c.pieces[pt][color], pos.pieces[pt][color]);
        for sq in Bits(old & !new) {
            sub.push(piece_index(side, king, sq, piece) as u16);
        }
        for sq in Bits(new & !old) {
            add.push(piece_index(side, king, sq, piece) as u16);
        }
    }
    c.pieces = pos.pieces;
    let acc: *mut Accumulator = &mut c.acc;
    // SAFETY: source and target may be the same accumulator.
    unsafe { update(acc, acc, [sub.as_slice(), add.as_slice()], [&[], &[]]) };
    &c.acc
}

#[inline(always)]
fn push_threat_indices(net: &Network, side: usize, orient: u8, threats: &[Threat], out: &mut List<u16, 1024>) {
    for t in threats {
        let i = net.threats.index(side, orient, t);
        let counts = i < THREAT_INPUTS;
        prefetch(&net.relation_weights[if counts { i } else { 0 }]);
        out.push_if(counts, i as u16);
    }
}

/// Fetches the start of a weight row; the CPU then follows along by itself.
#[inline(always)]
fn prefetch(row: &[u8; WIDTH]) {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        _mm_prefetch::<_MM_HINT_T0>(row.as_ptr().cast());
        _mm_prefetch::<_MM_HINT_T0>(row.as_ptr().add(64).cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = row;
}

fn combine(acc: &mut Accumulator, other: &Accumulator, f: fn(i16, i16) -> i16, g: fn(i32, i32) -> i32) {
    for (a, b) in acc.values.iter_mut().zip(&other.values) {
        *a = f(*a, *b);
    }
    for (a, b) in acc.psqt.iter_mut().zip(&other.psqt) {
        *a = g(*a, *b);
    }
}

/// Writes `src` with some inputs removed (`[0]`) and added (`[1]`) to `dst`.
///
/// # Safety
/// Both pointers must be valid; they may be equal but not partly overlap.
#[inline]
unsafe fn update(src: *const Accumulator, dst: *mut Accumulator, pieces: [&[u16]; 2], relations: [&[u16]; 2]) {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            return update_avx2(src, dst, pieces, relations);
        }
        update_scalar(src, dst, pieces, relations)
    }
}

unsafe fn update_scalar(src: *const Accumulator, dst: *mut Accumulator, pieces: [&[u16]; 2], relations: [&[u16]; 2]) {
    let net = network();
    let mut acc = unsafe { *src };
    for (list, sign) in pieces.into_iter().zip([-1i32, 1]) {
        for &i in list {
            let (row, psqt) = (&net.piece_weights[i as usize], &net.piece_psqt[i as usize]);
            for (a, &w) in acc.values.iter_mut().zip(row) {
                *a = a.wrapping_add(w.wrapping_mul(sign as i16));
            }
            for (a, &w) in acc.psqt.iter_mut().zip(psqt) {
                *a += w * sign;
            }
        }
    }
    for (list, sign) in relations.into_iter().zip([-1i32, 1]) {
        for &i in list {
            let (row, psqt) = (&net.relation_weights[i as usize], &net.relation_psqt[i as usize]);
            for (c, a) in acc.values.iter_mut().enumerate() {
                let at = relation_byte(c);
                let w = if at % 2 == 0 { row[at] ^ EVEN_FLIP } else { row[at] } as i8;
                *a = a.wrapping_add(w as i16 * sign as i16);
            }
            for (a, &w) in acc.psqt.iter_mut().zip(psqt) {
                *a += w * sign;
            }
        }
    }
    unsafe { *dst = acc };
}

/// Works through the accumulator in strips that fit in the CPU's registers, so
/// that each strip is loaded and stored only once.
///
/// Relation weights are bytes, and widening them one by one would keep a single
/// execution port busy while others idle. Instead, `lo` sums whole 16-bit words
/// and `hi` only their upper bytes; in the end `lo - 256 * hi` leaves the sum of
/// the lower bytes. All of it is exact modulo 2^16.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn update_avx2(src: *const Accumulator, dst: *mut Accumulator, pieces: [&[u16]; 2], relations: [&[u16]; 2]) {
    use std::arch::x86_64::*;
    /// Blocks of 32 columns per strip; each needs a `lo` and a `hi` register.
    const BLOCKS: usize = 4;
    let net = network();
    // Every even byte is stored 128 too high.
    let surplus = _mm256_set1_epi16((relations[1].len() as i16 - relations[0].len() as i16).wrapping_mul(128));
    unsafe {
        let (from, to) = ((*src).values.as_ptr(), (*dst).values.as_mut_ptr());
        for strip in (0..WIDTH).step_by(BLOCKS * 32) {
            let mut lo = [_mm256_setzero_si256(); BLOCKS];
            let mut hi = lo;
            for k in 0..BLOCKS {
                lo[k] = _mm256_load_si256(from.add(strip + 32 * k).cast());
                hi[k] = _mm256_load_si256(from.add(strip + 32 * k + 16).cast());
            }
            macro_rules! pieces {
                ($list:expr, $op:ident) => {
                    for &i in $list {
                        let row = net.piece_weights.get_unchecked(i as usize).as_ptr().add(strip);
                        for k in 0..BLOCKS {
                            lo[k] = $op(lo[k], _mm256_load_si256(row.add(32 * k).cast()));
                            hi[k] = $op(hi[k], _mm256_load_si256(row.add(32 * k + 16).cast()));
                        }
                    }
                };
            }
            macro_rules! relations {
                ($list:expr, $op:ident) => {
                    for &i in $list {
                        let row = net.relation_weights.get_unchecked(i as usize).as_ptr().add(strip);
                        for k in 0..BLOCKS {
                            let w = _mm256_load_si256(row.add(32 * k).cast());
                            lo[k] = $op(lo[k], w);
                            hi[k] = $op(hi[k], _mm256_srai_epi16::<8>(w));
                        }
                    }
                };
            }
            pieces!(pieces[0], _mm256_sub_epi16);
            pieces!(pieces[1], _mm256_add_epi16);
            for k in 0..BLOCKS {
                lo[k] = _mm256_add_epi16(lo[k], _mm256_slli_epi16::<8>(hi[k]));
            }
            relations!(relations[0], _mm256_sub_epi16);
            relations!(relations[1], _mm256_add_epi16);
            for k in 0..BLOCKS {
                let even = _mm256_sub_epi16(_mm256_sub_epi16(lo[k], _mm256_slli_epi16::<8>(hi[k])), surplus);
                _mm256_store_si256(to.add(strip + 32 * k).cast(), even);
                _mm256_store_si256(to.add(strip + 32 * k + 16).cast(), hi[k]);
            }
        }
        let mut sum = _mm256_load_si256((*src).psqt.as_ptr().cast());
        let load = |row: &[i32; BUCKETS]| _mm256_loadu_si256(row.as_ptr().cast());
        for &i in pieces[0] {
            sum = _mm256_sub_epi32(sum, load(net.piece_psqt.get_unchecked(i as usize)));
        }
        for &i in pieces[1] {
            sum = _mm256_add_epi32(sum, load(net.piece_psqt.get_unchecked(i as usize)));
        }
        for &i in relations[0] {
            sum = _mm256_sub_epi32(sum, load(net.relation_psqt.get_unchecked(i as usize)));
        }
        for &i in relations[1] {
            sum = _mm256_add_epi32(sum, load(net.relation_psqt.get_unchecked(i as usize)));
        }
        _mm256_store_si256((*dst).psqt.as_mut_ptr().cast(), sum);
    }
}

// ---------------------------------------------------------------- inference

/// Raw network output from the side to move's point of view, in Stockfish's
/// internal units: the "NNUE evaluation" its `eval` command prints.
pub fn evaluate(board: &mut Board) -> i32 {
    let state = &mut board.nnue;
    if !state.stack[state.top].computed {
        if state.top == 0 {
            board.nnue.stack[0].pos.set(&board.pieces, &board.piece_on, &board.king_sq);
        }
        board.nnue.compute();
    }
    let us = board.side_to_move as usize;
    let bucket = (board.occupancy[2].count_ones() as usize - 1) / 4 % BUCKETS;
    let acc = &board.nnue.stack[board.nnue.top].acc;
    let (us, them) = (&acc[us], &acc[us ^ 1]);

    let material = (us.psqt[bucket] - them.psqt[bucket]) / 2;
    material / OUTPUT_SCALE + propagate(&network().layers[bucket], us, them) / OUTPUT_SCALE
}

#[inline(always)]
fn propagate(net: &Layers, us: &Accumulator, them: &Accumulator) -> i32 {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avxvnni") && is_x86_feature_detected!("avx2") {
        return unsafe { propagate_vnni(net, us, them) };
    } else if is_x86_feature_detected!("avx2") {
        return unsafe { propagate_avx2(net, us, them) };
    }
    propagate_scalar(net, us, them)
}

/// Converts the last layer's sum to 16ths of an internal unit.
#[inline(always)]
fn scale_output(sum: i32) -> i32 {
    (sum as i64 * 600 * OUTPUT_SCALE as i64 / (2 * 128 * 64)) as i32
}

fn propagate_scalar(net: &Layers, us: &Accumulator, them: &Accumulator) -> i32 {
    // Each layer passes on both the squares and the plain values of its sums.
    fn activate(sum: &[i32; 32], shift: i32, out: &mut [u8]) {
        for (i, &s) in sum.iter().enumerate() {
            out[i] = ((s as i64 * s as i64) >> (2 * shift + 7)).min(127) as u8;
            out[i + 32] = (s >> shift).clamp(0, 127) as u8;
        }
    }
    let mut l1 = net.l1_biases;
    for (side, acc) in [us, them].into_iter().enumerate() {
        for i in 0..HALF {
            let clamp = |v: i16| v.clamp(0, 255) as i32;
            let c = column(i);
            let v = clamp(acc.values[c]) * clamp(acc.values[c + HALF]) / 512;
            let input = side * HALF + i;
            for (o, sum) in l1.iter_mut().enumerate() {
                *sum += v * net.l1_weights[input / 4][o * 4 + input % 4] as i32;
            }
        }
    }
    let mut hidden = [0u8; 128];
    activate(&l1, 7, &mut hidden[..64]);
    let mut l2 = net.l2_biases;
    for (i, &v) in hidden[..64].iter().enumerate() {
        for (o, sum) in l2.iter_mut().enumerate() {
            *sum += v as i32 * net.l2_weights[i / 4][o * 4 + i % 4] as i32;
        }
    }
    activate(&l2, 6, &mut hidden[64..]);
    let out: i32 = hidden.iter().zip(&net.l3_weights).map(|(&v, &w)| v as i32 * w as i32).sum();
    scale_output(net.l3_bias + out + l1[30] - l1[31])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn propagate_avx2(net: &Layers, us: &Accumulator, them: &Accumulator) -> i32 {
    unsafe { propagate_simd::<false>(net, us, them) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn propagate_vnni(net: &Layers, us: &Accumulator, them: &Accumulator) -> i32 {
    unsafe { propagate_simd::<true>(net, us, them) }
}

/// For each byte the positions of its set bits, one per byte from the lowest up.
static SET_BITS: [u64; 256] = {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        let (mut bit, mut n) = (0, 0);
        while bit < 8 {
            if i >> bit & 1 != 0 {
                t[i] |= bit << (8 * n);
                n += 1;
            }
            bit += 1;
        }
        i += 1;
    }
    t
};

/// Shared inference body; inlined into the two wrappers above so that it is
/// compiled with their instruction sets.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn propagate_simd<const VNNI: bool>(net: &Layers, us: &Accumulator, them: &Accumulator) -> i32 {
    use std::arch::x86_64::*;

    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi16(1);
    let mut input = std::mem::MaybeUninit::<Aligned<[u8; WIDTH]>>::uninit();
    // The groups of four inputs that are not all zero.
    let mut active = std::mem::MaybeUninit::<[u8; WIDTH / 4 + 8]>::uninit();
    let active = active.as_mut_ptr().cast::<u8>();
    let mut count = 0;

    unsafe {
        let inp = input.as_mut_ptr().cast::<u8>();
        let max = _mm256_set1_epi16(255);
        for (side, acc) in [us, them].into_iter().enumerate() {
            let a = acc.values.as_ptr();
            for i in (0..HALF).step_by(32) {
                // Product of the two halves / 512. A negative second factor makes the
                // product negative, which packing turns into zero.
                let product = |at: usize| {
                    let x = _mm256_load_si256(a.add(at).cast());
                    let y = _mm256_load_si256(a.add(at + HALF).cast());
                    let x = _mm256_slli_epi16(_mm256_max_epi16(_mm256_min_epi16(x, max), zero), 7);
                    _mm256_mulhi_epi16(x, _mm256_min_epi16(y, max))
                };
                let v = _mm256_packus_epi16(product(i), product(i + 16));
                let at = side * HALF + i;
                _mm256_store_si256(inp.add(at).cast(), v);
                let zeros = _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(v, zero)));
                // Writes eight group numbers, of which the first `ones` count.
                let bits = !zeros as usize & 0xFF;
                let groups = SET_BITS[bits] + (at / 4) as u64 * 0x0101_0101_0101_0101;
                active.add(count).cast::<u64>().write_unaligned(groups.to_le());
                count += bits.count_ones() as usize;
            }
        }

        macro_rules! add {
            ($sum:ident, $input:expr, $weights:expr, $g:expr) => {{
                let g: usize = $g;
                let x = _mm256_set1_epi32($input.add(4 * g).cast::<i32>().read());
                let w = $weights.get_unchecked(g).as_ptr();
                for k in 0..4 {
                    let w = _mm256_load_si256(w.add(32 * k).cast());
                    // maddubs can not saturate here: 2 * 127 * 128 < 32768.
                    $sum[k] = if VNNI {
                        _mm256_dpbusd_avx_epi32($sum[k], x, w)
                    } else {
                        _mm256_add_epi32($sum[k], _mm256_madd_epi16(_mm256_maddubs_epi16(x, w), ones))
                    };
                }
            }};
        }
        macro_rules! biases {
            ($b:expr) => {{
                let b = $b.as_ptr();
                [0, 8, 16, 24].map(|i| _mm256_loadu_si256(b.add(i).cast()))
            }};
        }
        // Squares go to `out`, plain values to `out + 32`; `SQ` is 2 * shift + 7 - 16.
        macro_rules! activate {
            ($sum:expr, $shift:literal, $sq:literal, $out:expr) => {{
                let lo = _mm256_packs_epi32($sum[0], $sum[1]);
                let hi = _mm256_packs_epi32($sum[2], $sum[3]);
                let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
                let square = |v| _mm256_srli_epi16::<$sq>(_mm256_mulhi_epi16(v, v));
                let plain = |v| _mm256_srli_epi16::<$shift>(_mm256_max_epi16(v, zero));
                let s = _mm256_packs_epi16(square(lo), square(hi));
                let p = _mm256_packs_epi16(plain(lo), plain(hi));
                _mm256_store_si256($out.cast(), _mm256_permutevar8x32_epi32(s, order));
                _mm256_store_si256($out.add(32).cast(), _mm256_permutevar8x32_epi32(p, order));
            }};
        }

        // Two independent sums, so an addition need not wait for the last.
        let mut sum = biases!(net.l1_biases);
        let mut other = [zero; 4];
        let mut i = 0;
        while i + 1 < count {
            add!(sum, inp, net.l1_weights, *active.add(i) as usize);
            add!(other, inp, net.l1_weights, *active.add(i + 1) as usize);
            i += 2;
        }
        if i < count {
            add!(sum, inp, net.l1_weights, *active.add(i) as usize);
        }
        for k in 0..4 {
            sum[k] = _mm256_add_epi32(sum[k], other[k]);
        }
        let skip = _mm256_extract_epi32::<6>(sum[3]) - _mm256_extract_epi32::<7>(sum[3]);

        let mut hidden = std::mem::MaybeUninit::<Aligned<[u8; 128]>>::uninit();
        let hid = hidden.as_mut_ptr().cast::<u8>();
        activate!(sum, 7, 5, hid);

        let mut sum = biases!(net.l2_biases);
        let mut other = [zero; 4];
        for g in (0..L2 * 2 / 4).step_by(2) {
            add!(sum, hid, net.l2_weights, g);
            add!(other, hid, net.l2_weights, g + 1);
        }
        for k in 0..4 {
            sum[k] = _mm256_add_epi32(sum[k], other[k]);
        }
        activate!(sum, 6, 3, hid.add(64));

        let mut total = zero;
        for k in 0..4 {
            let v = _mm256_load_si256(hid.add(32 * k).cast());
            let w = _mm256_loadu_si256(net.l3_weights.as_ptr().add(32 * k).cast());
            total = _mm256_add_epi32(total, _mm256_madd_epi16(_mm256_maddubs_epi16(v, w), ones));
        }
        let s = _mm_add_epi32(_mm256_castsi256_si128(total), _mm256_extracti128_si256(total, 1));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b01_00_11_10));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b10_11_00_01));
        scale_output(net.l3_bias + _mm_cvtsi128_si32(s) + skip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::MoveList;
    use crate::START_FEN;

    fn init() {
        movegen::init();
        NETWORK.get_or_init(|| Network::load(&format!("{}/{FILE_NAME}", env!("CARGO_MANIFEST_DIR"))).unwrap());
    }

    fn fresh(b: &Board) -> Board {
        Board::from_fen_960(&b.to_fen()).unwrap()
    }

    /// Scores printed by Stockfish 19's `eval` ("NNUE evaluation", internal units).
    #[test]
    fn matches_stockfish() {
        init();
        for (fen, score) in KNOWN {
            assert_eq!(evaluate(&mut Board::from_fen(fen).unwrap()), *score, "{fen}");
        }
    }
    const KNOWN: &[(&str, i32)] = &[
        (START_FEN, -1),
        ("rn1q1rk1/pppbppb1/3p1np1/6Bp/2BPP2P/2N2P2/PPP3P1/R2QK1NR w KQ - 3 8", 150),
        ("r2q1bn1/4kpp1/8/p4b1p/PnpP4/4rN1P/3KNPP1/R1BQ1R2 w - - 1 18", -711),
        ("2k1r3/4B3/2P1p3/4bp1p/1pb1P3/R4PPK/r7/1R3N2 w - - 1 37", -408),
        ("4bb1k/p1p5/n3pN2/p3P2p/7P/8/6P1/1K2R3 w - - 9 56", -620),
        ("2k5/7p/K6P/8/8/3r4/6q1/8 w - - 1 72", -3050),
        ("8/r2k4/6p1/r7/8/6K1/8/8 w - - 12 86", -2497),
    ];

    /// Updating from an ancestor, the king cache and the SIMD paths must all agree
    /// with a from-scratch scalar evaluation along random games.
    #[test]
    fn incremental_matches_scratch() {
        init();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for fen in [
            START_FEN,
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "1rk1r3/pppppppp/8/8/8/8/PPPPPPPP/1RK3R1 w GBeb - 0 1",
            "8/PPPk4/8/8/8/8/4Kppp/8 w - - 0 1",
        ] {
            for _ in 0..15 {
                let mut b = Board::from_fen_960(fen).unwrap();
                let mut made = Vec::new();
                for _ in 0..120 {
                    let mut list = MoveList::new();
                    b.generate_pseudo_legal_moves(&mut list);
                    let m = list.get(rng() as usize % list.len());
                    b.make_move(m);
                    if b.was_illegal() {
                        b.unmake_move(m);
                        continue;
                    }
                    made.push(m);
                    if rng() % 4 == 0 {
                        b.unmake_move(made.pop().unwrap());
                    }
                    if rng() % 3 != 0 {
                        continue;
                    }
                    let fast = evaluate(&mut b);
                    let mut f = fresh(&b);
                    assert_eq!(fast, evaluate(&mut f), "{}", b.to_fen());
                    let us = b.side_to_move as usize;
                    let acc = &b.nnue.stack[b.nnue.top].acc;
                    for net in &network().layers {
                        let slow = propagate_scalar(net, &acc[us], &acc[us ^ 1]);
                        assert_eq!(propagate(net, &acc[us], &acc[us ^ 1]), slow, "{}", b.to_fen());
                        #[cfg(target_arch = "x86_64")]
                        if is_x86_feature_detected!("avx2") {
                            // Used by CPUs without VNNI.
                            assert_eq!(unsafe { propagate_avx2(net, &acc[us], &acc[us ^ 1]) }, slow);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn scalar_update_matches() {
        init();
        let start = Accumulator { values: network().biases, psqt: [0; BUCKETS] };
        let (mut a, mut b) = (start, start);
        let pieces: [&[u16]; 2] = [&[5, 700], &[22527, 9000, 41]];
        let relations: [&[u16]; 2] = [&[0, 64367], &[59808, 59807, 1234]];
        unsafe {
            update(&start, &mut a, pieces, relations);
            update_scalar(&start, &mut b, pieces, relations);
        }
        assert!(a.values == b.values && a.psqt == b.psqt);
    }
}
