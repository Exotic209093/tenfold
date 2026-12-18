//! Read path: memory-mapped packs, a per-thread decoded-block cache, verification.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, ensure, Context, Result};
use memmap2::Mmap;
use rayon::prelude::*;

use crate::codec::{self, BlockCodec};
use crate::index::Index;
use crate::write::pack_name;

static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);

/// Decoded blocks keyed by (store id, block id), most recent first.
type BlockCache = VecDeque<((u64, u32), Vec<u8>)>;

/// Decoded blocks kept per thread. Files are laid out in order, so consecutive chunks
/// usually hit the same block; dedup'd chunks hit older blocks.
const CACHE_BLOCKS: usize = 16;

thread_local! {
    static CACHE: RefCell<BlockCache> = const { RefCell::new(VecDeque::new()) };
}

pub struct Store {
    id: u64,
    index: Index,
    packs: Vec<Mmap>,
    by_path: HashMap<String, usize>,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let buf = fs::read(dir.join("index.bin"))
            .with_context(|| format!("read index in {}", dir.display()))?;
        let index = Index::decode(&buf)?;
        let mut packs = Vec::with_capacity(index.packs as usize);
        for p in 0..index.packs {
            let path = dir.join("packs").join(pack_name(p));
            let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
            // SAFETY: packs are append-only and never modified once the index naming
            // them is written. External modification while open is unsupported.
            packs.push(unsafe { Mmap::map(&file)? });
        }
        validate(&index, &packs)?;
        let by_path = index
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.clone(), i))
            .collect();
        Ok(Self {
            id: NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed),
            index,
            packs,
            by_path,
        })
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    pub fn stored_bytes(&self) -> u64 {
        self.packs.iter().map(|m| m.len() as u64).sum()
    }

    /// Read a whole file into `out` (cleared first).
    pub fn read_file_into(&self, file: usize, out: &mut Vec<u8>) -> Result<()> {
        let f = &self.index.files[file];
        out.clear();
        out.reserve(f.size as usize);
        for &cid in &f.chunks {
            let c = &self.index.chunks[cid as usize];
            let b = &self.index.blocks[c.block as usize];
            let (s, e) = (c.offset as usize, c.offset as usize + c.len as usize);
            if b.codec == BlockCodec::Raw {
                let base = b.offset as usize;
                out.extend_from_slice(&self.packs[b.pack as usize][base + s..base + e]);
            } else {
                self.with_block(c.block, |blk| out.extend_from_slice(&blk[s..e]))?;
            }
        }
        Ok(())
    }

    /// Read a file and check it against its stored BLAKE3 hash.
    pub fn verify_file(&self, file: usize, buf: &mut Vec<u8>) -> Result<bool> {
        self.read_file_into(file, buf)?;
        Ok(blake3::hash(buf).as_bytes() == &self.index.files[file].hash)
    }

    /// Write every file under `dst`, which must be missing or empty.
    pub fn restore_all(&self, dst: &Path) -> Result<u64> {
        if dst.exists() {
            ensure!(
                fs::read_dir(dst)?.next().is_none(),
                "destination {} is not empty",
                dst.display()
            );
        }
        (0..self.index.files.len())
            .into_par_iter()
            .map_init(Vec::new, |buf, i| -> Result<u64> {
                self.read_file_into(i, buf)?;
                let path = dst.join(&self.index.files[i].path);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, &buf[..])?;
                Ok(buf.len() as u64)
            })
            .sum()
    }

    fn with_block<R>(&self, block: u32, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        let key = (self.id, block);
        CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
                if pos != 0 {
                    let hit = cache.remove(pos).expect("position is valid");
                    cache.push_front(hit);
                }
                return Ok(f(&cache[0].1));
            }
            let mut buf = if cache.len() >= CACHE_BLOCKS {
                cache.pop_back().expect("cache is full").1
            } else {
                Vec::new()
            };
            let b = &self.index.blocks[block as usize];
            buf.clear();
            buf.resize(b.ulen as usize, 0);
            let start = b.offset as usize;
            let src = &self.packs[b.pack as usize][start..start + b.clen as usize];
            codec::decompress_into(b.codec, src, &mut buf)?;
            cache.push_front((key, buf));
            Ok(f(&cache[0].1))
        })
    }
}

/// Check every cross-reference so reads can index without panicking on a bad store.
fn validate(index: &Index, packs: &[Mmap]) -> Result<()> {
    for (i, b) in index.blocks.iter().enumerate() {
        let pack = packs
            .get(b.pack as usize)
            .with_context(|| format!("block {i} names missing pack {}", b.pack))?;
        ensure!(
            b.offset + b.clen as u64 <= pack.len() as u64,
            "block {i} extends past the end of its pack"
        );
        if b.codec == BlockCodec::Raw {
            ensure!(b.clen == b.ulen, "raw block {i} has mismatched lengths");
        }
    }
    for (i, c) in index.chunks.iter().enumerate() {
        let b = index
            .blocks
            .get(c.block as usize)
            .with_context(|| format!("chunk {i} names missing block {}", c.block))?;
        ensure!(
            c.offset as u64 + c.len as u64 <= b.ulen as u64,
            "chunk {i} extends past its block"
        );
    }
    for f in &index.files {
        check_rel_path(&f.path)?;
        let mut total = 0u64;
        for &id in &f.chunks {
            let c = index
                .chunks
                .get(id as usize)
                .with_context(|| format!("file {} names missing chunk {id}", f.path))?;
            total += c.len as u64;
        }
        ensure!(
            total == f.size,
            "file {} size does not match its chunks",
            f.path
        );
    }
    Ok(())
}

/// Reject paths that could escape a restore directory.
fn check_rel_path(p: &str) -> Result<()> {
    if p.is_empty() || p.starts_with('/') || p.contains('\\') || p.contains(':') {
        bail!("unsafe path in index: {p:?}");
    }
    for part in p.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            bail!("unsafe path in index: {p:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escaping_paths() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "C:/x",
            "a\\b",
            "./a",
        ] {
            assert!(check_rel_path(bad).is_err(), "{bad}");
        }
        assert!(check_rel_path("a/b/c.txt").is_ok());
    }
}
