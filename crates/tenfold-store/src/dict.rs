//! Shared dictionaries for small blocks.
//!
//! A [`Dict`] is a byte string the tfz matcher may reference as if it preceded every
//! block: matches reach back into it, but its bytes are never stored in a block. A
//! 64 KiB block of structured data repeats a lot of what every other such block
//! contains (headers, name tables, common property layouts); a dictionary pays for that
//! content once per store instead of once per block.
//!
//! [`train`] builds a dictionary from sample blocks with a basic COVER-style search:
//! it scores fixed-size segments by how many of their 8-byte substrings occur in many
//! samples, picks the best segment, discounts what it covered, and repeats. The most
//! valuable segment ends up last, so its matches have the smallest offsets.
//! [`train_set`] does this per file extension for a list of source files; a [`DictSet`]
//! carries the result into the [`Writer`](crate::write::Writer).

use std::collections::{BTreeMap, BinaryHeap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};

use crate::{extension, SourceFile};

/// Largest dictionary accepted. With a block of up to 16 MiB the matcher's 24-bit
/// offsets still reach the dictionary start only while `dict + block <= 16 MiB`; a
/// dictionary that would break that for a block is skipped for that block.
pub const MAX_DICT_LEN: usize = 1 << 20;

/// Substring length COVER counts (and the shortest match worth a dictionary hit).
const DMER: usize = 8;
const TABLE_BITS: u32 = 22;
const MIN_SHARED_DIV: usize = 16;
/// Training reads at most this many sample bytes; the rest is ignored.
const MAX_TRAIN_BYTES: usize = 64 << 20;

/// A shared dictionary. Identified by a hash of its content, so decoders can keep a
/// primed history buffer between blocks that use the same dictionary.
#[derive(Clone)]
pub struct Dict {
    id: u64,
    bytes: Vec<u8>,
}

impl std::fmt::Debug for Dict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dict({} bytes, id {:016x})", self.bytes.len(), self.id)
    }
}

impl Dict {
    pub fn new(bytes: Vec<u8>) -> Result<Self> {
        ensure!(!bytes.is_empty(), "empty dictionary");
        ensure!(
            bytes.len() <= MAX_DICT_LEN,
            "dictionary over {MAX_DICT_LEN} bytes"
        );
        let h = blake3::hash(&bytes);
        let id = u64::from_le_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"));
        Ok(Self { id, bytes })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// BLAKE3 of the content, as recorded in the store index.
    pub fn hash(&self) -> [u8; 32] {
        *blake3::hash(&self.bytes).as_bytes()
    }
}

/// Dictionaries by file extension, in dictionary-id order (id = position + 1).
#[derive(Clone, Debug, Default)]
pub struct DictSet {
    entries: Vec<(String, Arc<Dict>)>,
}

impl DictSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the dictionary for `ext` (case-insensitive, without the dot).
    pub fn push(&mut self, ext: &str, dict: Dict) -> Result<()> {
        let ext = ext.to_ascii_lowercase();
        ensure!(
            !ext.is_empty() && ext.len() <= 255,
            "dictionary extension must be 1-255 bytes"
        );
        ensure!(
            self.entries.iter().all(|(e, _)| *e != ext),
            "two dictionaries for extension {ext}"
        );
        ensure!(
            self.entries.len() < usize::from(u16::MAX),
            "too many dictionaries"
        );
        self.entries.push((ext, Arc::new(dict)));
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<Dict>)> {
        self.entries.iter().map(|(e, d)| (e.as_str(), d))
    }

    /// Dictionary id (1-based) for a relative path, or 0 when its extension has none.
    pub(crate) fn id_for_path(&self, rel: &str) -> u16 {
        let ext = extension(rel);
        self.entries
            .iter()
            .position(|(e, _)| e.eq_ignore_ascii_case(ext))
            .map_or(0, |i| i as u16 + 1)
    }

    /// Dictionary by 1-based id.
    pub(crate) fn get(&self, id: u16) -> Option<&Arc<Dict>> {
        let i = usize::from(id).checked_sub(1)?;
        self.entries.get(i).map(|(_, d)| d)
    }

    pub(crate) fn ext(&self, id: u16) -> &str {
        &self.entries[usize::from(id) - 1].0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TrainParams {
    /// Dictionary size to build, in bytes.
    pub dict_len: usize,
    /// Segment length COVER scores and picks. 128-512 works for most data.
    pub segment: usize,
}

impl Default for TrainParams {
    fn default() -> Self {
        Self {
            dict_len: 32 * 1024,
            segment: 256,
        }
    }
}

#[inline]
fn slot(s: &[u8], i: usize) -> usize {
    let v = u64::from_le_bytes(s[i..i + DMER].try_into().expect("8 bytes"));
    (v.wrapping_mul(0x9E37_79B1_85EB_CA87) >> (64 - TABLE_BITS)) as usize
}

/// Document frequency of every hashed 8-byte substring, plus scratch for scoring.
struct Counts {
    freq: Vec<u32>,
    stamp: Vec<u32>,
    epoch: u32,
}

impl Counts {
    fn new(samples: &[&[u8]]) -> Self {
        let mut freq = vec![0u32; 1 << TABLE_BITS];
        // First used as "last sample that counted this slot", then as the scoring epoch.
        let mut stamp = vec![0u32; 1 << TABLE_BITS];
        for (sid, s) in samples.iter().enumerate() {
            let mark = sid as u32 + 1;
            for i in 0..s.len().saturating_sub(DMER - 1) {
                let h = slot(s, i);
                if stamp[h] != mark {
                    stamp[h] = mark;
                    freq[h] += 1;
                }
            }
        }
        stamp.fill(0);
        Self {
            freq,
            stamp,
            epoch: 0,
        }
    }

    /// Sum of the sample frequency of each distinct substring of `seg` that occurs in
    /// at least two samples. A substring repeated inside `seg` counts once. A segment
    /// where under 1 in `MIN_SHARED_DIV` bytes starts a shared substring scores 0: with
    /// a hashed table a few unrelated substrings always collide, and that is not content
    /// worth dictionary space.
    fn score(&mut self, seg: &[u8]) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.stamp.fill(0);
            self.epoch = 1;
        }
        let (mut sum, mut shared) = (0u64, 0usize);
        for i in 0..seg.len().saturating_sub(DMER - 1) {
            let h = slot(seg, i);
            if self.stamp[h] != self.epoch {
                self.stamp[h] = self.epoch;
                let f = self.freq[h];
                if f >= 2 {
                    sum += u64::from(f);
                    shared += 1;
                }
            }
        }
        if shared * MIN_SHARED_DIV < seg.len() {
            0
        } else {
            sum
        }
    }

    /// Stop rewarding the substrings of a chosen segment.
    fn consume(&mut self, seg: &[u8]) {
        for i in 0..seg.len().saturating_sub(DMER - 1) {
            self.freq[slot(seg, i)] = 0;
        }
    }
}

/// Build a dictionary from sample blocks. Returns fewer than `dict_len` bytes when the
/// samples hold no more shared content, and an empty vector when they share none.
pub fn train(samples: &[&[u8]], p: TrainParams) -> Vec<u8> {
    let k = p.segment.max(2 * DMER);
    let mut total = 0usize;
    let samples: Vec<&[u8]> = samples
        .iter()
        .copied()
        .take_while(|s| {
            total += s.len();
            total <= MAX_TRAIN_BYTES
        })
        .collect();
    if samples.len() < 2 || p.dict_len == 0 {
        return Vec::new();
    }
    let mut counts = Counts::new(&samples);

    // Candidate segments every k/4 bytes; (score, sample, start). Scores only fall as
    // content is consumed, so a popped entry is rescored and kept only if it still wins.
    let stride = (k / 4).max(1);
    let seg_of = |s: usize, st: usize| &samples[s][st..(st + k).min(samples[s].len())];
    let mut heap = BinaryHeap::new();
    for (s, data) in samples.iter().enumerate() {
        for st in (0..data.len()).step_by(stride) {
            if data.len() - st < 2 * DMER {
                break;
            }
            let score = counts.score(seg_of(s, st));
            if score > 0 {
                heap.push((score, s as u32, st as u32));
            }
        }
    }

    let mut chosen: Vec<&[u8]> = Vec::new();
    let mut used = 0usize;
    while used < p.dict_len {
        let Some((_, s, st)) = heap.pop() else { break };
        let seg = seg_of(s as usize, st as usize);
        let score = counts.score(seg);
        if score == 0 {
            continue;
        }
        if heap.peek().is_some_and(|top| top.0 > score) {
            heap.push((score, s, st));
            continue;
        }
        let take = seg.len().min(p.dict_len - used);
        chosen.push(&seg[..take]);
        used += take;
        counts.consume(seg);
    }

    let mut dict = Vec::with_capacity(used);
    for seg in chosen.iter().rev() {
        dict.extend_from_slice(seg);
    }
    dict
}

/// How [`train_set`] samples source files.
#[derive(Clone, Debug)]
pub struct TrainConfig {
    pub params: TrainParams,
    /// Sample piece size: use the store's block size so samples look like blocks.
    pub piece: usize,
    /// Sample bytes read per extension.
    pub max_sample_bytes: usize,
    /// Extensions with less data than this get no dictionary.
    pub min_ext_bytes: u64,
    /// Only these extensions (lowercase, no dot); `None` means every extension found.
    pub only: Option<Vec<String>>,
}

impl TrainConfig {
    pub fn new(params: TrainParams, piece: usize) -> Self {
        Self {
            params,
            piece,
            max_sample_bytes: 16 << 20,
            min_ext_bytes: (params.dict_len as u64) * 8,
            only: None,
        }
    }
}

/// Train one dictionary per file extension from the files under `root`.
///
/// Files are sampled evenly; each contributes up to four block-sized pieces spread
/// across the file. Unreadable files are skipped.
pub fn train_set(root: &Path, files: &[SourceFile], cfg: &TrainConfig) -> Result<DictSet> {
    ensure!(cfg.piece >= 1024, "sample piece too small");
    let mut by_ext: BTreeMap<String, Vec<&SourceFile>> = BTreeMap::new();
    for f in files {
        let ext = extension(&f.rel).to_ascii_lowercase();
        if ext.is_empty() || f.size == 0 {
            continue;
        }
        if cfg.only.as_ref().is_some_and(|only| !only.contains(&ext)) {
            continue;
        }
        by_ext.entry(ext).or_default().push(f);
    }
    let mut set = DictSet::new();
    for (ext, group) in by_ext {
        let total: u64 = group.iter().map(|f| f.size).sum();
        if total < cfg.min_ext_bytes {
            continue;
        }
        let step = total.div_ceil(cfg.max_sample_bytes as u64).max(1) as usize;
        let mut pieces: Vec<Vec<u8>> = Vec::new();
        let mut bytes = 0usize;
        for f in group.iter().step_by(step) {
            if bytes >= cfg.max_sample_bytes {
                break;
            }
            let Ok(got) = read_pieces(&root.join(&f.rel), f.size, cfg.piece) else {
                continue;
            };
            bytes += got.iter().map(Vec::len).sum::<usize>();
            pieces.extend(got);
        }
        let refs: Vec<&[u8]> = pieces.iter().map(Vec::as_slice).collect();
        let bytes = train(&refs, cfg.params);
        if bytes.is_empty() {
            continue;
        }
        set.push(&ext, Dict::new(bytes)?)?;
    }
    Ok(set)
}

/// Up to four pieces of `piece` bytes spread evenly over a file, each a distinct
/// piece-aligned slot: pieces of one file must not overlap, or the file's own bytes
/// would look shared between samples.
fn read_pieces(path: &Path, size: u64, piece: usize) -> Result<Vec<Vec<u8>>> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let piece = piece as u64;
    let slots = size.div_ceil(piece);
    let n = slots.min(4);
    let mut out = Vec::new();
    for k in 0..n {
        let slot = if n == 1 { 0 } else { k * (slots - 1) / (n - 1) };
        f.seek(SeekFrom::Start(slot * piece))?;
        let mut buf = Vec::new();
        (&mut f).take(piece).read_to_end(&mut buf)?;
        if !buf.is_empty() {
            out.push(buf);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records that share a fixed header and a few field templates but differ in values.
    fn records(n: usize, seed: u64) -> Vec<Vec<u8>> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|i| {
                let mut v =
                    b"RECORD-HEADER v3 /Game/Characters/Dinos/Template/ \x00\x01\x02\x03".to_vec();
                for _ in 0..40 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    v.extend_from_slice(
                        format!("field_{:02}=value{} ", x % 7, x % 1000).as_bytes(),
                    );
                }
                v.extend_from_slice(format!("id={i}\n").as_bytes());
                v
            })
            .collect()
    }

    #[test]
    fn dict_new_checks_bounds() {
        assert!(Dict::new(Vec::new()).is_err());
        assert!(Dict::new(vec![0; MAX_DICT_LEN + 1]).is_err());
        let d = Dict::new(vec![1, 2, 3]).unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d.hash(), *blake3::hash(&[1, 2, 3]).as_bytes());
        assert_ne!(d.id(), Dict::new(vec![1, 2, 4]).unwrap().id());
    }

    #[test]
    fn training_is_deterministic_and_bounded() {
        let recs = records(200, 5);
        let refs: Vec<&[u8]> = recs.iter().map(Vec::as_slice).collect();
        let p = TrainParams {
            dict_len: 4096,
            segment: 128,
        };
        let a = train(&refs, p);
        let b = train(&refs, p);
        assert_eq!(a, b);
        assert!(!a.is_empty() && a.len() <= 4096);
    }

    #[test]
    fn trained_dictionary_shrinks_held_out_blocks() {
        let train_recs = records(300, 1);
        let refs: Vec<&[u8]> = train_recs.iter().map(Vec::as_slice).collect();
        let dict = Dict::new(train(
            &refs,
            TrainParams {
                dict_len: 8192,
                segment: 128,
            },
        ))
        .unwrap();
        let (mut with, mut without) = (0usize, 0usize);
        for rec in records(60, 2) {
            let (enc, used) = crate::tfz::compress_with_dict(&rec, 3, &dict);
            assert!(used);
            let mut out = vec![0u8; rec.len()];
            crate::tfz::decompress_dict(&enc, &mut out, Some(&dict)).unwrap();
            assert_eq!(out, rec);
            with += enc.len();
            without += crate::tfz::compress(&rec, 3).len();
        }
        assert!(with * 100 < without * 85, "{with} vs {without}");
    }

    #[test]
    fn training_degenerate_inputs() {
        let p = TrainParams::default();
        assert!(train(&[], p).is_empty());
        assert!(train(&[b"only one sample is not enough".as_slice()], p).is_empty());
        let tiny: [&[u8]; 3] = [b"a", b"", b"abc"];
        assert!(train(&tiny, p).is_empty());
        let zero = TrainParams { dict_len: 0, ..p };
        assert!(train(&[b"abcdefghijklmnopqrstuvwxyz".as_slice(); 3], zero).is_empty());
        // Unrelated random samples share nothing worth a dictionary.
        let noise: Vec<Vec<u8>> = (0..4)
            .map(|s| {
                let mut x = 0x1234_5678u64 + s;
                (0..4096)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x as u8
                    })
                    .collect()
            })
            .collect();
        let refs: Vec<&[u8]> = noise.iter().map(Vec::as_slice).collect();
        assert!(train(&refs, p).len() < 512);
    }

    #[test]
    fn dict_set_lookup() {
        let mut set = DictSet::new();
        set.push("UAsset", Dict::new(vec![1; 16]).unwrap()).unwrap();
        set.push("txt", Dict::new(vec![2; 16]).unwrap()).unwrap();
        assert!(set.push("uasset", Dict::new(vec![3; 16]).unwrap()).is_err());
        assert!(set.push("", Dict::new(vec![3; 16]).unwrap()).is_err());
        assert_eq!(set.id_for_path("a/b/c.UASSET"), 1);
        assert_eq!(set.id_for_path("x.txt"), 2);
        assert_eq!(set.id_for_path("x.bin"), 0);
        assert_eq!(set.id_for_path("noext"), 0);
        assert_eq!(set.ext(2), "txt");
        assert!(set.get(0).is_none() && set.get(3).is_none());
        assert_eq!(set.get(1).unwrap().len(), 16);
    }
}
