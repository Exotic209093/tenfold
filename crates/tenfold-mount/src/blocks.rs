//! The store plus a shared decoded-block cache, background decode workers, prewarm
//! along a hot list, read-ahead along the load order, and the counters printed at
//! unmount.
//!
//! Locking: `inflight` holds the blocks some thread is decoding right now (a claim).
//! A thread that needs a claimed block waits on `done`; anything else decodes after
//! claiming. Background jobs are claimed only when a worker starts them, so a queued
//! job never delays a foreground read: the reader claims and decodes the block itself
//! and the worker later skips it. Lock order where two are held: `inflight`, then
//! `cache`. `jobs` is never held together with another lock.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use tenfold_store::order::Touch;
use tenfold_store::{unreal, Store};

use crate::hot::{self, HotList};

/// Bytes read from the start of a transformed file to find its untouched prefix (the
/// package summary is a few KiB).
pub const HEAD_BYTES: u64 = 256 * 1024;

/// Who needs a block: decodes and cache hits are counted per origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// A read the mounted program is waiting on.
    Foreground,
    /// Per-file or load-order read-ahead.
    ReadAhead,
    /// Prewarm along the hot list (including finding untouched prefixes for it).
    Prewarm,
}

/// Counters printed at unmount.
#[derive(Default)]
pub struct Stats {
    pub reads: AtomicU64,
    pub read_bytes: AtomicU64,
    /// Foreground block lookups served from the cache.
    pub hits: AtomicU64,
    /// Of `hits`: lookups that first waited for another thread's decode.
    pub waits: AtomicU64,
    /// Foreground misses: blocks decoded on the reading thread.
    pub fg_blocks: AtomicU64,
    pub fg_bytes: AtomicU64,
    pub ra_blocks: AtomicU64,
    pub ra_bytes: AtomicU64,
    pub prewarm_blocks: AtomicU64,
    pub prewarm_bytes: AtomicU64,
    pub decode_errors: AtomicU64,
    pub hot_blocks: AtomicU64,
    pub hot_bytes: AtomicU64,
    /// Leading hot blocks within the prewarm budget.
    pub prewarm_target: AtomicU64,
    /// Milliseconds from the hot list being ready to prewarm finishing; `u64::MAX`
    /// while it runs.
    pub prewarm_ms: AtomicU64,
    pub touched_blocks: AtomicU64,
    pub touched_bytes: AtomicU64,
    pub whole_files: AtomicU64,
    pub whole_bytes: AtomicU64,
    /// Of `whole_files`: assembled from cached blocks instead of read from the packs.
    pub whole_cached: AtomicU64,
}

fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1 << 20) as f64
}

impl Stats {
    /// The unmount report.
    pub fn report(&self) -> String {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let mut s = String::new();
        let _ = writeln!(
            s,
            "foreground reads: {} ({:.1} MiB)",
            g(&self.reads),
            mib(g(&self.read_bytes))
        );
        let _ = writeln!(
            s,
            "block cache: {} hits ({} after waiting for a decode in flight), {} misses",
            g(&self.hits),
            g(&self.waits),
            g(&self.fg_blocks)
        );
        let _ = writeln!(
            s,
            "blocks decoded: foreground {} ({:.1} MiB), read-ahead {} ({:.1} MiB), prewarm {} ({:.1} MiB), errors {}",
            g(&self.fg_blocks),
            mib(g(&self.fg_bytes)),
            g(&self.ra_blocks),
            mib(g(&self.ra_bytes)),
            g(&self.prewarm_blocks),
            mib(g(&self.prewarm_bytes)),
            g(&self.decode_errors)
        );
        let ms = g(&self.prewarm_ms);
        if ms == u64::MAX && g(&self.hot_blocks) == 0 {
            // No hot list was installed: no `--prewarm`, or its trace was still being
            // resolved (or was unreadable) at unmount.
            let _ = writeln!(s, "prewarm: off (no hot list)");
        } else {
            let took = if ms == u64::MAX {
                "not finished".to_string()
            } else {
                format!("{:.2} s", ms as f64 / 1000.0)
            };
            let _ = writeln!(
                s,
                "prewarm: hot list {} blocks ({:.1} MiB), {} within budget, {}; paged in {} more ({:.1} MiB compressed)",
                g(&self.hot_blocks),
                mib(g(&self.hot_bytes)),
                g(&self.prewarm_target),
                took,
                g(&self.touched_blocks),
                mib(g(&self.touched_bytes))
            );
        }
        let _ = write!(
            s,
            "whole-file decodes: {} ({:.1} MiB), {} from cached blocks",
            g(&self.whole_files),
            mib(g(&self.whole_bytes)),
            g(&self.whole_cached)
        );
        s
    }
}

/// Decoded blocks with a byte cap and least-recently-used eviction.
struct Lru {
    map: HashMap<u32, (Arc<Vec<u8>>, u64)>,
    bytes: usize,
    cap: usize,
}

/// Queued read-ahead blocks (not claimed yet).
#[derive(Default)]
struct Jobs {
    queue: VecDeque<u32>,
    queued: HashSet<u32>,
    stop: bool,
}

struct Prewarm {
    hot: HotList,
    /// Leading hot blocks prewarm decodes.
    limit: usize,
    /// Next hot position to hand out (at most `limit`).
    next: AtomicUsize,
    /// Prewarm jobs finished (decoded or skipped).
    finished: AtomicUsize,
    start: Instant,
    /// Hot position of the last foreground block, so a run of reads inside one block
    /// scans its window once.
    last_pos: AtomicUsize,
}

pub struct Blocks {
    store: Store,
    cache: Mutex<Lru>,
    clock: AtomicU64,
    inflight: Mutex<HashSet<u32>>,
    /// Signalled whenever a claimed decode finishes.
    done: Condvar,
    jobs: Mutex<Jobs>,
    job_ready: Condvar,
    prewarm: OnceLock<Prewarm>,
    /// Load-order read-ahead window in hot-list positions (0 = off).
    window: usize,
    /// Per transformed file: how many leading bytes the transform never changes.
    prefixes: Mutex<HashMap<usize, u64>>,
    stats: Stats,
    verbose: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding one of these locks leaves consistent data (every update
    // is a single insert/remove), so keep serving instead of cascading the panic.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Blocks {
    pub fn new(store: Store, cache_bytes: usize, window: usize, verbose: bool) -> Self {
        let stats = Stats::default();
        stats.prewarm_ms.store(u64::MAX, Ordering::Relaxed);
        Self {
            store,
            cache: Mutex::new(Lru {
                map: HashMap::new(),
                bytes: 0,
                cap: cache_bytes,
            }),
            clock: AtomicU64::new(0),
            inflight: Mutex::new(HashSet::new()),
            done: Condvar::new(),
            jobs: Mutex::new(Jobs::default()),
            job_ready: Condvar::new(),
            prewarm: OnceLock::new(),
            window,
            prefixes: Mutex::new(HashMap::new()),
            stats,
            verbose,
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    fn ulen(&self, id: u32) -> u64 {
        self.store
            .index()
            .blocks
            .get(id as usize)
            .map_or(0, |b| u64::from(b.ulen))
    }

    /// A cached block, marked as just used.
    fn cached(&self, id: u32) -> Option<Arc<Vec<u8>>> {
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut c = lock(&self.cache);
        c.map.get_mut(&id).map(|e| {
            e.1 = tick;
            e.0.clone()
        })
    }

    /// Whether `id` is cached, without marking it used.
    pub fn is_cached(&self, id: u32) -> bool {
        lock(&self.cache).map.contains_key(&id)
    }

    /// Whether `id` is on the hot list.
    pub fn is_hot(&self, id: u32) -> bool {
        self.prewarm
            .get()
            .is_some_and(|p| p.hot.position(id).is_some())
    }

    /// A decoded block: from the cache, by waiting for a decode already in progress,
    /// or by decoding it on this thread.
    pub fn get(&self, id: u32, origin: Origin) -> Result<Arc<Vec<u8>>> {
        let fg = origin == Origin::Foreground;
        if fg {
            self.note_hot(id);
        }
        let mut waited = false;
        loop {
            if let Some(b) = self.cached(id) {
                if fg {
                    add(&self.stats.hits, 1);
                    if waited {
                        add(&self.stats.waits, 1);
                    }
                }
                return Ok(b);
            }
            let mut inflight = lock(&self.inflight);
            if inflight.contains(&id) {
                waited = true;
                while inflight.contains(&id) {
                    inflight = self.done.wait(inflight).unwrap_or_else(|e| e.into_inner());
                }
                // Cached now, or the other decode failed and this thread retries.
                continue;
            }
            // Re-check under the claim lock: a decode may have finished in between.
            if lock(&self.cache).map.contains_key(&id) {
                continue;
            }
            inflight.insert(id);
            break;
        }
        self.decode_claimed(id, origin)
    }

    /// Claim `id` for a background decode, unless it is cached or being decoded.
    pub(crate) fn try_claim(&self, id: u32) -> bool {
        let mut inflight = lock(&self.inflight);
        if inflight.contains(&id) || lock(&self.cache).map.contains_key(&id) {
            return false;
        }
        inflight.insert(id)
    }

    /// Decode a block this thread has claimed, cache it, release the claim.
    pub(crate) fn decode_claimed(&self, id: u32, origin: Origin) -> Result<Arc<Vec<u8>>> {
        let result = self.decode_insert(id);
        lock(&self.inflight).remove(&id);
        self.done.notify_all();
        let (blocks, bytes) = match origin {
            Origin::Foreground => (&self.stats.fg_blocks, &self.stats.fg_bytes),
            Origin::ReadAhead => (&self.stats.ra_blocks, &self.stats.ra_bytes),
            Origin::Prewarm => (&self.stats.prewarm_blocks, &self.stats.prewarm_bytes),
        };
        match &result {
            Ok(b) => {
                add(blocks, 1);
                add(bytes, b.len() as u64);
            }
            Err(_) => add(&self.stats.decode_errors, 1),
        }
        result
    }

    fn decode_insert(&self, id: u32) -> Result<Arc<Vec<u8>>> {
        let mut buf = Vec::new();
        self.store.decode_block(id, &mut buf)?;
        if self.verbose {
            eprintln!("decode block {id} ({} bytes)", buf.len());
        }
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        let data = Arc::new(buf);
        let mut c = lock(&self.cache);
        c.bytes += data.len();
        if let Some((old, _)) = c.map.insert(id, (data.clone(), tick)) {
            c.bytes -= old.len();
        }
        while c.bytes > c.cap && c.map.len() > 1 {
            let Some((&old, _)) = c
                .map
                .iter()
                .filter(|(k, _)| **k != id)
                .min_by_key(|(_, v)| v.1)
            else {
                break;
            };
            if let Some((v, _)) = c.map.remove(&old) {
                c.bytes -= v.len();
            }
        }
        Ok(data)
    }

    /// Queue blocks for the read-ahead workers, skipping those cached, being decoded
    /// or already queued. Nothing is claimed here.
    pub fn queue(&self, ids: &[u32]) {
        let fresh: Vec<u32> = {
            let inflight = lock(&self.inflight);
            let cache = lock(&self.cache);
            ids.iter()
                .copied()
                .filter(|id| !inflight.contains(id) && !cache.map.contains_key(id))
                .collect()
        };
        if fresh.is_empty() {
            return;
        }
        let mut jobs = lock(&self.jobs);
        let mut n = 0;
        for id in fresh {
            if jobs.queued.insert(id) {
                jobs.queue.push_back(id);
                n += 1;
            }
        }
        drop(jobs);
        if n > 0 {
            self.job_ready.notify_all();
        }
    }

    /// Load-order read-ahead: a foreground read needs `id`; if it is on the hot list
    /// at position p, queue the hot blocks at p+1..=p+window.
    fn note_hot(&self, id: u32) {
        if self.window == 0 {
            return;
        }
        let Some(p) = self.prewarm.get() else { return };
        let Some(pos) = p.hot.position(id) else {
            return;
        };
        if p.last_pos.swap(pos, Ordering::Relaxed) == pos {
            return;
        }
        self.queue(p.hot.window(pos, self.window));
    }

    /// Install the hot list and let the workers prewarm its leading blocks, up to
    /// `budget` decoded bytes. Only the first call has an effect.
    pub fn start_prewarm(&self, hot: HotList, budget: u64) {
        let limit = hot::prewarm_len(&hot.blocks, |b| self.ulen(b), budget);
        let hot_bytes: u64 = hot.blocks.iter().map(|&b| self.ulen(b)).sum();
        let p = Prewarm {
            limit,
            next: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            start: Instant::now(),
            last_pos: AtomicUsize::new(usize::MAX),
            hot,
        };
        let blocks = p.hot.len() as u64;
        if self.prewarm.set(p).is_err() {
            return;
        }
        self.stats.hot_blocks.store(blocks, Ordering::Relaxed);
        self.stats.hot_bytes.store(hot_bytes, Ordering::Relaxed);
        self.stats
            .prewarm_target
            .store(limit as u64, Ordering::Relaxed);
        if limit == 0 {
            self.stats.prewarm_ms.store(0, Ordering::Relaxed);
        }
        // Workers look for prewarm work under the job lock and then wait on it. Taking
        // the lock here means each worker either sees the hot list in its check or is
        // already waiting when notified, so none sleeps through the start.
        drop(lock(&self.jobs));
        self.job_ready.notify_all();
    }

    /// Next job: queued read-ahead first (it follows the running program), then the
    /// next prewarm position. With `wait`, blocks until a job arrives or `stop`.
    fn next_job(&self, wait: bool) -> Option<(u32, Origin)> {
        let mut jobs = lock(&self.jobs);
        loop {
            if jobs.stop {
                return None;
            }
            if let Some(id) = jobs.queue.pop_front() {
                jobs.queued.remove(&id);
                return Some((id, Origin::ReadAhead));
            }
            if let Some(p) = self.prewarm.get() {
                let took = p
                    .next
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        (n < p.limit).then_some(n + 1)
                    });
                if let Ok(i) = took {
                    return Some((p.hot.blocks[i], Origin::Prewarm));
                }
            }
            if !wait {
                return None;
            }
            jobs = self.job_ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Run one background job. Returns false when there is none (`wait == false`) or
    /// the workers are stopping.
    pub fn work(&self, wait: bool) -> bool {
        let Some((id, origin)) = self.next_job(wait) else {
            return false;
        };
        if self.try_claim(id) {
            let _ = self.decode_claimed(id, origin);
        }
        if origin == Origin::Prewarm {
            if let Some(p) = self.prewarm.get() {
                if p.finished.fetch_add(1, Ordering::Relaxed) + 1 == p.limit {
                    let ms = p.start.elapsed().as_millis() as u64;
                    self.stats.prewarm_ms.store(ms, Ordering::Relaxed);
                }
            }
        }
        true
    }

    /// Start `n` background decode workers.
    pub fn spawn_workers(self: &Arc<Self>, n: usize) -> Result<()> {
        for i in 0..n {
            let me = self.clone();
            std::thread::Builder::new()
                .name(format!("tenfold-bg-{i}"))
                .spawn(move || while me.work(true) {})
                .context("spawn background worker")?;
        }
        Ok(())
    }

    /// Stop the workers (they finish the job in hand) and `touch_hot`.
    pub fn stop(&self) {
        lock(&self.jobs).stop = true;
        self.job_ready.notify_all();
    }

    fn stopping(&self) -> bool {
        lock(&self.jobs).stop
    }

    /// Page in the compressed bytes of hot blocks that are not cached, in hot-list
    /// order, up to `max_bytes`. Decodes read packs through a memory map, so a block
    /// touched here decodes later without waiting on the disk.
    pub fn touch_hot(&self, max_bytes: u64) {
        let Some(p) = self.prewarm.get() else { return };
        let mut total = 0u64;
        for &id in &p.hot.blocks {
            if total >= max_bytes || self.stopping() {
                break;
            }
            if self.is_cached(id) {
                continue;
            }
            let Ok(raw) = self.store.raw_block(id) else {
                continue;
            };
            let mut acc = 0u8;
            for b in raw.iter().step_by(4096).chain(raw.last()) {
                acc ^= *b;
            }
            std::hint::black_box(acc);
            total += raw.len() as u64;
            add(&self.stats.touched_blocks, 1);
            add(&self.stats.touched_bytes, raw.len() as u64);
        }
    }

    /// Copy bytes of store file `file` at `offset` into `buf`. `starts` are the file's
    /// chunk starts plus its size. Returns the bytes written (0 at or past EOF) and
    /// the chunk index after the last one read.
    pub fn read_range(
        &self,
        file: usize,
        starts: &[u64],
        buf: &mut [u8],
        offset: u64,
        origin: Origin,
    ) -> Result<(usize, usize)> {
        let idx = self.store.index();
        let f = idx.files.get(file).context("no such file")?;
        if offset >= f.size || starts.len() != f.chunks.len() + 1 {
            return Ok((0, f.chunks.len()));
        }
        let end = offset.saturating_add(buf.len() as u64).min(f.size);
        let mut ci = starts.partition_point(|&s| s <= offset).saturating_sub(1);
        let mut written = 0usize;
        while ci < f.chunks.len() && starts[ci] < end {
            let c = &idx.chunks[f.chunks[ci] as usize];
            let block = self.get(c.block, origin)?;
            let cs = starts[ci];
            let from = (offset.max(cs) - cs) as usize;
            let to = (end.min(cs + u64::from(c.len)) - cs) as usize;
            let src = block
                .get(c.offset as usize + from..c.offset as usize + to)
                .context("chunk outside its block")?;
            buf[written..written + src.len()].copy_from_slice(src);
            written += src.len();
            ci += 1;
        }
        Ok((written, ci))
    }

    /// How many leading bytes of transformed file `file` read the same with or without
    /// the transform (0 if unknown). Found once per file from its summary.
    pub fn untouched_prefix(&self, file: usize, origin: Origin) -> u64 {
        if let Some(&p) = lock(&self.prefixes).get(&file) {
            return p;
        }
        let Some(size) = self.store.index().files.get(file).map(|f| f.size) else {
            return 0;
        };
        let starts = hot::chunk_starts(self.store.index(), file);
        let mut head = vec![0u8; size.min(HEAD_BYTES) as usize];
        let p = match self.read_range(file, &starts, &mut head, 0, origin) {
            Ok((n, _)) if n == head.len() => {
                unreal::transform::untouched_prefix(&head, size as usize) as u64
            }
            _ => 0,
        };
        lock(&self.prefixes).insert(file, p);
        p
    }

    /// File `file` built from cached blocks with its transform undone, or None if a
    /// block is not cached (or the transform fails to undo).
    pub fn assemble_file(&self, file: usize) -> Option<Vec<u8>> {
        let idx = self.store.index();
        let f = idx.files.get(file)?;
        let mut have: HashMap<u32, Arc<Vec<u8>>> = HashMap::new();
        for &cid in &f.chunks {
            let b = idx.chunks[cid as usize].block;
            if let std::collections::hash_map::Entry::Vacant(slot) = have.entry(b) {
                slot.insert(self.cached(b)?);
            }
        }
        let size = usize::try_from(f.size).ok()?;
        let mut out = Vec::new();
        out.try_reserve_exact(size).ok()?;
        for &cid in &f.chunks {
            let c = &idx.chunks[cid as usize];
            let s = c.offset as usize;
            out.extend_from_slice(have[&c.block].get(s..s + c.len as usize)?);
        }
        if f.transform == unreal::transform::ID {
            unreal::transform::undo(&mut out).ok()?;
        }
        Some(out)
    }

    /// Decode a whole file (transform undone): from cached blocks when all are
    /// cached, else from the packs with the store's parallel reader.
    pub fn decode_whole(&self, file: usize) -> Result<Vec<u8>> {
        add(&self.stats.whole_files, 1);
        let data = match self.assemble_file(file) {
            Some(v) => {
                add(&self.stats.whole_cached, 1);
                v
            }
            None => {
                let mut buf = Vec::new();
                self.store.read_file_into(file, &mut buf)?;
                buf
            }
        };
        add(&self.stats.whole_bytes, data.len() as u64);
        Ok(data)
    }

    /// Resolve `touches` to a hot list. Untouched prefixes of transformed files are
    /// found first on up to `threads` threads (their head blocks land in the cache,
    /// counted as prewarm).
    pub fn resolve_hot(&self, touches: &[Touch], threads: usize) -> HotList {
        let idx = self.store.index();
        let paths = hot::path_map(idx);
        let need = hot::prefix_files(idx, touches, &paths);
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..threads.clamp(1, need.len().max(1)) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&file) = need.get(i) else { break };
                    if self.stopping() {
                        break;
                    }
                    self.untouched_prefix(file, Origin::Prewarm);
                });
            }
        });
        hot::resolve(idx, touches, &paths, |file| {
            self.untouched_prefix(file, Origin::Prewarm)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{blocks_of, file, small_store, store_of};
    use std::fs;
    use std::ops::Range;

    fn drain(b: &Blocks) -> usize {
        let mut n = 0;
        while b.work(false) {
            n += 1;
        }
        n
    }

    fn get(c: &AtomicU64) -> u64 {
        c.load(Ordering::Relaxed)
    }

    fn touch(path: &str, range: Option<Range<u64>>) -> Touch {
        Touch {
            path: path.into(),
            range,
        }
    }

    #[test]
    fn report_says_prewarm_off_without_a_hot_list() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let blocks = Blocks::new(store, 64 << 20, 0, false);
        let r = blocks.stats().report();
        assert!(r.contains("prewarm: off (no hot list)"), "{r}");
        assert!(!r.contains("not finished"), "{r}");
        // An empty hot list is installed prewarm, finished at once.
        blocks.start_prewarm(HotList::from_blocks(Vec::new()), 1 << 20);
        let r = blocks.stats().report();
        assert!(r.contains("prewarm: hot list 0 blocks"), "{r}");
        assert!(r.contains("0.00 s"), "{r}");
    }

    #[test]
    fn prewarm_stops_at_budget_and_reads_hit() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let a = file(&store, "Data/A.bin");
        let hot = blocks_of(&store, a, 0, u64::MAX);
        assert!(hot.len() >= 8, "{} blocks", hot.len());
        let ulen = |b: u32| u64::from(store.index().blocks[b as usize].ulen);
        let budget = ulen(hot[0]) + ulen(hot[1]) + ulen(hot[2]);
        let blocks = Blocks::new(store, 64 << 20, 0, false);
        blocks.start_prewarm(HotList::from_blocks(hot.clone()), budget);
        assert_eq!(drain(&blocks), 3);
        let s = blocks.stats();
        assert_eq!(get(&s.prewarm_blocks), 3);
        assert_eq!(get(&s.prewarm_target), 3);
        assert_ne!(get(&s.prewarm_ms), u64::MAX);
        assert!(hot[..3].iter().all(|&b| blocks.is_cached(b)));
        assert!(hot[3..].iter().all(|&b| !blocks.is_cached(b)));

        // A foreground read over the warmed blocks hits; past them it misses.
        let starts = hot::chunk_starts(blocks.store().index(), a);
        let mut buf = vec![0u8; 1000];
        blocks
            .read_range(a, &starts, &mut buf, 0, Origin::Foreground)
            .unwrap();
        assert_eq!(get(&s.fg_blocks), 0);
        assert!(get(&s.hits) >= 1);

        // Remaining hot blocks get their compressed bytes paged in.
        blocks.touch_hot(u64::MAX);
        assert_eq!(get(&s.touched_blocks), hot.len() as u64 - 3);
        println!("{}", s.report());
    }

    #[test]
    fn foreground_reads_stream_the_load_order_ahead() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let a = file(&store, "Data/A.bin");
        let hot = blocks_of(&store, a, 0, u64::MAX);
        let blocks = Blocks::new(store, 64 << 20, 4, false);
        blocks.start_prewarm(HotList::from_blocks(hot.clone()), 0);
        assert_eq!(drain(&blocks), 0, "zero budget: no prewarm");

        // Needing hot[2] queues hot[3..7].
        let data = blocks.get(hot[2], Origin::Foreground).unwrap();
        assert!(!data.is_empty());
        // Needing it again (same position) queues nothing new.
        blocks.get(hot[2], Origin::Foreground).unwrap();
        assert_eq!(drain(&blocks), 4);
        let s = blocks.stats();
        assert_eq!(get(&s.ra_blocks), 4);
        assert!(hot[3..7].iter().all(|&b| blocks.is_cached(b)));
        assert!(!blocks.is_cached(hot[7]));
        assert_eq!((get(&s.fg_blocks), get(&s.hits)), (1, 1));
    }

    #[test]
    fn queued_jobs_never_block_foreground_and_claims_dedupe() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let a = file(&store, "Data/A.bin");
        let ids = blocks_of(&store, a, 0, u64::MAX);
        let blocks = Arc::new(Blocks::new(store, 64 << 20, 0, false));
        let s = blocks.stats();

        // Queued but not started: the reader decodes it itself, the worker skips it.
        blocks.queue(&ids[..1]);
        blocks.get(ids[0], Origin::Foreground).unwrap();
        assert_eq!(drain(&blocks), 1);
        assert_eq!((get(&s.fg_blocks), get(&s.ra_blocks)), (1, 0));

        // Claimed by a background decode: the reader waits for it instead of decoding.
        assert!(blocks.try_claim(ids[1]));
        assert!(!blocks.try_claim(ids[1]));
        let reader = {
            let b = blocks.clone();
            let id = ids[1];
            std::thread::spawn(move || b.get(id, Origin::Foreground).unwrap().len())
        };
        // Give the reader time to block on the claim. Either way (waited, or it ran
        // after the decode and hit the cache) it must not decode the block itself.
        std::thread::sleep(std::time::Duration::from_millis(50));
        blocks.decode_claimed(ids[1], Origin::ReadAhead).unwrap();
        assert!(reader.join().unwrap() > 0);
        assert_eq!((get(&s.fg_blocks), get(&s.ra_blocks)), (1, 1));
        assert_eq!(get(&s.hits), 1);
        assert!(!blocks.try_claim(ids[1]), "cached blocks are not claimed");
    }

    #[test]
    fn cache_evicts_least_recently_used() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let a = file(&store, "Data/A.bin");
        let ids = blocks_of(&store, a, 0, u64::MAX);
        let one = store.index().blocks[ids[0] as usize].ulen as usize;
        // Room for about two blocks.
        let blocks = Blocks::new(store, 2 * one + one / 2, 0, false);
        blocks.get(ids[0], Origin::Foreground).unwrap();
        blocks.get(ids[1], Origin::Foreground).unwrap();
        blocks.get(ids[0], Origin::Foreground).unwrap();
        blocks.get(ids[2], Origin::Foreground).unwrap();
        assert!(blocks.is_cached(ids[0]));
        assert!(!blocks.is_cached(ids[1]));
        assert!(blocks.is_cached(ids[2]));
    }

    #[test]
    fn reads_match_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let want = fs::read(tmp.path().join("src/Data/A.bin")).unwrap();
        let a = file(&store, "Data/A.bin");
        let blocks = Blocks::new(store, 1 << 20, 8, false);
        let starts = hot::chunk_starts(blocks.store().index(), a);
        for (off, len) in [
            (0u64, 1usize),
            (4095, 70_000),
            (599_990, 100),
            (123_457, 200_000),
        ] {
            let mut buf = vec![0u8; len];
            let (n, _) = blocks
                .read_range(a, &starts, &mut buf, off, Origin::Foreground)
                .unwrap();
            let end = (off as usize + len).min(want.len());
            assert_eq!(&buf[..n], &want[off as usize..end]);
        }
        let mut buf = [0u8; 4];
        assert_eq!(
            blocks
                .read_range(a, &starts, &mut buf, 600_000, Origin::Foreground)
                .unwrap()
                .0,
            0
        );
    }

    #[test]
    fn transformed_files_need_every_block_past_the_prefix() {
        use tenfold_store::unreal::synth::texture_package;
        use tenfold_store::unreal::texture::Bcn;
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        // Larger than HEAD_BYTES, so finding the prefix does not cache every block.
        let pkg = texture_package(Bcn::Bc1, 1024, 1024, 5, 3);
        assert!(pkg.len() as u64 > 2 * HEAD_BYTES);
        fs::write(src.join("T.uasset"), &pkg).unwrap();
        let store = store_of(&src, &tmp.path().join("store"), true);
        let t = file(&store, "T.uasset");
        assert_ne!(store.index().files[t].transform, 0);
        let all = blocks_of(&store, t, 0, u64::MAX);
        assert!(all.len() > 2, "{} blocks", all.len());
        let blocks = Blocks::new(store, 64 << 20, 0, false);

        let prefix = blocks.untouched_prefix(t, Origin::Prewarm);
        assert!(prefix > 0 && prefix < pkg.len() as u64, "prefix {prefix}");
        let head = blocks_of(blocks.store(), t, 0, prefix);
        assert!(head.len() < all.len());

        let inside = blocks.resolve_hot(&[touch("t.UASSET", Some(0..prefix))], 2);
        assert_eq!(inside.blocks, head);
        assert_eq!(inside.whole_files, 0);
        let past = blocks.resolve_hot(&[touch("T.uasset", Some(prefix - 1..prefix + 1))], 2);
        assert_eq!(past.blocks, all);
        assert_eq!(past.whole_files, 1);

        // Whole-file decode: from the packs while blocks are missing, then from cache.
        let w = blocks.decode_whole(t).unwrap();
        assert_eq!(w, pkg);
        blocks.start_prewarm(past, u64::MAX);
        drain(&blocks);
        assert_eq!(blocks.decode_whole(t).unwrap(), pkg);
        let s = blocks.stats();
        assert_eq!((get(&s.whole_files), get(&s.whole_cached)), (2, 1));
    }
}
