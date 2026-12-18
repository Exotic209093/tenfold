//! Garbage collection: reclaim space held by blocks no file refers to any more (left
//! behind by `update` when files change or disappear).
//!
//! Packs whose unreferenced share reaches `min_garbage` are rewritten: their live blocks
//! are copied, still compressed, into new pack files. The new index replaces the old one
//! atomically, every file is then verified against its BLAKE3, and only then are the old
//! packs deleted. If verification fails the old index is put back.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{ensure, Context, Result};

use crate::index::{ChunkEntry, Index};
use crate::repack::verify_store;
use crate::write::{commit_index, finish_commit, pack_name, rollback_commit};
use crate::Store;

#[derive(Clone, Copy, Debug)]
pub struct GcOptions {
    /// Rewrite packs whose unreferenced share of bytes is at least this (0.0 to 1.0).
    pub min_garbage: f64,
    /// Roll to a new pack file after this many bytes.
    pub pack_size: u64,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            min_garbage: 0.5,
            pack_size: 1 << 30,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct GcReport {
    pub packs: u64,
    pub packs_rewritten: u64,
    pub blocks_dropped: u64,
    /// Pack bytes on disk before and after.
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Files re-read and checked against their BLAKE3.
    pub files_verified: u64,
    pub seconds: f64,
}

/// Collect garbage in the store at `dir`. See the module docs.
pub fn gc(dir: &Path, opts: GcOptions) -> Result<GcReport> {
    ensure!(
        (0.0..=1.0).contains(&opts.min_garbage),
        "min_garbage must be between 0 and 1"
    );
    let t = Instant::now();
    let store = Store::open(dir)?;
    let idx = store.index();
    ensure!(
        idx.dicts.is_empty(),
        "gc does not support stores with dictionaries yet"
    );
    let n_packs = idx.packs as usize;
    let mut report = GcReport {
        packs: n_packs as u64,
        bytes_before: pack_dir_bytes(dir)?,
        ..GcReport::default()
    };

    let mut live_chunk = vec![false; idx.chunks.len()];
    for &c in idx.files.iter().flat_map(|f| &f.chunks) {
        live_chunk[c as usize] = true;
    }
    let mut live_block = vec![false; idx.blocks.len()];
    for (c, _) in idx.chunks.iter().zip(&live_chunk).filter(|(_, &l)| l) {
        live_block[c.block as usize] = true;
    }
    let mut live_bytes = vec![0u64; n_packs];
    for (b, _) in idx.blocks.iter().zip(&live_block).filter(|(_, &l)| l) {
        live_bytes[b.pack as usize] += u64::from(b.clen);
    }
    let mut rewrite = vec![false; n_packs];
    for (p, r) in rewrite.iter_mut().enumerate() {
        let len = fs::metadata(dir.join("packs").join(pack_name(p as u32)))
            .map(|m| m.len())
            .unwrap_or(0);
        let garbage = len.saturating_sub(live_bytes[p]);
        *r = garbage > 0 && garbage as f64 >= opts.min_garbage * len as f64;
    }
    report.packs_rewritten = rewrite.iter().filter(|&&r| r).count() as u64;
    if report.packs_rewritten == 0 {
        report.bytes_after = report.bytes_before;
        report.seconds = t.elapsed().as_secs_f64();
        return Ok(report);
    }

    // Live blocks keep their order; those in rewritten packs move to new packs.
    let mut out = PackOut {
        dir,
        next: idx.packs,
        limit: opts.pack_size,
        cur: None,
        len: 0,
    };
    let mut blocks = Vec::new();
    let mut block_map = vec![0u32; idx.blocks.len()];
    for (i, b) in idx.blocks.iter().enumerate() {
        if !live_block[i] {
            continue;
        }
        let mut nb = b.clone();
        if rewrite[b.pack as usize] {
            (nb.pack, nb.offset) = out.append(store.raw_block(i as u32)?)?;
        }
        block_map[i] = blocks.len() as u32;
        blocks.push(nb);
    }
    out.finish()?;
    let mut chunk_map = vec![0u32; idx.chunks.len()];
    let mut chunks = Vec::new();
    let mut chunk_hashes = Vec::new();
    for (i, c) in idx
        .chunks
        .iter()
        .enumerate()
        .filter(|(i, _)| live_chunk[*i])
    {
        chunk_map[i] = chunks.len() as u32;
        chunks.push(ChunkEntry {
            block: block_map[c.block as usize],
            ..c.clone()
        });
        // A slim index has no hashes to carry over, and stays slim.
        if let Some(h) = idx.chunk_hashes.get(i) {
            chunk_hashes.push(*h);
        }
    }
    let mut files = idx.files.clone();
    for id in files.iter_mut().flat_map(|f| &mut f.chunks) {
        *id = chunk_map[*id as usize];
    }
    report.blocks_dropped = (idx.blocks.len() - blocks.len()) as u64;
    // Pack numbers are dense up to the last one in use; trailing removed packs vanish.
    let packs = blocks.iter().map(|b| b.pack + 1).max().unwrap_or(0);
    let new_index = Index {
        packs,
        blocks,
        chunks,
        chunk_hashes,
        files,
        dicts: Vec::new(),
        slim: idx.slim,
    };
    // The old maps must be gone before old packs are deleted (Windows refuses otherwise).
    drop(store);

    commit_index(dir, &new_index)?;
    let checked = Store::open(dir).and_then(|s| verify_store(&s));
    match checked {
        Ok(n) => report.files_verified = n,
        Err(e) => {
            rollback_commit(dir)?;
            return Err(e.context("gc rolled back to the previous index"));
        }
    }
    finish_commit(dir)?;
    for (p, _) in rewrite.iter().enumerate().filter(|(_, &r)| r) {
        remove_if_present(&dir.join("packs").join(pack_name(p as u32)))?;
    }
    remove_orphan_packs(dir, new_index.packs)?;
    report.bytes_after = pack_dir_bytes(dir)?;
    report.seconds = t.elapsed().as_secs_f64();
    Ok(report)
}

/// Appends blocks to new pack files numbered from `next`.
struct PackOut<'a> {
    dir: &'a Path,
    next: u32,
    limit: u64,
    cur: Option<BufWriter<File>>,
    len: u64,
}

impl PackOut<'_> {
    /// Write `bytes`; returns the pack number and offset they landed at.
    fn append(&mut self, bytes: &[u8]) -> Result<(u32, u64)> {
        if self.cur.is_none() || (self.len > 0 && self.len + bytes.len() as u64 > self.limit) {
            self.finish()?;
            let path = self.dir.join("packs").join(pack_name(self.next));
            let file = File::create(&path).with_context(|| format!("create {}", path.display()))?;
            self.cur = Some(BufWriter::with_capacity(1 << 20, file));
            self.next += 1;
            self.len = 0;
        }
        let at = (self.next - 1, self.len);
        self.cur.as_mut().expect("opened above").write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(at)
    }

    /// Flush and fsync the open pack.
    fn finish(&mut self) -> Result<()> {
        if let Some(mut w) = self.cur.take() {
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        Ok(())
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Pack files numbered `first` or higher are not in the index: leftovers of an
/// interrupted update.
fn remove_orphan_packs(dir: &Path, first: u32) -> Result<()> {
    for entry in fs::read_dir(dir.join("packs"))? {
        let path = entry?.path();
        let number = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".pack"))
            .and_then(|n| n.parse::<u32>().ok());
        if number.is_some_and(|n| n >= first) {
            remove_if_present(&path)?;
        }
    }
    Ok(())
}

fn pack_dir_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(dir.join("packs"))? {
        total += entry?.metadata()?.len();
    }
    Ok(total)
}
