//! HalfKP 256x2-32-32-1 NNUE (Stockfish 12/13 architecture).
//!
//! Accumulators live on a stack that mirrors make/unmake. `make_move` only
//! records which features changed; the actual vector work is done lazily when a
//! node is evaluated, so nodes that are pruned or cut off by the TT never pay
//! for it and unmaking a move is free. King moves are handled by a per-king-square
//! cache of accumulators that is updated by difference instead of from scratch.
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::sync::OnceLock;

use crate::board::Board;
use crate::types::{Accumulator, Color, PieceType, Square};

const KING_BUCKET_SIZE: usize = 641;
const INPUT_SIZE: usize = 64 * KING_BUCKET_SIZE;
const HALF_DIMENSIONS: usize = 256;
const L1_INPUTS: usize = 2 * HALF_DIMENSIONS;
const L2_SIZE: usize = 32;
const L3_SIZE: usize = 32;
const FV_SCALE: i32 = 16;
const WEIGHT_SCALE_BITS: i32 = 6;
const FILE_VERSION: u32 = 0x7AF3_2F16;

/// Marks an unused slot in `Dirty`.
const NO_PIECE: u8 = 0xFF;

#[repr(C, align(64))]
struct Aligned<T>(T);

pub struct Network {
    ft_biases: Aligned<[i16; HALF_DIMENSIONS]>,
    ft_weights: [[i16; HALF_DIMENSIONS]; INPUT_SIZE],
    /// Weights are stored per group of 4 inputs: `[input / 4][output * 4 + input % 4]`,
    /// which lets inference skip input groups that are entirely zero.
    l1_weights: Aligned<[[i8; L2_SIZE * 4]; L1_INPUTS / 4]>,
    l2_weights: Aligned<[[i8; L3_SIZE * 4]; L2_SIZE / 4]>,
    l3_weights: Aligned<[i8; L3_SIZE]>,
    l1_biases: Aligned<[i32; L2_SIZE]>,
    l2_biases: Aligned<[i32; L3_SIZE]>,
    l3_bias: i32,
}

pub static NETWORK: OnceLock<Box<Network>> = OnceLock::new();

impl Network {
    pub fn load(path: &str) -> io::Result<Box<Self>> {
        let bad = |msg: &str| io::Error::new(io::ErrorKind::InvalidData, msg.to_string());
        let mut r = BufReader::new(File::open(path)?);

        if read_u32(&mut r)? != FILE_VERSION {
            return Err(bad("unsupported NNUE file version"));
        }
        let _hash = read_u32(&mut r)?;
        let desc_len = read_u32(&mut r)? as usize;
        if desc_len > 4096 {
            return Err(bad("corrupt NNUE header"));
        }
        read_bytes(&mut r, desc_len)?;
        let _ft_hash = read_u32(&mut r)?;

        // SAFETY: every field is a plain integer array, for which zero is valid.
        let mut net: Box<Network> = unsafe { Box::new_zeroed().assume_init() };

        read_i16s(&mut r, &mut net.ft_biases.0)?;
        for row in net.ft_weights.iter_mut() {
            read_i16s(&mut r, row)?;
        }
        let _net_hash = read_u32(&mut r)?;
        read_i32s(&mut r, &mut net.l1_biases.0)?;
        let raw = read_bytes(&mut r, L1_INPUTS * L2_SIZE)?;
        for out in 0..L2_SIZE {
            for inp in 0..L1_INPUTS {
                net.l1_weights.0[inp / 4][out * 4 + inp % 4] = raw[out * L1_INPUTS + inp] as i8;
            }
        }
        read_i32s(&mut r, &mut net.l2_biases.0)?;
        let raw = read_bytes(&mut r, L2_SIZE * L3_SIZE)?;
        for out in 0..L3_SIZE {
            for inp in 0..L2_SIZE {
                net.l2_weights.0[inp / 4][out * 4 + inp % 4] = raw[out * L2_SIZE + inp] as i8;
            }
        }
        let mut bias = [0i32; 1];
        read_i32s(&mut r, &mut bias)?;
        net.l3_bias = bias[0];
        let raw = read_bytes(&mut r, L3_SIZE)?;
        for (w, b) in net.l3_weights.0.iter_mut().zip(raw) {
            *w = b as i8;
        }
        if r.read(&mut [0u8; 1])? != 0 {
            return Err(bad("trailing data: not a HalfKP 256x2-32-32 network"));
        }
        Ok(net)
    }
}

#[inline(always)]
fn network() -> &'static Network {
    NETWORK.get().expect("NNUE network not loaded")
}

#[inline(always)]
pub fn is_enabled() -> bool {
    NETWORK.get().is_some()
}

/// Feature index from `perspective`'s point of view. Kings are not features.
/// This architecture rotates the board by 180 degrees for black.
#[inline(always)]
pub fn make_index(
    perspective: Color,
    king_sq: Square,
    sq: Square,
    pt: PieceType,
    piece_color: Color,
) -> usize {
    debug_assert!(pt != PieceType::King);
    let flip = if perspective == Color::White { 0 } else { 63 };
    let theirs = (piece_color != perspective) as usize;
    (king_sq ^ flip) as usize * KING_BUCKET_SIZE
        + 1
        + (2 * pt as usize + theirs) * 64
        + (sq ^ flip) as usize
}

/// Feature changes made by one move, with pieces encoded as `color * 6 + type`.
/// Because kings are not features a move adds at most one and removes at most two.
#[derive(Clone, Copy)]
pub struct Dirty {
    pub add: (u8, Square),
    pub sub: [(u8, Square); 2],
    /// Bit per color: that side's king moved, so its perspective needs a refresh.
    pub king_moved: u8,
}

impl Dirty {
    pub const NONE: Dirty = Dirty {
        add: (NO_PIECE, 0),
        sub: [(NO_PIECE, 0); 2],
        king_moved: 0,
    };
}

#[derive(Clone)]
struct Entry {
    acc: [Accumulator; 2],
    computed: [bool; 2],
    dirty: Dirty,
}

impl Entry {
    fn new() -> Self {
        Entry { acc: [Accumulator::default(); 2], computed: [false; 2], dirty: Dirty::NONE }
    }
}

#[derive(Clone)]
struct CacheEntry {
    acc: Accumulator,
    pieces: [[u64; 2]; 5],
    valid: bool,
}

#[derive(Clone)]
pub struct NnueState {
    stack: Vec<Entry>,
    top: usize,
    cache: Vec<CacheEntry>, // [perspective * 64 + king square]
}

impl NnueState {
    pub fn new() -> Self {
        NnueState { stack: vec![Entry::new()], top: 0, cache: Vec::new() }
    }

    /// Forget all history; the current position will be refreshed on demand.
    pub fn reset(&mut self) {
        self.top = 0;
        self.stack[0].computed = [false; 2];
    }

    #[inline(always)]
    pub fn push(&mut self, dirty: Dirty) {
        self.top += 1;
        if self.top == self.stack.len() {
            self.stack.push(Entry::new());
        }
        let e = &mut self.stack[self.top];
        e.computed = [false; 2];
        e.dirty = dirty;
    }

    #[inline(always)]
    pub fn pop(&mut self) {
        // Moves made before the last reset() can not be popped back to; the base
        // entry is simply recomputed from the board in that case.
        if self.top == 0 {
            self.stack[0].computed = [false; 2];
        } else {
            self.top -= 1;
        }
    }
}

fn offset(perspective: Color, king_sq: Square, piece: (u8, Square)) -> usize {
    let color = if piece.0 < 6 { Color::White } else { Color::Black };
    make_index(perspective, king_sq, piece.1, PieceType::from((piece.0 % 6) as usize), color)
}

fn ensure_computed(board: &mut Board, side: Color) {
    let p = side as usize;
    let top = board.nnue.top;
    if board.nnue.stack[top].computed[p] {
        return;
    }
    // Find the closest usable ancestor.
    let mut i = top;
    let base = loop {
        if board.nnue.stack[i].dirty.king_moved & (1 << p) != 0 || i == 0 {
            break None;
        }
        i -= 1;
        if board.nnue.stack[i].computed[p] {
            break Some(i);
        }
    };
    match base {
        Some(base) => {
            let king_sq = board.king_sq[p];
            for j in base + 1..=top {
                let (lo, hi) = board.nnue.stack.split_at_mut(j);
                let (src, dst) = (&lo[j - 1].acc[p], &mut hi[0]);
                apply_dirty(src, &mut dst.acc[p], &dst.dirty, side, king_sq);
                dst.computed[p] = true;
            }
        }
        None => refresh(board, side),
    }
}

fn apply_dirty(src: &Accumulator, dst: &mut Accumulator, d: &Dirty, side: Color, ksq: Square) {
    let w = &network().ft_weights;
    let row = |piece| &w[offset(side, ksq, piece)];
    match (d.add.0 != NO_PIECE, d.sub[0].0 != NO_PIECE, d.sub[1].0 != NO_PIECE) {
        (true, true, false) => {
            let (a, s) = (row(d.add), row(d.sub[0]));
            for i in 0..HALF_DIMENSIONS {
                dst.values[i] = src.values[i].wrapping_add(a[i]).wrapping_sub(s[i]);
            }
        }
        (true, true, true) => {
            let (a, s, t) = (row(d.add), row(d.sub[0]), row(d.sub[1]));
            for i in 0..HALF_DIMENSIONS {
                dst.values[i] =
                    src.values[i].wrapping_add(a[i]).wrapping_sub(s[i]).wrapping_sub(t[i]);
            }
        }
        (false, true, false) => {
            let s = row(d.sub[0]);
            for i in 0..HALF_DIMENSIONS {
                dst.values[i] = src.values[i].wrapping_sub(s[i]);
            }
        }
        _ => {
            debug_assert!(d.add.0 == NO_PIECE && d.sub[0].0 == NO_PIECE);
            *dst = *src;
        }
    }
}

fn refresh(board: &mut Board, side: Color) {
    let net = network();
    let p = side as usize;
    let king_sq = board.king_sq[p];
    let state = &mut board.nnue;
    if state.cache.is_empty() {
        state.cache =
            vec![CacheEntry { acc: Accumulator::default(), pieces: [[0; 2]; 5], valid: false }; 128];
    }
    let c = &mut state.cache[p * 64 + king_sq as usize];
    if !c.valid {
        c.acc.values = net.ft_biases.0;
        c.pieces = [[0; 2]; 5];
        c.valid = true;
    }
    for pt in 0..5 {
        for (ci, color) in [Color::White, Color::Black].into_iter().enumerate() {
            let now = board.pieces[pt][ci];
            let old = std::mem::replace(&mut c.pieces[pt][ci], now);
            let mut diff = now ^ old;
            while diff != 0 {
                let sq = diff.trailing_zeros() as Square;
                diff &= diff - 1;
                let row = &net.ft_weights[make_index(side, king_sq, sq, pt.into(), color)];
                if now >> sq & 1 != 0 {
                    for i in 0..HALF_DIMENSIONS {
                        c.acc.values[i] = c.acc.values[i].wrapping_add(row[i]);
                    }
                } else {
                    for i in 0..HALF_DIMENSIONS {
                        c.acc.values[i] = c.acc.values[i].wrapping_sub(row[i]);
                    }
                }
            }
        }
    }
    let e = &mut state.stack[state.top];
    e.acc[p] = c.acc;
    e.computed[p] = true;
}

/// Raw network output from the side to move's point of view, in the network's
/// internal units (a pawn is worth roughly 200).
pub fn evaluate(board: &mut Board) -> i32 {
    ensure_computed(board, Color::White);
    ensure_computed(board, Color::Black);
    let us = board.side_to_move as usize;
    let acc = &board.nnue.stack[board.nnue.top].acc;

    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avxvnni") && is_x86_feature_detected!("avx2") {
        return unsafe { propagate_vnni(network(), &acc[us], &acc[us ^ 1]) };
    } else if is_x86_feature_detected!("avx2") {
        return unsafe { propagate_avx2(network(), &acc[us], &acc[us ^ 1]) };
    }
    propagate_scalar(network(), &acc[us], &acc[us ^ 1])
}

fn propagate_scalar(net: &Network, us: &Accumulator, them: &Accumulator) -> i32 {
    let clip = |v: i32| (v >> WEIGHT_SCALE_BITS).clamp(0, 127);
    let mut l1 = net.l1_biases.0;
    for i in 0..L1_INPUTS {
        let v = if i < HALF_DIMENSIONS { us.values[i] } else { them.values[i - HALF_DIMENSIONS] };
        let v = v.clamp(0, 127) as i32;
        for (o, sum) in l1.iter_mut().enumerate() {
            *sum += v * net.l1_weights.0[i / 4][o * 4 + i % 4] as i32;
        }
    }
    let mut l2 = net.l2_biases.0;
    for i in 0..L2_SIZE {
        for (o, sum) in l2.iter_mut().enumerate() {
            *sum += clip(l1[i]) * net.l2_weights.0[i / 4][o * 4 + i % 4] as i32;
        }
    }
    let mut out = net.l3_bias;
    for i in 0..L3_SIZE {
        out += clip(l2[i]) * net.l3_weights.0[i] as i32;
    }
    out / FV_SCALE
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn propagate_avx2(net: &Network, us: &Accumulator, them: &Accumulator) -> i32 {
    unsafe { propagate_simd::<false>(net, us, them) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,avxvnni")]
unsafe fn propagate_vnni(net: &Network, us: &Accumulator, them: &Accumulator) -> i32 {
    unsafe { propagate_simd::<true>(net, us, them) }
}

/// Shared inference body; inlined into the two wrappers above so that it is
/// compiled with their instruction sets.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn propagate_simd<const VNNI: bool>(net: &Network, us: &Accumulator, them: &Accumulator) -> i32 {
    use std::arch::x86_64::*;

    let mut input = Aligned([0u8; L1_INPUTS]);
    let zero = _mm256_setzero_si256();
    let ones = _mm256_set1_epi16(1);

    unsafe {
        let inp = input.0.as_mut_ptr();
        // Signed-saturating pack clamps to 127, max() clamps at 0.
        for (half, acc) in [us, them].into_iter().enumerate() {
            for i in (0..HALF_DIMENSIONS).step_by(32) {
                let a = _mm256_load_si256(acc.values.as_ptr().add(i).cast());
                let b = _mm256_load_si256(acc.values.as_ptr().add(i + 16).cast());
                let v = _mm256_permute4x64_epi64(_mm256_packs_epi16(a, b), 0b11_01_10_00);
                let dst = inp.add(half * HALF_DIMENSIONS + i);
                _mm256_store_si256(dst.cast(), _mm256_max_epi8(v, zero));
            }
        }

        // maddubs can not saturate here: 2 * 127 * 128 < 32768.
        macro_rules! layer {
            ($biases:expr, $weights:expr, $input:expr, $inputs:expr) => {{
                let bias = $biases.0.as_ptr();
                let mut sum = [
                    _mm256_load_si256(bias.cast()),
                    _mm256_load_si256(bias.add(8).cast()),
                    _mm256_load_si256(bias.add(16).cast()),
                    _mm256_load_si256(bias.add(24).cast()),
                ];
                // Bit g is set if the four inputs starting at 4 * g are not all zero.
                let mut nonzero = [0u64; 2];
                for base in (0..$inputs).step_by(32) {
                    let v = _mm256_load_si256($input.add(base).cast());
                    let zeros = _mm256_movemask_ps(_mm256_castsi256_ps(_mm256_cmpeq_epi32(v, zero)));
                    nonzero[base / 256] |= (!zeros as u64 & 0xFF) << (base / 4 % 64);
                }
                macro_rules! add {
                    ($sum:ident, $g:expr) => {{
                        let g: usize = $g;
                        let x = _mm256_set1_epi32($input.add(4 * g).cast::<i32>().read());
                        let w = $weights.0[g].as_ptr();
                        for k in 0..4 {
                            let w = _mm256_load_si256(w.add(32 * k).cast());
                            $sum[k] = if VNNI {
                                _mm256_dpbusd_avx_epi32($sum[k], x, w)
                            } else {
                                _mm256_add_epi32($sum[k], _mm256_madd_epi16(_mm256_maddubs_epi16(x, w), ones))
                            };
                        }
                    }};
                }
                // Two independent sums, so an addition need not wait for the last.
                let mut other = [zero; 4];
                for (half, mut nz) in nonzero.into_iter().enumerate() {
                    if nz.count_ones() & 1 != 0 {
                        add!(sum, 64 * half + nz.trailing_zeros() as usize);
                        nz &= nz - 1;
                    }
                    while nz != 0 {
                        add!(sum, 64 * half + nz.trailing_zeros() as usize);
                        nz &= nz - 1;
                        add!(other, 64 * half + nz.trailing_zeros() as usize);
                        nz &= nz - 1;
                    }
                }
                for k in 0..4 {
                    sum[k] = _mm256_add_epi32(sum[k], other[k]);
                }
                let lo = _mm256_packs_epi32(
                    _mm256_srai_epi32(sum[0], WEIGHT_SCALE_BITS),
                    _mm256_srai_epi32(sum[1], WEIGHT_SCALE_BITS),
                );
                let hi = _mm256_packs_epi32(
                    _mm256_srai_epi32(sum[2], WEIGHT_SCALE_BITS),
                    _mm256_srai_epi32(sum[3], WEIGHT_SCALE_BITS),
                );
                let v = _mm256_max_epi8(_mm256_packs_epi16(lo, hi), zero);
                _mm256_permutevar8x32_epi32(v, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7))
            }};
        }

        let mut l1 = Aligned([0u8; L2_SIZE]);
        let v = layer!(net.l1_biases, net.l1_weights, inp, L1_INPUTS);
        _mm256_store_si256(l1.0.as_mut_ptr().cast(), v);
        let v = layer!(net.l2_biases, net.l2_weights, l1.0.as_ptr(), L2_SIZE);

        let p = _mm256_maddubs_epi16(v, _mm256_load_si256(net.l3_weights.0.as_ptr().cast()));
        let p = _mm256_madd_epi16(p, ones);
        let s = _mm_add_epi32(_mm256_castsi256_si128(p), _mm256_extracti128_si256(p, 1));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b01_00_11_10));
        let s = _mm_add_epi32(s, _mm_shuffle_epi32(s, 0b10_11_00_01));
        (net.l3_bias + _mm_cvtsi128_si32(s)) / FV_SCALE
    }
}

fn read_bytes<R: Read>(r: &mut R, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_i16s<R: Read>(r: &mut R, out: &mut [i16]) -> io::Result<()> {
    let buf = read_bytes(r, out.len() * 2)?;
    for (v, b) in out.iter_mut().zip(buf.chunks_exact(2)) {
        *v = i16::from_le_bytes([b[0], b[1]]);
    }
    Ok(())
}

fn read_i32s<R: Read>(r: &mut R, out: &mut [i32]) -> io::Result<()> {
    let buf = read_bytes(r, out.len() * 4)?;
    for (v, b) in out.iter_mut().zip(buf.chunks_exact(4)) {
        *v = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::MoveList;
    use crate::{movegen, START_FEN};

    #[test]
    fn index_bounds() {
        let mut max = 0;
        for k in 0..64 {
            for s in 0..64 {
                for pt in 0..5usize {
                    for c in [Color::White, Color::Black] {
                        for p in [Color::White, Color::Black] {
                            max = max.max(make_index(p, k, s, pt.into(), c));
                        }
                    }
                }
            }
        }
        assert_eq!(max, INPUT_SIZE - 1);
    }

    #[test]
    fn rotated_positions_share_features() {
        // The black perspective is a 180 degree rotation, not a vertical flip.
        assert_eq!(
            make_index(Color::White, 4, 12, PieceType::Pawn, Color::White),
            make_index(Color::Black, 59, 51, PieceType::Pawn, Color::Black)
        );
    }

    /// Lazy updates, the king cache and the SIMD path must all agree with a
    /// from-scratch scalar evaluation along random games.
    #[test]
    fn incremental_matches_scratch() {
        movegen::init();
        let net = Network::load(concat!(env!("CARGO_MANIFEST_DIR"), "/nn-62ef826d1a6d.nnue"));
        NETWORK.get_or_init(|| net.unwrap());
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for fen in [START_FEN, "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1", "1rk1r3/pppppppp/8/8/8/8/PPPPPPPP/1RK3R1 w GBeb - 0 1"] {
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
                    if rng() % 3 == 0 {
                        let fast = evaluate(&mut b);
                        let mut fresh = Board::from_fen_960(&b.to_fen()).unwrap();
                        ensure_computed(&mut fresh, Color::White);
                        ensure_computed(&mut fresh, Color::Black);
                        let us = fresh.side_to_move as usize;
                        let acc = &fresh.nnue.stack[0].acc;
                        let slow = propagate_scalar(network(), &acc[us], &acc[us ^ 1]);
                        assert_eq!(fast, slow, "{}", b.to_fen());
                        #[cfg(target_arch = "x86_64")]
                        if is_x86_feature_detected!("avx2") {
                            // Used by CPUs without VNNI.
                            let avx2 = unsafe { propagate_avx2(network(), &acc[us], &acc[us ^ 1]) };
                            assert_eq!(avx2, slow, "{}", b.to_fen());
                        }
                    }
                }
            }
        }
    }
}
