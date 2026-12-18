//! The store index: blocks, chunks and files, persisted as one binary file.
//!
//! Format (all integers little-endian):
//! magic[8] packs:u32
//! blocks:u64 then per block  pack:u32 offset:u64 clen:u32 ulen:u32 codec:u8
//! chunks:u64 then per chunk  hash[32] block:u32 offset:u32 len:u32
//! files:u64  then per file   path_len:u32 path[path_len] size:u64 hash[32] transform:u8 mtime:u64 n:u32 chunk_id:u32 * n
//! (magic version 1 files have no `transform` byte, versions 1 and 2 have no `mtime`)

use std::io::Write;

use anyhow::{ensure, Context, Result};

use crate::codec::BlockCodec;

/// Current format. Versions 1 (no per-file transform byte) and 2 (no mtime) are still
/// readable; their files get `mtime` 0.
pub const MAGIC: &[u8; 8] = b"TFIDX\0\0\x03";
const MAGIC_V2: &[u8; 8] = b"TFIDX\0\0\x02";
const MAGIC_V1: &[u8; 8] = b"TFIDX\0\0\x01";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockEntry {
    pub pack: u32,
    pub offset: u64,
    pub clen: u32,
    pub ulen: u32,
    pub codec: BlockCodec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkEntry {
    pub hash: [u8; 32],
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
    pub files: Vec<FileEntry>,
}

impl Index {
    pub fn logical_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn encode<W: Write>(&self, w: &mut W) -> Result<()> {
        w.write_all(MAGIC)?;
        w.write_all(&self.packs.to_le_bytes())?;
        w.write_all(&(self.blocks.len() as u64).to_le_bytes())?;
        for b in &self.blocks {
            w.write_all(&b.pack.to_le_bytes())?;
            w.write_all(&b.offset.to_le_bytes())?;
            w.write_all(&b.clen.to_le_bytes())?;
            w.write_all(&b.ulen.to_le_bytes())?;
            w.write_all(&[b.codec as u8])?;
        }
        w.write_all(&(self.chunks.len() as u64).to_le_bytes())?;
        for c in &self.chunks {
            w.write_all(&c.hash)?;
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
        Ok(())
    }

    /// Parse an index. Structural cross-checks happen in `Store::open`.
    pub fn decode(buf: &[u8]) -> Result<Index> {
        let mut r = Reader { buf, pos: 0 };
        let magic = r.take(8)?;
        let v3 = magic == MAGIC;
        let v2 = v3 || magic == MAGIC_V2;
        ensure!(v2 || magic == MAGIC_V1, "not a tenfold index (bad magic)");
        let packs = r.u32()?;

        let n = r.count(21)?;
        let mut blocks = Vec::with_capacity(n);
        for _ in 0..n {
            blocks.push(BlockEntry {
                pack: r.u32()?,
                offset: r.u64()?,
                clen: r.u32()?,
                ulen: r.u32()?,
                codec: BlockCodec::from_u8(r.u8()?)?,
            });
        }

        let n = r.count(44)?;
        let mut chunks = Vec::with_capacity(n);
        for _ in 0..n {
            chunks.push(ChunkEntry {
                hash: r.hash()?,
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
            let transform = if v2 { r.u8()? } else { 0 };
            let mtime = if v3 { r.u64()? } else { 0 };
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
        ensure!(r.remaining() == 0, "trailing bytes after index");
        Ok(Index {
            packs,
            blocks,
            chunks,
            files,
        })
    }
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

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    fn hash(&mut self) -> Result<[u8; 32]> {
        Ok(self.take(32)?.try_into()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let idx = Index {
            packs: 1,
            blocks: vec![BlockEntry {
                pack: 0,
                offset: 0,
                clen: 10,
                ulen: 20,
                codec: BlockCodec::Zstd,
            }],
            chunks: vec![ChunkEntry {
                hash: [7; 32],
                block: 0,
                offset: 0,
                len: 20,
            }],
            files: vec![FileEntry {
                path: "a/b.txt".into(),
                size: 20,
                hash: [9; 32],
                transform: 1,
                mtime: 123,
                chunks: vec![0],
            }],
        };
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        assert_eq!(Index::decode(&buf).unwrap(), idx);
        assert!(Index::decode(&buf[..buf.len() - 1]).is_err());
    }

    /// Encode `idx` (which has no blocks or chunks) in an older format: `version` 2
    /// drops each file's mtime, version 1 also drops its transform byte.
    fn encode_old(idx: &Index, version: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(if version == 2 { MAGIC_V2 } else { MAGIC_V1 });
        buf.extend_from_slice(&idx.packs.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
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
        let idx = Index {
            packs: 1,
            blocks: Vec::new(),
            chunks: Vec::new(),
            files: vec![FileEntry {
                path: "x".into(),
                size: 0,
                hash: [1; 32],
                transform: 1,
                mtime: 99,
                chunks: Vec::new(),
            }],
        };
        let v2 = Index::decode(&encode_old(&idx, 2)).unwrap();
        assert_eq!((v2.files[0].transform, v2.files[0].mtime), (1, 0));
        let v1 = Index::decode(&encode_old(&idx, 1)).unwrap();
        assert_eq!((v1.files[0].transform, v1.files[0].mtime), (0, 0));
    }
}
