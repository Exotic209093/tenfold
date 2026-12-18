//! Ingest: chunk, dedup, pack into blocks, compress, append to pack files.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use rayon::prelude::*;

use crate::codec::{self, BlockCodec, Codec};
use crate::dict::DictSet;
use crate::index::{BlockEntry, ChunkEntry, DictEntry, FileEntry, Index};
use crate::order::{resolve_touches, Touch};
use crate::progress::{is_cancelled, Cancelled, NoProgress, Reporter, Tracker};
use crate::read::MAX_BLOCK_ULEN;
use crate::unreal::transform::Choice;
use crate::{unreal, SourceFile, Store};

#[derive(Clone, Copy, Debug)]
pub struct WriteOptions {
    pub codec: Codec,
    /// Average content-defined chunk size in bytes (min = avg/4, max = avg*4).
    pub chunk_avg: u32,
    /// Target uncompressed size of a block. Bigger blocks compress better but make
    /// small random reads decode more.
    pub block_size: usize,
    /// Roll to a new pack file after this many bytes.
    pub pack_size: u64,
    /// Read and chunk files in batches of about this many bytes, in parallel.
    pub batch_bytes: u64,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            codec: Codec::Zstd(3),
            chunk_avg: 16 * 1024,
            block_size: 256 * 1024,
            pack_size: 1 << 30,
            batch_bytes: 256 << 20,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct IngestReport {
    pub files: u64,
    pub skipped: u64,
    pub logical_bytes: u64,
    /// Bytes left after dedup, before compression.
    pub unique_bytes: u64,
    /// Pack bytes plus index bytes.
    pub stored_bytes: u64,
    /// Pack bytes written by this run (all new pack files).
    pub pack_bytes: u64,
    /// Size of the index after this run.
    pub index_bytes: u64,
    pub blocks: u64,
    pub raw_blocks: u64,
    /// Hot pass (`add_hot_*`): trace lines that matched a file.
    pub hot_touches: u64,
    /// Hot pass: distinct trace paths that matched no file.
    pub hot_unmatched: u64,
    /// Hot pass: bytes it placed, after dedup, before compression.
    pub hot_bytes: u64,
    /// Hot pass: blocks it wrote. They are contiguous and come before all later data.
    pub hot_blocks: u64,
    /// Hot pass: compressed bytes of those blocks.
    pub hot_pack_bytes: u64,
}

/// One file read, hashed and cut into chunks, ready for the sequential dedup step.
pub(crate) struct Prepared {
    pub(crate) rel: String,
    /// Bytes to store: the file, or its transform when `transform != 0`.
    pub(crate) data: Vec<u8>,
    /// Hash and length of the original file.
    pub(crate) hash: [u8; 32],
    pub(crate) transform: u8,
    pub(crate) mtime: u64,
    pub(crate) chunks: Vec<(usize, usize, [u8; 32])>,
    /// An existing entry to keep as is (its chunks are already stored), with
    /// `mtime` replaced. `data` and `chunks` are then empty.
    pub(crate) reuse: Option<FileEntry>,
}

pub struct Writer {
    dir: PathBuf,
    opts: WriteOptions,
    index: Index,
    known: HashMap<[u8; 32], u32>,
    cur_block: Vec<u8>,
    /// Id the current open block will get when it is sealed.
    open_block: u32,
    /// Blocks waiting for compression: (id, bytes, dictionary offered, 0 for none).
    sealed: Vec<(u32, Vec<u8>, u16)>,
    pack: Option<BufWriter<File>>,
    pack_len: u64,
    pack_bytes: u64,
    report: IngestReport,
    unreal: Choice,
    dicts: DictSet,
    /// Bytes each dictionary id (0 = none) contributes to the open block.
    votes: Vec<(u16, u64)>,
    /// Codec and block size of the hot pass, when they differ from `opts`.
    hot_tier: Option<(Codec, usize)>,
    /// Progress and cancellation (see [`Writer::with_progress`]).
    progress: Option<Arc<dyn Reporter>>,
    /// An add failed or was cancelled: the index would be incomplete, so `finish`
    /// refuses. `Some(true)` when it was a cancellation.
    poisoned: Option<bool>,
    /// Write the index in slim form (see [`Writer::with_slim_index`]).
    slim_index: bool,
}

impl Writer {
    /// Opt in to format-aware transforms for Unreal packages (`.uasset`, `.umap`): BCn
    /// texture mips are stored as byte planes. Restores are bit-exact either way.
    /// Same as [`Writer::with_unreal`] with [`Choice::Planes`] or [`Choice::Off`].
    pub fn with_unreal_transform(self, on: bool) -> Self {
        self.with_unreal(if on { Choice::Planes } else { Choice::Off })
    }

    /// Choose the transform for Unreal packages: byte planes, or the BCn context model
    /// (much smaller texture mips, much slower to undo; for cold and share-only stores).
    pub fn with_unreal(mut self, choice: Choice) -> Self {
        self.unreal = choice;
        self
    }

    /// Offer shared dictionaries (see [`crate::dict`]) to the tfz codec. Each block gets
    /// the dictionary of the extension that supplies most of its bytes, and keeps it only
    /// if that makes the block smaller. Other codecs ignore dictionaries. Only the
    /// dictionaries some block actually kept are written to the store.
    pub fn with_dicts(mut self, dicts: DictSet) -> Self {
        self.dicts = dicts;
        self
    }

    /// Store the hot pass (`add_hot_files`, `add_hot_from_store`) with its own codec and
    /// block size. The hot set is a small share of a store but it is what a load waits
    /// on, so a fast codec and small blocks there cost little space and cut decode time
    /// and the bytes decoded per small read. Every block records its codec, so the
    /// format does not change. Without this the hot pass uses the writer's options.
    pub fn with_hot_tier(mut self, codec: Codec, block_size: usize) -> Result<Self> {
        check_options(&WriteOptions {
            codec,
            block_size,
            ..self.opts
        })?;
        self.hot_tier = Some((codec, block_size));
        Ok(self)
    }

    /// Write the index in slim form (format 5, see [`Index::make_slim`]): much smaller
    /// and without chunk hashes, for a store that will only be read or shared. Such a
    /// store cannot be updated (`update` refuses it); repack it to get the hashes back.
    pub fn with_slim_index(mut self, on: bool) -> Self {
        self.slim_index = on;
        self
    }

    /// Create a new store in `dir`, which must be missing or empty.
    pub fn create(dir: &Path, opts: WriteOptions) -> Result<Self> {
        if dir.exists() {
            ensure!(
                fs::read_dir(dir)?.next().is_none(),
                "store directory {} is not empty",
                dir.display()
            );
        }
        check_options(&opts)?;
        fs::create_dir_all(dir.join("packs"))?;
        Ok(Self::with_index(dir, opts, Index::default()))
    }

    /// Continue an existing store: new chunks go into new blocks in new pack files, and
    /// chunks already in `index` are reused. Returns the writer, whose index has no
    /// files, and the files `index` held; the caller adds back the ones to keep with
    /// `keep_file` or re-adds them. Existing packs are never touched.
    pub(crate) fn open_append(
        dir: &Path,
        opts: WriteOptions,
        mut index: Index,
    ) -> Result<(Self, Vec<FileEntry>)> {
        check_options(&opts)?;
        index.require_chunk_hashes("update")?;
        ensure!(
            index.dicts.is_empty(),
            "update does not support stores with dictionaries yet"
        );
        let files = std::mem::take(&mut index.files);
        Ok((Self::with_index(dir, opts, index), files))
    }

    fn with_index(dir: &Path, opts: WriteOptions, index: Index) -> Self {
        let known = index
            .chunk_hashes
            .iter()
            .enumerate()
            .map(|(id, &hash)| (hash, id as u32))
            .collect();
        Self {
            dir: dir.to_path_buf(),
            opts,
            open_block: index.blocks.len() as u32,
            index,
            known,
            cur_block: Vec::with_capacity(opts.block_size),
            sealed: Vec::new(),
            pack: None,
            pack_len: 0,
            pack_bytes: 0,
            report: IngestReport::default(),
            unreal: Choice::Off,
            dicts: DictSet::new(),
            votes: Vec::new(),
            hot_tier: None,
            progress: None,
            poisoned: None,
            slim_index: false,
        }
    }

    /// Report progress to `reporter` and stop when it asks to. Each add reports its own
    /// phase ("hot", "ingest" or "copy") with that call's files and bytes; bytes count
    /// when a file has been read and chunked. A cancelled add returns
    /// [`crate::Cancelled`] after the files being read when it was noticed (at most one
    /// per worker thread; with the hot pass, at most one fetch window). The writer is then
    /// poisoned: [`Writer::finish`] returns `Cancelled` too and writes no index, so the
    /// directory never opens as a store. Delete it before ingesting into it again.
    pub fn with_progress(mut self, reporter: Arc<dyn Reporter>) -> Self {
        self.progress = Some(reporter);
        self
    }

    fn reporter(&self) -> Arc<dyn Reporter> {
        self.progress
            .clone()
            .unwrap_or_else(|| Arc::new(NoProgress))
    }

    /// Remember that an add failed, so `finish` refuses to commit a partial index.
    fn poison_on_err<T>(&mut self, r: Result<T>) -> Result<T> {
        if let Err(e) = &r {
            let cancelled = is_cancelled(e) || self.poisoned == Some(true);
            self.poisoned = Some(cancelled);
        }
        r
    }

    /// Add back an unchanged file of the store this writer continues.
    pub(crate) fn keep_file(&mut self, entry: FileEntry) {
        self.index.files.push(entry);
    }

    pub(crate) fn index(&self) -> &Index {
        &self.index
    }

    pub(crate) fn files_mut(&mut self) -> &mut Vec<FileEntry> {
        &mut self.index.files
    }

    pub(crate) fn unreal(&self) -> Choice {
        self.unreal
    }

    pub(crate) fn bounds(&self) -> (u32, u32, u32) {
        self.chunk_bounds()
    }

    /// Add files (paths relative to `root`) in the given order. Unreadable files are
    /// skipped and counted.
    pub fn add_files(&mut self, root: &Path, files: &[SourceFile]) -> Result<()> {
        let bounds = self.chunk_bounds();
        let sizes: Vec<u64> = files.iter().map(|f| f.size).collect();
        let unreal = self.unreal;
        self.add_batched("ingest", &sizes, |k| {
            Ok(prepare(root, &files[k], bounds, unreal))
        })
    }

    /// Add files of another store (by index into its file list) in the given order,
    /// without needing the original files. Every file is checked against the BLAKE3
    /// hash recorded in the source store; a mismatch aborts with an error.
    pub fn add_from_store(&mut self, src: &Store, files: &[usize]) -> Result<()> {
        let bounds = self.chunk_bounds();
        let unreal = self.unreal;
        let entries = &src.index().files;
        let sizes: Vec<u64> = files.iter().map(|&f| entries[f].size).collect();
        self.add_batched("copy", &sizes, |k| {
            prepare_from_store(src, files[k], bounds, unreal).map(Some)
        })
    }

    /// Run the hot pass with the hot tier's codec and block size, if one is set (see
    /// [`Writer::with_hot_tier`]). Blocks before and after it keep the normal options.
    fn hot_pass(&mut self, src: &dyn HotSource, touches: &[Touch]) -> Result<()> {
        // Data added before the hot pass is sealed and compressed with the normal options.
        if !self.cur_block.is_empty() {
            self.seal_block();
        }
        self.flush_sealed()?;
        let normal = self.opts;
        if let Some((codec, block_size)) = self.hot_tier {
            self.opts.codec = codec;
            self.opts.block_size = block_size;
        }
        // `add_hot` seals and compresses its last block before it returns.
        let done = self.add_hot(src, touches);
        self.opts = normal;
        self.poison_on_err(done)
    }

    /// Hot pass over files under `root`: store the chunks a trace read, in trace order,
    /// before anything else. Call it before [`Writer::add_files`] with the same files;
    /// see [`Writer::add_hot`] for what it does and guarantees.
    pub fn add_hot_files(
        &mut self,
        root: &Path,
        files: &[SourceFile],
        touches: &[Touch],
    ) -> Result<()> {
        let src = DiskSource {
            root,
            files,
            bounds: self.chunk_bounds(),
            unreal: self.unreal,
        };
        self.hot_pass(&src, touches)
    }

    /// Hot pass over the files of another store, as [`Writer::add_hot_files`]. Call it
    /// before [`Writer::add_from_store`].
    pub fn add_hot_from_store(&mut self, src: &Store, touches: &[Touch]) -> Result<()> {
        let src = StoreSource {
            store: src,
            bounds: self.chunk_bounds(),
            unreal: self.unreal,
            files: None,
        };
        self.hot_pass(&src, touches)
    }

    /// [`Writer::add_hot_from_store`] seeing only `files` of `src` (indexes into its
    /// file list): trace lines naming any other file match nothing, so no data of a
    /// file left out is stored. Call it before [`Writer::add_from_store`] with the same
    /// list.
    pub fn add_hot_from_store_files(
        &mut self,
        src: &Store,
        files: &[usize],
        touches: &[Touch],
    ) -> Result<()> {
        let n = src.index().files.len();
        ensure!(files.iter().all(|&f| f < n), "file index out of range");
        let src = StoreSource {
            store: src,
            bounds: self.chunk_bounds(),
            unreal: self.unreal,
            files: Some(files),
        };
        self.hot_pass(&src, touches)
    }

    /// Hot pass: store the chunks each trace line reads, in trace order, so the data a
    /// load needs is one contiguous run of blocks at the start of the store.
    ///
    /// For each touch (path matched like [`crate::order::apply_order`]; distinct
    /// unmatched paths are counted in the report), the chunks of the file that overlap
    /// the range (all chunks for a whole-file touch; a range past the end is clamped)
    /// are appended unless already stored. No file entries are created: the normal
    /// pass that follows finds these chunks in `known` and only records them. With the
    /// Unreal transform, a range of a transformed file is widened by
    /// [`unreal::transform::read_extent`] to every texture-mip region it overlaps,
    /// because the mount undoes the transform one whole region at a time (offsets
    /// outside regions map 1:1); the mount's hot list uses the same function. If the
    /// region table of such a file cannot be built, a ranged touch makes the whole file
    /// hot, as the mount then decodes it whole.
    ///
    /// Ordering guarantee: hot chunks are stored exactly in first-touch order across
    /// files (header of A, header of B, body of A), whatever `batch_bytes` is. The open
    /// block is sealed at the end, so hot blocks are a contiguous run starting at the
    /// first block this pass writes (block 0 for a new writer).
    ///
    /// Memory bound: (1) plan: traced files are read and chunked in parallel batches of
    /// about `batch_bytes` (as `add_batched`), keeping only their chunk lists (about 48
    /// bytes per chunk) and, for transformed files, their region tables (about 40
    /// bytes per texture mip), from which the ordered list of hot chunks is built. (2) fetch:
    /// that list is walked in windows of about `batch_bytes` of chunk data; each window
    /// reads only its chunks' byte ranges (adjacent chunks of a file in one read), or
    /// the whole file where the stored bytes are a transform of it (that file's size
    /// counts against the window). A file larger than `batch_bytes` is held alone, as in
    /// `add_batched`. Every fetched chunk is checked against its planned BLAKE3 hash, so
    /// a file changed between the two reads is an error, not a corrupt store.
    fn add_hot(&mut self, src: &dyn HotSource, touches: &[Touch]) -> Result<()> {
        let (touches, unmatched) = resolve_touches((0..src.count()).map(|f| src.path(f)), touches);
        self.report.hot_touches += touches.len() as u64;
        self.report.hot_unmatched += unmatched as u64;
        if !self.cur_block.is_empty() {
            self.seal_block();
        }
        self.flush_sealed()?;
        let first_block = self.open_block;
        let pack_before = self.pack_bytes;
        let unique_before = self.report.unique_bytes;

        // Traced files in first-touch order.
        let mut order = Vec::new();
        let mut traced = HashSet::new();
        for t in &touches {
            if traced.insert(t.file) {
                order.push(t.file);
            }
        }
        drop(traced);

        // Plan: chunk lists of the traced files, a batch at a time.
        let sizes: Vec<u64> = order.iter().map(|&f| src.size(f)).collect();
        let reporter = self.reporter();
        let tracker = Tracker::new(&*reporter, "hot", total(&sizes), sizes.len() as u64);
        let mut plans: HashMap<usize, HotPlan> = HashMap::new();
        for batch in batch_ranges(&sizes, self.opts.batch_bytes) {
            let prepared: Vec<Result<Option<Prepared>>> = order[batch.clone()]
                .par_iter()
                .map(|&f| {
                    tracker.check()?;
                    let p = src.prepare(f)?;
                    tracker.add(src.size(f), 1, Some(src.path(f)));
                    Ok(p)
                })
                .collect();
            for (&f, p) in order[batch].iter().zip(prepared) {
                // Unreadable now: the normal pass counts it as skipped.
                let Some(p) = p? else { continue };
                // The same table the mount builds from the stored bytes; without one,
                // every chunk of the file is hot.
                let regions = (p.transform != 0)
                    .then(|| unreal::transform::region_table_head(&p.data, p.data.len()).ok());
                plans.insert(
                    f,
                    HotPlan {
                        chunks: p
                            .chunks
                            .iter()
                            .map(|&(off, len, hash)| (off as u64, len as u32, hash))
                            .collect(),
                        full: p.transform != 0 || !src.ranged(f),
                        regions,
                    },
                );
            }
        }

        // The hot chunks, in first-touch order, each once.
        let mut emits: Vec<HotChunk> = Vec::new();
        let mut seen: HashSet<[u8; 32]> = HashSet::new();
        let mut done: HashSet<usize> = HashSet::new();
        for t in &touches {
            let Some(plan) = plans.get(&t.file) else {
                continue;
            };
            if done.contains(&t.file) {
                continue;
            }
            // A range of a transformed file also needs every region it overlaps whole.
            let range = match (&t.range, &plan.regions) {
                (Some(r), None) => Some(r.clone()),
                (Some(r), Some(Some(table))) => {
                    Some(unreal::transform::read_extent(table, r.clone()))
                }
                (None, _) | (Some(_), Some(None)) => None,
            };
            let picked = match &range {
                Some(r) => {
                    let lo = plan
                        .chunks
                        .partition_point(|c| c.0 + u64::from(c.1) <= r.start);
                    let hi = plan.chunks.partition_point(|c| c.0 < r.end).max(lo);
                    &plan.chunks[lo..hi]
                }
                None => {
                    done.insert(t.file);
                    &plan.chunks[..]
                }
            };
            for &(off, len, hash) in picked {
                if !self.known.contains_key(&hash) && seen.insert(hash) {
                    emits.push(HotChunk {
                        file: t.file,
                        off,
                        len,
                        hash,
                    });
                }
            }
        }
        drop(seen);
        let full: HashMap<usize, bool> = plans.iter().map(|(&f, p)| (f, p.full)).collect();
        drop(plans);

        // Fetch and store, a window at a time.
        let mut i = 0;
        while i < emits.len() {
            tracker.check()?;
            let mut j = i;
            let mut cost = 0u64;
            let mut whole_files = HashSet::new();
            while j < emits.len() {
                let e = &emits[j];
                let add = if !full[&e.file] {
                    u64::from(e.len)
                } else if whole_files.contains(&e.file) {
                    0
                } else {
                    src.size(e.file).max(u64::from(e.len))
                };
                if j > i && cost + add > self.opts.batch_bytes {
                    break;
                }
                if full[&e.file] {
                    whole_files.insert(e.file);
                }
                cost += add;
                j += 1;
            }
            let window = &emits[i..j];
            let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
            let mut group_of: HashMap<usize, usize> = HashMap::new();
            for (k, e) in window.iter().enumerate() {
                let g = *group_of.entry(e.file).or_insert_with(|| {
                    groups.push((e.file, Vec::new()));
                    groups.len() - 1
                });
                groups[g].1.push(k);
            }
            let fetched: Vec<Result<Fetched>> = groups
                .par_iter()
                .map(|(f, ks)| fetch_hot(src, *f, full[f], window, ks))
                .collect();
            let mut bytes: Vec<Vec<u8>> = vec![Vec::new(); window.len()];
            for r in fetched {
                for (k, b) in r? {
                    bytes[k] = b;
                }
            }
            for (e, b) in window.iter().zip(bytes) {
                ensure!(
                    b.len() == e.len as usize,
                    "hot chunk of {} not fetched",
                    src.path(e.file)
                );
                if !self.known.contains_key(&e.hash) {
                    let dict_id = self.dicts.id_for_path(src.path(e.file));
                    self.append_chunk(e.hash, &b, dict_id);
                }
            }
            self.flush_sealed()?;
            i = j;
        }
        if !self.cur_block.is_empty() {
            self.seal_block();
        }
        self.flush_sealed()?;
        tracker.report(None);
        self.report.hot_blocks += u64::from(self.open_block - first_block);
        self.report.hot_pack_bytes += self.pack_bytes - pack_before;
        self.report.hot_bytes += self.report.unique_bytes - unique_before;
        Ok(())
    }

    fn chunk_bounds(&self) -> (u32, u32, u32) {
        (
            (self.opts.chunk_avg / 4).max(64),
            self.opts.chunk_avg,
            self.opts.chunk_avg * 4,
        )
    }

    /// Prepare items `0..sizes.len()` in parallel batches of about `batch_bytes`, then
    /// add them in order. `None` from `prep` counts as skipped. Reports progress as
    /// `phase` and checks for cancellation before preparing each item.
    pub(crate) fn add_batched<F>(
        &mut self,
        phase: &'static str,
        sizes: &[u64],
        prep: F,
    ) -> Result<()>
    where
        F: Fn(usize) -> Result<Option<Prepared>> + Sync,
    {
        let done = self.add_batched_inner(phase, sizes, prep);
        self.poison_on_err(done)
    }

    fn add_batched_inner<F>(&mut self, phase: &'static str, sizes: &[u64], prep: F) -> Result<()>
    where
        F: Fn(usize) -> Result<Option<Prepared>> + Sync,
    {
        let reporter = self.reporter();
        let tracker = Tracker::new(&*reporter, phase, total(sizes), sizes.len() as u64);
        for batch in batch_ranges(sizes, self.opts.batch_bytes) {
            let prepared: Vec<Result<Option<Prepared>>> = batch
                .into_par_iter()
                .map(|k| {
                    tracker.check()?;
                    let p = prep(k)?;
                    tracker.add(sizes[k], 1, p.as_ref().map(|p| p.rel.as_str()));
                    Ok(p)
                })
                .collect();
            for p in prepared {
                match p? {
                    Some(p) => self.add_prepared(p),
                    None => self.report.skipped += 1,
                }
            }
            self.flush_sealed()?;
        }
        tracker.report(None);
        Ok(())
    }

    fn add_prepared(&mut self, p: Prepared) {
        if let Some(mut entry) = p.reuse {
            entry.mtime = p.mtime;
            self.report.files += 1;
            self.report.logical_bytes += entry.size;
            self.index.files.push(entry);
            return;
        }
        let mut ids = Vec::with_capacity(p.chunks.len());
        let dict_id = self.dicts.id_for_path(&p.rel);
        for (off, len, hash) in p.chunks {
            let id = match self.known.get(&hash) {
                Some(&id) => id,
                None => self.append_chunk(hash, &p.data[off..off + len], dict_id),
            };
            ids.push(id);
        }
        self.report.files += 1;
        self.report.logical_bytes += p.data.len() as u64;
        self.index.files.push(FileEntry {
            path: p.rel,
            size: p.data.len() as u64,
            hash: p.hash,
            transform: p.transform,
            mtime: p.mtime,
            chunks: ids,
        });
    }

    /// Store a chunk not yet in `known` in the open block. Returns its id.
    fn append_chunk(&mut self, hash: [u8; 32], bytes: &[u8], dict_id: u16) -> u32 {
        let len = bytes.len();
        if !self.cur_block.is_empty() && self.cur_block.len() + len > self.opts.block_size {
            self.seal_block();
        }
        let id = self.index.chunks.len() as u32;
        self.index.chunk_hashes.push(hash);
        self.index.chunks.push(ChunkEntry {
            block: self.open_block,
            offset: self.cur_block.len() as u32,
            len: len as u32,
        });
        self.cur_block.extend_from_slice(bytes);
        if !self.dicts.is_empty() {
            match self.votes.iter_mut().find(|v| v.0 == dict_id) {
                Some(v) => v.1 += len as u64,
                None => self.votes.push((dict_id, len as u64)),
            }
        }
        self.known.insert(hash, id);
        self.report.unique_bytes += len as u64;
        id
    }

    fn seal_block(&mut self) {
        let block = std::mem::replace(
            &mut self.cur_block,
            Vec::with_capacity(self.opts.block_size),
        );
        // The extension with the most bytes in the block picks the dictionary (ties go to
        // the lower id). Bytes of extensions without a dictionary (id 0) cannot win.
        let dict = self
            .votes
            .drain(..)
            .filter(|v| v.0 != 0)
            .max_by_key(|&(id, bytes)| (bytes, std::cmp::Reverse(id)))
            .map_or(0, |v| v.0);
        self.sealed.push((self.open_block, block, dict));
        self.open_block += 1;
    }

    /// Compress sealed blocks in parallel, then append them in id order.
    fn flush_sealed(&mut self) -> Result<()> {
        if self.sealed.is_empty() {
            return Ok(());
        }
        let codec = self.opts.codec;
        let sealed = std::mem::take(&mut self.sealed);
        let dicts = &self.dicts;
        let done: Vec<Result<CompressedBlock>> = sealed
            .into_par_iter()
            .map(|(id, raw, dict_id)| {
                let dict = dicts.get(dict_id).map(|d| &**d);
                let (tag, out, used) = codec::compress_with_dict(codec, &raw, dict)?;
                Ok((
                    id,
                    tag,
                    out,
                    raw.len() as u32,
                    if used { dict_id } else { 0 },
                ))
            })
            .collect();
        for r in done {
            let (id, tag, out, ulen, dict) = r?;
            self.write_block(id, tag, &out, ulen, dict)?;
        }
        Ok(())
    }

    fn write_block(
        &mut self,
        id: u32,
        tag: BlockCodec,
        bytes: &[u8],
        ulen: u32,
        dict: u16,
    ) -> Result<()> {
        ensure!(
            self.index.blocks.len() as u32 == id,
            "blocks written out of order"
        );
        if self.pack.is_none() || self.pack_len + bytes.len() as u64 > self.opts.pack_size {
            self.roll_pack()?;
        }
        let pack = self.pack.as_mut().expect("rolled above");
        pack.write_all(bytes)?;
        self.index.blocks.push(BlockEntry {
            pack: self.index.packs - 1,
            offset: self.pack_len,
            clen: bytes.len() as u32,
            ulen,
            codec: tag,
            dict,
        });
        self.pack_len += bytes.len() as u64;
        self.pack_bytes += bytes.len() as u64;
        self.report.blocks += 1;
        if tag == BlockCodec::Raw {
            self.report.raw_blocks += 1;
        }
        Ok(())
    }

    fn roll_pack(&mut self) -> Result<()> {
        if let Some(mut old) = self.pack.take() {
            old.flush()?;
            old.get_ref().sync_all()?;
        }
        let path = self.dir.join("packs").join(pack_name(self.index.packs));
        let file = File::create(&path).with_context(|| format!("create {}", path.display()))?;
        self.pack = Some(BufWriter::with_capacity(1 << 20, file));
        self.index.packs += 1;
        self.pack_len = 0;
        Ok(())
    }

    /// Flush everything, write the index atomically and return the report.
    pub fn finish(self) -> Result<IngestReport> {
        let dir = self.dir.clone();
        let report = self.commit()?;
        finish_commit(&dir)?;
        Ok(report)
    }

    /// Flush the new packs to disk, then replace the index atomically. When the store
    /// already had an index, the old one stays as `index.prev` until `finish_commit`
    /// (success) or `rollback_commit` (failure) is called.
    pub(crate) fn commit(mut self) -> Result<IngestReport> {
        match self.poisoned {
            Some(true) => return Err(Cancelled.into()),
            Some(false) => anyhow::bail!("an earlier add failed; not writing a partial index"),
            None => {}
        }
        if !self.cur_block.is_empty() {
            self.seal_block();
        }
        self.flush_sealed()?;
        if let Some(mut pack) = self.pack.take() {
            pack.flush()?;
            pack.get_ref().sync_all()?;
        }
        let dict_bytes = self.write_dicts()?;
        if self.slim_index {
            self.index.make_slim();
        }
        let index_bytes = commit_index(&self.dir, &self.index)?;
        self.report.pack_bytes = self.pack_bytes;
        self.report.index_bytes = index_bytes;
        self.report.stored_bytes = self.pack_bytes + index_bytes + dict_bytes;
        Ok(self.report)
    }

    /// Write the dictionaries some block kept to `dicts/` and list them in the index,
    /// renumbering block references to the written set. Returns the bytes written.
    /// Nothing is created for a store without dictionaries.
    fn write_dicts(&mut self) -> Result<u64> {
        let mut used = vec![false; self.dicts.len() + 1];
        for b in &self.index.blocks {
            used[usize::from(b.dict)] = true;
        }
        let mut remap = vec![0u16; self.dicts.len() + 1];
        let mut bytes = 0u64;
        for id in 1..=self.dicts.len() {
            if !used[id] {
                continue;
            }
            let dict = self.dicts.get(id as u16).expect("id within the set");
            let dir = self.dir.join("dicts");
            fs::create_dir_all(&dir)?;
            let path = dir.join(dict_name(self.index.dicts.len() as u32));
            let mut f =
                File::create(&path).with_context(|| format!("create {}", path.display()))?;
            f.write_all(dict.as_bytes())?;
            f.sync_all()?;
            self.index.dicts.push(DictEntry {
                ext: self.dicts.ext(id as u16).to_string(),
                len: dict.len() as u32,
                hash: dict.hash(),
            });
            remap[id] = self.index.dicts.len() as u16;
            bytes += dict.len() as u64;
        }
        for b in &mut self.index.blocks {
            b.dict = remap[usize::from(b.dict)];
        }
        Ok(bytes)
    }
}

fn check_options(opts: &WriteOptions) -> Result<()> {
    ensure!(opts.chunk_avg >= 256, "chunk size too small");
    ensure!(opts.block_size >= 4096, "block size too small");
    // `Store::open` rejects blocks over MAX_BLOCK_ULEN, so never write one. A chunk is
    // at most 4x the average, and a lone chunk can exceed `block_size`.
    let limit = MAX_BLOCK_ULEN as usize;
    ensure!(opts.block_size <= limit, "block size over 16 MiB");
    ensure!(
        opts.chunk_avg as usize <= limit / 4,
        "chunk size over 4 MiB"
    );
    Ok(())
}

/// Replace `dir/index.bin` with `index`, crash-safe: the new index is written and
/// fsynced as `index.tmp`, the current one is copied to `index.prev`, then `index.tmp`
/// is renamed over `index.bin` (atomic). Any pack the new index names must already be
/// durable. Returns the new index size.
pub(crate) fn commit_index(dir: &Path, index: &Index) -> Result<u64> {
    let tmp = dir.join("index.tmp");
    let bin = dir.join("index.bin");
    let mut w = BufWriter::new(File::create(&tmp)?);
    index.encode(&mut w)?;
    w.flush()?;
    w.get_ref().sync_all()?;
    let bytes = w.get_ref().metadata()?.len();
    drop(w);
    if bin.exists() {
        let prev = dir.join("index.prev");
        fs::copy(&bin, &prev).context("keep index.prev")?;
        // Windows needs write access for FlushFileBuffers.
        File::options()
            .write(true)
            .open(&prev)
            .and_then(|f| f.sync_all())
            .context("sync index.prev")?;
    }
    rename_retrying(&tmp, &bin).context("replace index.bin")?;
    Ok(bytes)
}

/// `fs::rename`, retried briefly on "access denied": on Windows a virus scanner or
/// indexer that has the target open can make an atomic replace fail for a moment.
pub(crate) fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 40 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// The update succeeded: drop `index.prev`.
pub(crate) fn finish_commit(dir: &Path) -> Result<()> {
    match fs::remove_file(dir.join("index.prev")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// The update failed after the index was replaced: put the old index back.
pub(crate) fn rollback_commit(dir: &Path) -> Result<()> {
    fs::rename(dir.join("index.prev"), dir.join("index.bin")).context("restore index.prev")
}

/// (block id, codec, encoded bytes, uncompressed length, dictionary kept or 0).
type CompressedBlock = (u32, BlockCodec, Vec<u8>, u32, u16);

pub(crate) fn pack_name(id: u32) -> String {
    format!("{id:05}.pack")
}

pub(crate) fn dict_name(id: u32) -> String {
    format!("{id:05}.dict")
}

/// Sum of `sizes`, saturating.
fn total(sizes: &[u64]) -> u64 {
    sizes.iter().fold(0u64, |a, &b| a.saturating_add(b))
}

/// Split items with these sizes into consecutive batches of about `limit` bytes (at
/// least one item each).
fn batch_ranges(sizes: &[u64], limit: u64) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < sizes.len() {
        let mut j = i;
        let mut bytes = 0u64;
        while j < sizes.len() && (j == i || bytes.saturating_add(sizes[j]) <= limit) {
            bytes = bytes.saturating_add(sizes[j]);
            j += 1;
        }
        out.push(i..j);
        i = j;
    }
    out
}

/// Bytes of hot chunks, by position in the fetch window.
type Fetched = Vec<(usize, Vec<u8>)>;

/// What the hot pass keeps of a traced file between planning and fetching.
struct HotPlan {
    /// (offset, length, hash) of every chunk of the stored bytes, by offset.
    chunks: Vec<(u64, u32, [u8; 32])>,
    /// The stored bytes must be rebuilt from the whole file (transform, or a source
    /// that cannot read ranges of it).
    full: bool,
    /// Transformed file: its region table, or `Some(None)` when it cannot be built (a
    /// ranged touch then makes every chunk hot). `None` for an untransformed file.
    regions: Option<Option<Vec<unreal::transform::Region>>>,
}

/// One chunk the hot pass stores: where it is in the stored bytes of `file`.
struct HotChunk {
    file: usize,
    off: u64,
    len: u32,
    hash: [u8; 32],
}

/// Where the hot pass reads files from.
trait HotSource: Sync {
    fn count(&self) -> usize;
    fn path(&self, f: usize) -> &str;
    fn size(&self, f: usize) -> u64;
    /// Read, hash and chunk a whole file, as the normal pass does. `None` = unreadable.
    fn prepare(&self, f: usize) -> Result<Option<Prepared>>;
    /// Whether [`HotSource::read_spans`] can read the original bytes of `f`.
    fn ranged(&self, f: usize) -> bool;
    /// The original bytes of each (offset, length) span of `f`.
    fn read_spans(&self, f: usize, spans: &[(u64, usize)]) -> Result<Vec<Vec<u8>>>;
}

struct DiskSource<'a> {
    root: &'a Path,
    files: &'a [SourceFile],
    bounds: (u32, u32, u32),
    unreal: Choice,
}

impl HotSource for DiskSource<'_> {
    fn count(&self) -> usize {
        self.files.len()
    }
    fn path(&self, f: usize) -> &str {
        &self.files[f].rel
    }
    fn size(&self, f: usize) -> u64 {
        self.files[f].size
    }
    fn prepare(&self, f: usize) -> Result<Option<Prepared>> {
        Ok(prepare(self.root, &self.files[f], self.bounds, self.unreal))
    }
    fn ranged(&self, _: usize) -> bool {
        true
    }
    fn read_spans(&self, f: usize, spans: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        let rel = &self.files[f].rel;
        let mut file = File::open(self.root.join(rel))
            .with_context(|| format!("{rel} became unreadable during ingest"))?;
        spans
            .iter()
            .map(|&(off, len)| {
                let mut buf = vec![0u8; len];
                file.seek(SeekFrom::Start(off))?;
                file.read_exact(&mut buf)
                    .with_context(|| format!("{rel} changed during ingest"))?;
                Ok(buf)
            })
            .collect()
    }
}

struct StoreSource<'a> {
    store: &'a Store,
    bounds: (u32, u32, u32),
    unreal: Choice,
    /// Only these files of `store` (by index), in this order; `None` = all.
    files: Option<&'a [usize]>,
}

impl StoreSource<'_> {
    /// Index into the store's file list of source file `f`.
    fn id(&self, f: usize) -> usize {
        self.files.map_or(f, |files| files[f])
    }
}

impl HotSource for StoreSource<'_> {
    fn count(&self) -> usize {
        self.files
            .map_or(self.store.index().files.len(), <[usize]>::len)
    }
    fn path(&self, f: usize) -> &str {
        &self.store.index().files[self.id(f)].path
    }
    fn size(&self, f: usize) -> u64 {
        self.store.index().files[self.id(f)].size
    }
    fn prepare(&self, f: usize) -> Result<Option<Prepared>> {
        prepare_from_store(self.store, self.id(f), self.bounds, self.unreal).map(Some)
    }
    fn ranged(&self, f: usize) -> bool {
        // Stored bytes equal the original only without a transform.
        self.store.index().files[self.id(f)].transform == 0
    }
    fn read_spans(&self, f: usize, spans: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
        let idx = self.store.index();
        let entry = &idx.files[self.id(f)];
        let mut starts = Vec::with_capacity(entry.chunks.len() + 1);
        let mut at = 0u64;
        starts.push(0);
        for &c in &entry.chunks {
            let c = idx
                .chunks
                .get(c as usize)
                .context("chunk id out of range")?;
            at += u64::from(c.len);
            starts.push(at);
        }
        ensure!(
            at == entry.size,
            "{}: chunks do not add up to its size",
            entry.path
        );
        let mut block = Vec::new();
        let mut cur = None;
        spans
            .iter()
            .map(|&(off, len)| {
                let end = off
                    .checked_add(len as u64)
                    .filter(|&e| e <= entry.size)
                    .with_context(|| format!("{}: span past its end", entry.path))?;
                let mut buf = Vec::with_capacity(len);
                let mut i = starts.partition_point(|&s| s <= off) - 1;
                let mut pos = off;
                while pos < end {
                    let c = &idx.chunks[entry.chunks[i] as usize];
                    if cur != Some(c.block) {
                        self.store.decode_block(c.block, &mut block)?;
                        cur = Some(c.block);
                    }
                    let n = (end.min(starts[i + 1]) - pos) as usize;
                    let from = c.offset as usize + (pos - starts[i]) as usize;
                    let part = block
                        .get(from..from + n)
                        .context("chunk outside its block")?;
                    buf.extend_from_slice(part);
                    pos += n as u64;
                    i += 1;
                }
                Ok(buf)
            })
            .collect()
    }
}

/// Bytes of the hot chunks `ks` (positions in `window`) of file `f`, each checked
/// against its planned hash. `full`: rebuild the stored bytes from the whole file.
fn fetch_hot(
    src: &dyn HotSource,
    f: usize,
    full: bool,
    window: &[HotChunk],
    ks: &[usize],
) -> Result<Fetched> {
    let changed = || format!("{} changed during ingest", src.path(f));
    let mut out = Vec::with_capacity(ks.len());
    if full {
        let p = src.prepare(f)?.with_context(changed)?;
        for &k in ks {
            let e = &window[k];
            let part = usize::try_from(e.off)
                .ok()
                .and_then(|off| p.data.get(off..off + e.len as usize))
                .with_context(changed)?;
            out.push((k, part.to_vec()));
        }
    } else {
        let mut sorted = ks.to_vec();
        sorted.sort_by_key(|&k| window[k].off);
        // Runs of adjacent chunks, read with one request each.
        let mut runs: Vec<(u64, usize)> = Vec::new();
        let mut members: Vec<Vec<usize>> = Vec::new();
        for k in sorted {
            let e = &window[k];
            match runs.last_mut() {
                Some(r) if r.0 + r.1 as u64 == e.off => {
                    r.1 += e.len as usize;
                    members.last_mut().expect("one per run").push(k);
                }
                _ => {
                    runs.push((e.off, e.len as usize));
                    members.push(vec![k]);
                }
            }
        }
        for (data, ks) in src.read_spans(f, &runs)?.into_iter().zip(members) {
            let mut at = 0;
            for k in ks {
                let len = window[k].len as usize;
                let part = data.get(at..at + len).with_context(changed)?;
                out.push((k, part.to_vec()));
                at += len;
            }
        }
    }
    for (k, b) in &out {
        ensure!(*blake3::hash(b).as_bytes() == window[*k].hash, changed());
    }
    Ok(out)
}

/// Read file `f` of `src`, check it against its recorded hash and chunk it.
fn prepare_from_store(
    src: &Store,
    f: usize,
    bounds: (u32, u32, u32),
    unreal: Choice,
) -> Result<Prepared> {
    let entry = &src.index().files[f];
    let mut data = Vec::new();
    src.read_file_into(f, &mut data)
        .with_context(|| format!("read {} from source store", entry.path))?;
    let p = prepare_data(entry.path.clone(), data, entry.mtime, bounds, unreal);
    ensure!(
        p.hash == entry.hash,
        "{} does not match its hash in the source store",
        entry.path
    );
    Ok(p)
}

fn prepare(
    root: &Path,
    f: &SourceFile,
    bounds: (u32, u32, u32),
    unreal: Choice,
) -> Option<Prepared> {
    let data = fs::read(root.join(&f.rel)).ok()?;
    Some(prepare_data(f.rel.clone(), data, f.mtime, bounds, unreal))
}

/// Hash `data` (the original bytes), optionally apply the Unreal transform, and cut it
/// into content-defined chunks. `bounds` is (min, avg, max).
pub(crate) fn prepare_data(
    rel: String,
    data: Vec<u8>,
    mtime: u64,
    bounds: (u32, u32, u32),
    unreal: Choice,
) -> Prepared {
    let hash = *blake3::hash(&data).as_bytes();
    cut(rel, data, hash, mtime, bounds, unreal)
}

/// Like `prepare_data` for a file whose BLAKE3 `hash` is already known.
pub(crate) fn cut(
    rel: String,
    mut data: Vec<u8>,
    hash: [u8; 32],
    mtime: u64,
    (min, avg, max): (u32, u32, u32),
    unreal: Choice,
) -> Prepared {
    let transform = if unreal::transform::eligible_path(&rel) {
        unreal::transform::apply_choice(&mut data, unreal)
    } else {
        0
    };
    let chunks = if data.is_empty() {
        Vec::new()
    } else {
        fastcdc::v2020::FastCDC::new(&data, min, avg, max)
            .map(|c| {
                let h = blake3::hash(&data[c.offset..c.offset + c.length]);
                (c.offset, c.length, *h.as_bytes())
            })
            .collect()
    };
    Prepared {
        rel,
        data,
        hash,
        transform,
        mtime,
        chunks,
        reuse: None,
    }
}
