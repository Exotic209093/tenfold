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
    pub blocks: u64,
    pub raw_blocks: u64,
}

/// One file read, hashed and cut into chunks, ready for the sequential dedup step.
struct Prepared {
    rel: String,
    /// Bytes to store: the file, or its transform when `transform != 0`.
    data: Vec<u8>,
    /// Hash and length of the original file.
    hash: [u8; 32],
    transform: u8,
    chunks: Vec<(usize, usize, [u8; 32])>,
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
        fs::create_dir_all(dir.join("packs"))?;
        Ok(Self {
            dir: dir.to_path_buf(),
            opts,
            index: Index::default(),
            known: HashMap::new(),
            cur_block: Vec::with_capacity(opts.block_size),
            open_block: 0,
            sealed: Vec::new(),
            pack: None,
            pack_len: 0,
            pack_bytes: 0,
            report: IngestReport::default(),
            unreal: false,
            dicts: DictSet::new(),
            votes: Vec::new(),
        })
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
            let p = prepare_data(entry.path.clone(), data, bounds, unreal);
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
    fn add_batched<F>(&mut self, sizes: &[u64], prep: F) -> Result<()>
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
    pub fn finish(mut self) -> Result<IngestReport> {
        if !self.cur_block.is_empty() {
            self.seal_block();
        }
        self.flush_sealed()?;
        if let Some(mut pack) = self.pack.take() {
            pack.flush()?;
            pack.get_ref().sync_all()?;
        }
        let dict_bytes = self.write_dicts()?;
        let tmp = self.dir.join("index.tmp");
        let mut w = BufWriter::new(File::create(&tmp)?);
        self.index.encode(&mut w)?;
        w.flush()?;
        w.get_ref().sync_all()?;
        drop(w);
        fs::rename(&tmp, self.dir.join("index.bin"))?;
        let index_bytes = fs::metadata(self.dir.join("index.bin"))?.len();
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
    Some(prepare_data(f.rel.clone(), data, bounds, unreal))
}

/// Hash `data` (the original bytes), optionally apply the Unreal transform, and cut it
/// into content-defined chunks. `bounds` is (min, avg, max).
fn prepare_data(
    rel: String,
    mut data: Vec<u8>,
    (min, avg, max): (u32, u32, u32),
    unreal: bool,
) -> Prepared {
    let hash = *blake3::hash(&data).as_bytes();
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
        chunks,
    }
}
