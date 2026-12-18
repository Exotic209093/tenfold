//! Length-limited canonical Huffman coding over bytes, with four interleaved streams
//! so the decoder keeps four independent dependency chains in flight.
//!
//! Section payload:
//! ```text
//! lens[128]          code length per symbol, 4 bits each (low nibble = even symbol)
//! len0 len1 len2:u32 byte length of streams 0..2 (stream 3 takes the rest)
//! stream0..stream3   LSB-first bit streams, each followed by 8 zero padding bytes
//! ```

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use anyhow::{bail, ensure, Result};

/// Longest code. 11 bits keeps the decode table at 2048 entries (4 KiB, L1-resident).
pub const MAX_BITS: u32 = 11;
const TABLE_SIZE: usize = 1 << MAX_BITS;
const MASK: u64 = TABLE_SIZE as u64 - 1;
const PAD: usize = 8;
const HEADER: usize = 128 + 12;

/// Code lengths for each byte value, limited to MAX_BITS. 0 = symbol unused.
pub fn code_lengths(counts: &[u64; 256]) -> [u8; 256] {
    let mut c = *counts;
    loop {
        let lens = huffman_lengths(&c);
        if lens.iter().all(|&l| u32::from(l) <= MAX_BITS) {
            return lens;
        }
        // Flatten the distribution and retry; (x + 1) / 2 keeps used symbols non-zero.
        for x in c.iter_mut().filter(|x| **x > 0) {
            *x = x.div_ceil(2);
        }
    }
}

fn huffman_lengths(counts: &[u64; 256]) -> [u8; 256] {
    let mut lens = [0u8; 256];
    let syms: Vec<usize> = (0..256).filter(|&s| counts[s] > 0).collect();
    match syms.len() {
        0 => return lens,
        1 => {
            lens[syms[0]] = 1;
            return lens;
        }
        _ => {}
    }
    let mut parent = vec![usize::MAX; 2 * syms.len() - 1];
    let mut heap: BinaryHeap<Reverse<(u64, usize)>> = syms
        .iter()
        .enumerate()
        .map(|(i, &s)| Reverse((counts[s], i)))
        .collect();
    let mut next = syms.len();
    while heap.len() > 1 {
        let Reverse((w1, a)) = heap.pop().expect("len > 1");
        let Reverse((w2, b)) = heap.pop().expect("len > 1");
        parent[a] = next;
        parent[b] = next;
        heap.push(Reverse((w1 + w2, next)));
        next += 1;
    }
    for (i, &s) in syms.iter().enumerate() {
        let mut depth = 0u32;
        let mut n = i;
        while parent[n] != usize::MAX {
            n = parent[n];
            depth += 1;
        }
        lens[s] = depth.min(255) as u8;
    }
    lens
}

/// Canonical codes, bit-reversed for LSB-first emission.
fn canonical_codes(lens: &[u8; 256]) -> [u16; 256] {
    let mut bl_count = [0u32; MAX_BITS as usize + 1];
    for &l in lens.iter().filter(|&&l| l > 0) {
        bl_count[l as usize] += 1;
    }
    let mut next = [0u32; MAX_BITS as usize + 2];
    let mut code = 0u32;
    for bits in 1..=MAX_BITS as usize {
        code = (code + bl_count[bits - 1]) << 1;
        next[bits] = code;
    }
    let mut codes = [0u16; 256];
    for s in 0..256 {
        let l = lens[s] as u32;
        if l > 0 {
            let c = next[l as usize];
            next[l as usize] += 1;
            codes[s] = (c.reverse_bits() >> (32 - l)) as u16;
        }
    }
    codes
}

/// Decode table: entry = symbol | (length << 8), indexed by the next MAX_BITS bits.
type Table = [u16; TABLE_SIZE];

fn build_table(lens: &[u8; 256]) -> Result<Box<Table>> {
    let mut kraft = 0u64;
    for &l in lens.iter().filter(|&&l| l > 0) {
        ensure!(u32::from(l) <= MAX_BITS, "huffman code too long");
        kraft += 1u64 << (MAX_BITS - u32::from(l));
    }
    ensure!(kraft <= TABLE_SIZE as u64, "huffman code over-subscribed");
    let codes = canonical_codes(lens);
    // Unused slots decode as symbol 0 with length 1: wrong but memory-safe on corrupt
    // input. Valid streams never reach them; BLAKE3 verification catches corruption.
    let mut table: Box<Table> = Box::new([1u16 << 8; TABLE_SIZE]);
    for s in 0..256 {
        let l = lens[s] as usize;
        if l > 0 {
            let mut idx = codes[s] as usize;
            while idx < TABLE_SIZE {
                table[idx] = s as u16 | ((l as u16) << 8);
                idx += 1 << l;
            }
        }
    }
    Ok(table)
}

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            acc: 0,
            n: 0,
        }
    }

    #[inline]
    fn put(&mut self, code: u64, len: u32) {
        self.acc |= code << self.n;
        self.n += len;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        while self.n > 0 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n = self.n.saturating_sub(8);
        }
        self.out.extend_from_slice(&[0u8; PAD]);
        self.out
    }
}

struct BitReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    /// Next 57+ bits, LSB-first. Past the end of a corrupt stream, reads zeros.
    #[inline(always)]
    fn word(&self) -> u64 {
        let byte = self.pos >> 3;
        let w = match self.buf.get(byte..byte + 8) {
            Some(s) => u64::from_le_bytes(s.try_into().expect("8 bytes")),
            None => {
                let mut b = [0u8; 8];
                if let Some(rest) = self.buf.get(byte..) {
                    b[..rest.len()].copy_from_slice(rest);
                }
                u64::from_le_bytes(b)
            }
        };
        w >> (self.pos & 7)
    }

    #[inline(always)]
    fn decode1(&mut self, t: &Table) -> u8 {
        let e = t[(self.word() & MASK) as usize];
        self.pos += (e >> 8) as usize;
        e as u8
    }

    /// Four symbols from one 64-bit load (4 * MAX_BITS = 44 <= 57 bits).
    #[inline(always)]
    fn decode4(&mut self, t: &Table, out: &mut [u8; 4]) {
        let w = self.word();
        let e0 = t[(w & MASK) as usize];
        let s0 = u32::from(e0 >> 8);
        let e1 = t[((w >> s0) & MASK) as usize];
        let s1 = s0 + u32::from(e1 >> 8);
        let e2 = t[((w >> s1) & MASK) as usize];
        let s2 = s1 + u32::from(e2 >> 8);
        let e3 = t[((w >> s2) & MASK) as usize];
        let s3 = s2 + u32::from(e3 >> 8);
        out[0] = e0 as u8;
        out[1] = e1 as u8;
        out[2] = e2 as u8;
        out[3] = e3 as u8;
        self.pos += s3 as usize;
    }
}

/// Bounds of the four streams' outputs for `count` symbols.
fn part_bounds(count: usize) -> [usize; 5] {
    let q = count.div_ceil(4);
    [
        0,
        q.min(count),
        (2 * q).min(count),
        (3 * q).min(count),
        count,
    ]
}

/// Huffman-encode `data` into a section payload.
pub fn encode4(data: &[u8]) -> Vec<u8> {
    let mut counts = [0u64; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let lens = code_lengths(&counts);
    let codes = canonical_codes(&lens);

    let bounds = part_bounds(data.len());
    let streams: Vec<Vec<u8>> = (0..4)
        .map(|k| {
            let part = &data[bounds[k]..bounds[k + 1]];
            let mut w = BitWriter::new(part.len() / 2 + 16);
            for &b in part {
                w.put(u64::from(codes[b as usize]), u32::from(lens[b as usize]));
            }
            w.finish()
        })
        .collect();

    let mut out = Vec::with_capacity(HEADER + streams.iter().map(Vec::len).sum::<usize>());
    for pair in lens.chunks(2) {
        out.push(pair[0] | (pair[1] << 4));
    }
    for s in &streams[..3] {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    }
    for s in &streams {
        out.extend_from_slice(s);
    }
    out
}

/// Decode a section payload of `out.len()` symbols into `out`.
pub fn decode4(payload: &[u8], out: &mut [u8]) -> Result<()> {
    ensure!(payload.len() >= HEADER, "huffman section truncated");
    let mut lens = [0u8; 256];
    for (i, &b) in payload[..128].iter().enumerate() {
        lens[2 * i] = b & 15;
        lens[2 * i + 1] = b >> 4;
    }
    let table = build_table(&lens)?;
    let len_at = |i: usize| -> usize {
        u32::from_le_bytes(
            payload[128 + 4 * i..132 + 4 * i]
                .try_into()
                .expect("4 bytes"),
        ) as usize
    };
    let (l0, l1, l2) = (len_at(0), len_at(1), len_at(2));
    let body = &payload[HEADER..];
    let Some(s3_start) = l0.checked_add(l1).and_then(|x| x.checked_add(l2)) else {
        bail!("huffman stream lengths overflow");
    };
    ensure!(s3_start <= body.len(), "huffman streams truncated");
    let mut r0 = BitReader {
        buf: &body[..l0],
        pos: 0,
    };
    let mut r1 = BitReader {
        buf: &body[l0..l0 + l1],
        pos: 0,
    };
    let mut r2 = BitReader {
        buf: &body[l0 + l1..s3_start],
        pos: 0,
    };
    let mut r3 = BitReader {
        buf: &body[s3_start..],
        pos: 0,
    };

    let b = part_bounds(out.len());
    let (o0, rest) = out.split_at_mut(b[1]);
    let (o1, rest) = rest.split_at_mut(b[2] - b[1]);
    let (o2, o3) = rest.split_at_mut(b[3] - b[2]);

    // Stream 3 is the shortest; run all four streams together, 4 symbols at a time.
    let quads = o3.len() / 4;
    for (((c0, c1), c2), c3) in o0
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(o1.as_chunks_mut::<4>().0.iter_mut())
        .zip(o2.as_chunks_mut::<4>().0.iter_mut())
        .zip(o3.as_chunks_mut::<4>().0.iter_mut())
        .take(quads)
    {
        r0.decode4(&table, c0);
        r1.decode4(&table, c1);
        r2.decode4(&table, c2);
        r3.decode4(&table, c3);
    }
    let done = quads * 4;
    for (o, r) in [(o0, &mut r0), (o1, &mut r1), (o2, &mut r2), (o3, &mut r3)] {
        for x in o[done..].iter_mut() {
            *x = r.decode1(&table);
        }
    }
    for r in [&r0, &r1, &r2, &r3] {
        ensure!(r.pos <= r.buf.len() * 8, "huffman stream overrun");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(data: &[u8]) {
        let enc = encode4(data);
        let mut out = vec![0u8; data.len()];
        decode4(&enc, &mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn round_trips() {
        round_trip(b"");
        round_trip(b"a");
        round_trip(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        round_trip(b"abracadabra, abracadabra!");
        let all: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
        round_trip(&all);
        // Very skewed distribution forces length limiting.
        let mut skew = Vec::new();
        for s in 0..40u8 {
            skew.extend(std::iter::repeat_n(s, 1usize << (s / 2).min(20)));
        }
        round_trip(&skew);
    }

    #[test]
    fn lengths_are_limited_and_complete() {
        let mut counts = [0u64; 256];
        for (i, c) in counts.iter_mut().enumerate().take(60) {
            *c = 1u64 << (i / 2);
        }
        let lens = code_lengths(&counts);
        assert!(lens.iter().all(|&l| u32::from(l) <= MAX_BITS));
        let kraft: u64 = lens
            .iter()
            .filter(|&&l| l > 0)
            .map(|&l| 1u64 << (MAX_BITS - u32::from(l)))
            .sum();
        assert_eq!(kraft, 1 << MAX_BITS);
    }

    #[test]
    fn skewed_text_compresses() {
        let data = b"the quick brown fox jumps over the lazy dog ".repeat(500);
        assert!(encode4(&data).len() < data.len() * 3 / 4);
    }
}
