//! Read path: packs read through a memory map (warm) or with unbuffered I/O (cold),
//! a per-thread decoded-block cache, intra-file parallelism and verification.
//!
//! A file is split into parts of ~`PART_BYTES` of output. Parts decode in parallel, so
//! one huge file uses every core. Within a part, blocks are fetched in batches; blocks
//! that sit next to each other in a pack are fetched with one large read.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, ensure, Context, Result};
use memmap2::Mmap;
use rayon::prelude::*;

use crate::codec::{self, BlockCodec};
use crate::dict::{Dict, MAX_DICT_LEN};
use crate::index::{BlockEntry, Index};
use crate::progress::{NoProgress, Reporter, Tracker};
use crate::reader::{self, Filled, Pending};
use crate::write::{dict_name, pack_name};

static NEXT_STORE_ID: AtomicU64 = AtomicU64::new(1);

/// Decoded blocks keyed by (store id, block id), most recent first.
type BlockCache = VecDeque<((u64, u32), Vec<u8>)>;

/// Unique blocks fetched per batch inside a part.
const BATCH_BLOCKS: usize = 32;
/// Decoded bytes per batch (a batch always takes at least one block).
const BATCH_BYTES: u64 = 16 << 20;
/// Decoded blocks kept per thread, capped by count and by bytes. The byte cap must
/// exceed one full batch plus one maximum-size (16 MiB) block, so a batch never evicts
/// a block it is about to copy from.
const CACHE_BLOCKS: usize = 2 * BATCH_BLOCKS;
const CACHE_BYTES: usize = 48 << 20;
/// Output bytes per parallel part of one file. Large enough that block-boundary
/// double decodes stay small with 4-16 MiB blocks.
const PART_BYTES: u64 = 32 << 20;
/// Largest decoded block `Store::open` accepts (the writer enforces the same limit).
pub(crate) const MAX_BLOCK_ULEN: u32 = 16 << 20;
/// Largest single unbuffered read when coalescing neighbouring blocks.
const MAX_RUN_BYTES: u64 = 8 << 20;

/// Reads kept queued or ready per part, counting the one being decoded. Each decode
/// thread then keeps this many reads (of up to `MAX_RUN_BYTES`) in flight, so the reader
/// pool sees a deep queue while parts still make progress evenly, and memory stays at
/// `READ_AHEAD * MAX_RUN_BYTES` per decode thread.
const READ_AHEAD: usize = 3;

/// One unbuffered read for the part this thread is decoding.
struct Planned {
    pack: u32,
    start: u64,
    end: u64,
    data: Fetch,
}

enum Fetch {
    /// Not requested yet.
    Idle,
    Queued(Pending),
    Ready(Filled),
    /// Placeholder while a queued read is being waited on (or after it failed).
    Gone,
}

thread_local! {
    static CACHE: RefCell<BlockCache> = const { RefCell::new(VecDeque::new()) };
    /// Reads queued ahead of decode for the current part (direct mode only).
    static PLAN: RefCell<Vec<Planned>> = const { RefCell::new(Vec::new()) };
}

/// Empties this thread's read plan when a part finishes, on any exit path, so unused
/// reads are dropped and their buffers return to the pool.
struct PlanGuard;

impl Drop for PlanGuard {
    fn drop(&mut self) {
        PLAN.with(|p| p.borrow_mut().clear());
    }
}

/// How blocks are fetched from packs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// Through the memory map: served from the OS page cache when warm.
    Mapped,
    /// Unbuffered reads straight from the device: what a cold read costs.
    Direct,
}

/// Drop every thread's decoded-block cache (all stores). Benchmarks call this between
/// passes so one pass cannot warm the next.
pub fn clear_thread_caches() {
    rayon::broadcast(|_| CACHE.with(|c| c.borrow_mut().clear()));
    CACHE.with(|c| c.borrow_mut().clear());
}

pub struct Store {
    id: u64,
    dir: PathBuf,
    index: Index,
    /// The packs some block lives in, by pack number. Pack numbers nothing refers to
    /// (removed by `gc`) have no file and no map.
    packs: HashMap<u32, Mmap>,
    /// Shared dictionaries, in index order (a block's `dict` is the 1-based position).
    dicts: Vec<Dict>,
    by_path: HashMap<String, usize>,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let buf = fs::read(dir.join("index.bin"))
            .with_context(|| format!("read index in {}", dir.display()))?;
        let index = Index::decode(&buf)?;
        let dicts = load_dicts(dir, &index)?;
        // Only packs that blocks name are opened, so the untrusted pack count sizes
        // nothing; an index naming a missing pack file fails on the first one.
        let mut packs = HashMap::new();
        let mut highest = None;
        for (i, b) in index.blocks.iter().enumerate() {
            ensure!(
                b.pack < index.packs,
                "block {i} names missing pack {}",
                b.pack
            );
            highest = highest.max(Some(b.pack));
            if let std::collections::hash_map::Entry::Vacant(slot) = packs.entry(b.pack) {
                let path = dir.join("packs").join(pack_name(b.pack));
                let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
                // SAFETY: packs are append-only and never modified once the index naming
                // them is written. External modification while open is unsupported.
                slot.insert(unsafe { Mmap::map(&file)? });
            }
        }
        // Writers number packs densely and `gc` trims the count, so a count past the last
        // pack in use means a damaged index.
        ensure!(
            index.packs as u64 <= highest.map_or(0, |h| u64::from(h) + 1),
            "index claims {} packs but blocks use {}",
            index.packs,
            highest.map_or(0, |h| u64::from(h) + 1)
        );
        validate(&index, &packs)?;
        let by_path = index
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.clone(), i))
            .collect();
        Ok(Self {
            id: NEXT_STORE_ID.fetch_add(1, Ordering::Relaxed),
            dir: dir.to_path_buf(),
            index,
            packs,
            dicts,
            by_path,
        })
    }

    /// The dictionary a block was compressed with, if any. `validate` checked the id.
    fn dict_of(&self, b: &BlockEntry) -> Option<&Dict> {
        let i = usize::from(b.dict).checked_sub(1)?;
        self.dicts.get(i)
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn find(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// Pack bytes plus dictionary bytes (the index itself is not counted).
    pub fn stored_bytes(&self) -> u64 {
        let packs: u64 = self.packs.values().map(|m| m.len() as u64).sum();
        packs + self.dicts.iter().map(|d| d.len() as u64).sum::<u64>()
    }

    /// Bytes of pack `pack` (empty if it does not exist).
    fn pack(&self, pack: u32) -> &[u8] {
        self.packs.get(&pack).map_or(&[][..], |m| &m[..])
    }

    /// The stored (compressed) bytes of one block, for copying it without recoding.
    pub fn raw_block(&self, block: u32) -> Result<&[u8]> {
        let b = self
            .index
            .blocks
            .get(block as usize)
            .with_context(|| format!("no block {block}"))?;
        let start = b.offset as usize;
        Ok(&self.pack(b.pack)[start..start + b.clen as usize])
    }

    /// Decode one whole block into `out` (resized to its length) through the map.
    /// For callers with their own cache, such as the mount.
    pub fn decode_block(&self, block: u32, out: &mut Vec<u8>) -> Result<()> {
        let b = self
            .index
            .blocks
            .get(block as usize)
            .with_context(|| format!("no block {block}"))?;
        out.clear();
        out.resize(b.ulen as usize, 0);
        let start = b.offset as usize;
        let src = &self.pack(b.pack)[start..start + b.clen as usize];
        codec::decompress_into_dict(b.codec, src, out, self.dict_of(b))
    }

    /// Read a whole file into `out` (resized to the file length) through the memory map.
    pub fn read_file_into(&self, file: usize, out: &mut Vec<u8>) -> Result<()> {
        self.read_file_with(file, out, ReadMode::Mapped)
    }

    /// Read a whole file into `out` (resized to the file length) using `mode`.
    pub fn read_file_with(&self, file: usize, out: &mut Vec<u8>, mode: ReadMode) -> Result<()> {
        let f = self
            .index
            .files
            .get(file)
            .context("no such file in store")?;
        let size = usize::try_from(f.size).context("file larger than the address space")?;
        // Only zero-fill on growth: buffers are reused across files.
        if out.len() < size {
            // The size is the sum of chunk lengths from the index: deduplication lets a
            // small store describe a file far larger than memory. Fail instead of abort.
            out.try_reserve_exact(size - out.len())
                .with_context(|| format!("cannot allocate {size} bytes for {}", f.path))?;
            out.resize(size, 0);
        } else {
            out.truncate(size);
        }

        // Split the chunk list into parts of about PART_BYTES of output.
        let mut parts: Vec<(&[u32], &mut [u8])> = Vec::new();
        let mut rest: &mut [u8] = out;
        let mut start = 0;
        let mut acc = 0u64;
        for (i, &cid) in f.chunks.iter().enumerate() {
            acc += self.index.chunks[cid as usize].len as u64;
            if acc >= PART_BYTES || i + 1 == f.chunks.len() {
                let (head, tail) = std::mem::take(&mut rest).split_at_mut(acc as usize);
                parts.push((&f.chunks[start..=i], head));
                rest = tail;
                start = i + 1;
                acc = 0;
            }
        }

        if parts.len() <= 1 {
            for (chunks, dst) in parts {
                self.read_part(chunks, dst, mode)?;
            }
        } else {
            parts
                .into_par_iter()
                .try_for_each(|(chunks, dst)| self.read_part(chunks, dst, mode))?;
        }
        if f.transform == crate::unreal::transform::ID {
            crate::unreal::transform::undo(out)?;
        }
        Ok(())
    }

    /// If `chunks[k..]` starts with every chunk of one block, in order, return that
    /// block and the index after its last chunk.
    fn full_block_at(&self, chunks: &[u32], k: usize) -> Option<(u32, usize)> {
        let first = &self.index.chunks[chunks[k] as usize];
        if first.offset != 0 {
            return None;
        }
        let ulen = self.index.blocks[first.block as usize].ulen;
        let mut acc = 0u32;
        for (t, &cid) in chunks.iter().enumerate().skip(k) {
            let c = &self.index.chunks[cid as usize];
            if c.block != first.block || c.offset != acc {
                return None;
            }
            acc += c.len;
            if acc == ulen {
                return Some((first.block, t + 1));
            }
        }
        None
    }

    /// Decode whole blocks straight into their place in `out`, skipping the cache.
    /// `runs` are (block, output position) for blocks that are adjacent in one pack.
    fn decode_direct(&self, runs: &[(u32, usize)], out: &mut [u8], mode: ReadMode) -> Result<()> {
        let first = &self.index.blocks[runs[0].0 as usize];
        let last = &self.index.blocks[runs[runs.len() - 1].0 as usize];
        let span_start = first.offset;
        let span_end = last.offset + u64::from(last.clen);
        let decode = |span: &[u8], out: &mut [u8]| -> Result<()> {
            for &(id, p) in runs {
                let b = &self.index.blocks[id as usize];
                let s = (b.offset - span_start) as usize;
                codec::decompress_into_dict(
                    b.codec,
                    &span[s..s + b.clen as usize],
                    &mut out[p..p + b.ulen as usize],
                    self.dict_of(b),
                )?;
            }
            Ok(())
        };
        match mode {
            ReadMode::Mapped => {
                let map = self.pack(first.pack);
                decode(&map[span_start as usize..span_end as usize], out)
            }
            ReadMode::Direct => {
                self.with_direct(first.pack, span_start, span_end, |span| decode(span, out))
            }
        }
    }

    /// Queue every unbuffered read this part will need, so the reader pool fetches them
    /// while earlier spans decode. Spans follow the decode loop's grouping (adjacent
    /// blocks of one pack, at most `MAX_RUN_BYTES`); a read that no queued span covers
    /// is issued on demand by `with_direct`.
    fn queue_reads(&self, chunks: &[u32]) {
        let mut spans: Vec<(u32, u64, u64)> = Vec::new();
        let mut last_block = u32::MAX;
        for &cid in chunks {
            let id = self.index.chunks[cid as usize].block;
            if id == last_block {
                continue;
            }
            last_block = id;
            let b = &self.index.blocks[id as usize];
            let end = b.offset + u64::from(b.clen);
            match spans.last_mut() {
                Some((pack, start, span_end))
                    if *pack == b.pack
                        && *span_end == b.offset
                        && end - *start <= MAX_RUN_BYTES =>
                {
                    *span_end = end;
                }
                _ => spans.push((b.pack, b.offset, end)),
            }
        }
        PLAN.with(|plan| {
            let mut plan = plan.borrow_mut();
            plan.clear();
            plan.extend(spans.into_iter().map(|(pack, start, end)| Planned {
                pack,
                start,
                end,
                data: Fetch::Idle,
            }));
            self.top_up(&mut plan, 0);
        });
    }

    /// Queue the idle reads from span `from` up to `READ_AHEAD` spans on, and free the
    /// buffers of spans before `from`, which decode has finished with.
    fn top_up(&self, plan: &mut [Planned], from: usize) {
        for (i, p) in plan.iter_mut().enumerate() {
            if i < from {
                p.data = Fetch::Gone;
            } else if i < from + READ_AHEAD {
                if let Fetch::Idle = p.data {
                    p.data =
                        Fetch::Queued(reader::submit(&self.dir, self.id, p.pack, p.start, p.end));
                }
            }
        }
    }

    /// Run `f` on pack bytes `[start, end)`, read without the OS cache: taken from a
    /// queued read that covers the range, else from a fresh read.
    fn with_direct<R>(
        &self,
        pack: u32,
        start: u64,
        end: u64,
        f: impl FnOnce(&[u8]) -> Result<R>,
    ) -> Result<R> {
        PLAN.with(|plan| {
            let mut plan = plan.borrow_mut();
            let covering = plan
                .iter()
                .position(|p| p.pack == pack && p.start <= start && end <= p.end);
            if let Some(i) = covering {
                self.top_up(&mut plan, i);
                let p = &mut plan[i];
                if matches!(p.data, Fetch::Queued(_)) {
                    if let Fetch::Queued(q) = std::mem::replace(&mut p.data, Fetch::Gone) {
                        p.data = Fetch::Ready(q.wait()?);
                    }
                }
                // A freed span (Gone) falls through to a fresh read below.
                // Kept for later runs inside the same span until decode moves past it.
                if let Fetch::Ready(r) = &p.data {
                    if let Some(span) = r.bytes(start, end) {
                        return f(span);
                    }
                }
            }
            let filled = reader::submit(&self.dir, self.id, pack, start, end).wait()?;
            f(filled
                .bytes(start, end)
                .context("read shorter than requested")?)
        })
    }

    /// Fill `out` with the bytes of `chunks`. Whole blocks used in order are decoded
    /// straight into `out`; everything else goes through the per-thread cache.
    fn read_part(&self, chunks: &[u32], out: &mut [u8], mode: ReadMode) -> Result<()> {
        let _plan = PlanGuard;
        if mode == ReadMode::Direct {
            self.queue_reads(chunks);
        }
        let mut pos = 0;
        let mut i = 0;
        let mut uniq: Vec<u32> = Vec::with_capacity(BATCH_BLOCKS);
        let mut runs: Vec<(u32, usize)> = Vec::new();
        while i < chunks.len() {
            // Fast path: a run of whole blocks, adjacent on disk.
            runs.clear();
            let (mut k, mut p) = (i, pos);
            while k < chunks.len() {
                let Some((b, next)) = self.full_block_at(chunks, k) else {
                    break;
                };
                let blk = &self.index.blocks[b as usize];
                if let Some(&(prev, _)) = runs.last() {
                    let pb = &self.index.blocks[prev as usize];
                    let first = &self.index.blocks[runs[0].0 as usize];
                    let adjacent =
                        blk.pack == pb.pack && blk.offset == pb.offset + u64::from(pb.clen);
                    if !adjacent || blk.offset + u64::from(blk.clen) - first.offset > MAX_RUN_BYTES
                    {
                        break;
                    }
                }
                runs.push((b, p));
                p += blk.ulen as usize;
                k = next;
            }
            if !runs.is_empty() {
                self.decode_direct(&runs, out, mode)?;
                pos = p;
                i = k;
                continue;
            }

            uniq.clear();
            let mut batch_bytes = 0u64;
            let mut j = i;
            while j < chunks.len() {
                // Stop the batch where a whole block starts, so the fast path takes it.
                if j > i && self.full_block_at(chunks, j).is_some() {
                    break;
                }
                let b = self.index.chunks[chunks[j] as usize].block;
                if !uniq.contains(&b) {
                    let ulen = u64::from(self.index.blocks[b as usize].ulen);
                    if uniq.len() == BATCH_BLOCKS
                        || (!uniq.is_empty() && batch_bytes + ulen > BATCH_BYTES)
                    {
                        break;
                    }
                    uniq.push(b);
                    batch_bytes += ulen;
                }
                j += 1;
            }
            self.ensure_cached(&uniq, mode)?;
            CACHE.with(|cell| -> Result<()> {
                let cache = cell.borrow();
                for &cid in &chunks[i..j] {
                    let c = &self.index.chunks[cid as usize];
                    let b = &self.index.blocks[c.block as usize];
                    let (s, e) = (c.offset as usize, c.offset as usize + c.len as usize);
                    let dst = &mut out[pos..pos + c.len as usize];
                    if mode == ReadMode::Mapped && b.codec == BlockCodec::Raw {
                        let base = b.offset as usize;
                        dst.copy_from_slice(&self.pack(b.pack)[base + s..base + e]);
                    } else {
                        let key = (self.id, c.block);
                        let blk = &cache
                            .iter()
                            .find(|(k, _)| *k == key)
                            .context("block missing from cache")?
                            .1;
                        dst.copy_from_slice(&blk[s..e]);
                    }
                    pos += c.len as usize;
                }
                Ok(())
            })?;
            i = j;
        }
        Ok(())
    }

    /// Make sure every block in `uniq` is decoded in this thread's cache (except raw
    /// blocks in mapped mode, which are copied straight from the map).
    fn ensure_cached(&self, uniq: &[u32], mode: ReadMode) -> Result<()> {
        let missing: Vec<u32> = CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let mut missing = Vec::new();
            for &b in uniq {
                if mode == ReadMode::Mapped
                    && self.index.blocks[b as usize].codec == BlockCodec::Raw
                {
                    continue;
                }
                let key = (self.id, b);
                // Touch hits so inserting the misses cannot evict them.
                if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
                    let hit = cache.remove(pos).expect("position is valid");
                    cache.push_front(hit);
                } else {
                    missing.push(b);
                }
            }
            missing
        });
        if missing.is_empty() {
            return Ok(());
        }

        // Group misses into runs that are contiguous on disk.
        let mut run_start = 0;
        for k in 1..=missing.len() {
            let contiguous = k < missing.len() && {
                let prev = &self.index.blocks[missing[k - 1] as usize];
                let next = &self.index.blocks[missing[k] as usize];
                let run_first = &self.index.blocks[missing[run_start] as usize];
                next.pack == prev.pack
                    && next.offset == prev.offset + prev.clen as u64
                    && next.offset + next.clen as u64 - run_first.offset <= MAX_RUN_BYTES
            };
            if !contiguous {
                self.fetch_run(&missing[run_start..k], mode)?;
                run_start = k;
            }
        }
        Ok(())
    }

    /// Fetch and decode a run of blocks that are adjacent in one pack.
    fn fetch_run(&self, run: &[u32], mode: ReadMode) -> Result<()> {
        let first = &self.index.blocks[run[0] as usize];
        let last = &self.index.blocks[run[run.len() - 1] as usize];
        let span_start = first.offset;
        let span_end = last.offset + last.clen as u64;
        match mode {
            ReadMode::Mapped => {
                let map = self.pack(first.pack);
                self.decode_run(
                    run,
                    &map[span_start as usize..span_end as usize],
                    span_start,
                )
            }
            ReadMode::Direct => self.with_direct(first.pack, span_start, span_end, |span| {
                self.decode_run(run, span, span_start)
            }),
        }
    }

    /// Decode each block of a run from `span` (which starts at pack offset `base`)
    /// into this thread's cache.
    fn decode_run(&self, run: &[u32], span: &[u8], base: u64) -> Result<()> {
        CACHE.with(|cell| -> Result<()> {
            let mut cache = cell.borrow_mut();
            for &id in run {
                let b: &BlockEntry = &self.index.blocks[id as usize];
                // Evict from the cold end until the new block fits both caps; reuse
                // the last evicted buffer.
                let mut held: usize = cache.iter().map(|(_, v)| v.len()).sum();
                let mut out = Vec::new();
                while !cache.is_empty()
                    && (cache.len() >= CACHE_BLOCKS || held + b.ulen as usize > CACHE_BYTES)
                {
                    out = cache.pop_back().expect("not empty").1;
                    held -= out.len();
                }
                out.clear();
                out.resize(b.ulen as usize, 0);
                let s = (b.offset - base) as usize;
                codec::decompress_into_dict(
                    b.codec,
                    &span[s..s + b.clen as usize],
                    &mut out,
                    self.dict_of(b),
                )?;
                cache.push_front(((self.id, id), out));
            }
            Ok(())
        })
    }

    /// Read a file and check it against its stored BLAKE3 hash.
    pub fn verify_file(&self, file: usize, buf: &mut Vec<u8>) -> Result<bool> {
        self.read_file_into(file, buf)?;
        Ok(blake3::hash(buf).as_bytes() == &self.index.files[file].hash)
    }

    /// Read file `file` in consecutive parts of about `PART_BYTES` (32 MiB), calling `f`
    /// on each in order, then check the whole file against its BLAKE3 hash: an `Err`
    /// after the last part means the bytes `f` saw were wrong. Memory stays at one part
    /// (`buf`) plus the per-thread block cache, except for files stored with the Unreal
    /// transform, which are undone whole and passed to `f` as one part.
    pub fn read_file_parts(
        &self,
        file: usize,
        buf: &mut Vec<u8>,
        mut f: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let e = self
            .index
            .files
            .get(file)
            .context("no such file in store")?;
        if e.transform != 0 {
            self.read_file_into(file, buf)?;
            ensure!(
                blake3::hash(buf).as_bytes() == &e.hash,
                "{} failed BLAKE3 check",
                e.path
            );
            return f(buf);
        }
        let mut hasher = blake3::Hasher::new();
        let mut start = 0;
        let mut acc = 0u64;
        for (i, &cid) in e.chunks.iter().enumerate() {
            acc += u64::from(self.index.chunks[cid as usize].len);
            if acc >= PART_BYTES || i + 1 == e.chunks.len() {
                // A part is at most PART_BYTES plus one chunk (validated <= 16 MiB).
                let len = acc as usize;
                buf.clear();
                buf.try_reserve_exact(len)
                    .with_context(|| format!("cannot allocate {len} bytes for {}", e.path))?;
                buf.resize(len, 0);
                self.read_part(&e.chunks[start..=i], buf, ReadMode::Mapped)?;
                hasher.update(buf);
                f(buf)?;
                start = i + 1;
                acc = 0;
            }
        }
        ensure!(
            hasher.finalize().as_bytes() == &e.hash,
            "{} failed BLAKE3 check",
            e.path
        );
        Ok(())
    }

    /// Write every file under `dst`, which must be missing or empty.
    pub fn restore_all(&self, dst: &Path) -> Result<u64> {
        Ok(self
            .restore_with(dst, RestoreOptions::default(), &NoProgress)?
            .written_bytes)
    }

    /// Write every file under `dst`. Without `opts.resume`, `dst` must be missing or
    /// empty. With it, a file already at its path with the right size and BLAKE3 is
    /// kept (hashing it is the check), anything else there is replaced, and files that
    /// are not in the store are left alone.
    ///
    /// Each file is written to `dst/.tenfold-restore/<n>.part`, fsynced, checked against
    /// its BLAKE3 hash while written, and only then renamed into place, so a crash or
    /// cancel never leaves a file at its real path that looks finished but is not.
    /// Memory: see [`Store::read_file_parts`]; one part per worker thread.
    ///
    /// Cancel: checked before each file and each part, so a worker stops within one
    /// 32 MiB part (or one 1 MiB read while hashing an existing file). Its temporary
    /// file is deleted; completed files stay. A crash can leave temporaries, which the
    /// next restore of `dst` deletes first. Never writes outside `dst`: paths were
    /// validated at open, and a path through a symbolic link or junction inside `dst`
    /// is refused.
    pub fn restore_with(
        &self,
        dst: &Path,
        opts: RestoreOptions,
        progress: &dyn Reporter,
    ) -> Result<RestoreReport> {
        if !opts.resume && dst.exists() {
            ensure!(
                fs::read_dir(dst)?.next().is_none(),
                "destination {} is not empty (use resume to continue a restore)",
                dst.display()
            );
        }
        let files = &self.index.files;
        for f in files {
            let first = f.path.split('/').next().unwrap_or("");
            ensure!(
                !first.eq_ignore_ascii_case(RESTORE_TMP),
                "store file {} collides with the restore folder {RESTORE_TMP}",
                f.path
            );
        }
        fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
        let tmp_dir = dst.join(RESTORE_TMP);
        if fs::symlink_metadata(&tmp_dir).is_ok() {
            fs::remove_dir_all(&tmp_dir)
                .with_context(|| format!("remove stale {}", tmp_dir.display()))?;
        }
        fs::create_dir(&tmp_dir).with_context(|| format!("create {}", tmp_dir.display()))?;

        let logical = files.iter().fold(0u64, |a, f| a.saturating_add(f.size));
        let tracker = Tracker::new(progress, "restore", logical, files.len() as u64);
        let written = AtomicU64::new(0);
        let written_bytes = AtomicU64::new(0);
        let skipped = AtomicU64::new(0);
        let replaced = AtomicU64::new(0);
        (0..files.len())
            .into_par_iter()
            .map_init(Vec::new, |buf, i| -> Result<()> {
                tracker.check()?;
                let e = &files[i];
                let path = safe_join(dst, &e.path)?;
                let mut existed = false;
                if opts.resume {
                    match fs::symlink_metadata(&path) {
                        Ok(m) if m.is_dir() => {
                            bail!("{} is a folder, the store has a file there", path.display())
                        }
                        Ok(m) => {
                            existed = true;
                            if m.is_file() && m.len() == e.size {
                                let (hash, read) = hash_file(&path, &tracker, &e.path)?;
                                if hash == e.hash {
                                    skipped.fetch_add(1, Ordering::Relaxed);
                                    tracker.add(0, 1, Some(&e.path));
                                    return Ok(());
                                }
                                tracker.sub_bytes(read);
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            return Err(err).with_context(|| format!("stat {}", path.display()))
                        }
                    }
                }
                let tmp = tmp_dir.join(format!("{i}.part"));
                let done = self.write_temp(i, &tmp, buf, &tracker);
                if let Err(err) = done {
                    let _ = fs::remove_file(&tmp);
                    return Err(err);
                }
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("create {}", parent.display()))?;
                }
                crate::write::rename_retrying(&tmp, &path)
                    .with_context(|| format!("move {} into place", path.display()))?;
                written.fetch_add(1, Ordering::Relaxed);
                written_bytes.fetch_add(e.size, Ordering::Relaxed);
                if existed {
                    replaced.fetch_add(1, Ordering::Relaxed);
                }
                tracker.add(0, 1, Some(&e.path));
                Ok(())
            })
            .collect::<Result<()>>()?;
        // Best effort: only fails if something else put files there.
        let _ = fs::remove_dir(&tmp_dir);
        tracker.report(None);
        Ok(RestoreReport {
            files: files.len() as u64,
            bytes: logical,
            written: written.into_inner(),
            written_bytes: written_bytes.into_inner(),
            skipped: skipped.into_inner(),
            replaced: replaced.into_inner(),
        })
    }

    /// Write file `i` to `tmp`, fsynced; Err (with `tmp` incomplete) if it fails its hash.
    fn write_temp(&self, i: usize, tmp: &Path, buf: &mut Vec<u8>, tracker: &Tracker) -> Result<()> {
        let name = &self.index.files[i].path;
        let mut out = File::create(tmp).with_context(|| format!("create {}", tmp.display()))?;
        self.read_file_parts(i, buf, |part| {
            tracker.check()?;
            out.write_all(part)
                .with_context(|| format!("write {}", tmp.display()))?;
            tracker.add(part.len() as u64, 0, Some(name));
            Ok(())
        })?;
        out.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
        Ok(())
    }
}

/// Folder inside a restore destination that holds files being written.
pub const RESTORE_TMP: &str = ".tenfold-restore";

/// Options for [`Store::restore_with`].
#[derive(Clone, Copy, Debug, Default)]
pub struct RestoreOptions {
    /// Continue into a non-empty folder: keep files that already match.
    pub resume: bool,
}

/// What [`Store::restore_with`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// Files in the store, and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Files written by this run (new or replaced), and their bytes.
    pub written: u64,
    pub written_bytes: u64,
    /// Files already present and correct (resume only).
    pub skipped: u64,
    /// Files present but wrong, rewritten (resume only; included in `written`).
    pub replaced: u64,
}

/// BLAKE3 of the file at `path`, read 1 MiB at a time with a cancel check per read,
/// counting the bytes read in `tracker`. Returns the hash and bytes read.
fn hash_file(path: &Path, tracker: &Tracker, name: &str) -> Result<([u8; 32], u64)> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        tracker.check()?;
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        hasher.update(&buf[..n]);
        total += n as u64;
        tracker.add(n as u64, 0, Some(name));
    }
    Ok((*hasher.finalize().as_bytes(), total))
}

/// `dst/rel` for a validated store path, refusing any path that would pass through a
/// symbolic link or junction already inside `dst`, or (on Windows) use a reserved
/// device name or a component Windows would silently alter.
fn safe_join(dst: &Path, rel: &str) -> Result<PathBuf> {
    check_rel_path(rel)?;
    let parts: Vec<&str> = rel.split('/').collect();
    if cfg!(windows) {
        for part in &parts {
            ensure!(
                !windows_unsafe_component(part),
                "path {rel:?} is not a safe Windows file name"
            );
        }
    }
    let mut path = dst.to_path_buf();
    for (k, part) in parts.iter().enumerate() {
        path.push(part);
        if k + 1 == parts.len() {
            break;
        }
        match fs::symlink_metadata(&path) {
            Ok(m) => ensure!(
                !m.file_type().is_symlink(),
                "{} is a link; refusing to restore through it",
                path.display()
            ),
            // Missing: created later as a real folder, as are all below it.
            Err(_) => return Ok(dst.join(rel)),
        }
    }
    Ok(path)
}

/// Device names (`CON`, `NUL`, `COM1`, ...) with or without an extension, and names
/// ending in a dot or space, which Windows strips.
fn windows_unsafe_component(part: &str) -> bool {
    if part.ends_with('.') || part.ends_with(' ') {
        return true;
    }
    let stem = part.split('.').next().unwrap_or(part).trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.len() == 4
        && upper.as_bytes()[3].is_ascii_digit())
}

/// Read `dicts/NNNNN.dict` for every dictionary the index lists, checking each file's
/// length and BLAKE3 against the index before anything decodes with it.
fn load_dicts(dir: &Path, index: &Index) -> Result<Vec<Dict>> {
    let mut dicts = Vec::new();
    for (i, e) in index.dicts.iter().enumerate() {
        let path = dir.join("dicts").join(dict_name(i as u32));
        // The length comes from the index: bound it before allocating.
        ensure!(
            e.len as usize <= MAX_DICT_LEN,
            "dictionary {i} claims {} bytes",
            e.len
        );
        let meta = fs::metadata(&path).with_context(|| format!("open {}", path.display()))?;
        ensure!(
            meta.len() == u64::from(e.len),
            "dictionary {i} is {} bytes, the index says {}",
            meta.len(),
            e.len
        );
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        ensure!(
            bytes.len() == e.len as usize && *blake3::hash(&bytes).as_bytes() == e.hash,
            "dictionary {i} does not match its hash in the index"
        );
        dicts.push(Dict::new(bytes)?);
    }
    Ok(dicts)
}

/// Check every cross-reference so reads can index without panicking on a bad store.
fn validate(index: &Index, packs: &HashMap<u32, Mmap>) -> Result<()> {
    for (i, b) in index.blocks.iter().enumerate() {
        let pack = packs
            .get(&b.pack)
            .with_context(|| format!("block {i} names missing pack {}", b.pack))?;
        // checked_add: a corrupt offset near u64::MAX must not wrap past this check.
        ensure!(
            b.offset
                .checked_add(u64::from(b.clen))
                .is_some_and(|end| end <= pack.len() as u64),
            "block {i} extends past the end of its pack"
        );
        // The decoded size comes from the index and sizes a buffer, so bound it.
        ensure!(
            b.ulen <= MAX_BLOCK_ULEN,
            "block {i} claims {} decoded bytes, over the {MAX_BLOCK_ULEN} limit",
            b.ulen
        );
        if b.codec == BlockCodec::Raw {
            ensure!(b.clen == b.ulen, "raw block {i} has mismatched lengths");
        }
        if b.dict != 0 {
            ensure!(
                usize::from(b.dict) <= index.dicts.len(),
                "block {i} names missing dictionary {}",
                b.dict
            );
            ensure!(
                b.codec == BlockCodec::Tfz,
                "block {i} has a dictionary but is not a tfz block"
            );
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
        ensure!(
            f.transform == 0 || f.transform == crate::unreal::transform::ID,
            "file {} uses unknown transform {}",
            f.path,
            f.transform
        );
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

    #[test]
    fn windows_device_names_are_unsafe() {
        for bad in [
            "CON",
            "nul.txt",
            "Aux.tar.gz",
            "com1",
            "LPT9.log",
            "a.",
            "b ",
        ] {
            assert!(windows_unsafe_component(bad), "{bad}");
        }
        for ok in [
            "CONFIG",
            "console.txt",
            "com",
            "COM10",
            "lpt",
            "a.b",
            "nullable",
        ] {
            assert!(!windows_unsafe_component(ok), "{ok}");
        }
    }
}
