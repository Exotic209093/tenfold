//! Length-limited canonical Huffman coding over bytes, with six interleaved streams so
//! the decoder keeps six independent dependency chains in flight. Symbol `i` goes to
//! stream `i % 6`, which keeps the streams the same length and makes the decoder write
//! consecutive output.
//!
//! Section payload:
//! ```text
//! lens[128]          code length per symbol, 4 bits each (low nibble = even symbol)
//! len0..len4:u32     byte length of streams 0..4 (stream 5 takes the rest)
//! stream0..stream5   LSB-first bit streams, no padding (the decoder reads zeros past the end)
//! ```

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

use anyhow::{ensure, Result};

/// Longest code. 11 bits keeps the decode table at 2048 entries (4 KiB, L1-resident).
pub const MAX_BITS: u32 = 11;
const TABLE_SIZE: usize = 1 << MAX_BITS;
const MASK: u64 = TABLE_SIZE as u64 - 1;
/// Interleaved bit streams; more streams keep more independent decode chains in flight.
const STREAMS: usize = 6;
/// Symbols decoded per 64-bit load (PER_LOAD * MAX_BITS <= 57 valid bits).
const PER_LOAD: usize = 4;
/// Output symbols per decoder step: `PER_LOAD` per stream.
const GROUP: usize = PER_LOAD * STREAMS;
const HEADER: usize = 128 + 4 * (STREAMS - 1);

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

/// Decode tables indexed by the next MAX_BITS bits. Separate arrays keep the length
/// (the loop-carried value) one load away from the index.
struct Table {
    len: [u8; TABLE_SIZE],
    sym: [u8; TABLE_SIZE],
}

fn build_table(lens: &[u8; 256], table: &mut Table) -> Result<()> {
    let mut bl_count = [0u32; 16];
    for &l in lens {
        bl_count[l as usize & 15] += 1;
    }
    ensure!(
        bl_count[MAX_BITS as usize + 1..].iter().all(|&c| c == 0),
        "huffman code too long"
    );
    let mut kraft = 0u32;
    let mut next = [0u32; MAX_BITS as usize + 1];
    let mut code = 0u32;
    for bits in 1..=MAX_BITS as usize {
        kraft += bl_count[bits] << (MAX_BITS as usize - bits);
        code = (code + bl_count[bits - 1] * (bits > 1) as u32) << 1;
        next[bits] = code;
    }
    ensure!(kraft <= TABLE_SIZE as u32, "huffman code over-subscribed");
    // Unused slots decode as symbol 0 with length 1: wrong but memory-safe on corrupt
    // input. Valid streams never reach them; BLAKE3 verification catches corruption.
    if kraft < TABLE_SIZE as u32 {
        table.len.fill(1);
        table.sym.fill(0);
    }
    for (s, &l) in lens.iter().enumerate() {
        if l == 0 {
            continue;
        }
        let l = u32::from(l);
        let c = next[l as usize];
        next[l as usize] += 1;
        let mut idx = (c.reverse_bits() >> (32 - l)) as usize;
        while idx < TABLE_SIZE {
            table.len[idx] = l as u8;
            table.sym[idx] = s as u8;
            idx += 1 << l;
        }
    }
    Ok(())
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
        self.out
    }
}

/// Next 57+ bits of `body` at bit position `pos`, LSB-first.
#[inline(always)]
fn peek(body: &[u8], pos: usize) -> u64 {
    let byte = pos >> 3;
    let w = match body.get(byte..byte + 8) {
        Some(s) => u64::from_le_bytes(s.try_into().expect("8 bytes")),
        None => peek_tail(body, byte),
    };
    w >> (pos & 7)
}

/// `peek` near the end of `body` (or past it, on a corrupt stream): missing bytes read
/// as zeros.
#[cold]
#[inline(never)]
fn peek_tail(body: &[u8], byte: usize) -> u64 {
    let mut b = [0u8; 8];
    if let Some(rest) = body.get(byte..) {
        let n = rest.len().min(8);
        b[..n].copy_from_slice(&rest[..n]);
    }
    u64::from_le_bytes(b)
}

/// One symbol; advances `pos`.
#[inline(always)]
fn decode1(t: &Table, body: &[u8], pos: &mut usize) -> u8 {
    let i = (peek(body, *pos) & MASK) as usize;
    *pos += usize::from(t.len[i]);
    t.sym[i]
}

/// `PER_LOAD` symbols from one 64-bit load; advances `pos`.
#[inline(always)]
fn decode_load(t: &Table, body: &[u8], pos: &mut usize) -> [u8; PER_LOAD] {
    let w = peek(body, *pos);
    let mut shift = 0u32;
    let mut out = [0u8; PER_LOAD];
    for o in &mut out {
        let i = ((w >> shift) & MASK) as usize;
        shift += u32::from(t.len[i]);
        *o = t.sym[i];
    }
    *pos += shift as usize;
    out
}

/// Huffman-encode `data` into a section payload. Symbol `i` goes to stream
/// `i % STREAMS`, so every stream sees the same statistics and the decoder writes
/// consecutive output.
pub fn encode(data: &[u8]) -> Vec<u8> {
    let mut counts = [0u64; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let lens = code_lengths(&counts);
    let codes = canonical_codes(&lens);

    let streams: Vec<Vec<u8>> = (0..STREAMS)
        .map(|k| {
            let mut w = BitWriter::new(data.len() / (2 * STREAMS) + 16);
            for &b in data.iter().skip(k).step_by(STREAMS) {
                w.put(u64::from(codes[b as usize]), u32::from(lens[b as usize]));
            }
            w.finish()
        })
        .collect();

    let mut out = Vec::with_capacity(HEADER + streams.iter().map(Vec::len).sum::<usize>());
    for pair in lens.chunks(2) {
        out.push(pair[0] | (pair[1] << 4));
    }
    for s in &streams[..STREAMS - 1] {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    }
    for s in &streams {
        out.extend_from_slice(s);
    }
    out
}

thread_local! {
    static TABLE: RefCell<Box<Table>> = RefCell::new(Box::new(Table {
        len: [0; TABLE_SIZE],
        sym: [0; TABLE_SIZE],
    }));
}

/// Decode a section payload of `out.len()` symbols into `out`.
pub fn decode(payload: &[u8], out: &mut [u8]) -> Result<()> {
    TABLE.with(|t| decode_with(payload, out, &mut t.borrow_mut()))
}

#[inline(never)]
fn decode_with(payload: &[u8], out: &mut [u8], table: &mut Table) -> Result<()> {
    ensure!(payload.len() >= HEADER, "huffman section truncated");
    let mut lens = [0u8; 256];
    for (i, &b) in payload[..128].iter().enumerate() {
        lens[2 * i] = b & 15;
        lens[2 * i + 1] = b >> 4;
    }
    build_table(&lens, table)?;
    let table: &Table = table;
    let body = &payload[HEADER..];
    let mut starts = [0usize; STREAMS + 1];
    for k in 0..STREAMS - 1 {
        let at = 128 + 4 * k;
        let len = u32::from_le_bytes(payload[at..at + 4].try_into().expect("4 bytes")) as usize;
        starts[k + 1] = starts[k].saturating_add(len).min(body.len() + 1);
        ensure!(starts[k + 1] <= body.len(), "huffman streams truncated");
    }
    starts[STREAMS] = body.len();
    // Bit positions are absolute in `body`, so one slice bounds every stream; a
    // corrupt stream can read its neighbour's bytes (memory-safe) and is rejected by
    // the end check below when it overruns its own bytes.
    let mut pos: [usize; STREAMS] = std::array::from_fn(|k| starts[k] * 8);

    let (groups, rest) = out.as_chunks_mut::<GROUP>();
    for win in groups {
        for k in 0..STREAMS {
            let s = decode_load(table, body, &mut pos[k]);
            for (j, &sym) in s.iter().enumerate() {
                win[k + j * STREAMS] = sym;
            }
        }
    }
    for (i, x) in rest.iter_mut().enumerate() {
        *x = decode1(table, body, &mut pos[i % STREAMS]);
    }
    for k in 0..STREAMS {
        ensure!(pos[k] <= starts[k + 1] * 8, "huffman stream overrun");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(data: &[u8]) {
        let enc = encode(data);
        let mut out = vec![0u8; data.len()];
        decode(&enc, &mut out).unwrap();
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

    fn skewed(len: usize) -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x.trailing_zeros() as u8).min(40) + (x >> 60) as u8 % 3
            })
            .collect()
    }

    #[test]
    fn round_trips_every_length_around_group_boundaries() {
        for len in 0..4 * GROUP + 3 {
            round_trip(&skewed(len));
        }
    }

    #[test]
    fn corrupt_payload_never_panics() {
        let data = skewed(5000);
        let enc = encode(&data);
        let mut out = vec![0u8; data.len()];
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        for _ in 0..4000 {
            let mut bad = enc.clone();
            for _ in 0..1 + (x % 4) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x as usize) % bad.len();
                bad[at] ^= (x >> 32) as u8 | 1;
            }
            let _ = decode(&bad, &mut out);
            let _ = decode(&bad[..bad.len() / 2], &mut out);
            let _ = decode(&bad[..(x as usize) % bad.len()], &mut out);
        }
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
        assert!(encode(&data).len() < data.len() * 3 / 4);
    }
}
