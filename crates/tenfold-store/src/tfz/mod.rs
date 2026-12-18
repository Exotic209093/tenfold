//! tfz: tenfold's own block codec.
//!
//! LZ77 with a repeat-offset, and the parse split into separate streams so each can be
//! coded on its own (the approach of modern game-asset codecs):
//!
//! - literals: Huffman, 4 interleaved streams
//! - tokens:   one byte per match, Huffman, 4 interleaved streams
//!   `bit 7` repeat last offset, `bits 4-6` literal run (7 = extended),
//!   `bits 0-3` match length - 4 (15 = extended)
//! - offsets:  2 bytes (blocks <= 64 KiB) or 3 bytes, little-endian
//! - extras:   LEB128 extensions for long literal runs and matches
//!
//! Block layout:
//! ```text
//! version:u8 flags:u8 sequences:u32
//! section literals | section tokens | section offsets | section extras
//! section = mode:u8 (0 raw, 1 huffman) count:u32 payload_len:u32 payload
//! ```
//! Literals after the last match are the tail of the literal stream.
//!
//! The decoder is safe Rust: corrupt input returns an error or wrong bytes, never UB.

mod huffman;

use std::cell::RefCell;

use anyhow::{bail, ensure, Result};

const VERSION: u8 = 1;
const FLAG_WIDE_OFFSETS: u8 = 1;
const MIN_MATCH: usize = 4;
const LIT_EXT: usize = 7;
const ML_EXT: usize = 15;
const MAX_BLOCK: usize = 1 << 24;
/// Extra zeroed bytes after decoded literals so literal copies can run 16 at a time.
const SLACK: usize = 32;
/// Sections smaller than this are stored raw; a Huffman header is 140 bytes.
const MIN_HUFFMAN: usize = 256;

#[derive(Clone, Copy)]
struct Params {
    hash_bits: u32,
    /// Hash-chain candidates examined per position.
    depth: u32,
    /// Index every position inside matches (better ratio, slower encode).
    insert_all: bool,
    /// Check whether starting one byte later gives a longer match.
    lazy: bool,
    /// Step grows with the literal run length: 1 + run >> skip_shift.
    skip_shift: u32,
}

impl Params {
    fn for_level(level: u8) -> Self {
        let (hash_bits, depth, insert_all, lazy, skip_shift) = match level {
            0 | 1 => (15, 1, false, false, 5),
            2 => (16, 4, true, false, 6),
            3 => (16, 16, true, true, 7),
            4 => (17, 64, true, true, 8),
            5 => (17, 256, true, true, 10),
            _ => (17, 1024, true, true, 31),
        };
        Self {
            hash_bits,
            depth,
            insert_all,
            lazy,
            skip_shift,
        }
    }
}

#[inline(always)]
fn read_u32(s: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(s[i..i + 4].try_into().expect("4 bytes"))
}

#[inline(always)]
fn read_u64(s: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(s[i..i + 8].try_into().expect("8 bytes"))
}

/// Length of the common prefix of `s[a..]` and `s[b..]`, with `a < b`.
#[inline]
fn match_len(s: &[u8], a: usize, b: usize) -> usize {
    let n = s.len();
    let mut len = 0;
    while b + len + 8 <= n {
        let x = read_u64(s, a + len) ^ read_u64(s, b + len);
        if x != 0 {
            return len + (x.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while b + len < n && s[a + len] == s[b + len] {
        len += 1;
    }
    len
}

#[derive(Clone, Copy, Default)]
struct Found {
    len: usize,
    off: usize,
}

struct Matcher<'a> {
    src: &'a [u8],
    p: Params,
    head: Vec<u32>,
    prev: Vec<u32>,
    /// Next position not yet inserted into the hash structures.
    next_insert: usize,
    /// Positions at or past this are never inserted (a 4-byte read must fit).
    insert_end: usize,
}

impl<'a> Matcher<'a> {
    fn new(src: &'a [u8], p: Params) -> Self {
        Self {
            src,
            p,
            head: vec![u32::MAX; 1 << p.hash_bits],
            prev: if p.depth > 1 {
                vec![u32::MAX; src.len()]
            } else {
                Vec::new()
            },
            next_insert: 0,
            insert_end: src.len().saturating_sub(MIN_MATCH - 1),
        }
    }

    #[inline(always)]
    fn hash(&self, i: usize) -> usize {
        (read_u32(self.src, i).wrapping_mul(0x9E37_79B1) >> (32 - self.p.hash_bits)) as usize
    }

    #[inline]
    fn insert(&mut self, i: usize) {
        let h = self.hash(i);
        if self.p.depth > 1 {
            self.prev[i] = self.head[h];
        }
        self.head[h] = i as u32;
    }

    /// Insert every position up to and including `i`.
    fn insert_upto(&mut self, i: usize) {
        let end = (i + 1).min(self.insert_end);
        while self.next_insert < end {
            self.insert(self.next_insert);
            self.next_insert += 1;
        }
        self.next_insert = self.next_insert.max(i + 1);
    }

    /// Best match at `i` (inserting `i` first), preferring the repeat offset.
    fn find(&mut self, i: usize, rep: usize) -> Found {
        let src = self.src;
        let mut best = Found::default();
        if rep != 0 && rep <= i {
            let l = match_len(src, i - rep, i);
            if l >= MIN_MATCH {
                best = Found { len: l, off: rep };
            }
        }
        if i + MIN_MATCH > src.len() {
            return best;
        }
        let h = self.hash(i);
        let mut cand = self.head[h];
        if self.next_insert <= i {
            if self.p.insert_all {
                self.insert_upto(i);
            } else {
                // Fast levels index only the positions they actually search.
                self.insert(i);
                self.next_insert = i + 1;
            }
        }
        let mut depth = self.p.depth;
        while cand != u32::MAX && depth > 0 {
            let c = cand as usize;
            if c >= i {
                break;
            }
            // Quick reject: the byte that would extend the best match must agree.
            if i + best.len < src.len() && src[c + best.len] == src[i + best.len] {
                let l = match_len(src, c, i);
                // A repeat match costs no offset bytes; require a real gain to leave it.
                let bar = if best.off == rep && best.len > 0 {
                    best.len + 1
                } else {
                    best.len
                };
                if l > bar {
                    best = Found { len: l, off: i - c };
                }
            }
            if self.p.depth == 1 {
                break;
            }
            cand = self.prev[c];
            depth -= 1;
        }
        best
    }
}

struct Streams {
    lits: Vec<u8>,
    tokens: Vec<u8>,
    offsets: Vec<u8>,
    extras: Vec<u8>,
}

fn put_leb(out: &mut Vec<u8>, mut v: usize) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

impl Streams {
    fn emit(&mut self, src: &[u8], anchor: usize, at: usize, f: Found, rep: usize, wide: bool) {
        let ll = at - anchor;
        self.lits.extend_from_slice(&src[anchor..at]);
        let mut token = 0u8;
        if f.off == rep {
            token |= 0x80;
        } else if wide {
            self.offsets
                .extend_from_slice(&(f.off as u32).to_le_bytes()[..3]);
        } else {
            self.offsets
                .extend_from_slice(&(f.off as u16).to_le_bytes());
        }
        if ll >= LIT_EXT {
            token |= (LIT_EXT as u8) << 4;
            put_leb(&mut self.extras, ll - LIT_EXT);
        } else {
            token |= (ll as u8) << 4;
        }
        let m = f.len - MIN_MATCH;
        if m >= ML_EXT {
            token |= ML_EXT as u8;
            put_leb(&mut self.extras, m - ML_EXT);
        } else {
            token |= m as u8;
        }
        self.tokens.push(token);
    }
}

fn write_section(out: &mut Vec<u8>, data: &[u8]) {
    if data.len() >= MIN_HUFFMAN {
        let enc = huffman::encode4(data);
        if enc.len() < data.len() {
            out.push(1);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(enc.len() as u32).to_le_bytes());
            out.extend_from_slice(&enc);
            return;
        }
    }
    out.push(0);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// Compress one block. Levels 1 (fastest) to 9 (smallest).
pub fn compress(src: &[u8], level: u8) -> Vec<u8> {
    assert!(src.len() <= MAX_BLOCK, "tfz block larger than 16 MiB");
    let p = Params::for_level(level);
    let wide = src.len() > 1 << 16;
    let mut st = Streams {
        lits: Vec::with_capacity(src.len() / 2),
        tokens: Vec::with_capacity(src.len() / 16),
        offsets: Vec::with_capacity(src.len() / 8),
        extras: Vec::new(),
    };
    let mut sequences = 0u32;
    let mut anchor = 0;

    if src.len() >= MIN_MATCH + 8 {
        let mut m = Matcher::new(src, p);
        let end = src.len() - MIN_MATCH;
        let mut rep = 0usize;
        let mut i = 0;
        while i < end {
            let mut cur = m.find(i, rep);
            if cur.len < MIN_MATCH {
                i += 1 + ((i - anchor) >> p.skip_shift);
                continue;
            }
            while p.lazy && i + 1 < end {
                let next = m.find(i + 1, rep);
                if next.len > cur.len + 1 {
                    i += 1;
                    cur = next;
                } else {
                    break;
                }
            }
            st.emit(src, anchor, i, cur, rep, wide);
            sequences += 1;
            rep = cur.off;
            i += cur.len;
            anchor = i;
            if p.insert_all {
                m.insert_upto(i - 1);
            } else if i - 2 < m.insert_end {
                m.insert(i - 2);
                m.next_insert = m.next_insert.max(i - 1);
            }
        }
    }
    st.lits.extend_from_slice(&src[anchor..]);

    let mut out = Vec::with_capacity(src.len() / 2 + 64);
    out.push(VERSION);
    out.push(if wide { FLAG_WIDE_OFFSETS } else { 0 });
    out.extend_from_slice(&sequences.to_le_bytes());
    write_section(&mut out, &st.lits);
    write_section(&mut out, &st.tokens);
    write_section(&mut out, &st.offsets);
    write_section(&mut out, &st.extras);
    out
}

struct Cursor<'a> {
    buf: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(n <= self.buf.len(), "tfz block truncated");
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<usize> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4 bytes")) as usize)
    }
}

/// A parsed section header: mode, symbol count and payload.
struct Section<'a> {
    mode: u8,
    count: usize,
    payload: &'a [u8],
}

fn parse_section<'a>(c: &mut Cursor<'a>, max_count: usize) -> Result<Section<'a>> {
    let mode = c.u8()?;
    let count = c.u32()?;
    let plen = c.u32()?;
    ensure!(count <= max_count, "tfz section larger than its block");
    let payload = c.take(plen)?;
    match mode {
        0 => ensure!(plen == count, "tfz raw section length mismatch"),
        1 => {}
        _ => bail!("tfz unknown section mode {mode}"),
    }
    Ok(Section {
        mode,
        count,
        payload,
    })
}

/// Decode a section into `scratch` (grown, never shrunk or zeroed: callers only rely
/// on `count + SLACK` bytes being addressable).
fn decode_into(sec: &Section<'_>, scratch: &mut Vec<u8>) -> Result<()> {
    if scratch.len() < sec.count + SLACK {
        scratch.resize(sec.count + SLACK, 0);
    }
    if sec.mode == 0 {
        scratch[..sec.count].copy_from_slice(sec.payload);
        Ok(())
    } else {
        huffman::decode4(sec.payload, &mut scratch[..sec.count])
    }
}

/// Borrow a raw section in place, or decode a Huffman one into `scratch`.
fn section_bytes<'a>(sec: &Section<'a>, scratch: &'a mut Vec<u8>) -> Result<&'a [u8]> {
    if sec.mode == 0 {
        return Ok(sec.payload);
    }
    decode_into(sec, scratch)?;
    Ok(&scratch[..sec.count])
}

#[inline]
fn read_leb(s: &[u8], pos: &mut usize) -> Result<usize> {
    let mut v = 0usize;
    for shift in (0..28).step_by(7) {
        let Some(&b) = s.get(*pos) else {
            bail!("tfz extras truncated");
        };
        *pos += 1;
        v |= ((b & 0x7F) as usize) << shift;
        if b < 0x80 {
            return Ok(v);
        }
    }
    bail!("tfz length too long")
}

#[derive(Default)]
struct Scratch {
    lits: Vec<u8>,
    tokens: Vec<u8>,
    offsets: Vec<u8>,
    extras: Vec<u8>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

/// Decode one block into `dst`, which must be exactly the original length.
pub fn decompress(src: &[u8], dst: &mut [u8]) -> Result<()> {
    SCRATCH.with(|cell| decompress_with(src, dst, &mut cell.borrow_mut()))
}

fn decompress_with(src: &[u8], dst: &mut [u8], s: &mut Scratch) -> Result<()> {
    let n = dst.len();
    let mut c = Cursor { buf: src };
    ensure!(c.u8()? == VERSION, "tfz unknown version");
    let flags = c.u8()?;
    let sequences = c.u32()?;
    let lit_sec = parse_section(&mut c, n)?;
    let tok_sec = parse_section(&mut c, n / MIN_MATCH + 1)?;
    let off_sec = parse_section(&mut c, n)?;
    let ext_sec = parse_section(&mut c, n)?;
    ensure!(c.buf.is_empty(), "tfz trailing bytes");
    ensure!(tok_sec.count == sequences, "tfz token count mismatch");

    // Literals always go to scratch so 16-byte copies can overrun into slack.
    decode_into(&lit_sec, &mut s.lits)?;
    let lit_count = lit_sec.count;
    let lits = &s.lits[..lit_count + SLACK];
    let tokens = section_bytes(&tok_sec, &mut s.tokens)?;
    let offsets = section_bytes(&off_sec, &mut s.offsets)?;
    let extras = section_bytes(&ext_sec, &mut s.extras)?;
    let wide = flags & FLAG_WIDE_OFFSETS != 0;
    let width = if wide { 3 } else { 2 };

    let (mut op, mut lp, mut offp, mut ep, mut rep) = (0usize, 0usize, 0usize, 0usize, 0usize);
    for &t in tokens {
        let mut ll = ((t >> 4) & 7) as usize;
        if ll == LIT_EXT {
            ll += read_leb(extras, &mut ep)?;
        }
        let mut ml = (t & 15) as usize;
        if ml == ML_EXT {
            ml += read_leb(extras, &mut ep)?;
        }
        ml += MIN_MATCH;

        // Literals: one 16-byte copy covers most runs.
        ensure!(lp + ll <= lit_count, "tfz literal run out of range");
        if ll <= 16 && op + 16 <= n {
            let chunk: [u8; 16] = lits[lp..lp + 16].try_into().expect("16");
            dst[op..op + 16].copy_from_slice(&chunk);
        } else {
            ensure!(op + ll <= n, "tfz literal run out of range");
            dst[op..op + ll].copy_from_slice(&lits[lp..lp + ll]);
        }
        op += ll;
        lp += ll;

        // Match offset.
        let off = if t & 0x80 != 0 {
            rep
        } else if let Some(b) = offsets.get(offp..offp + width) {
            offp += width;
            if wide {
                b[0] as usize | (b[1] as usize) << 8 | (b[2] as usize) << 16
            } else {
                b[0] as usize | (b[1] as usize) << 8
            }
        } else {
            bail!("tfz offsets truncated");
        };
        ensure!(off != 0 && off <= op, "tfz match offset out of range");
        rep = off;
        let from = op - off;

        // Match copy: fixed-size chunks (load into a register-sized array, then store)
        // when the source is at least one chunk back, so a chunk never reads bytes it
        // is about to write. The last chunk may overrun into bytes written later.
        if off >= 32 && op + ml + 32 <= n {
            let mut k = 0;
            while k < ml {
                let chunk: [u8; 32] = dst[from + k..from + k + 32].try_into().expect("32");
                dst[op + k..op + k + 32].copy_from_slice(&chunk);
                k += 32;
            }
        } else if off >= 16 && op + ml + 16 <= n {
            let mut k = 0;
            while k < ml {
                let chunk: [u8; 16] = dst[from + k..from + k + 16].try_into().expect("16");
                dst[op + k..op + k + 16].copy_from_slice(&chunk);
                k += 16;
            }
        } else if off >= 8 && op + ml + 8 <= n {
            let mut k = 0;
            while k < ml {
                let chunk: [u8; 8] = dst[from + k..from + k + 8].try_into().expect("8");
                dst[op + k..op + k + 8].copy_from_slice(&chunk);
                k += 8;
            }
        } else {
            ensure!(op + ml <= n, "tfz match out of range");
            if off >= ml {
                dst.copy_within(from..from + ml, op);
            } else {
                // Overlapping (periodic) match: copy the pattern in doubling runs.
                // Each run's source ends where it starts writing, so runs never
                // overlap, and `copied` stays a multiple of `off` until the last run.
                let mut copied = 0;
                while copied < ml {
                    let run = (off + copied).min(ml - copied);
                    dst.copy_within(from..from + run, op + copied);
                    copied += run;
                }
            }
        }
        op += ml;
    }
    let rest = lit_count - lp;
    ensure!(op + rest == n, "tfz output length mismatch");
    dst[op..].copy_from_slice(&lits[lp..lp + rest]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize, mut x: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn corpus() -> Vec<Vec<u8>> {
        let mut text = Vec::new();
        for i in 0..4000 {
            text.extend_from_slice(
                format!("record {i}: value={} name=item{}\n", i * 7, i % 13).as_bytes(),
            );
        }
        let mut mixed = noise(50_000, 3);
        mixed.extend_from_slice(&text[..60_000]);
        mixed.extend_from_slice(&noise(10_000, 3)); // repeats the start of the noise
        vec![
            vec![],
            vec![42],
            b"abc".to_vec(),
            b"abababababababababababababababab".to_vec(),
            vec![0u8; 100_000],
            noise(70_000, 9),
            text,
            mixed,
            (0..300_000u32).map(|i| (i % 251) as u8).collect(),
        ]
    }

    #[test]
    fn round_trips_all_levels() {
        for data in corpus() {
            for level in [1, 2, 3, 5, 9] {
                let enc = compress(&data, level);
                let mut out = vec![0u8; data.len()];
                decompress(&enc, &mut out)
                    .unwrap_or_else(|e| panic!("len {} level {level}: {e}", data.len()));
                assert_eq!(out, data, "len {} level {level}", data.len());
            }
        }
    }

    #[test]
    fn compresses_structured_data() {
        let data = &corpus()[6];
        let enc = compress(data, 3);
        assert!(
            enc.len() * 4 < data.len(),
            "{} -> {}",
            data.len(),
            enc.len()
        );
    }

    #[test]
    fn corrupt_input_never_panics() {
        let data = &corpus()[7];
        let enc = compress(data, 3);
        let mut out = vec![0u8; data.len()];
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..3000 {
            let mut bad = enc.clone();
            for _ in 0..1 + (x % 4) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let at = (x as usize) % bad.len();
                bad[at] ^= (x >> 32) as u8 | 1;
            }
            let _ = decompress(&bad, &mut out);
            let _ = decompress(&bad[..bad.len() / 2], &mut out);
        }
    }
}

#[cfg(test)]
mod profile {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::time::{Duration, Instant};

    /// Phase timings on a real file:
    /// `TFZ_PROFILE_FILE=<path> cargo test --release -p tenfold-store profile_phases -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn profile_phases() {
        let Ok(path) = std::env::var("TFZ_PROFILE_FILE") else {
            return;
        };
        let env = |k: &str, d: u64| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        };
        let mut f = std::fs::File::open(path).unwrap();
        f.seek(SeekFrom::Start(env("TFZ_PROFILE_OFFSET_MIB", 0) << 20))
            .unwrap();
        let mut data = Vec::new();
        f.take(64 << 20).read_to_end(&mut data).unwrap();
        let level = env("TFZ_LEVEL", 3) as u8;
        let blocks: Vec<(Vec<u8>, usize)> = data
            .chunks(256 * 1024)
            .map(|b| (compress(b, level), b.len()))
            .collect();

        let mut s = Scratch::default();
        let (mut t_lit, mut t_tok) = (Duration::ZERO, Duration::ZERO);
        let (mut lit_n, mut lit_c, mut tok_n, mut tok_c, mut off_c, mut ext_c) = (0, 0, 0, 0, 0, 0);
        for (enc, len) in &blocks {
            let mut c = Cursor { buf: enc };
            c.u8().unwrap();
            c.u8().unwrap();
            c.u32().unwrap();
            let lit = parse_section(&mut c, *len).unwrap();
            let tok = parse_section(&mut c, len / MIN_MATCH + 1).unwrap();
            let off = parse_section(&mut c, *len).unwrap();
            let ext = parse_section(&mut c, *len).unwrap();
            lit_n += lit.count;
            lit_c += lit.payload.len();
            tok_n += tok.count;
            tok_c += tok.payload.len();
            off_c += off.payload.len();
            ext_c += ext.payload.len();
            let t = Instant::now();
            decode_into(&lit, &mut s.lits).unwrap();
            t_lit += t.elapsed();
            let t = Instant::now();
            section_bytes(&tok, &mut s.tokens).unwrap();
            t_tok += t.elapsed();
        }
        let mut dst = vec![0u8; 256 * 1024];
        let t = Instant::now();
        for (enc, len) in &blocks {
            decompress_with(enc, &mut dst[..*len], &mut s).unwrap();
        }
        let t_all = t.elapsed();
        let mb = data.len() as f64 / 1e6;
        println!("level {level}, {:.0} MB, {} blocks", mb, blocks.len());
        println!(
            "literals  {lit_n} bytes -> {lit_c} ({:.1}% of input)",
            100.0 * lit_n as f64 / data.len() as f64
        );
        println!(
            "tokens    {tok_n} -> {tok_c}   avg match+lits per seq {:.1} bytes",
            data.len() as f64 / tok_n.max(1) as f64
        );
        println!("offsets   {off_c} bytes, extras {ext_c} bytes");
        println!(
            "time lit  {:.1} ms ({:.0} MB/s of literals)",
            t_lit.as_secs_f64() * 1e3,
            lit_n as f64 / 1e6 / t_lit.as_secs_f64()
        );
        println!("time tok  {:.1} ms", t_tok.as_secs_f64() * 1e3);
        println!(
            "time all  {:.1} ms ({:.0} MB/s output)",
            t_all.as_secs_f64() * 1e3,
            mb / t_all.as_secs_f64()
        );
        println!(
            "=> sequence loop ~{:.1} ms",
            (t_all - t_lit - t_tok).as_secs_f64() * 1e3
        );

        // Match statistics: what the sequence loop actually has to do.
        let (mut reps, mut ov, mut o16, mut o32, mut ext_l, mut ext_m, mut seqs) =
            (0, 0, 0, 0, 0, 0, 0);
        let mut ml_hist = [0usize; 6];
        for (enc, len) in &blocks {
            let mut c = Cursor { buf: enc };
            c.u8().unwrap();
            let flags = c.u8().unwrap();
            c.u32().unwrap();
            let _lit = parse_section(&mut c, *len).unwrap();
            let tok = parse_section(&mut c, len / MIN_MATCH + 1).unwrap();
            let off = parse_section(&mut c, *len).unwrap();
            let ext = parse_section(&mut c, *len).unwrap();
            let (mut tb, mut ob, mut eb) = (Vec::new(), Vec::new(), Vec::new());
            let toks = section_bytes(&tok, &mut tb).unwrap().to_vec();
            let offs = section_bytes(&off, &mut ob).unwrap().to_vec();
            let exts = section_bytes(&ext, &mut eb).unwrap().to_vec();
            let w = if flags & FLAG_WIDE_OFFSETS != 0 { 3 } else { 2 };
            let (mut op, mut ep, mut rep) = (0usize, 0usize, 0usize);
            for t in toks {
                seqs += 1;
                let mut ml = (t & 15) as usize;
                if (t >> 4) & 7 == 7 {
                    ext_l += 1;
                    read_leb(&exts, &mut ep).unwrap();
                }
                if ml == ML_EXT {
                    ext_m += 1;
                    ml += read_leb(&exts, &mut ep).unwrap();
                }
                ml += MIN_MATCH;
                let o = if t & 0x80 != 0 {
                    reps += 1;
                    rep
                } else {
                    let b = &offs[op..op + w];
                    op += w;
                    let hi = if w == 3 { (b[2] as usize) << 16 } else { 0 };
                    b[0] as usize | (b[1] as usize) << 8 | hi
                };
                rep = o;
                if o < ml {
                    ov += 1;
                } else if o < 16 {
                    o16 += 1;
                } else if o < 32 {
                    o32 += 1;
                }
                let bucket = match ml {
                    4..=7 => 0,
                    8..=15 => 1,
                    16..=31 => 2,
                    32..=63 => 3,
                    64..=255 => 4,
                    _ => 5,
                };
                ml_hist[bucket] += 1;
            }
        }
        let pct = |x: usize| 100.0 * x as f64 / seqs as f64;
        println!(
            "matches {seqs}: rep {:.1}%  overlapping {:.1}%  off<16 {:.1}%  off<32 {:.1}%  ext-lit {:.1}%  ext-match {:.1}%",
            pct(reps), pct(ov), pct(o16), pct(o32), pct(ext_l), pct(ext_m)
        );
        println!(
            "match len  4-7 {:.1}%  8-15 {:.1}%  16-31 {:.1}%  32-63 {:.1}%  64-255 {:.1}%  256+ {:.1}%",
            pct(ml_hist[0]), pct(ml_hist[1]), pct(ml_hist[2]), pct(ml_hist[3]), pct(ml_hist[4]), pct(ml_hist[5])
        );
    }
}
