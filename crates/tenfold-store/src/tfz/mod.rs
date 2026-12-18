//! tfz: tenfold's own block codec.
//!
//! LZ77 with three repeat offsets, and the parse split into separate streams so each
//! can be entropy-coded on its own (the approach of modern game-asset codecs):
//!
//! - literals:  Huffman, 6 interleaved streams
//! - tokens:    one byte per match, Huffman
//!   `bits 6-7` offset kind (0 explicit, 1-3 = repeat offset 0-2),
//!   `bits 3-5` literal run (7 = extended), `bits 0-2` match length - 4 (7 = extended)
//! - offsets:   explicit offsets split into byte planes (low, high, top), each Huffman;
//!   structured data reuses a few strides, so the planes compress well
//! - extras:    LEB128 extensions for long literal runs and matches, Huffman
//!
//! Block layout:
//! ```text
//! version:u8 flags:u8 sequences:u32
//! section literals | tokens | off_lo | off_hi | off_top | extras
//! section = mode:u8 (0 raw, 1 huffman, 2 context-mixed) count:u32 payload_len:u32 payload
//! ```
//! Literals after the last match are the tail of the literal stream. `off_top` is empty
//! unless the block is larger than 64 KiB.
//!
//! Levels 10-12 write version 6, where a section may also be mode 2: adaptive context
//! mixing with a binary arithmetic coder (`cm.rs`). A mode-2 literal section is decoded
//! interleaved with the parse, since its contexts come from the output; the offset
//! planes use the plane before them as a side context. Levels 1-9 still write version 4.
//!
//! The decoder is safe Rust: corrupt input returns an error or wrong bytes, never UB.

pub(crate) mod cm;
pub mod filter;
mod huffman;
mod lanes;
mod optimal;

use std::cell::RefCell;

use anyhow::{bail, ensure, Result};

use crate::dict::Dict;

/// Block format version written by levels 1-9, the first byte of the LZ block (after the
/// filter spec).
pub const VERSION: u8 = 4;
/// Version written by levels from `CM_LEVEL`: sections may use the context-mixing mode.
/// (Version 5 had a heavier context-mixing model and is no longer read.)
pub const VERSION_CM: u8 = 6;
/// Lowest level that writes `VERSION_CM` blocks.
pub const CM_LEVEL: u8 = 10;
/// Highest level `compress` accepts.
pub const MAX_LEVEL: u8 = 12;
/// Sections smaller than this are not tried with the context-mixing coder.
const MIN_CM: usize = 32;
/// A context-mixed section replaces the best other mode only if it is smaller by at
/// least `1 / CM_MIN_GAIN_DIV`.
const CM_MIN_GAIN_DIV: usize = 16;

/// Least saving, in bytes per 1000 symbols, for a section to be context-mixed at a
/// context-mixing level. Decoding a mixed symbol costs about the same whatever it
/// saves, so the lowest level mixes only the sections where it pays most (on game data,
/// literals save 0.1-0.2 bytes per symbol, token and extras sections often well under
/// 0.1) and the highest mixes whatever is smaller.
fn cm_min_saving(level: u8) -> usize {
    match level {
        0..=CM_LEVEL => 60,
        11 => 30,
        _ => 0,
    }
}
const FLAG_WIDE_OFFSETS: u8 = 1;
/// The block was parsed with a shared dictionary in front of it: matches may reach back
/// into the dictionary, which the decoder must supply (see `decompress_dict`).
const FLAG_DICT: u8 = 2;
/// Blocks shorter than this never use a dictionary (the header alone costs more).
const MIN_DICT_INPUT: usize = 16;
const MIN_MATCH: usize = 4;
const LIT_EXT: usize = 7;
const ML_EXT: usize = 7;
const MAX_BLOCK: usize = 1 << 24;
/// Initial repeat offsets (common strides in structured data).
const INITIAL_REPS: [usize; 3] = [1, 4, 8];
/// Extra bytes after decoded literals so literal copies can run 16 at a time.
const SLACK: usize = 32;
/// Sections smaller than this are stored raw; a Huffman header is ~150 bytes.
const MIN_HUFFMAN: usize = 256;

#[derive(Clone, Copy)]
struct Params {
    hash_bits: u32,
    /// Hash-chain candidates, or binary-tree nodes, examined per position.
    depth: u32,
    /// Index every position inside matches (better ratio, slower encode).
    insert_all: bool,
    /// Check whether starting one byte later gives a longer match.
    lazy: bool,
    /// Step grows with the literal run length: 1 + run >> skip_shift.
    skip_shift: u32,
    /// Use the binary-tree match finder (levels 5-9) instead of hash chains.
    bt: bool,
    /// Match length taken at once, without weighing alternatives.
    nice: usize,
    /// Match length at which a tree search stops and splices the new position in.
    limit: usize,
    /// Optimal parser: match lengths priced one by one up to this; longer matches are
    /// priced at their full length only.
    dense: usize,
}

impl Params {
    fn for_level(level: u8) -> Self {
        // Chain finders (levels 1-4) leave `nice` and `dense` unused.
        let (hash_bits, depth, insert_all, lazy, skip_shift) = match level {
            0 | 1 => (15, 1, false, false, 5),
            2 => (16, 4, true, false, 6),
            3 => (16, 16, true, true, 7),
            4 => (17, 64, true, true, 8),
            _ => (20, 32, true, true, 31),
        };
        // Levels 5-9 use the tree finder; 6-9 the optimal parser, whose `nice` and
        // `dense` trade speed for ratio, and whose `depth` bounds nodes per position.
        let (depth, nice, dense) = match level {
            0..=4 => (depth, 0, 0),
            5 => (16, 64, 0),
            6 => (32, 448, 128),
            7 => (32, 448, usize::MAX),
            8 => (96, 768, usize::MAX),
            9 | 10 => (192, 1024, usize::MAX),
            11 => (384, 2048, usize::MAX),
            _ => (768, 4096, usize::MAX),
        };
        Self {
            hash_bits,
            depth,
            insert_all,
            lazy,
            skip_shift,
            bt: level >= 5,
            nice,
            limit: TREE_LIMIT,
            dense,
        }
    }
}

/// Repeat-offset update shared by encoder and decoder.
#[inline(always)]
fn update_reps(reps: &mut [usize; 3], kind: u8, off: usize) {
    match kind {
        0 => {
            reps[2] = reps[1];
            reps[1] = reps[0];
            reps[0] = off;
        }
        1 => {}
        2 => reps.swap(0, 1),
        _ => {
            let r2 = reps[2];
            reps[2] = reps[1];
            reps[1] = reps[0];
            reps[0] = r2;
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

/// Like `match_len` but compares at most `cap` bytes (`b + cap` must not pass the end).
#[inline]
fn match_len_capped(s: &[u8], a: usize, b: usize, cap: usize) -> usize {
    let mut len = 0;
    while len + 8 <= cap {
        let x = read_u64(s, a + len) ^ read_u64(s, b + len);
        if x != 0 {
            return len + (x.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while len < cap && s[a + len] == s[b + len] {
        len += 1;
    }
    len
}

#[derive(Clone, Copy, Default)]
struct Found {
    len: usize,
    off: usize,
}

const NONE: u32 = u32::MAX;
/// Null link in the binary trees: zero, so the tables come as untouched zero pages.
/// Position 0 is therefore never indexed (nothing can precede it).
const TREE_NONE: u32 = 0;
/// Matches at least this long are indexed only at their tail.
const LONG_MATCH: usize = 128;
/// Positions at the end of a long match that are still indexed.
const LONG_MATCH_TAIL: usize = 64;
/// Tree searches compare at most this many bytes per node.
const TREE_LIMIT: usize = 4096;

struct Matcher<'a> {
    src: &'a [u8],
    p: Params,
    /// Hash chain head, or root of the binary tree for this hash.
    head: Vec<u32>,
    /// Hash chains: previous position with the same hash.
    prev: Vec<u32>,
    /// Binary trees: `son[2 * i]` and `son[2 * i + 1]` are the children of position `i`
    /// (suffixes ordered smaller / larger than `i`'s).
    son: Vec<u32>,
    hash_shift: u32,
    /// Next position not yet inserted into the hash structures.
    next_insert: usize,
    /// Positions at or past this are never inserted (a 4-byte read must fit).
    insert_end: usize,
}

impl<'a> Matcher<'a> {
    fn new(src: &'a [u8], p: Params) -> Self {
        // A small block gets a small table: clearing 4 MiB per 64 KiB block would dominate.
        let bits = if p.bt {
            p.hash_bits
                .min((usize::BITS - src.len().leading_zeros()).max(10))
        } else {
            p.hash_bits
        };
        Self {
            src,
            p,
            head: vec![if p.bt { TREE_NONE } else { NONE }; 1 << bits],
            prev: if p.depth > 1 && !p.bt {
                vec![NONE; src.len()]
            } else {
                Vec::new()
            },
            son: if p.bt {
                vec![TREE_NONE; 2 * src.len()]
            } else {
                Vec::new()
            },
            hash_shift: 32 - bits,
            next_insert: usize::from(p.bt),
            insert_end: src.len().saturating_sub(MIN_MATCH - 1),
        }
    }

    #[inline(always)]
    fn hash(&self, i: usize) -> usize {
        (read_u32(self.src, i).wrapping_mul(0x9E37_79B1) >> self.hash_shift) as usize
    }

    #[inline]
    fn insert(&mut self, i: usize) {
        if self.p.bt {
            self.bt_walk(i, usize::MAX, |_, _| {});
            return;
        }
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

    /// Index the positions a match of `len` bytes ending at `end` skipped over. Inside a
    /// long match only the tail is indexed: the matched source offers the same bytes,
    /// and walking every position of a long run costs a full `nice` compare each.
    fn insert_after_match(&mut self, end: usize, len: usize) {
        if self.p.bt && len >= LONG_MATCH {
            self.next_insert = self.next_insert.max(end.saturating_sub(LONG_MATCH_TAIL));
        }
        self.insert_upto(end - 1);
    }

    /// Insert every position before `i` (tree finder: `i` itself goes in with its search).
    fn insert_below(&mut self, i: usize) {
        let end = i.min(self.insert_end);
        while self.next_insert < end {
            self.insert(self.next_insert);
            self.next_insert += 1;
        }
        self.next_insert = self.next_insert.max(i);
    }

    /// Insert `i` into its binary tree while searching it: `hit(len, offset)` is called
    /// for every node that matches longer than `best` (and than all earlier hits), so
    /// lengths strictly increase. Lengths are capped at `limit`; the caller extends.
    /// The search ends at `limit`, after `depth` nodes, or at a null link; in the first
    /// case `i` takes over the matched node's place, since it is as good and newer.
    fn bt_walk(&mut self, i: usize, mut best: usize, mut hit: impl FnMut(usize, usize)) {
        let src = self.src;
        let limit = self.p.limit.min(src.len() - i);
        let h = self.hash(i);
        let mut cand = self.head[h];
        self.head[h] = i as u32;
        let (mut lo, mut hi) = (2 * i, 2 * i + 1);
        let (mut len_lo, mut len_hi) = (0, 0);
        let mut depth = self.p.depth;
        loop {
            if cand == TREE_NONE || depth == 0 {
                self.son[lo] = TREE_NONE;
                self.son[hi] = TREE_NONE;
                return;
            }
            depth -= 1;
            let c = cand as usize;
            // Everything under this node shares at least the shorter side's prefix.
            let known = len_lo.min(len_hi);
            let len = known + match_len_capped(src, c + known, i + known, limit - known);
            if len > best {
                best = len;
                hit(len, i - c);
            }
            if len >= limit {
                self.son[lo] = self.son[2 * c];
                self.son[hi] = self.son[2 * c + 1];
                return;
            }
            if src[c + len] < src[i + len] {
                self.son[lo] = cand;
                lo = 2 * c + 1;
                len_lo = len;
                cand = self.son[lo];
            } else {
                self.son[hi] = cand;
                hi = 2 * c;
                len_hi = len;
                cand = self.son[hi];
            }
        }
    }

    /// Every useful match at `i` (inserting `i` first), in strictly increasing length:
    /// repeat offsets first, then tree candidates. Needs the binary-tree finder.
    fn find_all(&mut self, i: usize, reps: &[usize; 3], out: &mut Vec<Found>) {
        out.clear();
        let src = self.src;
        let mut best = MIN_MATCH - 1;
        for &r in reps {
            if r <= i {
                let l = match_len(src, i - r, i);
                if l > best {
                    out.push(Found { len: l, off: r });
                    best = l;
                }
            }
        }
        if i == 0 || i >= self.insert_end {
            return;
        }
        self.insert_below(i);
        let n0 = out.len();
        self.bt_walk(i, best, |len, off| out.push(Found { len, off }));
        self.next_insert = i + 1;
        // The walk stops comparing at `limit`; a match that reached it may run on.
        if out.len() > n0 {
            let last = out.last_mut().expect("pushed");
            if last.len >= self.p.limit {
                last.len = match_len(src, i - last.off, i);
            }
        }
    }

    /// Best match at `i` (inserting `i` first), preferring repeat offsets.
    fn find(&mut self, i: usize, reps: &[usize; 3]) -> Found {
        let src = self.src;
        let mut best = Found::default();
        for &r in reps {
            if r <= i {
                let l = match_len(src, i - r, i);
                if l >= MIN_MATCH && l > best.len {
                    best = Found { len: l, off: r };
                }
            }
        }
        if i + MIN_MATCH > src.len() {
            return best;
        }
        // A repeat match costs no offset bytes; require a real gain to leave it.
        let mut bar = if best.len > 0 { best.len + 1 } else { 0 };
        if self.p.bt {
            if i == 0 || i >= self.insert_end {
                return best;
            }
            self.insert_below(i);
            let mut found = None;
            self.bt_walk(i, bar.max(MIN_MATCH - 1), |len, off| {
                found = Some(Found { len, off });
            });
            self.next_insert = i + 1;
            if let Some(mut f) = found {
                if f.len >= self.p.limit {
                    f.len = match_len(src, i - f.off, i);
                }
                best = f;
            }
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
        while cand != NONE && depth > 0 {
            let c = cand as usize;
            if c >= i {
                break;
            }
            // Quick reject: the byte that would extend the best match must agree.
            if i + bar < src.len() && src[c + bar] == src[i + bar] {
                let l = match_len(src, c, i);
                if l > bar.max(MIN_MATCH - 1) {
                    best = Found { len: l, off: i - c };
                    bar = l;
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

#[derive(Default)]
struct Streams {
    lits: Vec<u8>,
    tokens: Vec<u8>,
    off_lo: Vec<u8>,
    off_hi: Vec<u8>,
    off_top: Vec<u8>,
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
    fn emit(
        &mut self,
        src: &[u8],
        anchor: usize,
        at: usize,
        f: Found,
        reps: &mut [usize; 3],
        wide: bool,
    ) {
        let ll = at - anchor;
        self.lits.extend_from_slice(&src[anchor..at]);
        let kind = match reps.iter().position(|&r| r == f.off) {
            Some(k) => k as u8 + 1,
            None => {
                self.off_lo.push(f.off as u8);
                self.off_hi.push((f.off >> 8) as u8);
                if wide {
                    self.off_top.push((f.off >> 16) as u8);
                }
                0
            }
        };
        update_reps(reps, kind, f.off);
        let mut token = kind << 6;
        if ll >= LIT_EXT {
            token |= (LIT_EXT as u8) << 3;
            put_leb(&mut self.extras, ll - LIT_EXT);
        } else {
            token |= (ll as u8) << 3;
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
    write_section_with(out, data, None, 0);
}

/// Write `data` raw, Huffman-coded or as the given context-mixed payload, whichever is
/// smallest. The mixed payload must also save `min_saving` bytes per 1000 symbols (see
/// `cm_min_saving`).
fn write_section_with(out: &mut Vec<u8>, data: &[u8], mixed: Option<Vec<u8>>, min_saving: usize) {
    let huff = (data.len() >= MIN_HUFFMAN).then(|| huffman::encode(data));
    let mut best: (u8, &[u8]) = (0, data);
    if let Some(h) = &huff {
        if h.len() < best.1.len() {
            best = (1, h);
        }
    }
    if let Some(m) = &mixed {
        // Context mixing decodes far slower than Huffman: it must pay for itself.
        if m.len() + best.1.len() / CM_MIN_GAIN_DIV < best.1.len()
            && (best.1.len() - m.len()) * 1000 >= data.len() * min_saving
        {
            best = (2, m);
        }
    }
    out.push(best.0);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(best.1.len() as u32).to_le_bytes());
    out.extend_from_slice(best.1);
}

/// Context-mix a section if it is long enough to be worth trying.
fn mix_section(data: &[u8], side: Option<&[u8]>) -> Option<Vec<u8>> {
    (data.len() >= MIN_CM).then(|| cm::encode_bytes(data, side))
}

/// Replay a parse and call `f(pos, rep0, run)` for every literal in output order: its
/// output position, the most recent match offset and the literals since the last match.
/// `total` is the block length; literals after the last match are included.
fn for_each_literal(
    st: &Streams,
    wide: bool,
    total: usize,
    mut f: impl FnMut(usize, usize, usize),
) {
    let (mut pos, mut k, mut ep) = (0usize, 0usize, 0usize);
    let mut reps = INITIAL_REPS;
    for &t in &st.tokens {
        let kind = t >> 6;
        let mut ll = ((t >> 3) & 7) as usize;
        let mut ml = (t & 7) as usize;
        if ll == LIT_EXT {
            ll += read_leb(&st.extras, &mut ep).expect("encoder extras are well formed");
        }
        if ml == ML_EXT {
            ml += read_leb(&st.extras, &mut ep).expect("encoder extras are well formed");
        }
        for run in 0..ll {
            f(pos, reps[0], run);
            pos += 1;
        }
        let off = if kind == 0 {
            let mut o = st.off_lo[k] as usize | (st.off_hi[k] as usize) << 8;
            if wide {
                o |= (st.off_top[k] as usize) << 16;
            }
            k += 1;
            o
        } else {
            reps[kind as usize - 1]
        };
        update_reps(&mut reps, kind, off);
        pos += ml + MIN_MATCH;
    }
    for run in 0..total - pos {
        f(pos + run, reps[0], run);
    }
}

/// Context-mix the literals of a parse. The model's contexts are the output bytes, so the
/// parse is replayed to know each literal's position and the repeat offset in force.
fn mix_literals(src: &[u8], st: &Streams, wide: bool) -> Option<Vec<u8>> {
    if st.lits.len() < MIN_CM {
        return None;
    }
    let mut model = cm::LitModel::new(st.lits.len());
    let mut enc = cm::Encoder::new();
    for_each_literal(st, wide, src.len(), |pos, rep0, run| {
        model.code(&mut enc, src, pos, rep0, run, src[pos]);
    });
    Some(enc.finish())
}

/// `VERSION_CM` sections: each is stored raw, Huffman-coded or context-mixed. A section
/// is mixed only if that saves `min_saving` bytes per 1000 symbols (see `cm_min_saving`).
fn write_sections_cm(out: &mut Vec<u8>, src: &[u8], st: &Streams, wide: bool, min_saving: usize) {
    let s = min_saving;
    write_section_with(out, &st.lits, mix_literals(src, st, wide), s);
    write_section_with(out, &st.tokens, mix_section(&st.tokens, None), s);
    write_section_with(out, &st.off_lo, mix_section(&st.off_lo, None), s);
    let hi = mix_section(&st.off_hi, Some(&st.off_lo));
    write_section_with(out, &st.off_hi, hi, s);
    let top = mix_section(&st.off_top, Some(&st.off_hi));
    write_section_with(out, &st.off_top, top, s);
    let extras = (st.extras.len() >= MIN_CM)
        .then(|| cm::encode_extras(&st.tokens, &st.extras))
        .flatten();
    write_section_with(out, &st.extras, extras, s);
}

/// Compress one block. Levels 1 (fastest) to 9 (smallest Huffman-coded), then 10-12
/// (context mixing: smaller still, slow to encode and decode).
///
/// Output: a filter spec followed by the LZ block of the filtered data. The filter is
/// chosen by trial compression (see `choose_filter`). Blocks larger than `SEGMENT` are
/// segmented: each `SEGMENT` bytes gets its own filter (game data changes layout every
/// few hundred KiB), and LZ still runs over the whole block, so long-range matches
/// survive. Layout: `SEGMENTED`, then one spec per segment, then the LZ block.
pub fn compress(src: &[u8], level: u8) -> Vec<u8> {
    if src.len() > SEGMENT {
        let specs: Vec<filter::Spec> = src
            .chunks(SEGMENT)
            .map(|seg| choose_filter(seg, level))
            .collect();
        let mut out = Vec::new();
        if specs.iter().all(filter::Spec::is_none) {
            filter::Spec::Plain(filter::Filter::None).write(&mut out);
            out.extend_from_slice(&compress_lz(src, level));
            return out;
        }
        out.push(SEGMENTED);
        let mut filtered = Vec::with_capacity(src.len());
        for (seg, spec) in src.chunks(SEGMENT).zip(&specs) {
            spec.write(&mut out);
            if spec.is_none() {
                filtered.extend_from_slice(seg);
            } else {
                filtered.extend_from_slice(&spec.apply(seg));
            }
        }
        out.extend_from_slice(&compress_lz(&filtered, level));
        return out;
    }
    let spec = choose_filter(src, level);
    let mut out = Vec::new();
    spec.write(&mut out);
    if spec.is_none() {
        out.extend_from_slice(&compress_lz(src, level));
    } else {
        out.extend_from_slice(&compress_lz(&spec.apply(src), level));
    }
    out
}

/// Compress one block with a shared dictionary as history. Returns the block and whether
/// it uses the dictionary: the block is also compressed without it, and the smaller of
/// the two wins, so a dictionary never makes a block larger. A block that uses it must be
/// decoded with `decompress_dict` and the same dictionary.
///
/// The dictionary is only tried with no filter (a filter changes what bytes look like,
/// and the dictionary holds unfiltered content), and not at all for blocks under 16
/// bytes or when `dict + block` would pass the 16 MiB offset range.
pub fn compress_with_dict(src: &[u8], level: u8, dict: &Dict) -> (Vec<u8>, bool) {
    let plain = compress(src, level);
    if src.len() < MIN_DICT_INPUT || dict.len() + src.len() > MAX_BLOCK {
        return (plain, false);
    }
    let mut joined = Vec::with_capacity(dict.len() + src.len());
    joined.extend_from_slice(dict.as_bytes());
    joined.extend_from_slice(src);
    let mut out = Vec::new();
    filter::Spec::Plain(filter::Filter::None).write(&mut out);
    out.extend_from_slice(&compress_lz_from(&joined, level, dict.len()));
    if out.len() < plain.len() {
        (out, true)
    } else {
        (plain, false)
    }
}

/// Pick the filter that compresses `src` smallest, by trial compression of a sample:
/// 64 KiB at level 1 below level 7, 256 KiB at level 3 from level 7 up. The `Lanes4`
/// plan is made from the same sample and only trialled when its estimate beats plain
/// byte planes.
fn choose_filter(src: &[u8], level: u8) -> filter::Spec {
    use filter::{Filter, Spec};
    const SAMPLE: usize = 64 * 1024;
    const DEEP_SAMPLE: usize = 256 * 1024;
    if src.len() < 4096 {
        return Spec::Plain(Filter::None);
    }
    let (sample, trial_level) = if level >= 7 {
        let n = DEEP_SAMPLE.min(src.len());
        let start = ((src.len() - n) / 2) & !15;
        (&src[start..start + n], 3)
    } else if src.len() <= SAMPLE {
        (src, 1)
    } else {
        let start = ((src.len() - SAMPLE) / 2) & !15;
        (&src[start..start + SAMPLE], 1)
    };
    let trial = |spec: Spec| {
        if spec.is_none() {
            compress_lz(sample, trial_level).len()
        } else {
            compress_lz(&spec.apply(sample), trial_level).len()
        }
    };
    let mut best = (usize::MAX, Spec::Plain(Filter::None));
    for f in filter::ALL {
        let size = trial(Spec::Plain(f));
        if size < best.0 {
            best = (size, Spec::Plain(f));
        }
    }
    if let Some(plan) = filter::plan_lanes(sample) {
        if plan.bits < plan.raw_bits * LANES_TRIAL_RATIO {
            let spec = Spec::Lanes(plan.lanes);
            let size = trial(spec);
            if size < best.0 {
                best = (size, spec);
            }
        }
    }
    best.1
}

/// First byte of a segmented block (never a filter id: those are small).
const SEGMENTED: u8 = 0xFE;
/// Filter segment size for blocks larger than this (matches the size the filters were
/// tuned on).
const SEGMENT: usize = 256 * 1024;

/// A `Lanes4` plan is only trialled when its estimated bits are below this fraction of
/// the estimate for plain byte planes.
const LANES_TRIAL_RATIO: f32 = 0.97;

/// Literal price scales (see `optimal::order1_prices`) tried by the context-mixing
/// levels. Each is a full parse and encode; the smallest block wins.
fn lit_scales(level: u8) -> &'static [f64] {
    match level {
        0..=CM_LEVEL => &[0.45],
        11 => &[0.35, 0.6],
        _ => &[0.3, 0.45, 0.7],
    }
}

/// LZ-compress one block without a filter.
fn compress_lz(src: &[u8], level: u8) -> Vec<u8> {
    compress_lz_from(src, level, 0)
}

/// Compress `src[start..]` with `src[..start]` as shared history (a dictionary): the
/// first `start` bytes are indexed for matching but never emitted. `start == 0` is the
/// plain format; otherwise the block carries `FLAG_DICT`.
fn compress_lz_from(src: &[u8], level: u8, start: usize) -> Vec<u8> {
    assert!(src.len() <= MAX_BLOCK, "tfz block larger than 16 MiB");
    let wide = src.len() > 1 << 16;
    if level < CM_LEVEL || start > 0 {
        // Dictionary blocks use the Huffman levels: the context-mixing models assume the
        // block starts at its first byte.
        let (st, sequences) = parse(src, level.min(9), wide, start);
        return write_block(src, &st, sequences, wide, None, start);
    }
    // Context-mixing levels: the parse prices literals from a first parse, scaled by a
    // data-dependent factor, so try several and keep the smallest block.
    let first =
        (src.len() >= MIN_MATCH + 8).then(|| parse_lazy(src, Params::for_level(3), wide, 0));
    lit_scales(level)
        .iter()
        .map(|&scale| {
            let (st, sequences) = match &first {
                Some((first, _)) => {
                    let prices = optimal::Prices::from_streams(first, Some((src, wide, scale)));
                    optimal::parse(src, Params::for_level(level), &prices, wide, 0)
                }
                None => parse_lazy(src, Params::for_level(level), wide, 0),
            };
            write_block(src, &st, sequences, wide, Some(cm_min_saving(level)), 0)
        })
        // A plain level-9 block is also a candidate, so a context-mixing level is never
        // larger than level 9 (tiny blocks cannot pay the arithmetic coder's flush bytes).
        .chain(std::iter::once_with(|| {
            let (st, sequences) = parse(src, 9, wide, 0);
            write_block(src, &st, sequences, wide, None, 0)
        }))
        .min_by_key(Vec::len)
        .expect("at least one candidate")
}

/// Serialise a parse: version, flags, sequence count and the six sections.
fn write_block(
    src: &[u8],
    st: &Streams,
    sequences: u32,
    wide: bool,
    // `Some(min_saving)`: a context-mixing block (see `cm_min_saving`).
    mixed: Option<usize>,
    start: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() / 2 + 64);
    out.push(if mixed.is_some() { VERSION_CM } else { VERSION });
    let mut flags = 0;
    if wide {
        flags |= FLAG_WIDE_OFFSETS;
    }
    if start > 0 {
        flags |= FLAG_DICT;
    }
    out.push(flags);
    out.extend_from_slice(&sequences.to_le_bytes());
    if let Some(min_saving) = mixed {
        write_sections_cm(&mut out, src, st, wide, min_saving);
        return out;
    }
    for s in [
        &st.lits,
        &st.tokens,
        &st.off_lo,
        &st.off_hi,
        &st.off_top,
        &st.extras,
    ] {
        write_section(&mut out, s);
    }
    out
}

/// Parse `src[start..]` into streams at a Huffman level (1-9); `src[..start]` is
/// history only. Returns the streams and the sequence count.
fn parse(src: &[u8], level: u8, wide: bool, start: usize) -> (Streams, u32) {
    if level >= 6 && src.len() >= MIN_MATCH + 8 {
        // Learn symbol prices from a cheap greedy parse, then parse by price.
        let (first, _) = parse_lazy(src, Params::for_level(3), wide, start);
        let prices = optimal::Prices::from_streams(&first, None);
        optimal::parse(src, Params::for_level(level), &prices, wide, start)
    } else {
        parse_lazy(src, Params::for_level(level), wide, start)
    }
}

/// Greedy/lazy hash-chain parse of `src[start..]`; `src[..start]` is history only.
/// Returns the streams and the sequence count.
fn parse_lazy(src: &[u8], p: Params, wide: bool, start: usize) -> (Streams, u32) {
    let mut st = Streams::default();
    let mut sequences = 0u32;
    let mut anchor = start;

    if src.len() >= MIN_MATCH + 8 {
        let mut m = Matcher::new(src, p);
        m.insert_below(start);
        let end = src.len() - MIN_MATCH;
        let mut reps = INITIAL_REPS;
        let mut i = start;
        while i < end {
            let mut cur = m.find(i, &reps);
            if cur.len < MIN_MATCH {
                i += 1 + ((i - anchor) >> p.skip_shift);
                continue;
            }
            while p.lazy && i + 1 < end && !(p.bt && cur.len >= p.nice) {
                let next = m.find(i + 1, &reps);
                if next.len > cur.len + 1 {
                    i += 1;
                    cur = next;
                } else {
                    break;
                }
            }
            st.emit(src, anchor, i, cur, &mut reps, wide);
            sequences += 1;
            i += cur.len;
            anchor = i;
            if p.insert_all {
                m.insert_after_match(i, cur.len);
            } else if i - 2 < m.insert_end {
                m.insert(i - 2);
                m.next_insert = m.next_insert.max(i - 1);
            }
        }
    }
    st.lits.extend_from_slice(&src[anchor..]);
    (st, sequences)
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

fn parse_section<'a>(c: &mut Cursor<'a>, max_count: usize, cm_ok: bool) -> Result<Section<'a>> {
    let mode = c.u8()?;
    let count = c.u32()?;
    let plen = c.u32()?;
    ensure!(count <= max_count, "tfz section larger than its block");
    let payload = c.take(plen)?;
    match mode {
        0 => ensure!(plen == count, "tfz raw section length mismatch"),
        1 => {}
        2 if cm_ok => {}
        _ => bail!("tfz unknown section mode {mode}"),
    }
    Ok(Section {
        mode,
        count,
        payload,
    })
}

/// Decode a section into `scratch` (grown, never shrunk or zeroed: callers only rely
/// on `count + SLACK` bytes being addressable). `side` is the context plane of a
/// context-mixed section.
fn decode_into(sec: &Section<'_>, scratch: &mut Vec<u8>, side: Option<&[u8]>) -> Result<()> {
    if scratch.len() < sec.count + SLACK {
        scratch.resize(sec.count + SLACK, 0);
    }
    let out = &mut scratch[..sec.count];
    match sec.mode {
        0 => {
            out.copy_from_slice(sec.payload);
            Ok(())
        }
        1 => huffman::decode(sec.payload, out),
        _ => cm::decode_bytes(sec.payload, out, side),
    }
}

/// Borrow a raw section in place, or decode a coded one into `scratch`.
fn section_bytes<'a>(
    sec: &Section<'a>,
    scratch: &'a mut Vec<u8>,
    side: Option<&[u8]>,
) -> Result<&'a [u8]> {
    if sec.mode == 0 {
        return Ok(sec.payload);
    }
    decode_into(sec, scratch, side)?;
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
    lo: Vec<u8>,
    hi: Vec<u8>,
    top: Vec<u8>,
    extras: Vec<u8>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::default());
}

thread_local! {
    static FILTERED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// History buffer for dictionary blocks: the dictionary, then the block being decoded.
/// Decoding never writes below `base`, so the dictionary is copied in only when it
/// changes, not once per block.
#[derive(Default)]
struct Window {
    id: u64,
    base: usize,
    buf: Vec<u8>,
}

thread_local! {
    static WINDOW: RefCell<Window> = RefCell::new(Window::default());
}

/// Decode one block into `dst`, which must be exactly the original length. Fails on a
/// block that was compressed with a dictionary; use `decompress_dict` for those.
pub fn decompress(src: &[u8], dst: &mut [u8]) -> Result<()> {
    decompress_dict(src, dst, None)
}

/// Like `decompress`, with the dictionary the block was compressed with (if any). A
/// dictionary passed for a block that does not use one is ignored; a block that needs
/// one and gets none, or the wrong one, is an error or decodes to wrong bytes (which the
/// store's BLAKE3 check catches), never UB or a panic.
pub fn decompress_dict(src: &[u8], dst: &mut [u8], dict: Option<&Dict>) -> Result<()> {
    if let Some(rest) = src.strip_prefix(&[SEGMENTED]) {
        return decompress_segmented(rest, dst);
    }
    let (f, lz) = filter::Spec::read(src)?;
    let wants_dict = lz.get(1).is_some_and(|&flags| flags & FLAG_DICT != 0);
    if wants_dict {
        let Some(dict) = dict else {
            bail!("tfz block needs a dictionary");
        };
        return decompress_windowed(&f, lz, dst, dict);
    }
    SCRATCH.with(|cell| {
        let mut s = cell.borrow_mut();
        if f.is_none() {
            return decompress_with(lz, dst, 0, &mut s);
        }
        FILTERED.with(|fb| {
            let mut tmp = fb.borrow_mut();
            if tmp.len() < dst.len() {
                tmp.resize(dst.len(), 0);
            }
            let tmp = &mut tmp[..dst.len()];
            decompress_with(lz, tmp, 0, &mut s)?;
            f.undo(tmp, dst)
        })
    })
}

/// Decode a segmented block (see `compress`): one filter spec per `SEGMENT` bytes of
/// output, then the LZ block of the filtered data.
fn decompress_segmented(mut rest: &[u8], dst: &mut [u8]) -> Result<()> {
    let n = dst.len().div_ceil(SEGMENT);
    ensure!(n >= 2, "tfz segmented block smaller than two segments");
    let mut specs = Vec::with_capacity(n);
    for _ in 0..n {
        let (spec, r) = filter::Spec::read(rest)?;
        specs.push(spec);
        rest = r;
    }
    let lz = rest;
    ensure!(
        lz.get(1).is_none_or(|&flags| flags & FLAG_DICT == 0),
        "tfz segmented block cannot use a dictionary"
    );
    SCRATCH.with(|cell| {
        let mut s = cell.borrow_mut();
        FILTERED.with(|fb| {
            let mut tmp = fb.borrow_mut();
            if tmp.len() < dst.len() {
                tmp.resize(dst.len(), 0);
            }
            let tmp = &mut tmp[..dst.len()];
            decompress_with(lz, tmp, 0, &mut s)?;
            for ((spec, from), to) in specs
                .iter()
                .zip(tmp.chunks(SEGMENT))
                .zip(dst.chunks_mut(SEGMENT))
            {
                if spec.is_none() {
                    to.copy_from_slice(from);
                } else {
                    spec.undo(from, to)?;
                }
            }
            Ok(())
        })
    })
}

/// Decode a dictionary block: LZ-decode into `dict || output`, then take the tail.
fn decompress_windowed(f: &filter::Spec, lz: &[u8], dst: &mut [u8], dict: &Dict) -> Result<()> {
    let base = dict.len();
    let total = base + dst.len();
    ensure!(total <= MAX_BLOCK, "tfz dictionary block over 16 MiB");
    SCRATCH.with(|cell| {
        let mut s = cell.borrow_mut();
        WINDOW.with(|wcell| {
            let mut w = wcell.borrow_mut();
            let fresh = w.id != dict.id() || w.base != base;
            if w.buf.len() < total {
                w.buf.resize(total, 0);
            }
            if fresh {
                w.buf[..base].copy_from_slice(dict.as_bytes());
                w.id = dict.id();
                w.base = base;
            }
            let win = &mut w.buf[..total];
            decompress_with(lz, win, base, &mut s)?;
            if f.is_none() {
                dst.copy_from_slice(&win[base..]);
                Ok(())
            } else {
                f.undo(&win[base..], dst)
            }
        })
    })
}

/// Decode `lz` into `dst[base..]`; `dst[..base]` is dictionary history that matches may
/// reach into and that is never written.
fn decompress_with(src: &[u8], dst: &mut [u8], base: usize, s: &mut Scratch) -> Result<()> {
    let n = dst.len();
    let mut c = Cursor { buf: src };
    let version = c.u8()?;
    ensure!(
        version == VERSION || version == VERSION_CM,
        "tfz unknown version"
    );
    let cm_ok = version == VERSION_CM;
    let flags = c.u8()?;
    let sequences = c.u32()?;
    let lit_sec = parse_section(&mut c, n, cm_ok)?;
    let tok_sec = parse_section(&mut c, n / MIN_MATCH + 1, cm_ok)?;
    let lo_sec = parse_section(&mut c, n, cm_ok)?;
    let hi_sec = parse_section(&mut c, n, cm_ok)?;
    let top_sec = parse_section(&mut c, n, cm_ok)?;
    let ext_sec = parse_section(&mut c, n, cm_ok)?;
    ensure!(c.buf.is_empty(), "tfz trailing bytes");
    ensure!(tok_sec.count == sequences, "tfz token count mismatch");
    let n_off = lo_sec.count;
    ensure!(hi_sec.count == n_off, "tfz offset planes differ");
    let wide = flags & FLAG_WIDE_OFFSETS != 0;
    ensure!(
        top_sec.count == if wide { n_off } else { 0 },
        "tfz offset planes differ"
    );

    let tokens = section_bytes(&tok_sec, &mut s.tokens, None)?;
    let lo = section_bytes(&lo_sec, &mut s.lo, None)?;
    let hi = section_bytes(&hi_sec, &mut s.hi, Some(lo))?;
    let top: &[u8] = if wide {
        section_bytes(&top_sec, &mut s.top, Some(hi))?
    } else {
        // A zero plane keeps the offset assembly branch-free.
        if s.top.len() < n_off {
            s.top.resize(n_off, 0);
        }
        s.top[..n_off].fill(0);
        &s.top[..n_off]
    };
    let extras = if ext_sec.mode == 2 {
        // Context-mixed extras are coded field by field along the tokens.
        if s.extras.len() < ext_sec.count + SLACK {
            s.extras.resize(ext_sec.count + SLACK, 0);
        }
        let out = &mut s.extras[..ext_sec.count];
        cm::decode_extras(ext_sec.payload, tokens, out)?;
        &s.extras[..ext_sec.count]
    } else {
        section_bytes(&ext_sec, &mut s.extras, None)?
    };
    let (lo, hi, top) = (&lo[..n_off], &hi[..n_off], &top[..n_off]);

    let lit_count = lit_sec.count;
    if lit_sec.mode == 2 {
        ensure!(base == 0, "tfz context-mixed block cannot use a dictionary");
        let planes = Planes {
            tokens,
            lo,
            hi,
            top,
            extras,
        };
        return decode_mixed(&lit_sec, &planes, dst);
    }
    // Literals always go to scratch so 16-byte copies can overrun into slack.
    decode_into(&lit_sec, &mut s.lits, None)?;
    let lits = &s.lits[..lit_count + SLACK];

    let (mut op, mut lp, mut k, mut ep) = (base, 0usize, 0usize, 0usize);
    let mut reps = INITIAL_REPS;
    for &t in tokens {
        let kind = t >> 6;
        let llc = ((t >> 3) & 7) as usize;
        let mlc = (t & 7) as usize;

        // Fast path: literal run < 7, match length < 11, offset >= 16, room to
        // overrun the output. Fixed 16-byte copies and one predictable branch.
        if llc < LIT_EXT && mlc < ML_EXT && op + 48 <= n && lp + llc <= lit_count {
            let off = if kind == 0 {
                match (lo.get(k), hi.get(k), top.get(k)) {
                    (Some(&a), Some(&b), Some(&c)) => {
                        a as usize | (b as usize) << 8 | (c as usize) << 16
                    }
                    _ => bail!("tfz offsets truncated"),
                }
            } else {
                reps[kind as usize - 1]
            };
            if off >= 16 && off <= op + llc {
                let chunk: [u8; 16] = lits[lp..lp + 16].try_into().expect("16");
                dst[op..op + 16].copy_from_slice(&chunk);
                op += llc;
                lp += llc;
                let from = op - off;
                let m: [u8; 16] = dst[from..from + 16].try_into().expect("16");
                dst[op..op + 16].copy_from_slice(&m);
                op += mlc + MIN_MATCH;
                k += (kind == 0) as usize;
                update_reps(&mut reps, kind, off);
                continue;
            }
        }

        let mut ll = llc;
        if ll == LIT_EXT {
            ll += read_leb(extras, &mut ep)?;
        }
        let mut ml = mlc;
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
        let off = if kind == 0 {
            let (Some(&a), Some(&b), Some(&c)) = (lo.get(k), hi.get(k), top.get(k)) else {
                bail!("tfz offsets truncated");
            };
            k += 1;
            a as usize | (b as usize) << 8 | (c as usize) << 16
        } else {
            reps[kind as usize - 1]
        };
        ensure!(off != 0 && off <= op, "tfz match offset out of range");
        update_reps(&mut reps, kind, off);
        let from = op - off;

        // Match copy: fixed-size chunks (load into an array, then store) when the
        // source is at least one chunk back, so a chunk never reads bytes it is about
        // to write. The last chunk may overrun into bytes written later.
        if off >= 32 && op + ml + 32 <= n {
            let mut j = 0;
            while j < ml {
                let chunk: [u8; 32] = dst[from + j..from + j + 32].try_into().expect("32");
                dst[op + j..op + j + 32].copy_from_slice(&chunk);
                j += 32;
            }
        } else if off >= 16 && op + ml + 16 <= n {
            let mut j = 0;
            while j < ml {
                let chunk: [u8; 16] = dst[from + j..from + j + 16].try_into().expect("16");
                dst[op + j..op + j + 16].copy_from_slice(&chunk);
                j += 16;
            }
        } else if off >= 8 && op + ml + 8 <= n {
            let mut j = 0;
            while j < ml {
                let chunk: [u8; 8] = dst[from + j..from + j + 8].try_into().expect("8");
                dst[op + j..op + j + 8].copy_from_slice(&chunk);
                j += 8;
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
    ensure!(k == n_off, "tfz unused offsets");
    let rest = lit_count - lp;
    ensure!(op + rest == n, "tfz output length mismatch");
    dst[op..].copy_from_slice(&lits[lp..lp + rest]);
    Ok(())
}

/// The decoded parse planes of a block.
struct Planes<'a> {
    tokens: &'a [u8],
    lo: &'a [u8],
    hi: &'a [u8],
    top: &'a [u8],
    extras: &'a [u8],
}

/// Decode a block whose literals are context-mixed: literals are decoded in place as the
/// parse is replayed, since their contexts are the output bytes before them.
fn decode_mixed(lit_sec: &Section<'_>, pl: &Planes<'_>, dst: &mut [u8]) -> Result<()> {
    let n = dst.len();
    let lit_count = lit_sec.count;
    let mut model = cm::LitModel::new(lit_count);
    let mut dec = cm::Decoder::new(lit_sec.payload);
    let (mut op, mut lp, mut k, mut ep) = (0usize, 0usize, 0usize, 0usize);
    let mut reps = INITIAL_REPS;
    for &t in pl.tokens {
        let kind = t >> 6;
        let mut ll = ((t >> 3) & 7) as usize;
        let mut ml = (t & 7) as usize;
        if ll == LIT_EXT {
            ll += read_leb(pl.extras, &mut ep)?;
        }
        if ml == ML_EXT {
            ml += read_leb(pl.extras, &mut ep)?;
        }
        ml += MIN_MATCH;

        ensure!(
            lp + ll <= lit_count && op + ll <= n,
            "tfz literal run out of range"
        );
        for run in 0..ll {
            let b = model.code(&mut dec, dst, op, reps[0], run, 0);
            dst[op] = b;
            op += 1;
        }
        lp += ll;

        let off = if kind == 0 {
            let (Some(&a), Some(&b), Some(&c)) = (pl.lo.get(k), pl.hi.get(k), pl.top.get(k)) else {
                bail!("tfz offsets truncated");
            };
            k += 1;
            a as usize | (b as usize) << 8 | (c as usize) << 16
        } else {
            reps[kind as usize - 1]
        };
        ensure!(off != 0 && off <= op, "tfz match offset out of range");
        update_reps(&mut reps, kind, off);
        ensure!(op + ml <= n, "tfz match out of range");
        let from = op - off;
        if off >= ml {
            dst.copy_within(from..from + ml, op);
        } else {
            // Overlapping (periodic) match: copy the pattern in doubling runs.
            let mut copied = 0;
            while copied < ml {
                let run = (off + copied).min(ml - copied);
                dst.copy_within(from..from + run, op + copied);
                copied += run;
            }
        }
        op += ml;
    }
    ensure!(k == pl.lo.len(), "tfz unused offsets");
    let rest = lit_count - lp;
    ensure!(op + rest == n, "tfz output length mismatch");
    for run in 0..rest {
        let b = model.code(&mut dec, dst, op, reps[0], run, 0);
        dst[op] = b;
        op += 1;
    }
    dec.finish()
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
                                                    // Strided records, as in mesh and landscape data.
        let mut strided = Vec::new();
        for i in 0..40_000u32 {
            strided.extend_from_slice(&(i / 7).to_le_bytes());
            strided.extend_from_slice(&[1, 0, 0, 0, (i % 3) as u8, 0, 0, 63]);
        }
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
            strided,
        ]
    }

    #[test]
    fn round_trips_all_levels() {
        for data in corpus() {
            // Levels 11-12 try several parses per block: keep the large inputs to level 10.
            let top = if data.len() > 100_000 {
                CM_LEVEL
            } else {
                MAX_LEVEL
            };
            for level in 1..=top {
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

    /// Text records built from a fixed vocabulary: what a dictionary is good for.
    fn templated(n: usize, seed: u64) -> Vec<u8> {
        // Mixed so that neighbouring seeds give unrelated streams (`seed | 1` would not).
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut v = Vec::new();
        for i in 0..n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.extend_from_slice(
                format!(
                    "<Property name=\"Dino_{}\" type=\"FloatProperty\" owner=\"/Game/Dinos/Rex\" id={i}/>\n",
                    x % 100
                )
                .as_bytes(),
            );
        }
        v
    }

    fn dict_from(data: &[u8]) -> Dict {
        Dict::new(data.to_vec()).unwrap()
    }

    #[test]
    fn dictionary_round_trips_all_levels_and_sizes() {
        let dicts = [
            dict_from(&templated(2, 1)),
            dict_from(&templated(60, 2)),
            dict_from(&templated(900, 3)), // over 64 KiB: offsets need the third byte
        ];
        for dict in &dicts {
            for len in [0usize, 1, 15, 16, 17, 100, 4000, 70_000] {
                let src = templated(len / 80 + 1, 9);
                let src = &src[..len.min(src.len())];
                for level in 1..=9 {
                    let (enc, used) = compress_with_dict(src, level, dict);
                    let mut out = vec![0u8; src.len()];
                    decompress_dict(&enc, &mut out, Some(dict)).unwrap_or_else(|e| {
                        panic!("dict {} len {len} level {level}: {e}", dict.len())
                    });
                    assert_eq!(out, src, "dict {} len {len} level {level}", dict.len());
                    if !used {
                        // An unused dictionary must leave a plain, dictionary-free block.
                        let mut again = vec![0u8; src.len()];
                        decompress(&enc, &mut again).unwrap();
                        assert_eq!(again, src);
                    }
                }
            }
        }
    }

    #[test]
    fn dictionary_helps_small_blocks_and_never_hurts() {
        let dict = dict_from(&templated(400, 5));
        for level in [1, 3, 5, 7, 9] {
            let mut with = 0;
            let mut without = 0;
            for seed in 0..8 {
                // Short blocks: too little room to learn the vocabulary on their own.
                let block = &templated(70, 100 + seed)[..700];
                let (enc, used) = compress_with_dict(block, level, &dict);
                assert!(
                    used,
                    "level {level}: templated block should use the dictionary"
                );
                let plain = compress(block, level);
                assert!(enc.len() <= plain.len());
                with += enc.len();
                without += plain.len();
            }
            // Each 700-byte block carries ~60 bytes of section headers either way.
            assert!(
                with * 10 < without * 8,
                "level {level}: {with} vs {without}"
            );
        }
        // Unrelated noise: the dictionary cannot help, and must not cost anything.
        let junk = noise(5000, 77);
        let (enc, used) = compress_with_dict(&junk, 3, &dict);
        assert!(!used);
        assert_eq!(enc, compress(&junk, 3));
    }

    #[test]
    fn dictionary_block_needs_its_dictionary() {
        let dict = dict_from(&templated(300, 5));
        let block = &templated(70, 7)[..4096];
        let (enc, used) = compress_with_dict(block, 3, &dict);
        assert!(used);
        let mut out = vec![0u8; block.len()];
        assert!(decompress(&enc, &mut out).is_err(), "no dictionary given");
        // The wrong dictionary decodes to wrong bytes or an error, never a panic.
        for other in [
            dict_from(&templated(300, 6)),
            dict_from(b"short dictionary"),
        ] {
            if decompress_dict(&enc, &mut out, Some(&other)).is_ok() {
                assert_ne!(out, block);
            }
        }
        // Switching dictionaries between blocks on one thread re-primes the history.
        let other = dict_from(&templated(300, 6));
        let (enc2, used2) = compress_with_dict(block, 3, &other);
        assert!(used2);
        for _ in 0..2 {
            decompress_dict(&enc, &mut out, Some(&dict)).unwrap();
            assert_eq!(out, block);
            decompress_dict(&enc2, &mut out, Some(&other)).unwrap();
            assert_eq!(out, block);
        }
    }

    #[test]
    fn dictionary_oversize_total_is_skipped_or_rejected() {
        let dict = dict_from(&templated(2000, 1));
        // Encoder side: dictionary + block over 16 MiB falls back to a plain block.
        let big = vec![7u8; MAX_BLOCK - dict.len() + 1];
        let (enc, used) = compress_with_dict(&big, 1, &dict);
        assert!(!used);
        let mut out = vec![0u8; big.len()];
        decompress(&enc, &mut out).unwrap();
        assert_eq!(out, big);
        // Decoder side: a dictionary block claimed for a too-large output is an error.
        let block = &templated(70, 7)[..700];
        let (enc, used) = compress_with_dict(block, 3, &dict);
        assert!(used);
        let mut huge = vec![0u8; MAX_BLOCK];
        assert!(decompress_dict(&enc, &mut huge, Some(&dict)).is_err());
    }

    #[test]
    fn corrupt_dictionary_blocks_never_panic() {
        let dict = dict_from(&templated(300, 5));
        let other = dict_from(&templated(20, 8));
        for (len, level) in [(4096usize, 3u8), (30_000, 3), (30_000, 7)] {
            let block = &templated(len / 70, 7)[..len];
            let (enc, used) = compress_with_dict(block, level, &dict);
            assert!(used);
            let mut out = vec![0u8; block.len()];
            let mut x = 0x2545_F491_4F6C_DD1Du64;
            for _ in 0..2000 {
                let mut bad = enc.clone();
                for _ in 0..1 + (x % 4) {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    let at = (x as usize) % bad.len();
                    bad[at] ^= (x >> 32) as u8 | 1;
                }
                let _ = decompress_dict(&bad, &mut out, Some(&dict));
                let _ = decompress_dict(&bad, &mut out, Some(&other));
                let _ = decompress_dict(&bad[..bad.len() / 2], &mut out, Some(&dict));
                let _ = decompress_dict(&bad, &mut out[..len / 2], Some(&dict));
            }
        }
    }

    /// Rows of 4-byte cells: smooth 16-bit height, a gradient byte and a constant byte.
    fn landscape(cells: usize, width: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(cells * 4);
        for i in 0..cells {
            let (r, c) = ((i / width) as i64, (i % width) as i64);
            // Rough along a row, coherent down a column: only a 2-D predictor sees it.
            let rough = ((c * 2_654_435_761) >> 7) % 4000;
            let noise = ((i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 60) as i64 % 4;
            let h = (10_000 + rough + r * 3 + noise) as u16;
            v.extend_from_slice(&h.to_le_bytes());
            v.push(((rough >> 3) + r) as u8);
            v.push(0x80);
        }
        v
    }

    #[test]
    fn grid_data_uses_lanes_and_round_trips() {
        for cells in [65_536usize, 65_537, 20_000, 1100] {
            for extra in [0usize, 1, 3] {
                let mut data = landscape(cells, 512);
                data.extend((0..extra).map(|i| i as u8 + 9));
                for level in [1, 3, 7] {
                    let enc = compress(&data, level);
                    if cells >= 20_000 {
                        // Over one segment the block is segmented; its first segment
                        // must still pick Lanes4.
                        let first = if enc[0] == SEGMENTED { enc[1] } else { enc[0] };
                        assert_eq!(first, filter::Filter::Lanes4 as u8, "cells {cells}");
                    }
                    let plain = compress_lz(&data, level).len();
                    if cells >= 20_000 {
                        assert!(enc.len() * 2 < plain, "{} vs plain {plain}", enc.len());
                    }
                    let mut out = vec![0u8; data.len()];
                    decompress(&enc, &mut out).unwrap();
                    assert_eq!(out, data, "cells {cells} extra {extra} level {level}");
                }
            }
        }
    }

    #[test]
    fn corrupt_lanes_header_is_an_error() {
        let data = landscape(30_000, 512);
        let enc = compress(&data, 3);
        assert_eq!(enc[0], filter::Filter::Lanes4 as u8);
        let mut out = vec![0u8; data.len()];
        let mut zero_width = enc.clone();
        zero_width[1] = 0;
        zero_width[2] = 0;
        assert!(decompress(&zero_width, &mut out).is_err());
        let mut bad_mode = enc.clone();
        bad_mode[3] = 99;
        assert!(decompress(&bad_mode, &mut out).is_err());
        assert!(decompress(&enc[..4], &mut out).is_err());
        let mut huge_width = enc;
        huge_width[1] = 0xFF;
        huge_width[2] = 0xFF;
        let _ = decompress(&huge_width, &mut out);
    }

    /// The LZ block (after the filter byte) of a plain-filtered level-`level` block.
    fn lz_block(data: &[u8], level: u8) -> Vec<u8> {
        compress_lz(data, level)
    }

    #[test]
    fn levels_pick_their_format_version() {
        // Text is always smaller context-mixed; tiny strided data may fall back to level 9.
        let data = &corpus()[6];
        for level in [1, 9, CM_LEVEL, MAX_LEVEL] {
            let lz = lz_block(data, level);
            let want = if level >= CM_LEVEL {
                VERSION_CM
            } else {
                VERSION
            };
            assert_eq!(lz[0], want, "level {level}");
        }
    }

    #[test]
    fn context_mixing_levels_are_never_larger_and_usually_smaller() {
        for i in [6, 7, 9] {
            let data = &corpus()[i];
            let huffman = compress(data, 9).len();
            let mixed = compress(data, CM_LEVEL).len();
            assert!(mixed <= huffman, "corpus {i}: {mixed} vs {huffman}");
            if i != 9 {
                assert!(mixed < huffman, "corpus {i}: {mixed} vs {huffman}");
            }
        }
    }

    #[test]
    fn mode_two_sections_need_version_five() {
        // Take a version-5 block and relabel it version 4: its mode-2 sections must be
        // refused, not decoded.
        let data = &corpus()[6];
        let mut lz = lz_block(data, CM_LEVEL);
        let mut c = Cursor { buf: &lz[6..] };
        let mut has_mixed = false;
        for _ in 0..6 {
            has_mixed |= parse_section(&mut c, data.len(), true).unwrap().mode == 2;
        }
        assert!(has_mixed, "text should use context mixing");
        lz[0] = VERSION;
        let mut out = vec![0u8; data.len()];
        assert!(decompress_with(&lz, &mut out, 0, &mut Scratch::default()).is_err());
        lz[0] = VERSION_CM + 1;
        assert!(decompress_with(&lz, &mut out, 0, &mut Scratch::default()).is_err());
    }

    #[test]
    fn level_nine_blocks_are_unchanged_by_the_new_mode() {
        // Levels 1-9 never write mode 2 and keep decoding as before.
        for data in corpus() {
            for level in [1, 5, 9] {
                let lz = lz_block(&data, level);
                assert_eq!(lz[0], VERSION);
                let mut c = Cursor { buf: &lz[6..] };
                for _ in 0..6 {
                    let sec = parse_section(&mut c, data.len(), false).unwrap();
                    assert!(sec.mode < 2);
                }
            }
        }
    }

    #[test]
    fn corrupt_context_mixed_blocks_never_panic() {
        let (text, mixed, strided) = (
            corpus()[6].clone(),
            corpus()[7].clone(),
            corpus()[9].clone(),
        );
        for data in [
            &text[..40_000],
            &mixed[..60_000],
            &strided[..30_000],
            &landscape(20_000, 512)[..],
        ] {
            let enc = compress(data, CM_LEVEL);
            let mut out = vec![0u8; data.len()];
            decompress(&enc, &mut out).unwrap();
            assert_eq!(&out, data);
            let mut x = 0xDEAD_BEEF_1234_5678u64;
            for _ in 0..600 {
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

    #[test]
    fn corrupt_input_never_panics() {
        for data in [&corpus()[7], &corpus()[9], &landscape(70_000, 512)] {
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
}

#[cfg(test)]
mod profile {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::time::{Duration, Instant};

    /// Stream sizes and phase timings on a real file:
    /// `TFZ_PROFILE_FILE=<path> cargo test --release -p tenfold-store --lib profile_phases -- --ignored --nocapture`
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
            .map(|b| (compress_lz(b, level), b.len()))
            .collect();

        let names = [
            "literals", "tokens", "off_lo", "off_hi", "off_top", "extras",
        ];
        let mut counts = [0usize; 6];
        let mut sizes = [0usize; 6];
        let mut s = Scratch::default();
        let mut t_lit = Duration::MAX;
        let mut t_sec = Duration::MAX;
        for rep in 0..10 {
            let (mut lit_rep, mut sec_rep) = (Duration::ZERO, Duration::ZERO);
            for (enc, len) in &blocks {
                let mut c = Cursor { buf: enc };
                c.u8().unwrap();
                c.u8().unwrap();
                c.u32().unwrap();
                for i in 0..6 {
                    let sec = parse_section(&mut c, *len, false).unwrap();
                    if rep == 0 {
                        counts[i] += sec.count;
                        sizes[i] += sec.payload.len() + 9;
                    }
                    let t = Instant::now();
                    let scratch = match i {
                        0 => &mut s.lits,
                        1 => &mut s.tokens,
                        2 => &mut s.lo,
                        3 => &mut s.hi,
                        4 => &mut s.top,
                        _ => &mut s.extras,
                    };
                    decode_into(&sec, scratch, None).unwrap();
                    let e = t.elapsed();
                    sec_rep += e;
                    if i == 0 {
                        lit_rep += e;
                    }
                }
            }
            t_lit = t_lit.min(lit_rep);
            t_sec = t_sec.min(sec_rep);
        }
        let mut dst = vec![0u8; 256 * 1024];
        let mut t_all = Duration::MAX;
        for _ in 0..30 {
            let t = Instant::now();
            for (enc, len) in &blocks {
                decompress_with(enc, &mut dst[..*len], 0, &mut s).unwrap();
            }
            t_all = t_all.min(t.elapsed());
        }
        let total: usize = sizes.iter().sum();
        println!(
            "level {level}: {} -> {} bytes ({:.3}x)",
            data.len(),
            total,
            data.len() as f64 / total as f64
        );
        for i in 0..6 {
            println!(
                "  {:<9} {:>10} symbols -> {:>10} bytes ({:>5.1}% of output)",
                names[i],
                counts[i],
                sizes[i],
                100.0 * sizes[i] as f64 / total as f64
            );
        }
        println!(
            "decode {:.1} ms ({:.0} MB/s), literal Huffman {:.1} ms, all sections {:.1} ms",
            t_all.as_secs_f64() * 1e3,
            data.len() as f64 / 1e6 / t_all.as_secs_f64(),
            t_lit.as_secs_f64() * 1e3,
            t_sec.as_secs_f64() * 1e3
        );
    }
}

#[cfg(test)]
mod explore {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    fn load64(off: u64) -> Option<Vec<u8>> {
        let path = std::env::var("TFZ_PROFILE_FILE").ok()?;
        let mut f = std::fs::File::open(path).unwrap();
        f.seek(SeekFrom::Start(off << 20)).unwrap();
        let mut data = Vec::new();
        f.take(64 << 20).read_to_end(&mut data).unwrap();
        Some(data)
    }

    /// Best-of-N speed of the filter undo alone (single core, in memory):
    /// `TFZ_PROFILE_FILE=<path> cargo test --release -p tenfold-store --lib undo_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn undo_speed() {
        let off: u64 = std::env::var("TFZ_PROFILE_OFFSET_MIB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let Some(data) = load64(off) else { return };
        let blocks: Vec<&[u8]> = data
            .chunks(256 * 1024)
            .filter(|b| b.len() == 256 * 1024)
            .collect();
        let plan_specs: Vec<filter::Spec> = blocks
            .iter()
            .map(|b| match filter::plan_lanes(b) {
                Some(p) => filter::Spec::Lanes(p.lanes),
                None => filter::Spec::Plain(filter::Filter::None),
            })
            .collect();
        let mut mc = [0usize; 8];
        for s in &plan_specs {
            if let filter::Spec::Lanes(l) = s {
                for m in l.modes {
                    mc[m as usize] += 1;
                }
            }
        }
        println!("planned lane modes (raw,left,up,grad): {mc:?}");
        let run = |name: &str, specs: Vec<filter::Spec>| {
            let enc: Vec<Vec<u8>> = blocks.iter().zip(&specs).map(|(b, s)| s.apply(b)).collect();
            let mut out = vec![0u8; 256 * 1024];
            let mut best = f64::MAX;
            for _ in 0..15 {
                let t = std::time::Instant::now();
                for (e, s) in enc.iter().zip(&specs) {
                    s.undo(e, &mut out).unwrap();
                }
                best = best.min(t.elapsed().as_secs_f64());
            }
            println!("undo {name:<8} {:.2} GB/s", data.len() as f64 / 1e9 / best);
        };
        run(
            "delta32",
            vec![filter::Spec::Plain(filter::Filter::Delta32); blocks.len()],
        );
        run(
            "shuffle4",
            vec![filter::Spec::Plain(filter::Filter::Shuffle4); blocks.len()],
        );
        run("lanes", plan_specs);
    }

    /// Size of each filter + tfz on a real file (64 MiB, 256 KiB blocks), and the size
    /// of picking the best filter per block:
    /// `TFZ_PROFILE_FILE=<path> cargo test --release -p tenfold-store --lib filter_explore -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn filter_explore() {
        let Ok(path) = std::env::var("TFZ_PROFILE_FILE") else {
            return;
        };
        let off: u64 = std::env::var("TFZ_PROFILE_OFFSET_MIB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut f = std::fs::File::open(path).unwrap();
        f.seek(SeekFrom::Start(off << 20)).unwrap();
        let mut data = Vec::new();
        f.take(64 << 20).read_to_end(&mut data).unwrap();
        let mut totals = [0usize; filter::ALL.len()];
        let mut best_total = 0usize;
        let mut chosen_total = 0usize;
        let mut wins = [0usize; filter::ALL.len()];
        for block in data.chunks(256 * 1024) {
            chosen_total += compress(block, 3).len();
            let sizes: Vec<usize> = filter::ALL
                .iter()
                .map(|&flt| compress_lz(&filter::apply(flt, block), 3).len())
                .collect();
            for (t, s) in totals.iter_mut().zip(&sizes) {
                *t += s;
            }
            let (i, &m) = sizes.iter().enumerate().min_by_key(|x| x.1).unwrap();
            best_total += m;
            wins[i] += 1;
        }
        for (i, flt) in filter::ALL.iter().enumerate() {
            println!(
                "{:<10?} {:.3}x  (best for {} blocks)",
                flt,
                data.len() as f64 / totals[i] as f64,
                wins[i]
            );
        }
        println!("best/block {:.3}x", data.len() as f64 / best_total as f64);
        println!(
            "compress(level 3) {:.3}x",
            data.len() as f64 / chosen_total as f64
        );
    }
}

/// Section-by-section size and speed of the context-mixing mode against Huffman, on a
/// real file: `TFZ_PROFILE_FILE=<file> [TFZ_PROFILE_OFFSET_MIB=<n> TFZ_MIB=<n> TFZ_LEVEL=<n>]
/// cargo test --release -p tenfold-store --lib cm_explore -- --ignored --nocapture`.
#[cfg(test)]
mod cm_explore {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::time::Instant;

    fn env(name: &str, default: u64) -> u64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    #[test]
    #[ignore]
    fn cm_explore() {
        let Ok(path) = std::env::var("TFZ_PROFILE_FILE") else {
            return;
        };
        let mut f = std::fs::File::open(path).unwrap();
        f.seek(SeekFrom::Start(env("TFZ_PROFILE_OFFSET_MIB", 0) << 20))
            .unwrap();
        let mut data = Vec::new();
        f.take(env("TFZ_MIB", 16) << 20)
            .read_to_end(&mut data)
            .unwrap();
        let level = env("TFZ_LEVEL", 6) as u8;
        let names = [
            "literals", "tokens", "off_lo", "off_hi", "off_top", "extras",
        ];
        let (mut huff, mut mixed) = ([0usize; 6], [0usize; 6]);
        let (mut total_huff, mut total_mixed) = (0usize, 0usize);
        let (mut t_enc, mut t_dec) = (0f64, 0f64);
        let mut cm_syms = [0usize; 6];
        for block in data.chunks(256 * 1024) {
            let spec = choose_filter(block, 3);
            let filtered = spec.apply(block);
            let wide = filtered.len() > 1 << 16;
            let (st, sequences) = if level >= CM_LEVEL {
                let scale = env("TFZ_SCALE", 45) as f64 / 100.0;
                let (first, _) = parse_lazy(&filtered, Params::for_level(3), wide, 0);
                let prices = optimal::Prices::from_streams(&first, Some((&filtered, wide, scale)));
                optimal::parse(&filtered, Params::for_level(level), &prices, wide, 0)
            } else {
                parse(&filtered, level, wide, 0)
            };
            let planes = [
                &st.lits,
                &st.tokens,
                &st.off_lo,
                &st.off_hi,
                &st.off_top,
                &st.extras,
            ];
            for (i, p) in planes.iter().enumerate() {
                let mut v = Vec::new();
                write_section(&mut v, p);
                huff[i] += v.len();
            }
            let mut v4 = vec![VERSION, wide as u8];
            v4.extend_from_slice(&sequences.to_le_bytes());
            for p in planes {
                write_section(&mut v4, p);
            }
            total_huff += v4.len();

            let t = Instant::now();
            let mut v5 = vec![VERSION_CM, wide as u8];
            v5.extend_from_slice(&sequences.to_le_bytes());
            write_sections_cm(&mut v5, &filtered, &st, wide, cm_min_saving(level));
            t_enc += t.elapsed().as_secs_f64();
            total_mixed += v5.len();
            let mut c = Cursor { buf: &v5[6..] };
            for (i, m) in mixed.iter_mut().enumerate() {
                let sec = parse_section(&mut c, filtered.len(), true).unwrap();
                *m += sec.payload.len() + 9;
                if sec.mode == 2 {
                    cm_syms[i] += sec.count;
                }
            }
            let mut out = vec![0u8; filtered.len()];
            let mut best = f64::MAX;
            for _ in 0..5 {
                let t = Instant::now();
                decompress_with(&v5, &mut out, 0, &mut Scratch::default()).unwrap();
                best = best.min(t.elapsed().as_secs_f64());
            }
            t_dec += best;
            assert_eq!(out, filtered);
        }
        println!(
            "cm symbols per section (lits,tok,lo,hi,top,ext): {cm_syms:?} of {} bytes",
            data.len()
        );
        let mb = data.len() as f64 / 1e6;
        for i in 0..6 {
            println!("{:9} huffman {:9} cm {:9}", names[i], huff[i], mixed[i]);
        }
        println!(
            "total huffman {total_huff} cm {total_mixed} ({:.2}%)  cm enc {:.1} MB/s dec {:.1} MB/s",
            100.0 * total_mixed as f64 / total_huff as f64,
            mb / t_enc,
            mb / t_dec
        );
    }
}

#[cfg(test)]
mod segmented_tests {
    use super::*;

    fn grid(n: usize, width: usize, seed: u32) -> Vec<u8> {
        (0..n / 4)
            .flat_map(|i| {
                let (x, y) = ((i % width) as u32, (i / width) as u32);
                (x * 3 + y * 5 + seed).to_le_bytes()
            })
            .collect()
    }

    #[test]
    fn segmented_blocks_round_trip() {
        // Three regions with different layouts, plus an odd-sized tail.
        let mut data = grid(300_000, 512, 1);
        data.extend((0..200_000u32).map(|i| (i % 251) as u8));
        data.extend(grid(400_000, 128, 9));
        data.extend_from_slice(b"tail");
        for level in [1, 3, 5] {
            let enc = compress(&data, level);
            let mut out = vec![0u8; data.len()];
            decompress(&enc, &mut out).unwrap();
            assert_eq!(out, data, "level {level}");
        }
    }

    #[test]
    fn segmented_header_corruption_never_panics() {
        let mut data = grid(600_000, 256, 3);
        data.extend((0..100_000u32).map(|i| (i * 7) as u8));
        let enc = compress(&data, 3);
        assert_eq!(enc[0], SEGMENTED);
        let mut out = vec![0u8; data.len()];
        for at in 0..64.min(enc.len()) {
            for x in [1u8, 0x80, 0xFF] {
                let mut bad = enc.clone();
                bad[at] ^= x;
                let _ = decompress(&bad, &mut out);
            }
        }
        // Wrong output length: segment count no longer matches.
        let mut short = vec![0u8; SEGMENT];
        assert!(decompress(&enc, &mut short).is_err());
    }
}
