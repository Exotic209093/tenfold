//! Reversible planar transform for BC1/BC3/BC4/BC5 block data.
//!
//! A BCn stream interleaves, per 4x4 block, two endpoints with 2 or 3 bit selector
//! indices. LZ and order-0 Huffman see that as near-random bytes. The transform turns
//! each 8-byte half-block (colour or alpha) into planes: the two endpoints, predicted
//! from the neighbouring block per RGB565 component and zigzag coded, as byte planes,
//! followed by the selector bytes. The output has exactly the input length and the
//! transform is bijective for any bytes, valid BCn or not.

use anyhow::{ensure, Result};

use super::texture::Bcn;

/// Which earlier block predicts the endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pred {
    None,
    /// Previous block in memory order.
    Left,
    /// Block one row up (previous block in the first row).
    Up,
}

/// How the second endpoint is coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Second {
    /// Difference from the neighbour's second endpoint.
    Neighbour,
    /// Difference from this block's first endpoint.
    FromFirst,
    /// First endpoint plus the neighbour's endpoint gap.
    Gap,
    /// Not predicted: the second endpoint is stored as is.
    Raw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub pred: Pred,
    pub second: Second,
    /// Predict RGB565 endpoints per R5/G6/B5 component (otherwise as 16-bit values).
    pub split_rgb: bool,
    /// Map signed residuals to small unsigned values (0, -1, 1, -2, ...).
    pub zigzag: bool,
    /// Selector bytes in one plane per byte position (otherwise block-major).
    pub index_planes: bool,
}

impl Mode {
    /// Pure plane separation with no prediction: endpoint bytes become planes, selector
    /// bytes stay block-major. Measured best on ARK textures (prediction and zigzag add
    /// nothing on top), and a plain byte permutation, so it decodes fast. This is the
    /// mode the store uses.
    pub const PLANES: Mode = Mode {
        pred: Pred::None,
        second: Second::Neighbour,
        split_rgb: false,
        zigzag: false,
        index_planes: false,
    };
}

/// One 8-byte half-block: two endpoints then selector bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Half {
    Colour,
    Alpha,
}

impl Half {
    /// Bit widths of the components of one endpoint, most significant first.
    fn widths(self, split: bool) -> &'static [u32] {
        match (self, split) {
            (Half::Colour, true) => &[5, 6, 5],
            (Half::Colour, false) => &[16],
            (Half::Alpha, _) => &[8],
        }
    }

    /// Bytes per endpoint word.
    fn word_bytes(self) -> usize {
        match self {
            Half::Colour => 2,
            Half::Alpha => 1,
        }
    }

    fn index_bytes(self) -> usize {
        match self {
            Half::Colour => 4,
            Half::Alpha => 6,
        }
    }

    fn read_word(self, b: &[u8]) -> u32 {
        match self {
            Half::Colour => u32::from(u16::from_le_bytes([b[0], b[1]])),
            Half::Alpha => u32::from(b[0]),
        }
    }
}

/// Split an endpoint word into components, most significant first.
fn split_word(mut w: u32, widths: &[u32]) -> [u32; 3] {
    let mut f = [0u32; 3];
    for (k, &bits) in widths.iter().enumerate().rev() {
        f[k] = w & mask(bits);
        w >>= bits;
    }
    f
}

fn join_word(f: &[u32], widths: &[u32]) -> u32 {
    widths
        .iter()
        .zip(f)
        .fold(0, |w, (&bits, &c)| (w << bits) | c)
}

/// Components of both endpoints of a block: first endpoint's, then second's.
fn components(e0: u32, e1: u32, widths: &[u32]) -> [u32; 6] {
    let (a, b) = (split_word(e0, widths), split_word(e1, widths));
    let pair = widths.len();
    let mut f = [0u32; 6];
    f[..pair].copy_from_slice(&a[..pair]);
    f[pair..2 * pair].copy_from_slice(&b[..pair]);
    f
}

fn mask(bits: u32) -> u32 {
    (1u32 << bits) - 1
}

fn zigzag(v: u32, bits: u32) -> u32 {
    let s = ((v << (32 - bits)) as i32) >> (32 - bits);
    (((s << 1) ^ (s >> 31)) as u32) & mask(bits)
}

fn unzigzag(z: u32, bits: u32) -> u32 {
    ((z >> 1) ^ (z & 1).wrapping_neg()) & mask(bits)
}

fn halves(kind: Bcn) -> &'static [(Half, usize)] {
    match kind {
        Bcn::Bc1 => &[(Half::Colour, 0)],
        Bcn::Bc3 => &[(Half::Alpha, 0), (Half::Colour, 8)],
        Bcn::Bc4 => &[(Half::Alpha, 0)],
        Bcn::Bc5 => &[(Half::Alpha, 0), (Half::Alpha, 8)],
    }
}

/// Earlier block used as predictor for block `i`, if any.
fn neighbour(i: usize, width: usize, pred: Pred) -> Option<usize> {
    match pred {
        Pred::None => None,
        Pred::Left => i.checked_sub(1),
        Pred::Up => i.checked_sub(width.max(1)).or_else(|| i.checked_sub(1)),
    }
}

/// Prediction for component `k` (0..2*pair, first endpoint then second) of a block whose
/// first-endpoint components so far are `cur`, given decoded earlier blocks `f`.
fn predict(
    f: &[[u32; 6]],
    cur: &[u32; 6],
    nb: Option<usize>,
    k: usize,
    pair: usize,
    second: Second,
) -> u32 {
    let n = |idx: usize| nb.map_or(0, |j| f[j][idx]);
    if k < pair {
        return n(k);
    }
    let first = cur[k - pair];
    match second {
        Second::Neighbour => n(k),
        Second::FromFirst => first,
        Second::Gap => first.wrapping_add(n(k)).wrapping_sub(n(k - pair)),
        Second::Raw => 0,
    }
}

/// Transform `src` (BCn data of `blocks_x` blocks per row) into planes. Trailing bytes
/// that do not fill a block are copied unchanged. Same length as the input.
pub fn forward(kind: Bcn, blocks_x: usize, mode: Mode, src: &[u8]) -> Vec<u8> {
    if mode == Mode::PLANES {
        return forward_planes(kind, src);
    }
    forward_generic(kind, blocks_x, mode, src)
}

/// [`Mode::PLANES`] as a straight byte permutation.
fn forward_planes(kind: Bcn, src: &[u8]) -> Vec<u8> {
    let bb = kind.block_bytes();
    let n = src.len() / bb;
    let blocks = src[..n * bb].chunks_exact(bb);
    let mut out = Vec::with_capacity(src.len());
    for &(half, off) in halves(kind) {
        let ends = 2 * half.word_bytes();
        for p in 0..ends {
            out.extend(blocks.clone().map(|b| b[off + p]));
        }
        for b in blocks.clone() {
            out.extend_from_slice(&b[off + ends..off + 8]);
        }
    }
    out.extend_from_slice(&src[n * bb..]);
    out
}

fn inverse_planes(kind: Bcn, data: &[u8], out: &mut [u8]) -> Result<()> {
    let bb = kind.block_bytes();
    let n = data.len() / bb;
    let mut pos = 0;
    for &(half, off) in halves(kind) {
        let ends = 2 * half.word_bytes();
        let ib = 8 - ends;
        let mut planes: [&[u8]; 4] = [&[]; 4];
        for plane in planes.iter_mut().take(ends) {
            *plane = take(data, &mut pos, n)?;
        }
        let idx = take(data, &mut pos, n * ib)?;
        for (i, blk) in out[..n * bb].chunks_exact_mut(bb).enumerate() {
            for p in 0..ends {
                blk[off + p] = planes[p][i];
            }
            blk[off + ends..off + 8].copy_from_slice(&idx[i * ib..(i + 1) * ib]);
        }
    }
    out[n * bb..].copy_from_slice(&data[n * bb..]);
    Ok(())
}

fn forward_generic(kind: Bcn, blocks_x: usize, mode: Mode, src: &[u8]) -> Vec<u8> {
    let bb = kind.block_bytes();
    let n = src.len() / bb;
    let mut out = Vec::with_capacity(src.len());
    for &(half, off) in halves(kind) {
        let widths = half.widths(mode.split_rgb);
        let pair = widths.len();
        let wb = half.word_bytes();
        let blocks = || (0..n).map(|i| &src[i * bb + off..i * bb + off + 8]);
        let fields: Vec<[u32; 6]> = blocks()
            .map(|b| components(half.read_word(b), half.read_word(&b[wb..]), widths))
            .collect();
        let mut words = vec![[0u32; 2]; n];
        for i in 0..n {
            let nb = neighbour(i, blocks_x, mode.pred);
            let mut coded = [0u32; 6];
            for k in 0..2 * pair {
                let bits = widths[k % pair];
                let p = predict(&fields, &fields[i], nb, k, pair, mode.second);
                let d = fields[i][k].wrapping_sub(p) & mask(bits);
                coded[k] = if mode.zigzag { zigzag(d, bits) } else { d };
            }
            words[i] = [
                join_word(&coded[..pair], widths),
                join_word(&coded[pair..2 * pair], widths),
            ];
        }
        for e in 0..2 {
            for byte in 0..wb {
                out.extend(words.iter().map(|w| (w[e] >> (8 * byte)) as u8));
            }
        }
        let ib = half.index_bytes();
        let idx_at = |i: usize, j: usize| src[i * bb + off + 2 * wb + j];
        if mode.index_planes {
            for j in 0..ib {
                out.extend((0..n).map(|i| idx_at(i, j)));
            }
        } else {
            for i in 0..n {
                out.extend((0..ib).map(|j| idx_at(i, j)));
            }
        }
    }
    out.extend_from_slice(&src[n * bb..]);
    out
}

fn take<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let s = pos
        .checked_add(len)
        .and_then(|end| data.get(*pos..end))
        .ok_or_else(|| anyhow::anyhow!("bcn data truncated"))?;
    *pos += len;
    Ok(s)
}

/// Inverse of [`forward`]; `out.len()` must equal `data.len()`.
pub fn inverse(kind: Bcn, blocks_x: usize, mode: Mode, data: &[u8], out: &mut [u8]) -> Result<()> {
    ensure!(data.len() == out.len(), "bcn length mismatch");
    if mode == Mode::PLANES {
        return inverse_planes(kind, data, out);
    }
    let bb = kind.block_bytes();
    let n = data.len() / bb;
    let mut pos = 0;
    for &(half, off) in halves(kind) {
        let widths = half.widths(mode.split_rgb);
        let pair = widths.len();
        let wb = half.word_bytes();
        let mut words = vec![[0u32; 2]; n];
        for e in 0..2 {
            for byte in 0..wb {
                for (w, &b) in words.iter_mut().zip(take(data, &mut pos, n)?) {
                    w[e] |= u32::from(b) << (8 * byte);
                }
            }
        }
        let ib = half.index_bytes();
        let idx = take(data, &mut pos, n * ib)?;
        let mut fields = vec![[0u32; 6]; n];
        for i in 0..n {
            let nb = neighbour(i, blocks_x, mode.pred);
            let coded = components(words[i][0], words[i][1], widths);
            let mut cur = [0u32; 6];
            for k in 0..2 * pair {
                let bits = widths[k % pair];
                let d = if mode.zigzag {
                    unzigzag(coded[k], bits)
                } else {
                    coded[k]
                };
                let p = predict(&fields, &cur, nb, k, pair, mode.second);
                cur[k] = d.wrapping_add(p) & mask(bits);
            }
            fields[i] = cur;
            let b = &mut out[i * bb + off..i * bb + off + 8];
            let e0 = join_word(&cur[..pair], widths);
            let e1 = join_word(&cur[pair..2 * pair], widths);
            b[..wb].copy_from_slice(&e0.to_le_bytes()[..wb]);
            b[wb..2 * wb].copy_from_slice(&e1.to_le_bytes()[..wb]);
            for j in 0..ib {
                b[2 * wb + j] = if mode.index_planes {
                    idx[j * n + i]
                } else {
                    idx[i * ib + j]
                };
            }
        }
    }
    out[n * bb..].copy_from_slice(&data[n * bb..]);
    Ok(())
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

    /// Smooth-ish synthetic BCn data with some random noise blocks.
    fn synthetic(kind: Bcn, blocks: usize) -> Vec<u8> {
        let mut s = 7u64;
        let mut v = Vec::new();
        for i in 0..blocks {
            for &(half, _) in halves(kind) {
                match half {
                    Half::Colour => {
                        let r = (i / 3) as u16 & 31;
                        let g = (i / 2) as u16 & 63;
                        let b = (i / 5) as u16 & 31;
                        let c0 = (r << 11) | (g << 5) | b;
                        let c1 = c0.wrapping_sub(u16::from(lcg(&mut s) & 0x41));
                        v.extend_from_slice(&c0.to_le_bytes());
                        v.extend_from_slice(&c1.to_le_bytes());
                    }
                    Half::Alpha => v.extend_from_slice(&[(i / 4) as u8, (i / 4) as u8 ^ 0x55]),
                }
                v.extend((0..half.index_bytes()).map(|_| lcg(&mut s)));
            }
            if i % 17 == 0 {
                let l = v.len();
                v[l - 8..].iter_mut().for_each(|b| *b = lcg(&mut s));
            }
        }
        v
    }

    fn all_modes() -> Vec<Mode> {
        let mut m = Vec::new();
        for pred in [Pred::None, Pred::Left, Pred::Up] {
            for second in [
                Second::Neighbour,
                Second::FromFirst,
                Second::Gap,
                Second::Raw,
            ] {
                for split_rgb in [false, true] {
                    for zigzag in [false, true] {
                        for index_planes in [false, true] {
                            m.push(Mode {
                                pred,
                                second,
                                split_rgb,
                                zigzag,
                                index_planes,
                            });
                        }
                    }
                }
            }
        }
        m
    }

    #[test]
    fn round_trips_every_mode_and_kind() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            for blocks in [0usize, 1, 7, 64, 301] {
                let mut src = synthetic(kind, blocks);
                src.extend_from_slice(&[1, 2, 3]); // ragged tail
                for width in [1usize, 5, 64] {
                    for mode in all_modes() {
                        let enc = forward(kind, width, mode, &src);
                        assert_eq!(enc.len(), src.len());
                        let mut dec = vec![0u8; src.len()];
                        inverse(kind, width, mode, &enc, &mut dec).unwrap();
                        assert_eq!(dec, src, "{kind:?} {mode:?} blocks {blocks} width {width}");
                    }
                }
            }
        }
    }

    #[test]
    fn arbitrary_bytes_round_trip() {
        let mut s = 99u64;
        let src: Vec<u8> = (0..16 * 100 + 5).map(|_| lcg(&mut s)).collect();
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc5] {
            let enc = forward(kind, 10, Mode::PLANES, &src);
            let mut dec = vec![0u8; src.len()];
            inverse(kind, 10, Mode::PLANES, &enc, &mut dec).unwrap();
            assert_eq!(dec, src);
        }
    }

    #[test]
    fn fast_planes_match_generic_path() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            for blocks in [0usize, 3, 100] {
                let mut src = synthetic(kind, blocks);
                src.push(9);
                let generic = forward_generic(kind, 7, Mode::PLANES, &src);
                assert_eq!(forward(kind, 7, Mode::PLANES, &src), generic);
            }
        }
    }

    #[test]
    fn zigzag_is_a_bijection() {
        for bits in [5u32, 6, 8, 16] {
            let mut seen = vec![false; 1 << bits];
            for v in 0..1u32 << bits {
                let z = zigzag(v, bits);
                assert!(!seen[z as usize]);
                seen[z as usize] = true;
                assert_eq!(unzigzag(z, bits), v);
            }
        }
    }

    #[test]
    fn inverse_rejects_length_mismatch() {
        let mut out = vec![0u8; 16];
        assert!(inverse(Bcn::Bc1, 1, Mode::PLANES, &[0u8; 8], &mut out).is_err());
    }

    #[test]
    fn smooth_data_gets_more_compressible() {
        let src = synthetic(Bcn::Bc1, 8192);
        let plain = crate::tfz::compress(&src, 5).len();
        let enc = forward(Bcn::Bc1, 64, Mode::PLANES, &src);
        assert!(crate::tfz::compress(&enc, 5).len() < plain);
    }
}
