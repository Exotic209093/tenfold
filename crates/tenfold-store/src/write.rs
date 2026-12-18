//! Ingest: chunk, dedup, pack into blocks, compress, append to pack files.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use rayon::prelude::*;

use crate::codec::{self, BlockCodec, Codec};
use crate::dict::DictSet;
use crate::index::{BlockEntry, ChunkEntry, DictEntry, FileEntry, Index};
use crate::read::MAX_BLOCK_ULEN;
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
    unreal: bool,
    dicts: DictSet,
    /// Bytes each dictionary id (0 = none) contributes to the open block.
    votes: Vec<(u16, u64)>,
}

impl Writer {
    /// Opt in to format-aware transforms for Unreal packages (`.uasset`, `.umap`): BCn
    /// texture mips are stored as byte planes. Restores are bit-exact either way.
    pub fn with_unreal_transform(mut self, on: bool) -> Self {
        self.unreal = on;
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
        ensure!(
            index.dicts.is_empty(),
            "update does not support stores with dictionaries yet"
        );
        let files = std::mem::take(&mut index.files);
        Ok((Self::with_index(dir, opts, index), files))
    }

    fn with_index(dir: &Path, opts: WriteOptions, index: Index) -> Self {
        let known = index
            .chunks
            .iter()
            .enumerate()
            .map(|(id, c)| (c.hash, id as u32))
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
            unreal: false,
            dicts: DictSet::new(),
            votes: Vec::new(),
        }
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

    pub(crate) fn unreal(&self) -> bool {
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
        self.add_batched(&sizes, |k| Ok(prepare(root, &files[k], bounds, unreal)))
    }

    /// Add files of another store (by index into its file list) in the given order,
    /// without needing the original files. Every file is checked against the BLAKE3
    /// hash recorded in the source store; a mismatch aborts with an error.
    pub fn add_from_store(&mut self, src: &Store, files: &[usize]) -> Result<()> {
        let bounds = self.chunk_bounds();
        let unreal = self.unreal;
        let entries = &src.index().files;
        let sizes: Vec<u64> = files.iter().map(|&f| entries[f].size).collect();
        self.add_batched(&sizes, |k| {
            let entry = &entries[files[k]];
            let mut data = Vec::new();
            src.read_file_into(files[k], &mut data)
                .with_context(|| format!("read {} from source store", entry.path))?;
            let p = prepare_data(entry.path.clone(), data, entry.mtime, bounds, unreal);
            ensure!(
                p.hash == entry.hash,
                "{} does not match its hash in the source store",
                entry.path
            );
            Ok(Some(p))
        })
    }

    fn chunk_bounds(&self) -> (u32, u32, u32) {
        (
            (self.opts.chunk_avg / 4).max(64),
            self.opts.chunk_avg,
            self.opts.chunk_avg * 4,
        )
    }

    /// Prepare items `0..sizes.len()` in parallel batches of about `batch_bytes`, then
    /// add them in order. `None` from `prep` counts as skipped.
    pub(crate) fn add_batched<F>(&mut self, sizes: &[u64], prep: F) -> Result<()>
    where
        F: Fn(usize) -> Result<Option<Prepared>> + Sync,
    {
        let mut i = 0;
        while i < sizes.len() {
            let mut j = i;
            let mut bytes = 0u64;
            while j < sizes.len() && (j == i || bytes + sizes[j] <= self.opts.batch_bytes) {
                bytes += sizes[j];
                j += 1;
            }
            let prepared: Vec<Result<Option<Prepared>>> =
                (i..j).into_par_iter().map(&prep).collect();
            for p in prepared {
                match p? {
                    Some(p) => self.add_prepared(p),
                    None => self.report.skipped += 1,
                }
            }
            self.flush_sealed()?;
            i = j;
        }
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
                None => {
                    if !self.cur_block.is_empty()
                        && self.cur_block.len() + len > self.opts.block_size
                    {
                        self.seal_block();
                    }
                    let id = self.index.chunks.len() as u32;
                    self.index.chunks.push(ChunkEntry {
                        hash,
                        block: self.open_block,
                        offset: self.cur_block.len() as u32,
                        len: len as u32,
                    });
                    self.cur_block.extend_from_slice(&p.data[off..off + len]);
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
        if !self.cur_block.is_empty() {
            self.seal_block();
        }
        self.flush_sealed()?;
        if let Some(mut pack) = self.pack.take() {
            pack.flush()?;
            pack.get_ref().sync_all()?;
        }
        let dict_bytes = self.write_dicts()?;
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
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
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

fn prepare(root: &Path, f: &SourceFile, bounds: (u32, u32, u32), unreal: bool) -> Option<Prepared> {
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
    unreal: bool,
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
    unreal: bool,
) -> Prepared {
    let mut transform = 0;
    if unreal && unreal::transform::eligible_path(&rel) && unreal::transform::apply(&mut data) {
        transform = unreal::transform::ID;
    }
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
