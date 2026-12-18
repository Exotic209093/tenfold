//! Measurements behind the dedup and similarity decisions (`tenfold dedup-study`,
//! `docs/dedup.md`): how much more chunk dedup finds at other chunk sizes, and how much
//! a long-window compressor finds between near-duplicate files that chunk dedup misses.
//! Read-only on the source files.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::{unreal, SourceFile};

/// Bytes the store's index spends per chunk entry in format version 3 (hash, block,
/// offset, length).
pub const V3_CHUNK_ENTRY: u64 = 44;
/// Bytes per chunk reference in a file's chunk list in format version 3.
pub const V3_CHUNK_REF: u64 = 4;

/// Dedup at one average chunk size.
#[derive(Clone, Debug, Default)]
pub struct ChunkSizeRow {
    pub chunk_avg: u32,
    /// Chunk references over all files (what the files' chunk lists hold).
    pub refs: u64,
    /// Distinct chunks (what the chunk table holds).
    pub unique_chunks: u64,
    pub unique_bytes: u64,
}

impl ChunkSizeRow {
    /// Index bytes for chunks and chunk references in format version 3.
    pub fn v3_index_bytes(&self) -> u64 {
        self.unique_chunks * V3_CHUNK_ENTRY + self.refs * V3_CHUNK_REF
    }
}

/// What [`unique_by_chunk_size`] found.
#[derive(Clone, Debug, Default)]
pub struct ChunkScan {
    pub files: u64,
    pub unreadable: u64,
    /// Bytes chunked (after the Unreal transform, which keeps lengths).
    pub logical_bytes: u64,
    pub rows: Vec<ChunkSizeRow>,
}

/// Cut every file of `files` (relative to `root`) into FastCDC chunks at each average
/// in `avgs` (min avg/4, max avg*4, as the writer does) and count distinct chunks and
/// their bytes. Nothing is compressed or stored: chunks are told apart by the first 8
/// bytes of their BLAKE3 hash (a collision among 10^8 chunks is about 3 in 10^4 likely
/// and would undercount one chunk). `unreal` applies the texture transform first, as
/// `ingest --unreal` does. Files are read in parallel batches of about `batch_bytes`;
/// `progress` is called after each batch with (files done, bytes done).
pub fn unique_by_chunk_size(
    root: &Path,
    files: &[SourceFile],
    avgs: &[u32],
    unreal: bool,
    batch_bytes: u64,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<ChunkScan> {
    let mut seen: Vec<HashSet<u64>> = avgs.iter().map(|_| HashSet::new()).collect();
    let mut scan = ChunkScan {
        rows: avgs
            .iter()
            .map(|&chunk_avg| ChunkSizeRow {
                chunk_avg,
                ..ChunkSizeRow::default()
            })
            .collect(),
        ..ChunkScan::default()
    };
    let mut i = 0;
    while i < files.len() {
        let mut j = i;
        let mut bytes = 0u64;
        while j < files.len() && (j == i || bytes + files[j].size <= batch_bytes) {
            bytes += files[j].size;
            j += 1;
        }
        // Per file: per average, (8-byte hash, length) of each chunk.
        type Cut = Option<(u64, Vec<Vec<(u64, u32)>>)>;
        let cuts: Vec<Cut> = files[i..j]
            .par_iter()
            .map(|f| {
                let mut data = fs::read(root.join(&f.rel)).ok()?;
                if unreal && unreal::transform::eligible_path(&f.rel) {
                    unreal::transform::apply(&mut data);
                }
                let per_avg = avgs.iter().map(|&avg| chunk_keys(&data, avg)).collect();
                Some((data.len() as u64, per_avg))
            })
            .collect();
        for cut in cuts {
            let Some((len, per_avg)) = cut else {
                scan.unreadable += 1;
                continue;
            };
            scan.files += 1;
            scan.logical_bytes += len;
            for ((row, set), keys) in scan.rows.iter_mut().zip(&mut seen).zip(per_avg) {
                row.refs += keys.len() as u64;
                for (key, len) in keys {
                    if set.insert(key) {
                        row.unique_chunks += 1;
                        row.unique_bytes += u64::from(len);
                    }
                }
            }
        }
        progress(scan.files + scan.unreadable, scan.logical_bytes);
        i = j;
    }
    Ok(scan)
}

/// FastCDC chunks of `data` at average `avg`: (first 8 hash bytes, length).
fn chunk_keys(data: &[u8], avg: u32) -> Vec<(u64, u32)> {
    if data.is_empty() {
        return Vec::new();
    }
    fastcdc::v2020::FastCDC::new(data, (avg / 4).max(64), avg, avg * 4)
        .map(|c| {
            let h = blake3::hash(&data[c.offset..c.offset + c.length]);
            let key = u64::from_le_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"));
            (key, c.length as u32)
        })
        .collect()
}

/// The cost of storing `b` next to an already stored `a`, two ways.
#[derive(Clone, Debug, Default)]
pub struct PairBound {
    pub a_bytes: u64,
    pub b_bytes: u64,
    /// Bytes of `b`'s chunks that `a` (or an earlier chunk of `b`) does not hold.
    pub b_new_bytes: u64,
    /// Today's way: `b`'s new chunks packed in file order into blocks, each compressed
    /// on its own (zstd at `level`, no long window).
    pub b_blocks: u64,
    /// Upper bound: long-window zstd of `a` then `b` in one stream, minus long-window
    /// zstd of `a` alone. Finds every repeat within the window, inside chunks too.
    pub b_joint: u64,
    /// For scale: `a`'s distinct chunks compressed the block way.
    pub a_blocks: u64,
}

/// Measure [`PairBound`] for two files (stored bytes, after any transform). Chunking
/// uses `chunk_avg` like the writer; blocks are `block_size` bytes; both ways use zstd
/// at `level` so they compare. Uses about 2x the pair's size plus a window of up to
/// 2 GiB of memory.
pub fn pair_bound(
    a: &[u8],
    b: &[u8],
    chunk_avg: u32,
    block_size: usize,
    level: i32,
) -> Result<PairBound> {
    let mut known = HashSet::new();
    let a_new = new_chunks(a, chunk_avg, &mut known);
    let b_new = new_chunks(b, chunk_avg, &mut known);
    let joint_len = a.len() as u64 + b.len() as u64;
    let window_log = (64 - joint_len.max(1 << 20).leading_zeros()).min(31);
    let a_long = long_zstd(&[a], level, window_log)?;
    let ab_long = long_zstd(&[a, b], level, window_log)?;
    Ok(PairBound {
        a_bytes: a.len() as u64,
        b_bytes: b.len() as u64,
        b_new_bytes: b_new.len() as u64,
        b_blocks: blocks_zstd(&b_new, block_size, level)?,
        b_joint: ab_long.saturating_sub(a_long),
        a_blocks: blocks_zstd(&a_new, block_size, level)?,
    })
}

/// The chunks of `data` not in `known` (added to it), concatenated in order.
fn new_chunks(data: &[u8], avg: u32, known: &mut HashSet<[u8; 32]>) -> Vec<u8> {
    let mut out = Vec::new();
    if data.is_empty() {
        return out;
    }
    for c in fastcdc::v2020::FastCDC::new(data, (avg / 4).max(64), avg, avg * 4) {
        let bytes = &data[c.offset..c.offset + c.length];
        if known.insert(*blake3::hash(bytes).as_bytes()) {
            out.extend_from_slice(bytes);
        }
    }
    out
}

/// Compressed size of `data` cut into `block_size` blocks, each compressed alone.
fn blocks_zstd(data: &[u8], block_size: usize, level: i32) -> Result<u64> {
    let sizes: Vec<Result<u64>> = data
        .par_chunks(block_size.max(1))
        .map(|blk| Ok(zstd::bulk::compress(blk, level)?.len() as u64))
        .collect();
    sizes.into_iter().sum()
}

/// Compressed size of `parts` as one zstd stream with long-distance matching.
fn long_zstd(parts: &[&[u8]], level: i32, window_log: u32) -> Result<u64> {
    let mut enc = zstd::stream::Encoder::new(Counter(0), level)?;
    enc.long_distance_matching(true)?;
    enc.window_log(window_log)?;
    for p in parts {
        enc.write_all(p).context("long-window compress")?;
    }
    Ok(enc.finish()?.0)
}

/// A writer that only counts.
struct Counter(u64);

impl Write for Counter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn pair_bound_sees_edits_inside_chunks() {
        // b is a with one byte changed every 8 KiB: no 16 KiB chunk survives, so chunk
        // dedup finds nothing, but a long window finds almost all of b in a.
        let a = noise(4 << 20, 7);
        let mut b = a.clone();
        for i in (0..b.len()).step_by(8 << 10) {
            b[i] ^= 0xff;
        }
        let r = pair_bound(&a, &b, 16 << 10, 1 << 20, 3).unwrap();
        assert!(r.b_new_bytes > (b.len() as u64) * 9 / 10, "{r:?}");
        assert!(r.b_blocks > (b.len() as u64) * 9 / 10, "{r:?}");
        assert!(r.b_joint < (b.len() as u64) / 20, "{r:?}");
        // An identical b costs nothing either way.
        let same = pair_bound(&a, &a, 16 << 10, 1 << 20, 3).unwrap();
        assert_eq!((same.b_new_bytes, same.b_blocks), (0, 0));
        assert!(same.b_joint < 64 << 10, "{same:?}");
    }

    #[test]
    fn smaller_chunks_find_more() {
        let dir = tempfile::tempdir().unwrap();
        let a = noise(1 << 20, 3);
        let mut b = a.clone();
        for i in (0..b.len()).step_by(24 << 10) {
            b[i] ^= 1;
        }
        fs::write(dir.path().join("a.bin"), &a).unwrap();
        fs::write(dir.path().join("b.bin"), &b).unwrap();
        let files: Vec<SourceFile> = ["a.bin", "b.bin", "missing.bin"]
            .iter()
            .map(|r| SourceFile {
                rel: r.to_string(),
                size: 1 << 20,
                mtime: 0,
            })
            .collect();
        let s = unique_by_chunk_size(
            dir.path(),
            &files,
            &[4 << 10, 32 << 10],
            false,
            1 << 30,
            &|_, _| {},
        )
        .unwrap();
        assert_eq!((s.files, s.unreadable, s.logical_bytes), (2, 1, 2 << 20));
        let (small, big) = (&s.rows[0], &s.rows[1]);
        assert!(small.unique_bytes < big.unique_bytes, "{s:?}");
        assert!(small.unique_chunks > big.unique_chunks, "{s:?}");
        assert!(small.unique_bytes >= 1 << 20 && big.unique_bytes <= 2 << 20);
        assert_eq!(
            small.v3_index_bytes(),
            small.unique_chunks * 44 + small.refs * 4
        );
    }
}
