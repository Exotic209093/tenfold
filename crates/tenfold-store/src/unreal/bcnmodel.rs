//! Context-mixing model of BCn blocks: codes one mip (BC1, BC3, BC4 or BC5) losslessly
//! with knowledge of the block layout and the 2-D neighbourhood.
//!
//! Blocks are visited in raster order. Each 8-byte half-block (colour or alpha) is coded
//! as fields:
//! - endpoints as `lo = min`, `hi = max` and the order bit (`e0 > e1`, the block's mode),
//!   so the mode is one decision and the values are order-free; `lo` is predicted from
//!   the left, upper and upper-left blocks (median predictor, per RGB565 component) and
//!   `hi` from `lo` plus the neighbours' endpoint gap; residuals are coded as a bucket
//!   (unary) plus low bits;
//! - selector indices per pixel, with the pixel value predicted from already decoded
//!   neighbouring pixels (inside the block and across block borders) projected onto the
//!   block's palette as the main context.
//!
//! Every decision is one binary arithmetic-coded bit predicted by six hashed context
//! counters mixed by a logistic mixer (the coder and counters of `tfz::cm`). Encoder
//! and decoder run the same `code_mip`, so they cannot drift apart. Work and memory are
//! linear in the mip size; a corrupt stream decodes to wrong bytes or an error.

use anyhow::{ensure, Result};

use super::texture::Bcn;
use crate::tfz::cm::{next_slot, BitIo, Decoder, Encoder, SQUASH, STRETCH};

/// Counters are stored XOR this value so a zeroed table starts at probability 1/2.
const SLOT_INIT: u32 = 1 << 31;
const INPUTS: usize = 7;
const LANES: usize = 8;
const LIMIT: u32 = 255;
const MIX_RATE: i32 = 10;
const MIX_SHIFT: u32 = 14;
const WEIGHT_LIMIT: i32 = 1 << 22;

/// Hashed context counters mixed by a weight set chosen per decision.
/// Sixteen counters on one cache line: the decisions of one context that share `node >> 4`.
#[derive(Clone, Copy)]
#[repr(align(64))]
struct Line([u32; 16]);

struct Mixer {
    tables: [Vec<Line>; INPUTS],
    shift: u32,
    weights: Vec<[i32; LANES]>,
}

impl Mixer {
    fn new(bits: u32, selectors: usize) -> Self {
        let init = 65536 * 3 / 2 / INPUTS as i32;
        Self {
            tables: std::array::from_fn(|_| vec![Line([0; 16]); 1 << bits]),
            shift: 32 - bits,
            weights: vec![[init; LANES]; selectors],
        }
    }

    /// The counter line of each input for contexts `ctx` and decision group `group`.
    #[inline(always)]
    fn lines(&self, ctx: &[u32; INPUTS], group: u32) -> [usize; INPUTS] {
        std::array::from_fn(|i| {
            let mut h = ctx[i]
                .wrapping_add(group.wrapping_mul(0x9E37_79B9))
                .wrapping_add(i as u32)
                .wrapping_mul(0x85EB_CA6B);
            h ^= h >> 15;
            h = h.wrapping_mul(0xC2B2_AE35);
            (h >> self.shift) as usize
        })
    }

    /// [`Self::at`] for decision `node`: line group `node >> 4`, slot `node & 15`.
    fn bit<C: BitIo>(
        &mut self,
        io: &mut C,
        bit: u32,
        ctx: &[u32; INPUTS],
        node: u32,
        sel: usize,
    ) -> u32 {
        let at = self.lines(ctx, node >> 4);
        self.at(io, bit, &at, node as usize & 15, sel)
    }

    /// Code `bit` (encoder) or decode it (decoder) with counter `slot` of lines `at`.
    #[inline(always)]
    fn at<C: BitIo>(
        &mut self,
        io: &mut C,
        bit: u32,
        at: &[usize; INPUTS],
        slot: usize,
        sel: usize,
    ) -> u32 {
        let mut st = [0i32; LANES];
        for ((s, table), &line) in st.iter_mut().zip(&self.tables).zip(at) {
            let v = table[line].0[slot] ^ SLOT_INIT;
            *s = i32::from(STRETCH[(v >> 20) as usize]);
        }
        st[INPUTS] = 256;
        let w = &mut self.weights[sel];
        let dot: i64 = w
            .iter()
            .zip(&st)
            .map(|(&w, &s)| i64::from(w) * i64::from(s))
            .sum();
        let d = (dot >> 16).clamp(-2047, 2047) as i32;
        let pr = u32::from(SQUASH[(d + 2048) as usize & 4095]);
        let bit = io.code(bit, pr.clamp(1, 4095));
        let err = (((bit as i32) << 12) - pr as i32) * MIX_RATE;
        for (w, &s) in w.iter_mut().zip(&st) {
            let nw = *w + ((s * err + (1 << (MIX_SHIFT - 1))) >> MIX_SHIFT);
            *w = nw.clamp(-WEIGHT_LIMIT, WEIGHT_LIMIT);
        }
        for (table, &line) in self.tables.iter_mut().zip(at) {
            let c = &mut table[line].0[slot];
            *c = next_slot(*c ^ SLOT_INIT, bit, LIMIT) ^ SLOT_INIT;
        }
        bit
    }

    /// Code `z < 2^bits` as a bucket `k` (bit length of `z`, unary) then the `k - 1` bits
    /// below its top bit. Selectors `sel0 .. sel0 + 10` are used.
    fn value<C: BitIo>(
        &mut self,
        io: &mut C,
        z: u32,
        bits: u32,
        ctx: &[u32; INPUTS],
        sel0: usize,
    ) -> (u32, u32) {
        let k_true = 32 - z.leading_zeros();
        let mut k = 0;
        let at = self.lines(ctx, 0);
        while k < bits {
            let more = self.at(
                io,
                u32::from(k_true > k),
                &at,
                1 + k as usize,
                sel0 + k.min(8) as usize,
            );
            if more == 0 {
                break;
            }
            k += 1;
        }
        if k <= 1 {
            return (k, k);
        }
        let mut acc = 1u32;
        let at = self.lines(ctx, 4 + k * 16);
        for b in (0..k - 1).rev() {
            let bit = if k <= 5 {
                self.at(io, (z >> b) & 1, &at, acc as usize, sel0 + 9)
            } else {
                self.bit(io, (z >> b) & 1, ctx, 64 + (k << 8) + acc, sel0 + 9)
            };
            acc = (acc << 1) | bit;
        }
        (acc, k)
    }
}

/// Signed quantised magnitude: 0, then 1..=5 positive, 9..=13 negative.
fn sgnq(v: i32) -> u32 {
    qmag(v) | u32::from(v < 0) << 3
}

/// Smallest and largest decoded value on the borders of the left and upper blocks.
fn border_range(n: &Near<'_, AlphaBlock>) -> (Option<i32>, Option<i32>) {
    let mut r: Option<(i32, i32)> = None;
    let l = n.l.map(|b| [b.px[3], b.px[7], b.px[11], b.px[15]]);
    let u = n.u.map(|b| [b.px[12], b.px[13], b.px[14], b.px[15]]);
    for v in l.into_iter().chain(u).flatten() {
        let v = i32::from(v);
        r = Some(r.map_or((v, v), |(a, b)| (a.min(v), b.max(v))));
    }
    (r.map(|r| r.0), r.map(|r| r.1))
}

fn med(a: i32, b: i32, c: i32) -> i32 {
    let (lo, hi) = (a.min(b), a.max(b));
    if c >= hi {
        lo
    } else if c <= lo {
        hi
    } else {
        a + b - c
    }
}

/// Median predictor over optional left, up and upper-left values.
fn predict(l: Option<i32>, u: Option<i32>, ul: Option<i32>) -> Option<i32> {
    match (l, u, ul) {
        (Some(l), Some(u), Some(ul)) => Some(med(l, u, ul)),
        (Some(l), Some(u), None) => Some((l + u + 1) >> 1),
        (Some(v), None, _) | (None, Some(v), _) => Some(v),
        (None, None, _) => None,
    }
}

fn zigzag(v: i32, bits: u32) -> u32 {
    let m = (1u32 << bits) - 1;
    let s = ((v as u32) << (32 - bits)) as i32 >> (32 - bits);
    ((s << 1) ^ (s >> 31)) as u32 & m
}

fn unzigzag(z: u32) -> i32 {
    (z >> 1) as i32 ^ -((z & 1) as i32)
}

/// Quantised magnitude: 0, 1, 2-3, 4-7, ... as 0..=5.
fn qmag(v: i32) -> u32 {
    (32 - v.unsigned_abs().leading_zeros()).min(5)
}

/// Per-block state of one alpha half kept for the neighbours.
#[derive(Clone, Copy, Default)]
struct AlphaBlock {
    lo: u8,
    d: u8,
    m: u8,
    klo: u8,
    kd: u8,
    px: [u8; 16],
    sur: [u8; 16],
}

/// Per-block state of one colour half kept for the neighbours.
#[derive(Clone, Copy, Default)]
struct ColourBlock {
    lo: [u8; 3],
    gap: [i8; 3],
    m: u8,
    k: [u8; 6],
    px: [[u8; 3]; 16],
    sur: [u8; 16],
}

const WIDTHS: [u32; 3] = [5, 6, 5];

fn rgb565(c: u16) -> [u8; 3] {
    [(c >> 11) as u8, ((c >> 5) & 63) as u8, (c & 31) as u8]
}

fn join565(f: [u8; 3]) -> u16 {
    (u16::from(f[0]) << 11) | (u16::from(f[1]) << 5) | u16::from(f[2])
}

fn expand(f: [u8; 3]) -> [i32; 3] {
    let r = i32::from(f[0]);
    let g = i32::from(f[1]);
    let b = i32::from(f[2]);
    [
        (r << 3) | (r >> 2),
        (g << 2) | (g >> 4),
        (b << 3) | (b >> 2),
    ]
}

fn alpha_palette(a0: u8, a1: u8) -> [u8; 8] {
    let (a, b) = (u32::from(a0), u32::from(a1));
    let mut p = [a0, a1, 0, 0, 0, 0, 0, 0];
    if a0 > a1 {
        for i in 1..7u32 {
            p[1 + i as usize] = (((7 - i) * a + i * b) / 7) as u8;
        }
    } else {
        for i in 1..5u32 {
            p[1 + i as usize] = (((5 - i) * a + i * b) / 5) as u8;
        }
        p[6] = 0;
        p[7] = 255;
    }
    p
}

fn colour_palette(e0: u16, e1: u16, four: bool) -> [[i32; 3]; 4] {
    let (a, b) = (expand(rgb565(e0)), expand(rgb565(e1)));
    let mut p = [a, b, [0; 3], [0; 3]];
    for c in 0..3 {
        if four {
            p[2][c] = (2 * a[c] + b[c]) / 3;
            p[3][c] = (a[c] + 2 * b[c]) / 3;
        } else {
            p[2][c] = (a[c] + b[c]) / 2;
        }
    }
    p
}

/// Index of the palette entry nearest to `v`, lowest index on ties.
fn nearest_alpha(p: &[u8; 8], v: i32) -> u32 {
    let mut best = (i32::MAX, 0);
    for (i, &e) in p.iter().enumerate() {
        let d = (i32::from(e) - v).abs();
        if d < best.0 {
            best = (d, i as u32);
        }
    }
    best.1
}

fn nearest_colour(p: &[[i32; 3]; 4], v: [i32; 3]) -> (u32, i32) {
    let mut best = (i32::MAX, 0);
    for (i, e) in p.iter().enumerate() {
        let d: i32 = (0..3).map(|c| (e[c] - v[c]).pow(2)).sum();
        if d < best.0 {
            best = (d, i as u32);
        }
    }
    (best.1, best.0)
}

/// Models for one half-block plane: endpoints and indices.
struct HalfModel {
    ends: Mixer,
    idx: Mixer,
}

const END_SELS: usize = 8 * 10;
const IDX_SELS: usize = 64;

impl HalfModel {
    fn new(bits: u32) -> Self {
        Self {
            ends: Mixer::new(bits, END_SELS),
            idx: Mixer::new(bits, IDX_SELS),
        }
    }
}

/// Neighbour blocks of the current one in a plane: left, up, upper-left.
struct Near<'a, T> {
    l: Option<&'a T>,
    u: Option<&'a T>,
    ul: Option<&'a T>,
}

/// Neighbouring decoded pixel values of pixel `j` of the current block (left, up,
/// upper-left), from the block itself (`cur`, pixels before `j`) or the neighbours.
fn pixel_near<T: Copy>(j: usize, cur: &[T; 16], n: &Near<'_, [T; 16]>) -> [Option<T>; 3] {
    let (x, y) = (j & 3, j >> 2);
    let left = if x > 0 {
        Some(cur[j - 1])
    } else {
        n.l.map(|b| b[j + 3])
    };
    let up = if y > 0 {
        Some(cur[j - 4])
    } else {
        n.u.map(|b| b[12 + x])
    };
    let ul = match (x > 0, y > 0) {
        (true, true) => Some(cur[j - 5]),
        (false, true) => n.l.map(|b| b[j - 1]),
        (true, false) => n.u.map(|b| b[11 + x]),
        (false, false) => n.ul.map(|b| b[15]),
    };
    [left, up, ul]
}

fn code_alpha<C: BitIo>(
    io: &mut C,
    m: &mut HalfModel,
    b: &mut [u8],
    n: &Near<'_, AlphaBlock>,
    h: u32,
    side: &[u8; 16],
) -> AlphaBlock {
    let (a0, a1) = (b[0], b[1]);
    let (lo, hi) = (a0.min(a1), a0.max(a1));
    let g = |f: fn(&AlphaBlock) -> u8| {
        (
            n.l.map(|b| i32::from(f(b))),
            n.u.map(|b| i32::from(f(b))),
            n.ul.map(|b| i32::from(f(b))),
        )
    };
    let nk =
        |f: fn(&AlphaBlock) -> u8| u32::from(n.l.map_or(7, f)) | u32::from(n.u.map_or(7, f)) << 3;
    let (bmin, bmax) = border_range(n);
    // lo
    let (pl, pu, pul) = g(|b| b.lo);
    let p_lo = predict(pl, pu, pul).unwrap_or(0);
    let ctx = [
        h,
        h | nk(|b| b.klo) << 4,
        h | (p_lo as u32 >> 3) << 4,
        h | u32::from(n.l.map_or(2, |b| b.m)) << 4 | u32::from(n.u.map_or(2, |b| b.m)) << 6,
        h | nk(|b| b.kd) << 4,
        h | (p_lo as u32) << 4 | nk(|b| b.klo) << 12,
        h | sgnq(bmin.map_or(0, |v| v - p_lo)) << 4 | u32::from(bmin.is_some()) << 8,
    ];
    let (z, klo) = m
        .ends
        .value(io, zigzag(i32::from(lo) - p_lo, 8), 8, &ctx, 0);
    let lo = (p_lo + unzigzag(z)) as u8;
    // hi - lo
    let (dl, du, dul) = g(|b| b.d);
    let p_d = predict(dl, du, dul).unwrap_or(0);
    let ctx = [
        h | 1 << 3,
        h | 1 << 3 | nk(|b| b.kd) << 4,
        h | 1 << 3 | (p_d as u32 >> 2) << 4,
        h | 1 << 3 | klo << 4 | (u32::from(lo) >> 4) << 8,
        h | 1 << 3 | (u32::from(lo) >> 2) << 4,
        h | 1 << 3 | (p_d as u32) << 4 | klo << 12,
        h | 1 << 3 | sgnq(bmin.zip(bmax).map_or(0, |(a, b)| b - a - p_d)) << 4 | klo << 8,
    ];
    let (z, kd) = m.ends.value(
        io,
        zigzag(i32::from(hi.wrapping_sub(lo)) - p_d, 8),
        8,
        &ctx,
        10,
    );
    let d = (p_d + unzigzag(z)) as u8;
    let hi = lo.wrapping_add(d);
    // order bit
    let mode = if d > 0 {
        let ctx = [
            h | 2 << 3,
            h | 2 << 3
                | u32::from(n.l.map_or(2, |b| b.m)) << 4
                | u32::from(n.u.map_or(2, |b| b.m)) << 6,
            h | 2 << 3 | qmag(i32::from(d)) << 4,
            h | 2 << 3 | (u32::from(lo) >> 5) << 4 | (u32::from(hi) >> 5) << 7,
            h | 2 << 3 | u32::from(lo == 0) << 4 | u32::from(hi == 255) << 5,
            h | 2 << 3 | kd << 4 | klo << 8,
            h | 2 << 3
                | u32::from(n.ul.map_or(2, |b| b.m)) << 4
                | u32::from(n.l.map_or(2, |b| b.m)) << 6
                | u32::from(n.u.map_or(2, |b| b.m)) << 8,
        ];
        m.ends.bit(io, u32::from(a0 > a1), &ctx, 0, 20) as u8
    } else {
        0
    };
    let (a0, a1) = if mode == 1 { (hi, lo) } else { (lo, hi) };
    b[0] = a0;
    b[1] = a1;
    // indices
    let pal = alpha_palette(a0, a1);
    let bits = u64::from_le_bytes([b[2], b[3], b[4], b[5], b[6], b[7], 0, 0]);
    let mut out = 0u64;
    let mut px = [0u8; 16];
    let mut idx = [8u8; 16];
    let mut sur = [8u8; 16];
    let px_near = Near {
        l: n.l.map(|b| &b.px),
        u: n.u.map(|b| &b.px),
        ul: n.ul.map(|b| &b.px),
    };
    let dq = qmag(i32::from(d));
    let six = u32::from(a0 <= a1);
    for j in 0..16 {
        let [l, u, ul] = pixel_near(j, &px, &px_near);
        let (l, u, ul) = (l.map(i32::from), u.map(i32::from), ul.map(i32::from));
        let pred = predict(l, u, ul);
        let (pi, err) = match pred {
            Some(v) => {
                let pi = nearest_alpha(&pal, v);
                (pi, qmag(i32::from(pal[pi as usize]) - v))
            }
            None => (8, 6),
        };
        let pil = l.map_or(8, |v| nearest_alpha(&pal, v));
        let piu = u.map_or(8, |v| nearest_alpha(&pal, v));
        let (x, y) = (j & 3, j >> 2);
        let il = if x > 0 { u32::from(idx[j - 1]) } else { 8 };
        let iu = if y > 0 { u32::from(idx[j - 4]) } else { 8 };
        let prev = |k: usize| if j >= k { u32::from(idx[j - k]) } else { 8 };
        let fine = match pred {
            Some(v) if d > 0 => {
                let steps = if six == 1 { 5 } else { 7 };
                let r = (v - i32::from(a0)) * steps * 4 / (i32::from(a1) - i32::from(a0));
                (r.clamp(-2, steps * 4 + 2) + 2) as u32
            }
            _ => 63,
        };
        let ctx = [
            h | pi << 2 | six << 6 | dq << 7,
            h | fine << 2 | six << 8 | dq << 9 | err.min(3) << 12,
            h | il << 2 | iu << 6 | six << 10 | u32::from(dq == 0) << 11,
            h | pil << 2 | piu << 6 | six << 10 | u32::from(dq == 0) << 11,
            h | (j as u32) << 2 | prev(1) << 6 | dq << 10,
            h | prev(1) << 2 | prev(2) << 6 | prev(4) << 10 | prev(5) << 14 | six << 18,
            h | u32::from(side[j]) << 2 | fine << 6 | six << 12 | u32::from(dq == 0) << 13,
        ];
        let sel = (usize::from(pred.is_some()) << 3 | dq.min(3) as usize) << 2;
        let t = (bits >> (3 * j)) as u32 & 7;
        let mut node = 1u32;
        let at = m.idx.lines(&ctx, 0);
        for k in (0..3).rev() {
            let bit = m.idx.at(
                io,
                (t >> k) & 1,
                &at,
                node as usize,
                sel + (2 - k as usize).min(3),
            );
            node = (node << 1) | bit;
        }
        let v = node & 7;
        idx[j] = v as u8;
        px[j] = pal[v as usize];
        sur[j] = pred.map_or(8, |p| sgnq(i32::from(px[j]) - p).min(15) as u8);
        out |= u64::from(v) << (3 * j);
    }
    b[2..8].copy_from_slice(&out.to_le_bytes()[..6]);
    AlphaBlock {
        lo,
        d,
        m: mode,
        klo: klo as u8,
        kd: kd as u8,
        px,
        sur,
    }
}

fn code_colour<C: BitIo>(
    io: &mut C,
    m: &mut HalfModel,
    b: &mut [u8],
    n: &Near<'_, ColourBlock>,
    h: u32,
    always_four: bool,
    side: &[u8; 16],
) -> ColourBlock {
    let e0 = u16::from_le_bytes([b[0], b[1]]);
    let e1 = u16::from_le_bytes([b[2], b[3]]);
    let (lo_t, hi_t) = (rgb565(e0.min(e1)), rgb565(e0.max(e1)));
    let mut lo = [0u8; 3];
    let mut hi = [0u8; 3];
    let mut gap = [0i8; 3];
    let mut k = [0u8; 6];
    let nk =
        |i: usize| u32::from(n.l.map_or(7, |b| b.k[i])) | u32::from(n.u.map_or(7, |b| b.k[i])) << 3;
    let modes = u32::from(n.l.map_or(2, |b| b.m)) | u32::from(n.u.map_or(2, |b| b.m)) << 2;
    let mut zs = 15u32;
    let mut zlo = [0u32; 3];
    for c in 0..3 {
        let bits = WIDTHS[c];
        let p = predict(
            n.l.map(|b| i32::from(b.lo[c])),
            n.u.map(|b| i32::from(b.lo[c])),
            n.ul.map(|b| i32::from(b.lo[c])),
        )
        .unwrap_or(0);
        let f = (c as u32) << 3 | h;
        let prevk = if c > 0 { u32::from(k[c - 1]) } else { 7 };
        let ctx = [
            f,
            f | nk(c) << 5,
            f | prevk << 5 | (p as u32 >> 2) << 8,
            f | modes << 5 | prevk << 9,
            f | prevk << 5 | if c == 2 { u32::from(k[0]) << 8 } else { 0 },
            f | (p as u32) << 5 | nk(c) << 11,
            f | zs.min(15) << 5 | nk(c) << 9,
        ];
        let z = zigzag(i32::from(lo_t[c]) - p, bits);
        let (z, kk) = m.ends.value(io, z, bits, &ctx, 10 * c);
        lo[c] = ((p + unzigzag(z)) as u32 & ((1 << bits) - 1)) as u8;
        k[c] = kk as u8;
        zs = z;
        zlo[c] = z;
    }
    for c in 0..3 {
        let bits = WIDTHS[c];
        let pg = predict(
            n.l.map(|b| i32::from(b.gap[c])),
            n.u.map(|b| i32::from(b.gap[c])),
            n.ul.map(|b| i32::from(b.gap[c])),
        )
        .unwrap_or(0);
        let p = i32::from(lo[c]) + pg;
        let f = (3 + c as u32) << 3 | h;
        let prevk = u32::from(k[2 + c]);
        let ctx = [
            f,
            f | nk(3 + c) << 5,
            f | prevk << 5 | qmag(pg) << 8,
            f | modes << 5 | u32::from(k[c]) << 9,
            f | prevk << 5 | if c > 0 { u32::from(k[3]) << 8 } else { 0 },
            f | (pg as u32 & 0x7F) << 5 | prevk << 12,
            f | zlo[c].min(15) << 5 | prevk << 9 | u32::from(k[c]) << 12,
        ];
        let z = zigzag(i32::from(hi_t[c]) - p, bits);
        let (z, kk) = m.ends.value(io, z, bits, &ctx, 30 + 10 * c);
        hi[c] = ((p + unzigzag(z)) as u32 & ((1 << bits) - 1)) as u8;
        gap[c] = (i32::from(hi[c]) - i32::from(lo[c])) as i8;
        k[3 + c] = kk as u8;
    }
    let (lo16, hi16) = (join565(lo), join565(hi));
    let mode = if lo16 != hi16 {
        let ctx = [
            h | 7 << 3,
            h | 7 << 3 | modes << 5,
            h | 7 << 3 | u32::from(lo16 < hi16) << 5,
            h | 7 << 3 | (u32::from(k[3]) + u32::from(k[4]) + u32::from(k[5])) << 5,
            h | 7 << 3 | modes << 5 | u32::from(lo16 == 0) << 9,
            h | 7 << 3 | modes << 5 | u32::from(k[0]) << 9 | u32::from(k[3]) << 12,
            h | 7 << 3 | u32::from(n.ul.map_or(2, |b| b.m)) << 5 | modes << 7,
        ];
        m.ends.bit(io, u32::from(e0 > e1), &ctx, 0, 70) as u8
    } else {
        0
    };
    let (e0, e1) = if mode == 1 {
        (hi16, lo16)
    } else {
        (lo16, hi16)
    };
    b[..2].copy_from_slice(&e0.to_le_bytes());
    b[2..4].copy_from_slice(&e1.to_le_bytes());
    let four = always_four || e0 > e1;
    let pal = colour_palette(e0, e1, four);
    let spread: i32 = (0..3).map(|c| (pal[0][c] - pal[1][c]).abs()).sum();
    let dq = qmag(spread);
    let bits = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let mut out = 0u32;
    let mut px = [[0u8; 3]; 16];
    let mut idx = [4u8; 16];
    let px_near = Near {
        l: n.l.map(|b| &b.px),
        u: n.u.map(|b| &b.px),
        ul: n.ul.map(|b| &b.px),
    };
    let fm = u32::from(four);
    let axis: [i32; 3] = std::array::from_fn(|c| pal[1][c] - pal[0][c]);
    let den: i32 = axis.iter().map(|a| a * a).sum();
    let mut sur = [8u8; 16];
    for j in 0..16 {
        let [l, u, ul] = pixel_near(j, &px, &px_near);
        let chan = |o: Option<[u8; 3]>, c: usize| o.map(|v| i32::from(v[c]));
        let pred = match (
            predict(chan(l, 0), chan(u, 0), chan(ul, 0)),
            predict(chan(l, 1), chan(u, 1), chan(ul, 1)),
            predict(chan(l, 2), chan(u, 2), chan(ul, 2)),
        ) {
            (Some(r), Some(g), Some(b)) => Some([r, g, b]),
            _ => None,
        };
        let (pi, err) = match pred {
            Some(v) => {
                let (pi, d) = nearest_colour(&pal, v);
                (pi, qmag(d >> 2))
            }
            None => (4, 7),
        };
        let near_of =
            |o: Option<[u8; 3]>| o.map_or(4, |v| nearest_colour(&pal, v.map(i32::from)).0);
        let (pil, piu) = (near_of(l), near_of(u));
        let (x, y) = (j & 3, j >> 2);
        let il = if x > 0 { u32::from(idx[j - 1]) } else { 4 };
        let iu = if y > 0 { u32::from(idx[j - 4]) } else { 4 };
        let prev = |k: usize| if j >= k { u32::from(idx[j - k]) } else { 4 };
        let fine = match pred {
            Some(v) if den > 0 => {
                let steps = if four { 3 } else { 2 };
                let num: i32 = (0..3).map(|c| (v[c] - pal[0][c]) * axis[c]).sum();
                let r = num * steps * 4 / den;
                (r.clamp(-2, steps * 4 + 2) + 2) as u32
            }
            _ => 63,
        };
        let ctx = [
            h | pi << 2 | fm << 5 | dq << 6,
            h | fine << 2 | fm << 8 | dq << 9 | err.min(3) << 12,
            h | il << 2 | iu << 5 | fm << 8 | u32::from(dq == 0) << 9,
            h | pil << 2 | piu << 5 | fm << 8 | u32::from(dq == 0) << 9,
            h | (j as u32) << 2 | prev(1) << 6 | dq << 9,
            h | prev(1) << 2 | prev(2) << 5 | prev(4) << 8 | prev(5) << 11 | fm << 14,
            h | u32::from(side[j]) << 2 | fine << 6 | fm << 12 | u32::from(dq == 0) << 13,
        ];
        let sel = (usize::from(pred.is_some()) << 3 | dq.min(3) as usize) << 2;
        let t = (bits >> (2 * j)) & 3;
        let at = m.idx.lines(&ctx, 0);
        let hi_bit = m.idx.at(io, t >> 1, &at, 1, sel);
        let lo_bit = m.idx.at(
            io,
            t & 1,
            &at,
            2 + hi_bit as usize,
            sel + 1 + hi_bit as usize,
        );
        let v = hi_bit << 1 | lo_bit;
        idx[j] = v as u8;
        let c = pal[v as usize];
        px[j] = [c[0] as u8, c[1] as u8, c[2] as u8];
        sur[j] = pred.map_or(8, |p| {
            sgnq((0..3).map(|c| i32::from(px[j][c]) - p[c]).sum()).min(15) as u8
        });
        out |= v << (2 * j);
    }
    b[4..8].copy_from_slice(&out.to_le_bytes());
    ColourBlock {
        lo,
        gap,
        m: mode,
        k,
        px,
        sur,
    }
}

/// Plane layout of a format: (is colour, byte offset) per half.
fn halves(kind: Bcn) -> &'static [(bool, usize)] {
    match kind {
        Bcn::Bc1 => &[(true, 0)],
        Bcn::Bc3 => &[(false, 0), (true, 8)],
        Bcn::Bc4 => &[(false, 0)],
        Bcn::Bc5 => &[(false, 0), (false, 8)],
    }
}

fn table_bits(len: usize) -> u32 {
    let log = usize::BITS - len.max(1).leading_zeros();
    log.saturating_sub(7).clamp(8, 13)
}

/// Run the model over `data` (BCn blocks, `blocks_x` per row, then any ragged tail):
/// the encoder passes the mip and gets it back unchanged, the decoder passes any bytes
/// of the right length and gets the decoded mip.
fn code_mip<C: BitIo>(io: &mut C, kind: Bcn, blocks_x: usize, data: &mut [u8]) {
    let bb = kind.block_bytes();
    let n = data.len() / bb;
    let w = blocks_x.max(1);
    let hs = halves(kind);
    let bits = table_bits(data.len());
    let mut models: Vec<HalfModel> = hs.iter().map(|_| HalfModel::new(bits)).collect();
    let mut alpha_rows = [
        vec![AlphaBlock::default(); w],
        vec![AlphaBlock::default(); w],
    ];
    let mut alpha_rows2 = [
        vec![AlphaBlock::default(); w],
        vec![AlphaBlock::default(); w],
    ];
    let mut colour_rows = [
        vec![ColourBlock::default(); w],
        vec![ColourBlock::default(); w],
    ];
    for i in 0..n {
        let (x, y) = (i % w, i / w);
        let cur = y & 1;
        let blk = &mut data[i * bb..(i + 1) * bb];
        let mut side = [8u8; 16];
        for (hi, &(colour, off)) in hs.iter().enumerate() {
            let half = &mut blk[off..off + 8];
            let h = hi as u32;
            if colour {
                let [r0, r1] = &mut colour_rows;
                let (cur_row, prev_row) = if cur == 0 { (r0, &*r1) } else { (r1, &*r0) };
                let near = Near {
                    l: (x > 0).then(|| &cur_row[x - 1]),
                    u: (y > 0).then(|| &prev_row[x]),
                    ul: (x > 0 && y > 0).then(|| &prev_row[x - 1]),
                };
                let s = code_colour(io, &mut models[hi], half, &near, h, kind != Bcn::Bc1, &side);
                side = s.sur;
                cur_row[x] = s;
            } else {
                let rows = if hi == 0 {
                    &mut alpha_rows
                } else {
                    &mut alpha_rows2
                };
                let [r0, r1] = rows;
                let (cur_row, prev_row) = if cur == 0 { (r0, &*r1) } else { (r1, &*r0) };
                let near = Near {
                    l: (x > 0).then(|| &cur_row[x - 1]),
                    u: (y > 0).then(|| &prev_row[x]),
                    ul: (x > 0 && y > 0).then(|| &prev_row[x - 1]),
                };
                let s = code_alpha(io, &mut models[hi], half, &near, h, &side);
                side = s.sur;
                cur_row[x] = s;
            }
        }
    }
    // Ragged tail: plain bytes.
    let tail = &mut data[n * bb..];
    if !tail.is_empty() {
        let m = &mut models[0].ends;
        let mut last = 0u32;
        for byte in tail.iter_mut() {
            let ctx = [0xFFFF, last, 0, 0, 0, 0, 0];
            let mut node = 1u32;
            for k in (0..8).rev() {
                let bit = m.bit(io, u32::from(*byte >> k) & 1, &ctx, 256 + node, 79);
                node = (node << 1) | bit;
            }
            *byte = node as u8;
            last = u32::from(*byte) | 0x1_0000;
        }
    }
}

/// Compress one mip: the arithmetic-coded stream.
pub fn encode(kind: Bcn, blocks_x: usize, mip: &[u8]) -> Vec<u8> {
    let mut data = mip.to_vec();
    let mut enc = Encoder::new();
    code_mip(&mut enc, kind, blocks_x, &mut data);
    debug_assert_eq!(data, mip);
    enc.finish()
}

/// Inverse of [`encode`]: `out` is exactly the mip's length.
pub fn decode(kind: Bcn, blocks_x: usize, stream: &[u8], out: &mut [u8]) -> Result<()> {
    ensure!(stream.len() >= 4, "bcn model stream too short");
    let mut dec = Decoder::new(stream);
    code_mip(&mut dec, kind, blocks_x, out);
    dec.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u8 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as u8
    }

    #[test]
    fn round_trips_random_and_ragged() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            for len in [0usize, 5, 16, 160, 4099] {
                for w in [0usize, 1, 3, 16] {
                    let mut s = len as u64 + 3;
                    let src: Vec<u8> = (0..len).map(|_| lcg(&mut s)).collect();
                    let enc = encode(kind, w, &src);
                    let mut out = vec![0u8; len];
                    decode(kind, w, &enc, &mut out).unwrap();
                    assert_eq!(out, src, "{kind:?} {len} {w}");
                }
            }
        }
    }

    #[test]
    fn texture_like_blocks_shrink_and_round_trip() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            let src = crate::unreal::synth::bcn_blocks(kind, 64 * 64, 5);
            let enc = encode(kind, 64, &src);
            assert!(
                enc.len() < src.len(),
                "{kind:?}: {} !< {}",
                enc.len(),
                src.len()
            );
            // (Synthetic endpoints repeat along memory order, which LZ finds and the
            // 2-D model does not, so no comparison with planes + tfz here: the real-data
            // numbers are in docs/unreal-format.md.)
            let mut out = vec![0u8; src.len()];
            decode(kind, 64, &enc, &mut out).unwrap();
            assert_eq!(out, src);
        }
    }

    #[test]
    fn corrupt_streams_never_panic() {
        let src = crate::unreal::synth::bcn_blocks(Bcn::Bc3, 32 * 32, 2);
        let enc = encode(Bcn::Bc3, 32, &src);
        let mut out = vec![0u8; src.len()];
        // A stream must be consumed exactly.
        let mut long = enc.clone();
        long.push(0);
        assert!(decode(Bcn::Bc3, 32, &long, &mut out).is_err());
        assert!(decode(Bcn::Bc3, 32, &enc[..enc.len() - 1], &mut out).is_err());
        assert!(decode(Bcn::Bc3, 32, &[], &mut out).is_err());
        let mut s = 11u64;
        for _ in 0..200 {
            let mut bad = enc.clone();
            let at = (lcg(&mut s) as usize * 251 + lcg(&mut s) as usize) % bad.len();
            bad[at] ^= lcg(&mut s) | 1;
            let _ = decode(Bcn::Bc3, 32, &bad, &mut out);
            // Wrong kind or row width: wrong bytes or an error.
            let _ = decode(Bcn::Bc5, 7, &bad, &mut out);
        }
    }
}
