//! Price-based ("optimal") parsing for the high tfz levels (6-9).
//!
//! A first lazy parse supplies symbol statistics; from them every choice gets a price
//! in 1/16-bit units. The parser then walks the block in windows of `WINDOW` bytes and
//! runs a shortest-path search over "literal" and "match of length l" edges, tracking
//! the repeat-offset state along each path, and emits the cheapest path.

use super::{
    update_reps, Found, Matcher, Params, Streams, INITIAL_REPS, LIT_EXT, MIN_MATCH, ML_EXT,
};

const WINDOW: usize = 4096;

/// Price tables in 1/16 bit.
pub(super) struct Prices {
    lit: [u32; 256],
    /// Order-1 literal prices indexed `prev << 8 | byte`, for the context-mixing levels
    /// (their literal coder sees the previous byte). Empty for the Huffman levels.
    lit1: Vec<u32>,
    /// Token price marginalised over the literal-run field: index kind * 8 + match code.
    tok: [u32; 32],
    lo: [u32; 256],
    hi: [u32; 256],
    top: [u32; 256],
    ext_byte: u32,
}

fn price_table(counts: &[u64], len: usize) -> Vec<u32> {
    let total: f64 = counts.iter().sum::<u64>() as f64 + len as f64;
    counts
        .iter()
        .map(|&c| (-(((c as f64) + 1.0) / total).log2() * 16.0).round() as u32)
        .collect()
}

fn byte_prices(data: &[u8]) -> [u32; 256] {
    let mut c = [0u64; 256];
    for &b in data {
        c[b as usize] += 1;
    }
    price_table(&c, 256).try_into().expect("256")
}

/// Weight of the order-0 distribution when an order-1 context has few samples.
const ORDER1_PRIOR: f64 = 3.0;

/// Literal prices conditioned on the previous output byte, learnt from the literals of a
/// first parse (`st` over `src`). The context-mixing literal coder spends much less than
/// an order-1 model, and a match carries costs the price model misses, so the prices are
/// scaled down by `scale` (found empirically; the best value depends on the data).
fn order1_prices(st: &Streams, src: &[u8], wide: bool, scale: f64) -> Vec<u32> {
    let mut c0 = [0u64; 256];
    for &b in &st.lits {
        c0[b as usize] += 1;
    }
    let total0 = st.lits.len() as f64 + 256.0;
    let mut c1 = vec![0u32; 1 << 16];
    let mut tot1 = [0u32; 256];
    super::for_each_literal(st, wide, src.len(), |pos, _, _| {
        let prev = if pos > 0 { src[pos - 1] } else { 0 } as usize;
        c1[prev << 8 | src[pos] as usize] += 1;
        tot1[prev] += 1;
    });
    let mut out = vec![0u32; 1 << 16];
    for prev in 0..256 {
        for b in 0..256 {
            let p0 = (c0[b] as f64 + 1.0) / total0;
            let p = (f64::from(c1[prev << 8 | b]) + ORDER1_PRIOR * p0)
                / (f64::from(tot1[prev]) + ORDER1_PRIOR);
            out[prev << 8 | b] = (-p.log2() * 16.0 * scale).round() as u32;
        }
    }
    out
}

impl Prices {
    #[inline]
    fn lit_cost(&self, prev: u8, byte: u8) -> u32 {
        if self.lit1.is_empty() {
            self.lit[byte as usize]
        } else {
            self.lit1[(prev as usize) << 8 | byte as usize]
        }
    }

    pub(super) fn from_streams(st: &Streams, ctx: Option<(&[u8], bool, f64)>) -> Self {
        let mut tok = [0u64; 32];
        for &t in &st.tokens {
            tok[((t >> 6) as usize) * 8 + (t & 7) as usize] += 1;
        }
        let ext_byte = if st.extras.is_empty() {
            8 * 16
        } else {
            let p = byte_prices(&st.extras);
            let mut c = [0u64; 256];
            for &b in &st.extras {
                c[b as usize] += 1;
            }
            let sum: u64 = (0..256).map(|s| c[s] * u64::from(p[s])).sum();
            (sum / st.extras.len() as u64) as u32
        };
        Self {
            lit: byte_prices(&st.lits),
            lit1: ctx.map_or_else(Vec::new, |(src, wide, scale)| {
                order1_prices(st, src, wide, scale)
            }),
            tok: price_table(&tok, 32).try_into().expect("32"),
            lo: byte_prices(&st.off_lo),
            hi: byte_prices(&st.off_hi),
            top: byte_prices(&st.off_top),
            ext_byte,
        }
    }

    #[inline]
    fn offset(&self, kind: u8, off: usize, wide: bool) -> u32 {
        if kind != 0 {
            return 0;
        }
        let top = if wide { self.top[(off >> 16) & 255] } else { 0 };
        self.lo[off & 255] + self.hi[(off >> 8) & 255] + top
    }

    #[inline]
    fn token_and_length(&self, kind: u8, len: usize) -> u32 {
        let m = len - MIN_MATCH;
        let k = kind as usize * 8;
        if m < ML_EXT {
            self.tok[k + m]
        } else {
            let mut v = m - ML_EXT;
            let mut bytes = 1;
            while v >= 0x80 {
                v >>= 7;
                bytes += 1;
            }
            self.tok[k + ML_EXT] + self.ext_byte * bytes
        }
    }
}

#[inline]
fn rep_kind(reps: &[usize; 3], off: usize) -> u8 {
    match reps.iter().position(|&r| r == off) {
        Some(k) => k as u8 + 1,
        None => 0,
    }
}

/// Parse `src[start..]` with price-based decisions; `src[..start]` is history (a
/// dictionary) that matches may reach into. `nice` is the match length that is taken
/// immediately without searching further (it also bounds the window overhang).
pub(super) fn parse(
    src: &[u8],
    p: Params,
    pr: &Prices,
    wide: bool,
    start: usize,
) -> (Streams, u32) {
    let nice = p.nice;
    let end = src.len() - MIN_MATCH;
    let mut m = Matcher::new(src, p);
    m.insert_below(start);
    let mut st = Streams::default();
    let mut seqs = 0u32;
    let mut reps = INITIAL_REPS;
    let mut anchor = start;
    let mut pos = start;

    // Token + length price for each repeat kind and match length.
    let stride = nice + 1;
    let mut len_price = vec![0u32; 4 * stride];
    for kind in 0..4u8 {
        for l in MIN_MATCH..=nice {
            len_price[kind as usize * stride + l] = pr.token_and_length(kind, l);
        }
    }

    let cap = WINDOW + nice + 1;
    let mut cost = vec![u32::MAX; cap];
    // (from offset in window, match length or 0 for a literal, match offset)
    let mut edge = vec![(0u32, 0u32, 0u32); cap];
    let mut rstate = vec![[0usize; 3]; cap];
    let mut cands: Vec<Found> = Vec::new();
    let mut path: Vec<(usize, usize, usize)> = Vec::new();

    while pos < end {
        let lim = (pos + WINDOW).min(end);
        cost.fill(u32::MAX);
        cost[0] = 0;
        rstate[0] = reps;
        let mut stop = lim;
        let mut long: Option<Found> = None;

        for (i, &byte) in src.iter().enumerate().take(lim).skip(pos) {
            let k = i - pos;
            let c = cost[k];
            let r = rstate[k];
            let prev = if i > 0 { src[i - 1] } else { 0 };
            let lc = c + pr.lit_cost(prev, byte);
            if lc < cost[k + 1] {
                cost[k + 1] = lc;
                edge[k + 1] = (k as u32, 0, 0);
                rstate[k + 1] = r;
            }
            m.find_all(i, &r, &mut cands);
            if let Some(last) = cands.last() {
                if last.len >= nice {
                    stop = i;
                    long = Some(*last);
                    break;
                }
            }
            let mut from_len = MIN_MATCH;
            for f in &cands {
                let kind = rep_kind(&r, f.off);
                let base = c + pr.offset(kind, f.off, wide);
                let mut relax = |l: usize| {
                    let t = base + len_price[kind as usize * stride + l];
                    let kk = k + l;
                    if t < cost[kk] {
                        cost[kk] = t;
                        edge[kk] = (k as u32, l as u32, f.off as u32);
                        let mut nr = r;
                        update_reps(&mut nr, kind, f.off);
                        rstate[kk] = nr;
                    }
                };
                // Every length is priced up to `dense`; beyond that only the full length.
                // The same match, shifted, is found again at the next positions.
                let dense_end = f.len.min(p.dense);
                for l in from_len..=dense_end {
                    relax(l);
                }
                if f.len > dense_end.max(from_len - 1) {
                    relax(f.len);
                }
                from_len = f.len + 1;
            }
        }

        // Walk the cheapest path back from `stop` and emit it in order.
        path.clear();
        let mut k = stop - pos;
        while k > 0 {
            let (from, l, off) = edge[k];
            if l > 0 {
                path.push((pos + from as usize, l as usize, off as usize));
            }
            k = from as usize;
        }
        for &(at, l, off) in path.iter().rev() {
            st.emit(src, anchor, at, Found { len: l, off }, &mut reps, wide);
            seqs += 1;
            anchor = at + l;
        }
        pos = stop;
        if let Some(f) = long {
            st.emit(src, anchor, pos, f, &mut reps, wide);
            seqs += 1;
            pos += f.len;
            anchor = pos;
            m.insert_after_match(pos, f.len);
        }
    }
    st.lits.extend_from_slice(&src[anchor..]);
    // LIT_EXT is part of the token layout the prices assume.
    debug_assert_eq!(LIT_EXT, 7);
    (st, seqs)
}
