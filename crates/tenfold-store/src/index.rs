//! The store index: blocks, chunks and files, persisted as one binary file.
//!
//! Format (all integers little-endian):
//! magic[8] packs:u32
//! blocks:u64 then per block  pack:u32 offset:u64 clen:u32 ulen:u32 codec:u8 [dict:u16]
//! chunks:u64 then per chunk  hash[32] block:u32 offset:u32 len:u32
//! files:u64  then per file   path_len:u32 path[path_len] size:u64 hash[32] transform:u8 mtime:u64 n:u32 chunk_id:u32 * n
//! [dicts:u64 then per dictionary len:u32 hash[32] ext_len:u8 ext[ext_len]]
//!
//! Versions:
//! - 1: no per-file `transform` and no `mtime`.
//! - 2: adds `transform`; no `mtime`.
//! - 3: adds `mtime` (current format for stores without dictionaries).
//! - 4: version 3 plus dictionaries: `dict:u16` after each block's `codec` (0 = none,
//!   n = dictionary n - 1) and the dictionary table after the files. Written only when a
//!   store has dictionaries (`dicts/NNNNN.dict`).
//! - 5: slim, for a store that is only read (see [`Index::make_slim`]). No chunk hashes
//!   and no mtimes; the rest is column-coded and compressed. Layout:
//!   `magic[8] body_len:u64 zstd_frame(body)`, where the body is a list of sections,
//!   each `len:varint bytes[len]`, in this order (varint = LEB128, zz = zigzag):
//!
//!   | section | per element |
//!   | --- | --- |
//!   | head | `packs blocks chunks files dicts`, then per dictionary `len hash[32] ext_len ext` |
//!   | block pack | zz(pack - previous pack) |
//!   | block offset | zz(offset - end of the previous block when in the same pack, else 0) |
//!   | block lengths | `clen ulen` |
//!   | block codec | `codec:u8 dict` |
//!   | chunk block | zz(block - previous chunk's block) |
//!   | chunk offset | zz(offset - end of the previous chunk when in the same block, else 0) |
//!   | chunk len | `len` |
//!   | file path | `shared prefix with the previous path, suffix_len, suffix` |
//!   | file meta | `size transform:u8 chunk_count` |
//!   | file hash | `hash[32]` |
//!   | file chunks | zz(chunk id - (previous chunk id + 1)), over all files in order |
//!
//!   A writer appends chunks block by block and a new file's chunks follow each other,
//!   so the deltas are almost all 0 and compress to almost nothing.
//!
//! Older versions read with `transform` 0 and/or `mtime` 0.

use std::io::{Read, Write};

use anyhow::{bail, ensure, Context, Result};

use crate::codec::BlockCodec;
use crate::dict::MAX_DICT_LEN;

/// Format of stores without dictionaries.
pub const MAGIC: &[u8; 8] = b"TFIDX\0\0\x03";
/// Format of stores with dictionaries.
pub const MAGIC_V4: &[u8; 8] = b"TFIDX\0\0\x04";
/// Slim format (no chunk hashes, no mtimes, compressed).
pub const MAGIC_SLIM: &[u8; 8] = b"TFIDX\0\0\x05";
const MAGIC_V2: &[u8; 8] = b"TFIDX\0\0\x02";
const MAGIC_V1: &[u8; 8] = b"TFIDX\0\0\x01";

/// zstd level of a slim index body. 10.35 million chunks encode in about 10 s.
const SLIM_LEVEL: i32 = 19;
/// A slim body may decode to at most this many bytes per compressed byte, plus
/// `SLIM_SLACK`: real bodies are mostly hashes and chunk lengths and stay far below,
/// and the cap keeps a tiny hostile file from claiming gigabytes.
const SLIM_MAX_RATIO: u64 = 64;
const SLIM_SLACK: u64 = 16 << 20;
/// Sections of a slim body.
const SLIM_SECTIONS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockEntry {
    pub pack: u32,
    pub offset: u64,
    pub clen: u32,
    pub ulen: u32,
    pub codec: BlockCodec,
    /// Dictionary the block was compressed with: 0 for none, else the 1-based position
    /// in `Index::dicts`. Only tfz blocks have one.
    pub dict: u16,
}

/// A shared dictionary stored in `dicts/NNNNN.dict`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictEntry {
    /// Extension (lowercase, no dot) the dictionary was trained for; informational.
    pub ext: String,
    pub len: u32,
    /// BLAKE3 of the dictionary file, checked when the store is opened.
    pub hash: [u8; 32],
}

/// Where a stored chunk lives. Its BLAKE3 is in `Index::chunk_hashes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkEntry {
    pub block: u32,
    pub offset: u32,
    pub len: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Relative path with `/` separators.
    pub path: String,
    pub size: u64,
    /// BLAKE3 of the whole file, used for verification.
    pub hash: [u8; 32],
    /// Reversible pre-transform applied before chunking (0 = none; see
    /// `unreal::transform::ID`). `hash` and `size` describe the original file.
    pub transform: u8,
    /// Modification time of the source file when it was stored, in nanoseconds since the
    /// Unix epoch. 0 means unknown: `update` then re-hashes the file.
    pub mtime: u64,
    pub chunks: Vec<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    pub packs: u32,
    pub blocks: Vec<BlockEntry>,
    pub chunks: Vec<ChunkEntry>,
    /// BLAKE3 of each chunk, by chunk id: what ingest dedup and `update` match new data
    /// against. One per chunk, or empty in a slim index.
    pub chunk_hashes: Vec<[u8; 32]>,
    pub files: Vec<FileEntry>,
    pub dicts: Vec<DictEntry>,
    /// Slim form (version 5): no chunk hashes and no mtimes. Reads, restores, verify,
    /// the mount, `stats` and `gc` work as before; operations that match new data
    /// against stored chunks (`update`, appending) refuse it.
    pub slim: bool,
}

impl Index {
    pub fn logical_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Drop what only writing needs: chunk hashes and mtimes. Encodes as version 5.
    pub fn make_slim(&mut self) {
        self.slim = true;
        self.chunk_hashes = Vec::new();
        for f in &mut self.files {
            f.mtime = 0;
        }
    }

    /// Fail with a clear message when this index is slim. `what` names the operation.
    pub fn require_chunk_hashes(&self, what: &str) -> Result<()> {
        ensure!(
            !self.slim,
            "{what} needs chunk hashes, which this store's slim index (format 5) leaves \
             out; `tenfold repack` the store into a new one without --slim-index first"
        );
        Ok(())
    }

    /// Write the index: version 5 when slim, else version 3, or 4 with dictionaries.
    /// Fails if a block names a dictionary the index does not list, a dictionary
    /// extension is over 255 bytes, or a full index lacks a hash per chunk (none of
    /// which could be read back).
    pub fn encode<W: Write>(&self, w: &mut W) -> Result<()> {
        for b in &self.blocks {
            ensure!(
                usize::from(b.dict) <= self.dicts.len(),
                "block names a missing dictionary"
            );
        }
        for d in &self.dicts {
            ensure!(d.ext.len() <= 255, "dictionary extension over 255 bytes");
        }
        if self.slim {
            return self.encode_slim(w);
        }
        ensure!(
            self.chunk_hashes.len() == self.chunks.len(),
            "index has {} chunk hashes for {} chunks",
            self.chunk_hashes.len(),
            self.chunks.len()
        );
        let with_dicts = !self.dicts.is_empty();
        w.write_all(if with_dicts { MAGIC_V4 } else { MAGIC })?;
        w.write_all(&self.packs.to_le_bytes())?;
        w.write_all(&(self.blocks.len() as u64).to_le_bytes())?;
        for b in &self.blocks {
            w.write_all(&b.pack.to_le_bytes())?;
            w.write_all(&b.offset.to_le_bytes())?;
            w.write_all(&b.clen.to_le_bytes())?;
            w.write_all(&b.ulen.to_le_bytes())?;
            w.write_all(&[b.codec as u8])?;
            if with_dicts {
                w.write_all(&b.dict.to_le_bytes())?;
            }
        }
        w.write_all(&(self.chunks.len() as u64).to_le_bytes())?;
        for (c, hash) in self.chunks.iter().zip(&self.chunk_hashes) {
            w.write_all(hash)?;
            w.write_all(&c.block.to_le_bytes())?;
            w.write_all(&c.offset.to_le_bytes())?;
            w.write_all(&c.len.to_le_bytes())?;
        }
        w.write_all(&(self.files.len() as u64).to_le_bytes())?;
        for f in &self.files {
            w.write_all(&(f.path.len() as u32).to_le_bytes())?;
            w.write_all(f.path.as_bytes())?;
            w.write_all(&f.size.to_le_bytes())?;
            w.write_all(&f.hash)?;
            w.write_all(&[f.transform])?;
            w.write_all(&f.mtime.to_le_bytes())?;
            w.write_all(&(f.chunks.len() as u32).to_le_bytes())?;
            for id in &f.chunks {
                w.write_all(&id.to_le_bytes())?;
            }
        }
        if with_dicts {
            w.write_all(&(self.dicts.len() as u64).to_le_bytes())?;
            for d in &self.dicts {
                w.write_all(&d.len.to_le_bytes())?;
                w.write_all(&d.hash)?;
                w.write_all(&[d.ext.len() as u8])?;
                w.write_all(d.ext.as_bytes())?;
            }
        }
        Ok(())
    }

    /// Version 5 (see the module docs). mtimes are not written.
    fn encode_slim<W: Write>(&self, w: &mut W) -> Result<()> {
        let body = self.slim_body();
        let frame = zstd::bulk::compress(&body, SLIM_LEVEL).context("compress slim index")?;
        w.write_all(MAGIC_SLIM)?;
        w.write_all(&(body.len() as u64).to_le_bytes())?;
        w.write_all(&frame)?;
        Ok(())
    }

    /// The uncompressed body of a version 5 index.
    pub fn slim_body(&self) -> Vec<u8> {
        let mut s: [Vec<u8>; SLIM_SECTIONS] = Default::default();
        let [head, b_pack, b_off, b_len, b_codec, c_block, c_off, c_len, f_path, f_meta, f_hash, f_chunks] =
            &mut s;
        for n in [
            u64::from(self.packs),
            self.blocks.len() as u64,
            self.chunks.len() as u64,
            self.files.len() as u64,
            self.dicts.len() as u64,
        ] {
            put(head, n);
        }
        for d in &self.dicts {
            put(head, u64::from(d.len));
            head.extend_from_slice(&d.hash);
            put(head, d.ext.len() as u64);
            head.extend_from_slice(d.ext.as_bytes());
        }
        let (mut pack, mut end) = (0u32, 0u64);
        for b in &self.blocks {
            let expect = if b.pack == pack { end } else { 0 };
            put(b_pack, zz(i64::from(b.pack.wrapping_sub(pack) as i32)));
            put(b_off, zz(b.offset.wrapping_sub(expect) as i64));
            put(b_len, u64::from(b.clen));
            put(b_len, u64::from(b.ulen));
            b_codec.push(b.codec as u8);
            put(b_codec, u64::from(b.dict));
            pack = b.pack;
            end = b.offset.wrapping_add(u64::from(b.clen));
        }
        let (mut block, mut end) = (0u32, 0u32);
        for c in &self.chunks {
            let expect = if c.block == block { end } else { 0 };
            put(c_block, zz(i64::from(c.block.wrapping_sub(block) as i32)));
            put(c_off, zz(i64::from(c.offset.wrapping_sub(expect) as i32)));
            put(c_len, u64::from(c.len));
            block = c.block;
            end = c.offset.wrapping_add(c.len);
        }
        let mut prev: &str = "";
        let mut next_id = 0u32;
        for f in &self.files {
            let shared = common_prefix(prev, &f.path);
            put(f_path, shared as u64);
            put(f_path, (f.path.len() - shared) as u64);
            f_path.extend_from_slice(&f.path.as_bytes()[shared..]);
            put(f_meta, f.size);
            f_meta.push(f.transform);
            put(f_meta, f.chunks.len() as u64);
            f_hash.extend_from_slice(&f.hash);
            for &id in &f.chunks {
                put(f_chunks, zz(i64::from(id.wrapping_sub(next_id) as i32)));
                next_id = id.wrapping_add(1);
            }
            prev = &f.path;
        }
        let mut body = Vec::with_capacity(s.iter().map(|x| x.len() + 10).sum());
        for sec in &s {
            put(&mut body, sec.len() as u64);
            body.extend_from_slice(sec);
        }
        body
    }

    /// Parse an index of any version. Structural cross-checks happen in `Store::open`.
    pub fn decode(buf: &[u8]) -> Result<Index> {
        let mut r = Reader { buf, pos: 0 };
        let magic = r.take(8)?;
        if magic == MAGIC_SLIM {
            return decode_slim(r);
        }
        let with_dicts = magic == MAGIC_V4;
        let has_mtime = with_dicts || magic == MAGIC;
        let has_transform = has_mtime || magic == MAGIC_V2;
        ensure!(
            has_transform || magic == MAGIC_V1,
            "not a tenfold index (bad magic)"
        );
        let packs = r.u32()?;

        let n = r.count(if with_dicts { 23 } else { 21 })?;
        let mut blocks = Vec::with_capacity(n);
        for _ in 0..n {
            blocks.push(BlockEntry {
                pack: r.u32()?,
                offset: r.u64()?,
                clen: r.u32()?,
                ulen: r.u32()?,
                codec: BlockCodec::from_u8(r.u8()?)?,
                dict: if with_dicts { r.u16()? } else { 0 },
            });
        }

        let n = r.count(44)?;
        let mut chunks = Vec::with_capacity(n);
        let mut chunk_hashes = Vec::with_capacity(n);
        for _ in 0..n {
            chunk_hashes.push(r.hash()?);
            chunks.push(ChunkEntry {
                block: r.u32()?,
                offset: r.u32()?,
                len: r.u32()?,
            });
        }

        let n = r.count(48)?;
        let mut files = Vec::with_capacity(n);
        for _ in 0..n {
            let len = r.u32()? as usize;
            let path = String::from_utf8(r.take(len)?.to_vec()).context("file path not UTF-8")?;
            let size = r.u64()?;
            let hash = r.hash()?;
            let transform = if has_transform { r.u8()? } else { 0 };
            let mtime = if has_mtime { r.u64()? } else { 0 };
            let n = r.u32()? as usize;
            ensure!(n.saturating_mul(4) <= r.remaining(), "index truncated");
            let mut ids = Vec::with_capacity(n);
            for _ in 0..n {
                ids.push(r.u32()?);
            }
            files.push(FileEntry {
                path,
                size,
                hash,
                transform,
                mtime,
                chunks: ids,
            });
        }
        let mut dicts = Vec::new();
        if with_dicts {
            let n = r.count(37)?;
            for _ in 0..n {
                let len = r.u32()?;
                let hash = r.hash()?;
                let ext_len = usize::from(r.u8()?);
                let ext = String::from_utf8(r.take(ext_len)?.to_vec())
                    .context("dictionary extension not UTF-8")?;
                dicts.push(dict_entry(ext, len, hash)?);
            }
            ensure!(!dicts.is_empty(), "version 4 index without dictionaries");
        }
        check_dict_refs(&blocks, &dicts)?;
        ensure!(r.remaining() == 0, "trailing bytes after index");
        Ok(Index {
            packs,
            blocks,
            chunks,
            chunk_hashes,
            files,
            dicts,
            slim: false,
        })
    }
}

/// Decode a version 5 index after its magic.
fn decode_slim(mut r: Reader<'_>) -> Result<Index> {
    let body_len = r.u64()?;
    let frame = r.take(r.remaining())?;
    let cap = (frame.len() as u64)
        .saturating_mul(SLIM_MAX_RATIO)
        .saturating_add(SLIM_SLACK);
    ensure!(
        body_len <= cap,
        "slim index claims {body_len} bytes from a {}-byte frame",
        frame.len()
    );
    // Streamed: the buffer grows with the bytes the frame really produces, never from
    // the claimed length alone.
    let mut body = Vec::new();
    zstd::stream::read::Decoder::new(frame)
        .context("slim index frame")?
        .take(body_len.saturating_add(1))
        .read_to_end(&mut body)
        .context("slim index frame is corrupt")?;
    ensure!(
        body.len() as u64 == body_len,
        "slim index body is {} bytes, the header says {body_len}",
        body.len()
    );
    decode_slim_body(&body)
}

/// Decode the body of a version 5 index (see the module docs). Public for fuzzing:
/// every count is checked against the bytes left in its section before anything is
/// allocated from it, so memory stays proportional to `body.len()`.
pub fn decode_slim_body(body: &[u8]) -> Result<Index> {
    let mut all = Reader { buf: body, pos: 0 };
    let mut s: Vec<Reader<'_>> = Vec::with_capacity(SLIM_SECTIONS);
    for _ in 0..SLIM_SECTIONS {
        let n = usize::try_from(all.var()?).context("section length overflow")?;
        s.push(Reader {
            buf: all.take(n)?,
            pos: 0,
        });
    }
    ensure!(all.remaining() == 0, "trailing bytes after index");
    let [head, b_pack, b_off, b_len, b_codec, c_block, c_off, c_len, f_path, f_meta, f_hash, f_chunks] =
        &mut s[..]
    else {
        bail!("slim index sections");
    };

    let packs = head.var_u32()?;
    // Every element takes at least one byte of its first section (32 for a file hash).
    let n_blocks = head.var_count(b_pack.remaining())?;
    let n_chunks = head.var_count(c_block.remaining())?;
    let n_files = head.var_count(f_hash.remaining() / 32)?;
    let n_dicts = head.var_count(head.remaining() / 34)?;
    let mut dicts = Vec::with_capacity(n_dicts);
    for _ in 0..n_dicts {
        let len = head.var_u32()?;
        let hash = head.hash()?;
        let ext_len = head.var_count(255)?;
        let ext = String::from_utf8(head.take(ext_len)?.to_vec())
            .context("dictionary extension not UTF-8")?;
        dicts.push(dict_entry(ext, len, hash)?);
    }

    let mut blocks = Vec::with_capacity(n_blocks);
    let (mut pack, mut end) = (0u32, 0u64);
    for _ in 0..n_blocks {
        let p = pack.wrapping_add(unzz_i32(b_pack.var()?)? as u32);
        let expect = if p == pack { end } else { 0 };
        let offset = expect.wrapping_add(unzz(b_off.var()?) as u64);
        let clen = b_len.var_u32()?;
        let ulen = b_len.var_u32()?;
        let codec = BlockCodec::from_u8(b_codec.u8()?)?;
        let dict = u16::try_from(b_codec.var()?).context("block dictionary out of range")?;
        blocks.push(BlockEntry {
            pack: p,
            offset,
            clen,
            ulen,
            codec,
            dict,
        });
        pack = p;
        end = offset.wrapping_add(u64::from(clen));
    }
    check_dict_refs(&blocks, &dicts)?;

    let mut chunks = Vec::with_capacity(n_chunks);
    let (mut block, mut end) = (0u32, 0u32);
    for _ in 0..n_chunks {
        let b = block.wrapping_add(unzz_i32(c_block.var()?)? as u32);
        let expect = if b == block { end } else { 0 };
        let offset = expect.wrapping_add(unzz_i32(c_off.var()?)? as u32);
        let len = c_len.var_u32()?;
        chunks.push(ChunkEntry {
            block: b,
            offset,
            len,
        });
        block = b;
        end = offset.wrapping_add(len);
    }

    let mut files = Vec::with_capacity(n_files);
    let mut prev: Vec<u8> = Vec::new();
    let mut next_id = 0u32;
    for _ in 0..n_files {
        let shared = f_path.var_count(prev.len())?;
        let suffix_len = f_path.var_count(f_path.remaining())?;
        prev.truncate(shared);
        prev.extend_from_slice(f_path.take(suffix_len)?);
        let path = String::from_utf8(prev.clone()).context("file path not UTF-8")?;
        let size = f_meta.var()?;
        let transform = f_meta.u8()?;
        // Each id takes at least one byte of the chunk-list section.
        let n = f_meta.var_count(f_chunks.remaining())?;
        let mut ids = Vec::with_capacity(n);
        for _ in 0..n {
            let id = next_id.wrapping_add(unzz_i32(f_chunks.var()?)? as u32);
            ids.push(id);
            next_id = id.wrapping_add(1);
        }
        files.push(FileEntry {
            path,
            size,
            hash: f_hash.hash()?,
            transform,
            mtime: 0,
            chunks: ids,
        });
    }
    for sec in s.iter() {
        ensure!(
            sec.remaining() == 0,
            "trailing bytes in a slim index section"
        );
    }
    Ok(Index {
        packs,
        blocks,
        chunks,
        chunk_hashes: Vec::new(),
        files,
        dicts,
        slim: true,
    })
}

fn dict_entry(ext: String, len: u32, hash: [u8; 32]) -> Result<DictEntry> {
    ensure!(
        (1..=MAX_DICT_LEN as u32).contains(&len),
        "dictionary length {len} out of range"
    );
    Ok(DictEntry { ext, len, hash })
}

fn check_dict_refs(blocks: &[BlockEntry], dicts: &[DictEntry]) -> Result<()> {
    ensure!(
        blocks.iter().all(|b| usize::from(b.dict) <= dicts.len()),
        "block names a missing dictionary"
    );
    Ok(())
}

/// Bytes `a` and `b` share at the start, cut back to a UTF-8 boundary of `b`.
fn common_prefix(a: &str, b: &str) -> usize {
    let mut n = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    while !b.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// Append `v` as LEB128.
fn put(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn zz(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzz(v: u64) -> i64 {
    (v >> 1) as i64 ^ -((v & 1) as i64)
}

/// Unzigzag a delta written from an `i32`.
fn unzz_i32(v: u64) -> Result<i32> {
    i32::try_from(unzz(v)).context("delta out of range")
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(n <= self.remaining(), "index truncated");
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// Read an element count and check it could fit in the remaining bytes.
    fn count(&mut self, min_elem_size: usize) -> Result<usize> {
        let n = usize::try_from(self.u64()?).context("count overflow")?;
        ensure!(
            n.saturating_mul(min_elem_size) <= self.remaining(),
            "index truncated"
        );
        Ok(n)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    fn hash(&mut self) -> Result<[u8; 32]> {
        Ok(self.take(32)?.try_into()?)
    }

    /// A LEB128 value of at most 10 bytes that fits in a u64.
    fn var(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..70).step_by(7) {
            let b = self.u8()?;
            ensure!(shift < 63 || b <= 1, "varint overflows 64 bits");
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        bail!("varint longer than 10 bytes")
    }

    fn var_u32(&mut self) -> Result<u32> {
        u32::try_from(self.var()?).context("value over 32 bits")
    }

    /// A LEB128 count of at most `max`.
    fn var_count(&mut self, max: usize) -> Result<usize> {
        let n = self.var()?;
        ensure!(n <= max as u64, "index truncated");
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Index {
        Index {
            packs: 1,
            blocks: vec![BlockEntry {
                pack: 0,
                offset: 0,
                clen: 10,
                ulen: 20,
                codec: BlockCodec::Zstd,
                dict: 0,
            }],
            chunks: vec![ChunkEntry {
                block: 0,
                offset: 0,
                len: 20,
            }],
            chunk_hashes: vec![[7; 32]],
            files: vec![FileEntry {
                path: "a/b.txt".into(),
                size: 20,
                hash: [9; 32],
                transform: 1,
                mtime: 123,
                chunks: vec![0],
            }],
            dicts: Vec::new(),
            slim: false,
        }
    }

    fn with_dicts() -> Index {
        let mut idx = sample();
        idx.blocks[0].codec = BlockCodec::Tfz;
        idx.blocks[0].dict = 2;
        idx.blocks.push(BlockEntry {
            dict: 1,
            ..idx.blocks[0].clone()
        });
        idx.dicts = vec![
            DictEntry {
                ext: "uasset".into(),
                len: 32768,
                hash: [3; 32],
            },
            DictEntry {
                ext: String::new(),
                len: 1,
                hash: [4; 32],
            },
        ];
        idx
    }

    /// A larger index shaped like a real store: chunks appended block by block, files
    /// mostly reading runs of consecutive chunks, some shared, some gaps (after gc).
    fn realistic() -> Index {
        let mut idx = Index {
            packs: 3,
            ..Index::default()
        };
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        let mut offset = 0u64;
        for b in 0..300u32 {
            let pack = b / 100;
            if b % 100 == 0 {
                offset = 0;
            }
            let clen = 1000 + rnd(50_000) as u32;
            idx.blocks.push(BlockEntry {
                pack,
                offset,
                clen,
                ulen: 262_144,
                codec: if b % 7 == 0 {
                    BlockCodec::Raw
                } else {
                    BlockCodec::Tfz
                },
                dict: 0,
            });
            offset += u64::from(clen) + if b == 150 { 4096 } else { 0 };
            let mut at = 0u32;
            while at < 200_000 {
                let len = 4096 + rnd(30_000) as u32;
                idx.chunks.push(ChunkEntry {
                    block: b,
                    offset: at,
                    len,
                });
                let mut h = [0u8; 32];
                h[..8].copy_from_slice(&rnd(u64::MAX).to_le_bytes());
                idx.chunk_hashes.push(h);
                // A gap now and then, as gc leaves.
                at += len + if rnd(50) == 0 { 777 } else { 0 };
            }
        }
        let n = idx.chunks.len() as u32;
        let mut next = 0u32;
        for i in 0..400 {
            let mut ids = Vec::new();
            for _ in 0..rnd(40) {
                if rnd(4) == 0 {
                    ids.push(rnd(u64::from(n)) as u32);
                } else if next < n {
                    ids.push(next);
                    next += 1;
                }
            }
            let size = ids
                .iter()
                .map(|&c| u64::from(idx.chunks[c as usize].len))
                .sum();
            idx.files.push(FileEntry {
                path: format!("Content/Maps/Sub{}/Ünïcode_{i:04}.uasset", i / 50),
                size,
                hash: [i as u8; 32],
                transform: (i % 3 == 0) as u8,
                mtime: 1_700_000_000_000_000_000 + i,
                chunks: ids,
            });
        }
        idx
    }

    fn slim_of(idx: &Index) -> Index {
        let mut s = idx.clone();
        s.make_slim();
        s
    }

    #[test]
    fn encode_decode_round_trip() {
        let idx = sample();
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        assert_eq!(&buf[..8], MAGIC, "no dictionaries: version 3");
        assert_eq!(Index::decode(&buf).unwrap(), idx);
        assert!(Index::decode(&buf[..buf.len() - 1]).is_err());
    }

    #[test]
    fn dictionary_index_round_trips_as_version_4() {
        let idx = with_dicts();
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        assert_eq!(&buf[..8], MAGIC_V4);
        assert_eq!(Index::decode(&buf).unwrap(), idx);
        for cut in 0..buf.len() {
            assert!(Index::decode(&buf[..cut]).is_err(), "cut {cut}");
        }
    }

    #[test]
    fn full_index_needs_a_hash_per_chunk() {
        let mut idx = sample();
        idx.chunk_hashes.clear();
        let err = idx.encode(&mut Vec::new()).unwrap_err().to_string();
        assert!(err.contains("chunk hashes"), "{err}");
    }

    #[test]
    fn slim_round_trips_and_is_smaller() {
        for idx in [sample(), with_dicts(), realistic(), Index::default()] {
            let slim = slim_of(&idx);
            let mut buf = Vec::new();
            slim.encode(&mut buf).unwrap();
            assert_eq!(&buf[..8], MAGIC_SLIM);
            let back = Index::decode(&buf).unwrap();
            assert_eq!(back, slim);
            assert!(back.slim && back.chunk_hashes.is_empty());
            assert!(back.files.iter().all(|f| f.mtime == 0));
            // Everything a read needs is unchanged.
            assert_eq!(
                (&back.blocks, &back.chunks, back.packs, &back.dicts),
                (&idx.blocks, &idx.chunks, idx.packs, &idx.dicts)
            );
            for (a, b) in back.files.iter().zip(&idx.files) {
                assert_eq!(
                    (&a.path, a.size, a.hash, a.transform, &a.chunks),
                    (&b.path, b.size, b.hash, b.transform, &b.chunks)
                );
            }
        }
        let idx = realistic();
        let (mut full, mut slim) = (Vec::new(), Vec::new());
        idx.encode(&mut full).unwrap();
        slim_of(&idx).encode(&mut slim).unwrap();
        assert!(
            slim.len() * 4 < full.len(),
            "{} vs {}",
            slim.len(),
            full.len()
        );
    }

    #[test]
    fn slim_round_trips_extreme_values() {
        let mut idx = sample();
        idx.packs = u32::MAX;
        idx.blocks[0].pack = u32::MAX - 1;
        idx.blocks[0].offset = u64::MAX;
        idx.blocks[0].clen = u32::MAX;
        idx.blocks.push(BlockEntry {
            pack: 0,
            offset: 5,
            ..idx.blocks[0].clone()
        });
        idx.chunks = vec![
            ChunkEntry {
                block: u32::MAX,
                offset: u32::MAX,
                len: u32::MAX,
            },
            ChunkEntry {
                block: 0,
                offset: 3,
                len: 0,
            },
        ];
        idx.files[0].chunks = vec![u32::MAX, 0, u32::MAX, 1, 0];
        idx.files[0].size = u64::MAX;
        idx.files.push(FileEntry {
            path: "a/bé/ü".into(),
            ..idx.files[0].clone()
        });
        idx.files.push(FileEntry {
            path: "a/bê".into(),
            chunks: Vec::new(),
            ..idx.files[0].clone()
        });
        let slim = slim_of(&idx);
        let mut buf = Vec::new();
        slim.encode(&mut buf).unwrap();
        assert_eq!(Index::decode(&buf).unwrap(), slim);
    }

    #[test]
    fn slim_rejects_every_cut_and_corrupt_lengths() {
        let mut buf = Vec::new();
        slim_of(&with_dicts()).encode(&mut buf).unwrap();
        for cut in 0..buf.len() {
            assert!(Index::decode(&buf[..cut]).is_err(), "cut {cut}");
        }
        // A body length the frame does not produce.
        for delta in [1i64, -1] {
            let mut b = buf.clone();
            let n = u64::from_le_bytes(b[8..16].try_into().unwrap()).wrapping_add(delta as u64);
            b[8..16].copy_from_slice(&n.to_le_bytes());
            assert!(Index::decode(&b).is_err(), "{delta}");
        }
        // A claimed body far larger than the frame could hold is refused up front.
        let mut b = buf.clone();
        b[8..16].copy_from_slice(&(1u64 << 40).to_le_bytes());
        let err = Index::decode(&b).unwrap_err().to_string();
        assert!(err.contains("claims"), "{err}");
    }

    #[test]
    fn slim_body_rejects_hostile_counts() {
        let body = slim_of(&realistic()).slim_body();
        assert!(decode_slim_body(&body).is_ok());
        // Every cut and every single-byte change errors or decodes; none panics.
        for cut in (0..body.len()).step_by(97) {
            assert!(decode_slim_body(&body[..cut]).is_err(), "cut {cut}");
        }
        for i in (0..body.len()).step_by(13) {
            let mut b = body.clone();
            b[i] ^= 0x5a;
            let _ = decode_slim_body(&b);
        }
        // A head claiming 2^60 files in an otherwise empty body.
        let mut sec: [Vec<u8>; SLIM_SECTIONS] = Default::default();
        for n in [0u64, 0, 0, 1 << 60, 0] {
            put(&mut sec[0], n);
        }
        let mut b = Vec::new();
        for s in &sec {
            put(&mut b, s.len() as u64);
            b.extend_from_slice(s);
        }
        let err = decode_slim_body(&b).unwrap_err().to_string();
        assert!(err.contains("truncated"), "{err}");
        // A varint that does not end, and one that overflows.
        let mut r = Reader {
            buf: &[0xff; 11],
            pos: 0,
        };
        assert!(r.var().is_err());
        let mut over = vec![0xff; 9];
        over.push(0x02);
        let mut r = Reader { buf: &over, pos: 0 };
        assert!(r.var().is_err());
        let mut max = vec![0xff; 9];
        max.push(0x01);
        let mut r = Reader { buf: &max, pos: 0 };
        assert_eq!(r.var().unwrap(), u64::MAX);
    }

    #[test]
    fn zigzag_round_trips() {
        for v in [0i64, 1, -1, i64::MAX, i64::MIN, 12345, -98765] {
            assert_eq!(unzz(zz(v)), v);
        }
        assert_eq!(common_prefix("aé", "aê"), 1, "cut back to a char boundary");
    }

    #[test]
    fn rejects_dictionary_references_that_do_not_exist() {
        let mut idx = with_dicts();
        idx.blocks[0].dict = 3;
        assert!(idx.encode(&mut Vec::new()).is_err());
        // The same lie written by hand: patch a valid image. The first block record
        // starts at 8 (magic) + 4 (packs) + 8 (count); dict is its last two bytes.
        let mut buf = Vec::new();
        with_dicts().encode(&mut buf).unwrap();
        buf[20 + 21] = 3;
        assert!(Index::decode(&buf).is_err());
        // Dictionary entries: zero and oversize lengths are refused.
        for bad in [0u32, MAX_DICT_LEN as u32 + 1] {
            let mut idx = with_dicts();
            idx.dicts[0].len = bad;
            let mut buf = Vec::new();
            idx.encode(&mut buf).unwrap();
            assert!(Index::decode(&buf).is_err(), "len {bad}");
            let mut buf = Vec::new();
            slim_of(&idx).encode(&mut buf).unwrap();
            assert!(Index::decode(&buf).is_err(), "slim len {bad}");
        }
        // A version 4 header with an empty dictionary table is not something we write.
        let mut idx = with_dicts();
        for b in &mut idx.blocks {
            b.dict = 0;
        }
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        assert!(Index::decode(&buf).is_ok());
        // Dictionary table: count (8) + ("uasset": 4 + 32 + 1 + 6) + ("": 4 + 32 + 1).
        buf.truncate(buf.len() - 88);
        buf.extend_from_slice(&0u64.to_le_bytes());
        let err = Index::decode(&buf).unwrap_err().to_string();
        assert!(err.contains("without dictionaries"), "{err}");
        // Slim: a block naming a dictionary the table lacks.
        let mut slim = slim_of(&with_dicts());
        slim.dicts.pop();
        slim.blocks[0].dict = 1;
        slim.blocks[1].dict = 0;
        let mut body = slim.slim_body();
        assert!(decode_slim_body(&body).is_ok());
        // Patch the block's dictionary id: the last byte of the block-codec section is
        // the second block's dict, the one before its codec, the one before that the
        // first block's dict.
        let mut s = Reader { buf: &body, pos: 0 };
        let mut at = 0;
        for k in 0..5 {
            let n = s.var().unwrap() as usize;
            at = s.pos + n;
            if k < 4 {
                s.take(n).unwrap();
            }
        }
        body[at - 3] = 2;
        let err = decode_slim_body(&body).unwrap_err().to_string();
        assert!(err.contains("missing dictionary"), "{err}");
    }

    /// Encode `idx` (no dictionaries) in an older format: version 2 drops each file's
    /// mtime, version 1 also drops its transform byte.
    fn encode_old(idx: &Index, version: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(if version == 2 { MAGIC_V2 } else { MAGIC_V1 });
        buf.extend_from_slice(&idx.packs.to_le_bytes());
        buf.extend_from_slice(&(idx.blocks.len() as u64).to_le_bytes());
        for b in &idx.blocks {
            buf.extend_from_slice(&b.pack.to_le_bytes());
            buf.extend_from_slice(&b.offset.to_le_bytes());
            buf.extend_from_slice(&b.clen.to_le_bytes());
            buf.extend_from_slice(&b.ulen.to_le_bytes());
            buf.push(b.codec as u8);
        }
        buf.extend_from_slice(&(idx.chunks.len() as u64).to_le_bytes());
        for (c, hash) in idx.chunks.iter().zip(&idx.chunk_hashes) {
            buf.extend_from_slice(hash);
            buf.extend_from_slice(&c.block.to_le_bytes());
            buf.extend_from_slice(&c.offset.to_le_bytes());
            buf.extend_from_slice(&c.len.to_le_bytes());
        }
        buf.extend_from_slice(&(idx.files.len() as u64).to_le_bytes());
        for f in &idx.files {
            buf.extend_from_slice(&(f.path.len() as u32).to_le_bytes());
            buf.extend_from_slice(f.path.as_bytes());
            buf.extend_from_slice(&f.size.to_le_bytes());
            buf.extend_from_slice(&f.hash);
            if version == 2 {
                buf.push(f.transform);
            }
            buf.extend_from_slice(&(f.chunks.len() as u32).to_le_bytes());
            for id in &f.chunks {
                buf.extend_from_slice(&id.to_le_bytes());
            }
        }
        buf
    }

    #[test]
    fn old_versions_still_decode() {
        let idx = sample();
        let v2 = Index::decode(&encode_old(&idx, 2)).unwrap();
        assert_eq!((v2.files[0].transform, v2.files[0].mtime), (1, 0));
        assert_eq!(v2.blocks, idx.blocks);
        assert_eq!(v2.chunks, idx.chunks);
        assert_eq!(v2.chunk_hashes, idx.chunk_hashes);
        let v1 = Index::decode(&encode_old(&idx, 1)).unwrap();
        assert_eq!((v1.files[0].transform, v1.files[0].mtime), (0, 0));
    }
}
