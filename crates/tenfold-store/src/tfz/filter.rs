//! Reversible pre-filters for numeric data (heightmaps, vertex buffers, float arrays).
//!
//! LZ sees packed little-endian numbers as noise: neighbouring values differ in their
//! low bytes, so matches are short and literals look random. Splitting values into byte
//! planes (shuffle) and storing differences between neighbours (delta) turns smooth
//! numeric data into long runs of small, repetitive bytes.

use anyhow::{bail, ensure, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Filter {
    None = 0,
    /// Byte delta: x[i] - x[i-1].
    Delta8 = 1,
    /// Split 2-byte values into 2 byte planes.
    Shuffle2 = 2,
    /// Split 4-byte values into 4 byte planes.
    Shuffle4 = 3,
    /// Delta of u16 words, then 2 byte planes.
    Delta16 = 4,
    /// Delta of u32 words, then 4 byte planes.
    Delta32 = 5,
}

pub const ALL: [Filter; 6] = [
    Filter::None,
    Filter::Delta8,
    Filter::Shuffle2,
    Filter::Shuffle4,
    Filter::Delta16,
    Filter::Delta32,
];

impl Filter {
    pub fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            0 => Filter::None,
            1 => Filter::Delta8,
            2 => Filter::Shuffle2,
            3 => Filter::Shuffle4,
            4 => Filter::Delta16,
            5 => Filter::Delta32,
            _ => bail!("tfz unknown filter {v}"),
        })
    }
}

/// Byte planes for `stride`-byte values; trailing bytes (len % stride) stay at the end.
fn shuffle(src: &[u8], stride: usize, out: &mut Vec<u8>) {
    let n = src.len() / stride;
    out.clear();
    out.reserve(src.len());
    for p in 0..stride {
        out.extend(src[..n * stride].iter().skip(p).step_by(stride));
    }
    out.extend_from_slice(&src[n * stride..]);
}

/// Rebuild 4-byte values from 4 planes in one pass, optionally undoing a u32 delta.
fn unshuffle4(src: &[u8], out: &mut [u8], delta: bool) {
    let n = src.len() / 4;
    let (p0, rest) = src.split_at(n);
    let (p1, rest) = rest.split_at(n);
    let (p2, rest) = rest.split_at(n);
    let (p3, tail) = rest.split_at(n);
    let mut prev = 0u32;
    let words = out.as_chunks_mut::<4>().0.iter_mut();
    for ((((o, &a), &b), &c), &d) in words.zip(p0).zip(p1).zip(p2).zip(p3) {
        let mut v = u32::from_le_bytes([a, b, c, d]);
        if delta {
            v = v.wrapping_add(prev);
            prev = v;
        }
        *o = v.to_le_bytes();
    }
    out[n * 4..].copy_from_slice(tail);
}

/// Rebuild 2-byte values from 2 planes in one pass, optionally undoing a u16 delta.
fn unshuffle2(src: &[u8], out: &mut [u8], delta: bool) {
    let n = src.len() / 2;
    let (p0, rest) = src.split_at(n);
    let (p1, tail) = rest.split_at(n);
    let mut prev = 0u16;
    let words = out.as_chunks_mut::<2>().0.iter_mut();
    for ((o, &a), &b) in words.zip(p0).zip(p1) {
        let mut v = u16::from_le_bytes([a, b]);
        if delta {
            v = v.wrapping_add(prev);
            prev = v;
        }
        *o = v.to_le_bytes();
    }
    out[n * 2..].copy_from_slice(tail);
}

/// Replace `stride`-byte little-endian words with differences from the previous word.
fn delta_words(buf: &mut [u8], stride: usize) {
    let n = buf.len() / stride;
    let mut prev = 0u32;
    for i in 0..n {
        let w = &mut buf[i * stride..(i + 1) * stride];
        let v = if stride == 2 {
            u32::from(u16::from_le_bytes([w[0], w[1]]))
        } else {
            u32::from_le_bytes([w[0], w[1], w[2], w[3]])
        };
        let d = v.wrapping_sub(prev);
        prev = v;
        w.copy_from_slice(&d.to_le_bytes()[..stride]);
    }
}

/// Apply `f` to `src`.
pub fn apply(f: Filter, src: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match f {
        Filter::None => out.extend_from_slice(src),
        Filter::Delta8 => {
            out.reserve(src.len());
            let mut prev = 0u8;
            for &b in src {
                out.push(b.wrapping_sub(prev));
                prev = b;
            }
        }
        Filter::Shuffle2 => shuffle(src, 2, &mut out),
        Filter::Shuffle4 => shuffle(src, 4, &mut out),
        Filter::Delta16 | Filter::Delta32 => {
            let stride = if f == Filter::Delta16 { 2 } else { 4 };
            let mut tmp = src.to_vec();
            delta_words(&mut tmp, stride);
            shuffle(&tmp, stride, &mut out);
        }
    }
    out
}

/// Undo `f`: `data` is the filtered bytes, `out` receives the original (same length).
pub fn undo(f: Filter, data: &[u8], out: &mut [u8]) -> Result<()> {
    ensure!(data.len() == out.len(), "tfz filter length mismatch");
    match f {
        Filter::None => out.copy_from_slice(data),
        Filter::Delta8 => {
            let mut prev = 0u8;
            for (o, &d) in out.iter_mut().zip(data) {
                prev = prev.wrapping_add(d);
                *o = prev;
            }
        }
        Filter::Shuffle2 => unshuffle2(data, out, false),
        Filter::Shuffle4 => unshuffle4(data, out, false),
        Filter::Delta16 => unshuffle2(data, out, true),
        Filter::Delta32 => unshuffle4(data, out, true),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_filter_round_trips() {
        for len in [0usize, 1, 2, 3, 5, 8, 1001, 65_537] {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + i / 7) as u8).collect();
            for f in ALL {
                let enc = apply(f, &data);
                assert_eq!(enc.len(), data.len());
                let mut out = vec![0u8; len];
                undo(f, &enc, &mut out).unwrap();
                assert_eq!(out, data, "{f:?} len {len}");
            }
        }
    }
}
