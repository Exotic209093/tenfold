//! Adaptive context-mixing entropy coding (tfz section mode 2, format version 6).
//!
//! Bitwise binary arithmetic coding: every byte is coded as eight binary decisions. Each
//! decision is predicted by several adaptive context models (counters indexed by the
//! bits seen so far in the byte plus a context hash); their predictions are combined by
//! a small online-trained logistic mixer. Encoder and decoder run the same `Cm::code_byte`
//! through the `BitIo` trait, so the two sides cannot drift apart.
//!
//! Two model shapes are built on it:
//! - `LitModel`: literals, with the previous output bytes, the byte one repeat-offset
//!   back (the "match byte", which sees record strides) and the position in the literal
//!   run as contexts. Literals are coded interleaved with the parse, because those
//!   contexts come from the decoded output.
//! - `encode_bytes` / `decode_bytes`: token, offset and extras sections, with the
//!   previous bytes of the same section and an optional side plane as contexts.
//!
//! Decoding is safe Rust with work and memory bounded by the symbol count the caller has
//! already validated against the block size: a corrupt stream decodes to wrong bytes or
//! an error, never a panic or an unbounded allocation.

use std::cell::RefCell;

use anyhow::{ensure, Result};

use super::{LIT_EXT, ML_EXT};

/// Probability resolution of the coder and the mixer output.
const PBITS: u32 = 12;
/// Counter slot: 22-bit probability in the high bits, 10-bit hit count in the low bits.
const SLOT_INIT: u32 = 1 << 31;
/// Largest number of model inputs.
const MAX_INPUTS: usize = 8;
/// Mixer learning rate numerator (shift `MIX_SHIFT`).
const MIX_RATE: i32 = 20;
const MIX_SHIFT: u32 = 14;
/// Mixer weights are clamped (16.16 fixed point) so training can never overflow.
const WEIGHT_LIMIT: i32 = 1 << 22;
/// Hashed tables get `ceil_log2(count) - TABLE_SHRINK` bits of lines, within these bounds.
const TABLE_SHRINK: u32 = 2;
const MIN_TABLE_BITS: u32 = 8;
const MAX_TABLE_BITS: u32 = 18;

const fn squash_calc(d: i32) -> i32 {
    const T: [i32; 33] = [
        1, 2, 3, 6, 10, 16, 27, 45, 73, 120, 194, 310, 488, 747, 1101, 1546, 2047, 2549, 2994,
        3348, 3607, 3785, 3901, 3975, 4022, 4050, 4068, 4079, 4085, 4089, 4092, 4093, 4094,
    ];
    if d > 2047 {
        return 4094;
    }
    if d < -2047 {
        return 1;
    }
    let w = d & 127;
    let i = ((d >> 7) + 16) as usize;
    (T[i] * (128 - w) + T[i + 1] * w + 64) >> 7
}

const fn build_squash() -> [u16; 4096] {
    let mut t = [0u16; 4096];
    let mut i = 0;
    while i < 4096 {
        t[i] = squash_calc(i as i32 - 2048) as u16;
        i += 1;
    }
    t
}

const fn build_stretch() -> [i16; 4096] {
    let mut t = [0i16; 4096];
    let mut pi = 0usize;
    let mut x = -2047i32;
    while x <= 2047 {
        let v = squash_calc(x) as usize;
        while pi <= v {
            t[pi] = x as i16;
            pi += 1;
        }
        x += 1;
    }
    while pi < 4096 {
        t[pi] = 2047;
        pi += 1;
    }
    t
}

const fn build_rate() -> [u32; 1024] {
    let mut t = [0u32; 1024];
    let mut i = 0;
    while i < 1024 {
        t[i] = 16384 / (i as u32 + i as u32 + 3);
        i += 1;
    }
    t
}

/// Logistic squash: stretch-domain value (+-2047, 8 fractional bits) to a 12-bit probability.
pub(crate) static SQUASH: [u16; 4096] = build_squash();
/// Inverse of `SQUASH`: 12-bit probability to the stretch domain.
pub(crate) static STRETCH: [i16; 4096] = build_stretch();
/// Counter adaptation rate by hit count: about 1 / (n + 1.5).
static RATE: [u32; 1024] = build_rate();

/// A counter slot after coding `bit`: the probability moves toward the bit by the rate
/// for its hit count, and the count grows up to `limit`.
#[inline(always)]
pub(crate) fn next_slot(v: u32, bit: u32, limit: u32) -> u32 {
    let n = v & 1023;
    let p = (v >> 10) as i32;
    let diff = ((bit as i32) << 22) - p;
    // Only the low 32 bits of the product are kept, so a wrapping 32-bit multiply
    // gives the same result as a widening one and vectorises.
    let delta = ((diff >> 3).wrapping_mul(RATE[n as usize] as i32) as u32) & 0xFFFF_FC00;
    let base = if n < limit {
        v + 1
    } else {
        (v & 0xFFFF_FC00) | limit
    };
    base.wrapping_add(delta)
}

#[inline(always)]
fn hash2(a: u32, b: u32) -> u32 {
    let x = (u64::from(a) << 32 | u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (x >> 40) as u32
}

/// A binary arithmetic coder end: `code` encodes `bit` (encoder) or ignores it and
/// returns the decoded bit (decoder). `p` is P(bit = 1) in 1..=4095.
pub(crate) trait BitIo {
    fn code(&mut self, bit: u32, p: u32) -> u32;
}

pub(crate) struct Encoder {
    x1: u32,
    x2: u32,
    out: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Self {
            x1: 0,
            x2: u32::MAX,
            out: Vec::new(),
        }
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        self.out.extend_from_slice(&self.x1.to_be_bytes());
        self.out
    }
}

impl BitIo for Encoder {
    #[inline(always)]
    fn code(&mut self, bit: u32, p: u32) -> u32 {
        let xmid = self.x1 + ((self.x2 - self.x1) >> PBITS) * p;
        if bit != 0 {
            self.x2 = xmid;
        } else {
            self.x1 = xmid + 1;
        }
        while (self.x1 ^ self.x2) & 0xFF00_0000 == 0 {
            self.out.push((self.x2 >> 24) as u8);
            self.x1 <<= 8;
            self.x2 = (self.x2 << 8) | 255;
        }
        bit
    }
}

pub(crate) struct Decoder<'a> {
    x1: u32,
    x2: u32,
    x: u32,
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        let mut d = Self {
            x1: 0,
            x2: u32::MAX,
            x: 0,
            buf,
            pos: 0,
        };
        for _ in 0..4 {
            d.x = (d.x << 8) | d.next();
        }
        d
    }

    #[inline(always)]
    fn next(&mut self) -> u32 {
        let b = self.buf.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        u32::from(b)
    }

    /// A valid stream is consumed exactly: the encoder emits one byte per shift plus four.
    pub(crate) fn finish(self) -> Result<()> {
        ensure!(self.pos == self.buf.len(), "tfz cm stream length mismatch");
        Ok(())
    }
}

impl BitIo for Decoder<'_> {
    #[inline(always)]
    fn code(&mut self, _bit: u32, p: u32) -> u32 {
        let xmid = self.x1 + ((self.x2 - self.x1) >> PBITS) * p;
        let bit = (self.x <= xmid) as u32;
        if bit != 0 {
            self.x2 = xmid;
        } else {
            self.x1 = xmid + 1;
        }
        while (self.x1 ^ self.x2) & 0xFF00_0000 == 0 {
            self.x1 <<= 8;
            self.x2 = (self.x2 << 8) | 255;
            self.x = (self.x << 8) | self.next();
        }
        bit
    }
}

/// One cache line of counters: the 15 binary decisions of a nibble (slot 0 is unused).
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Line([u32; 16]);

thread_local! {
    /// Counter tables kept for reuse: allocating and page-faulting megabytes per section
    /// would cost as much as decoding it.
    static POOL: RefCell<Vec<Vec<Line>>> = const { RefCell::new(Vec::new()) };
}

/// Most table memory a thread keeps for reuse.
const POOL_LIMIT_BYTES: usize = 32 << 20;

/// A table of `lines` fresh counters, from the pool when one is big enough.
fn take_table(lines: usize) -> Vec<Line> {
    let mut v = POOL
        .with(|p| {
            let mut p = p.borrow_mut();
            let best = (0..p.len())
                .filter(|&i| p[i].capacity() >= lines)
                .min_by_key(|&i| p[i].capacity())?;
            Some(p.swap_remove(best))
        })
        .unwrap_or_default();
    v.clear();
    v.resize(lines, Line([SLOT_INIT; 16]));
    v
}

fn give_back(table: Vec<Line>) {
    POOL.with(|p| {
        let mut p = p.borrow_mut();
        let held: usize = p.iter().map(|t| t.capacity() * 64).sum();
        if held + table.capacity() * 64 <= POOL_LIMIT_BYTES {
            p.push(table);
        }
    });
}

impl<const N: usize> Drop for Cm<N> {
    fn drop(&mut self) {
        for t in &mut self.tables {
            give_back(std::mem::take(t));
        }
    }
}

/// `N` context models mixed by a logistic mixer whose weight set is picked per bit.
///
/// A context selects one `Line` per nibble (hashed with the first nibble for the second
/// one), so a byte touches two cache lines per model.
struct Cm<const N: usize> {
    tables: [Vec<Line>; N],
    /// Line-count mask per table.
    masks: [usize; N],
    /// Mixer weights per weight set: one lane per input, the bias input at `N`, unused
    /// lanes idle (their inputs are zero), so the mixer works on fixed-width lanes.
    weights: Vec<[i32; MAX_INPUTS]>,
    limit: u32,
}

impl<const N: usize> Cm<N> {
    /// `bits[i]` is the log2 line count of table `i`.
    fn new(bits: [u32; N], selectors: usize, limit: u32) -> Self {
        debug_assert!(N < MAX_INPUTS);
        let init_weight = (65536 * 3 / 2 / N as i32).max(1);
        Self {
            tables: bits.map(|b| take_table(1usize << b)),
            masks: bits.map(|b| (1usize << b) - 1),
            weights: vec![[init_weight; MAX_INPUTS]; selectors * 256],
            limit,
        }
    }

    /// Code one byte. `ctx[i]` is the context value of table `i`, `sel` picks the mixer
    /// weight family. The encoder passes the byte, the decoder any value; both get the
    /// coded byte back.
    ///
    /// Each bit costs every model a counter read and update plus the mixer's dot product
    /// and training, so the work per bit is what bounds decode speed: the lines are
    /// borrowed once per nibble and the mixer runs on fixed-width lanes.
    #[inline(always)]
    fn code_byte<C: BitIo>(&mut self, io: &mut C, ctx: [u32; N], sel: usize, byte: u8) -> u8 {
        let Self {
            tables,
            masks,
            weights,
            limit,
        } = self;
        let limit = *limit;
        let mut c0 = 1usize;
        for nibble in 0..2 {
            // Each table's line for this nibble, borrowed once for its four bits.
            let mut lines = tables.iter_mut().zip(ctx.iter().zip(masks.iter()));
            let mut rows: [&mut [u32; 16]; N] = std::array::from_fn(|_| {
                let (table, (&c, &mask)) = lines.next().expect("one context per table");
                &mut table[hash2(c, c0 as u32) as usize & mask].0
            });
            let mut p = 1usize;
            for j in 0..4 {
                let k = 7 - 4 * nibble - j;
                let mut slots = [0u32; N];
                for (v, row) in slots.iter_mut().zip(&rows) {
                    *v = row[p & 15];
                }
                let mut st = [0i32; MAX_INPUTS];
                for (s, &v) in st.iter_mut().zip(&slots) {
                    *s = i32::from(STRETCH[(v >> 20) as usize]);
                }
                st[N] = 256;
                let w = &mut weights[sel * 256 + c0];
                let dot: i64 = w
                    .iter()
                    .zip(&st)
                    .map(|(&w, &s)| i64::from(w) * i64::from(s))
                    .sum();
                let d = (dot >> 16).clamp(-2047, 2047) as i32;
                let pr = u32::from(SQUASH[(d + 2048) as usize & 4095]);
                let bit = io.code(u32::from(byte >> k) & 1, pr.clamp(1, 4095));
                let err = (((bit as i32) << PBITS) - pr as i32) * MIX_RATE;
                for (w, &s) in w.iter_mut().zip(&st) {
                    let nw = *w + ((s * err + (1 << (MIX_SHIFT - 1))) >> MIX_SHIFT);
                    *w = nw.clamp(-WEIGHT_LIMIT, WEIGHT_LIMIT);
                }
                for (row, &v) in rows.iter_mut().zip(&slots) {
                    row[p & 15] = next_slot(v, bit, limit);
                }
                c0 = (c0 << 1) | bit as usize;
                p = (p << 1) | bit as usize;
            }
        }
        c0 as u8
    }
}

/// log2 line count for a hashed table coding `count` bytes.
fn hashed_bits(count: usize) -> u32 {
    let log = usize::BITS - count.max(1).leading_zeros();
    log.saturating_sub(TABLE_SHRINK)
        .clamp(MIN_TABLE_BITS, MAX_TABLE_BITS)
}

const LIT_INPUTS: usize = 4;
/// Counter hit-count limit: higher adapts slower and models stationary data better.
const LIT_LIMIT: u32 = 255;
const BYTE_LIMIT: u32 = 255;

/// Literal model. Contexts come from the output decoded so far.
pub(super) struct LitModel {
    cm: Cm<LIT_INPUTS>,
}

impl LitModel {
    pub(super) fn new(count: usize) -> Self {
        let h = hashed_bits(count);
        Self {
            cm: Cm::new([h, 12, h, h], 4, LIT_LIMIT),
        }
    }

    /// Code the literal at `buf[op]`. `buf[..op]` is the output so far, `rep0` the most
    /// recent match offset and `run` the number of literals since the last match.
    /// The encoder passes the literal as `byte`; the decoder gets it back.
    #[inline(always)]
    pub(super) fn code<C: BitIo>(
        &mut self,
        io: &mut C,
        buf: &[u8],
        op: usize,
        rep0: usize,
        run: usize,
        byte: u8,
    ) -> u8 {
        let at = |back: usize| -> u32 {
            if back <= op {
                u32::from(buf[op - back])
            } else {
                0
            }
        };
        let (c1, c2, c3) = (at(1), at(2), at(3));
        let mb = at(rep0);
        let rp = run.min(3) as u32;
        // An order-1 input adds almost nothing next to these and costs a model per bit.
        let ctx = [
            c1 | c2 << 8,
            mb | rp << 8,
            mb | c1 << 8 | rp << 16,
            c1 | c2 << 8 | c3 << 16,
        ];
        self.cm.code_byte(io, ctx, rp as usize, byte)
    }
}

const BYTE_INPUTS: usize = 4;

fn byte_model(count: usize) -> Cm<BYTE_INPUTS> {
    let h = hashed_bits(count);
    Cm::new([6, h, h, h], 1, BYTE_LIMIT)
}

#[inline(always)]
fn byte_ctx(prev: &[u8], i: usize, side: u32) -> [u32; BYTE_INPUTS] {
    let at = |back: usize| -> u32 {
        if back <= i {
            u32::from(prev[i - back])
        } else {
            0
        }
    };
    let (c1, c2, c3) = (at(1), at(2), at(3));
    // Order 0, 2 and 3, and the side plane with order 1 (which also stands in for a
    // plain order-1 input).
    [0, c1 | c2 << 8, c1 | c2 << 8 | c3 << 16, side | c1 << 8]
}

/// Compress a token, offset or extras section. `side` (same length) gives each byte one
/// extra context byte, e.g. the matching byte of another plane.
pub(super) fn encode_bytes(data: &[u8], side: Option<&[u8]>) -> Vec<u8> {
    let mut m = byte_model(data.len());
    let mut enc = Encoder::new();
    for (i, &b) in data.iter().enumerate() {
        let s = side.map_or(0, |s| u32::from(s[i]));
        m.code_byte(&mut enc, byte_ctx(data, i, s), 0, b);
    }
    enc.finish()
}

/// Inverse of `encode_bytes`; `out` is exactly the section's symbol count.
pub(super) fn decode_bytes(payload: &[u8], out: &mut [u8], side: Option<&[u8]>) -> Result<()> {
    if let Some(s) = side {
        ensure!(s.len() >= out.len(), "tfz cm side plane too short");
    }
    let mut m = byte_model(out.len());
    let mut dec = Decoder::new(payload);
    for i in 0..out.len() {
        let s = side.map_or(0, |s| u32::from(s[i]));
        let b = m.code_byte(&mut dec, byte_ctx(out, i, s), 0, 0);
        out[i] = b;
    }
    dec.finish()
}

const EXTRAS_INPUTS: usize = 4;
/// A length extension is a LEB128 value of at most this many bytes.
const MAX_LEB_BYTES: u32 = 4;

/// Walk the token stream and code the extras bytes it implies, field by field, with
/// contexts from the token that owns the field. `data` is read by the encoder and filled
/// by the decoder; it must hold exactly the extras the tokens ask for.
fn code_extras<C: BitIo>(io: &mut C, tokens: &[u8], data: &mut [u8]) -> Result<()> {
    let h = hashed_bits(data.len());
    let mut m = Cm::<EXTRAS_INPUTS>::new([12, h, h, h], 1, BYTE_LIMIT);
    let mut pos = 0usize;
    // First byte of the last two fields of each type (literal run, match length).
    let mut hist = [[0u32; 2]; 2];
    for &t in tokens {
        let kind = u32::from(t >> 6);
        let lc = u32::from((t >> 3) & 7);
        let mc = u32::from(t & 7);
        for (ty, owns) in [lc == LIT_EXT as u32, mc == ML_EXT as u32]
            .into_iter()
            .enumerate()
        {
            if !owns {
                continue;
            }
            let ty32 = ty as u32;
            let (mut prev, mut first) = (0u32, 0u32);
            for j in 0..MAX_LEB_BYTES {
                ensure!(pos < data.len(), "tfz extras shorter than its tokens");
                let ctx = [
                    ty32 | kind << 1 | j << 3 | prev << 5,
                    ty32 | j << 1 | hist[ty][0] << 3 | prev << 11,
                    ty32 | kind << 1 | j << 3 | lc << 5 | mc << 8 | prev << 11,
                    ty32 | j << 1 | hist[ty][0] << 3 | hist[ty][1] << 11,
                ];
                let b = m.code_byte(io, ctx, 0, data[pos]);
                data[pos] = b;
                pos += 1;
                prev = u32::from(b);
                if j == 0 {
                    first = prev;
                }
                if b < 0x80 {
                    break;
                }
            }
            hist[ty][1] = hist[ty][0];
            hist[ty][0] = first;
        }
    }
    ensure!(pos == data.len(), "tfz extras longer than its tokens");
    Ok(())
}

/// Compress an extras section, using the tokens that own its fields as context.
/// Returns `None` if the extras do not match the tokens (never for an encoder's own
/// streams).
pub(super) fn encode_extras(tokens: &[u8], extras: &[u8]) -> Option<Vec<u8>> {
    let mut data = extras.to_vec();
    let mut enc = Encoder::new();
    code_extras(&mut enc, tokens, &mut data).ok()?;
    Some(enc.finish())
}

/// Inverse of `encode_extras`; `out` is exactly the section's symbol count.
pub(super) fn decode_extras(payload: &[u8], tokens: &[u8], out: &mut [u8]) -> Result<()> {
    let mut dec = Decoder::new(payload);
    code_extras(&mut dec, tokens, out)?;
    dec.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skewed(len: usize, mut x: u64) -> Vec<u8> {
        (0..len)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                // Mostly a slowly changing pattern, sometimes noise.
                if x.is_multiple_of(7) {
                    (x >> 32) as u8
                } else {
                    (i / 5 % 11) as u8
                }
            })
            .collect()
    }

    fn round_trip(data: &[u8], side: Option<&[u8]>) -> usize {
        let enc = encode_bytes(data, side);
        let mut out = vec![0u8; data.len()];
        decode_bytes(&enc, &mut out, side).unwrap();
        assert_eq!(out, data);
        enc.len()
    }

    #[test]
    fn bytes_round_trip_and_compress() {
        for len in [0, 1, 2, 31, 32, 255, 4096, 70_000] {
            let data = skewed(len, 5 + len as u64);
            let size = round_trip(&data, None);
            if len >= 4096 {
                assert!(size * 2 < len, "{len} -> {size}");
            }
        }
    }

    #[test]
    fn side_plane_is_used_and_required() {
        let side = skewed(20_000, 9);
        let data: Vec<u8> = side.iter().map(|&b| b.wrapping_mul(3)).collect();
        let with = round_trip(&data, Some(&side));
        let without = round_trip(&data, None);
        assert!(with < without, "{with} vs {without}");
        let enc = encode_bytes(&data, Some(&side));
        let mut out = vec![0u8; data.len()];
        assert!(decode_bytes(&enc, &mut out, Some(&side[..10])).is_err());
    }

    #[test]
    fn corrupt_streams_never_panic() {
        let data = skewed(30_000, 3);
        let enc = encode_bytes(&data, None);
        let mut out = vec![0u8; data.len()];
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..300 {
            let mut bad = enc.clone();
            for _ in 0..1 + x % 3 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = x as usize % bad.len();
                bad[at] ^= (x >> 32) as u8 | 1;
            }
            let _ = decode_bytes(&bad, &mut out, None);
            let _ = decode_bytes(&bad[..bad.len() / 2], &mut out, None);
        }
    }

    #[test]
    fn stream_length_must_match() {
        let data = skewed(5000, 1);
        let enc = encode_bytes(&data, None);
        let mut out = vec![0u8; data.len()];
        let mut long = enc.clone();
        long.push(0);
        assert!(decode_bytes(&long, &mut out, None).is_err());
        assert!(decode_bytes(&enc[..enc.len() - 1], &mut out, None).is_err());
        assert!(decode_bytes(&[], &mut out, None).is_err());
    }

    #[test]
    fn extras_follow_their_tokens() {
        // Tokens: literal-run extension, match extension, both, neither.
        let tokens: Vec<u8> = (0..2000u32)
            .map(|i| match i % 4 {
                0 => 0x38 | 3,
                1 => 4 << 3 | 7,
                2 => 0x38 | 7,
                _ => 0x40 | 1,
            })
            .collect();
        let mut extras = Vec::new();
        for i in 0..2000usize {
            let fields = match i % 4 {
                0 | 1 => 1,
                2 => 2,
                _ => 0,
            };
            for f in 0..fields {
                super::super::put_leb(&mut extras, (i * 37 + f * 1000) % 90_000);
            }
        }
        let enc = encode_extras(&tokens, &extras).unwrap();
        let mut out = vec![0u8; extras.len()];
        decode_extras(&enc, &tokens, &mut out).unwrap();
        assert_eq!(out, extras);
        // Fewer or more extras than the tokens ask for is an error either way.
        let mut short = vec![0u8; extras.len() - 1];
        assert!(decode_extras(&enc, &tokens, &mut short).is_err());
        let mut long = vec![0u8; extras.len() + 1];
        assert!(decode_extras(&enc, &tokens, &mut long).is_err());
        assert!(encode_extras(&tokens, &extras[..extras.len() - 1]).is_none());
    }
}
