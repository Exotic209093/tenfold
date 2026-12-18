//! The store index: blocks, chunks and files, persisted as one binary file.
//!
//! Format (all integers little-endian):
//! magic[8] packs:u32
//! blocks:u64 then per block  pack:u32 offset:u64 clen:u32 ulen:u32 codec:u8
//! chunks:u64 then per chunk  hash[32] block:u32 offset:u32 len:u32
//! files:u64  then per file   path_len:u32 path[path_len] size:u64 hash[32] transform:u8 n:u32 chunk_id:u32 * n
//! (magic version 1 files have no `transform` byte)
//!
//! Version 3 is written only for stores that have dictionaries (`dicts/NNNNN.dict`); a
//! store without any is still written as version 2, so older readers keep working. It
//! adds `dict:u16` after each block's `codec` (0 = none, n = dictionary n - 1) and, after
//! the files, `dicts:u64` then per dictionary `len:u32 hash[32] ext_len:u8 ext[ext_len]`.

use std::io::Write;

use anyhow::{ensure, Context, Result};

use crate::codec::BlockCodec;
use crate::dict::MAX_DICT_LEN;

/// Format of stores without dictionaries. Version 1 (no per-file transform byte) is
/// still readable.
pub const MAGIC: &[u8; 8] = b"TFIDX\0\0\x02";
/// Format of stores with dictionaries.
pub const MAGIC_V3: &[u8; 8] = b"TFIDX\0\0\x03";
const MAGIC_V1: &[u8; 8] = b"TFIDX\0\0\x01";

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
    pub chunks: Vec<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    pub packs: u32,
    pub blocks: Vec<BlockEntry>,
    pub chunks: Vec<ChunkEntry>,
    pub files: Vec<FileEntry>,
    pub dicts: Vec<DictEntry>,
}

impl Index {
    pub fn logical_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Write the index. Fails if a block names a dictionary the index does not list, or
    /// a dictionary extension is over 255 bytes (neither can be read back).
    pub fn encode<W: Write>(&self, w: &mut W) -> Result<()> {
        let v3 = !self.dicts.is_empty();
        for b in &self.blocks {
            ensure!(
                usize::from(b.dict) <= self.dicts.len(),
                "block names a missing dictionary"
            );
        }
        w.write_all(if v3 { MAGIC_V3 } else { MAGIC })?;
        w.write_all(&self.packs.to_le_bytes())?;
        w.write_all(&(self.blocks.len() as u64).to_le_bytes())?;
        for b in &self.blocks {
            w.write_all(&b.pack.to_le_bytes())?;
            w.write_all(&b.offset.to_le_bytes())?;
            w.write_all(&b.clen.to_le_bytes())?;
            w.write_all(&b.ulen.to_le_bytes())?;
            w.write_all(&[b.codec as u8])?;
            if v3 {
                w.write_all(&b.dict.to_le_bytes())?;
            }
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
            w.write_all(&(f.chunks.len() as u32).to_le_bytes())?;
            for id in &f.chunks {
                w.write_all(&id.to_le_bytes())?;
            }
        }
        if v3 {
            w.write_all(&(self.dicts.len() as u64).to_le_bytes())?;
            for d in &self.dicts {
                ensure!(d.ext.len() <= 255, "dictionary extension over 255 bytes");
                w.write_all(&d.len.to_le_bytes())?;
                w.write_all(&d.hash)?;
                w.write_all(&[d.ext.len() as u8])?;
                w.write_all(d.ext.as_bytes())?;
            }
        }
        Ok(())
    }

    /// Parse an index. Structural cross-checks happen in `Store::open`.
    pub fn decode(buf: &[u8]) -> Result<Index> {
        let mut r = Reader { buf, pos: 0 };
        let magic = r.take(8)?;
        let v3 = magic == MAGIC_V3;
        let v2 = v3 || magic == MAGIC;
        ensure!(v2 || magic == MAGIC_V1, "not a tenfold index (bad magic)");
        let packs = r.u32()?;

        let n = r.count(if v3 { 23 } else { 21 })?;
        let mut blocks = Vec::with_capacity(n);
        for _ in 0..n {
            blocks.push(BlockEntry {
                pack: r.u32()?,
                offset: r.u64()?,
                clen: r.u32()?,
                ulen: r.u32()?,
                codec: BlockCodec::from_u8(r.u8()?)?,
                dict: if v3 { r.u16()? } else { 0 },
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
                chunks: ids,
            });
        }
        let mut dicts = Vec::new();
        if v3 {
            let n = r.count(37)?;
            for _ in 0..n {
                let len = r.u32()?;
                ensure!(
                    (1..=MAX_DICT_LEN as u32).contains(&len),
                    "dictionary length {len} out of range"
                );
                let hash = r.hash()?;
                let ext_len = usize::from(r.u8()?);
                let ext = String::from_utf8(r.take(ext_len)?.to_vec())
                    .context("dictionary extension not UTF-8")?;
                dicts.push(DictEntry { ext, len, hash });
            }
            ensure!(!dicts.is_empty(), "version 3 index without dictionaries");
            ensure!(
                blocks.iter().all(|b| usize::from(b.dict) <= dicts.len()),
                "block names a missing dictionary"
            );
        }
        ensure!(r.remaining() == 0, "trailing bytes after index");
        Ok(Index {
            packs,
            blocks,
            chunks,
            files,
            dicts,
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
                chunks: vec![0],
            }],
            dicts: Vec::new(),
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

    #[test]
    fn encode_decode_round_trip() {
        let idx = sample();
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        assert_eq!(
            &buf[..8],
            MAGIC,
            "no dictionaries: still the version 2 format"
        );
        assert_eq!(Index::decode(&buf).unwrap(), idx);
        assert!(Index::decode(&buf[..buf.len() - 1]).is_err());
    }

    #[test]
    fn dictionary_index_round_trips_as_version_3() {
        let idx = with_dicts();
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        assert_eq!(&buf[..8], MAGIC_V3);
        assert_eq!(Index::decode(&buf).unwrap(), idx);
        for cut in 0..buf.len() {
            assert!(Index::decode(&buf[..cut]).is_err(), "cut {cut}");
        }
    }

    #[test]
    fn rejects_dictionary_references_that_do_not_exist() {
        let mut idx = with_dicts();
        idx.blocks[0].dict = 3;
        assert!(idx.encode(&mut Vec::new()).is_err());
        // The same lie written by hand: patch a valid image.
        let mut buf = Vec::new();
        with_dicts().encode(&mut buf).unwrap();
        // First block record starts at 8 (magic) + 4 (packs) + 8 (count); dict is its
        // last two bytes (record is 23 bytes).
        buf[20 + 21] = 3;
        assert!(Index::decode(&buf).is_err());
        // Dictionary entries: zero and oversize lengths are refused.
        for bad in [0u32, MAX_DICT_LEN as u32 + 1] {
            let mut idx = with_dicts();
            idx.dicts[0].len = bad;
            let mut buf = Vec::new();
            idx.encode(&mut buf).unwrap();
            assert!(Index::decode(&buf).is_err(), "len {bad}");
        }
        // A version 3 header with an empty dictionary table is not something we write.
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
    }

    /// An index image exactly as the version 2 writer produced it before dictionaries
    /// existed (hand-assembled from the documented layout): must keep decoding.
    #[test]
    fn decodes_version_2_and_1_images() {
        let mut v2 = Vec::new();
        v2.extend_from_slice(b"TFIDX\0\0\x02");
        v2.extend_from_slice(&1u32.to_le_bytes()); // packs
        v2.extend_from_slice(&1u64.to_le_bytes()); // blocks
        v2.extend_from_slice(&0u32.to_le_bytes()); // pack
        v2.extend_from_slice(&0u64.to_le_bytes()); // offset
        v2.extend_from_slice(&10u32.to_le_bytes()); // clen
        v2.extend_from_slice(&20u32.to_le_bytes()); // ulen
        v2.push(2); // zstd
        v2.extend_from_slice(&1u64.to_le_bytes()); // chunks
        v2.extend_from_slice(&[7; 32]);
        v2.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 20, 0, 0, 0]); // block 0 offset 0 len 20
        v2.extend_from_slice(&1u64.to_le_bytes()); // files
        v2.extend_from_slice(&7u32.to_le_bytes());
        v2.extend_from_slice(b"a/b.txt");
        v2.extend_from_slice(&20u64.to_le_bytes());
        v2.extend_from_slice(&[9; 32]);
        let v1_file_tail = v2.len();
        v2.push(1); // transform
        v2.extend_from_slice(&1u32.to_le_bytes());
        v2.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(Index::decode(&v2).unwrap(), sample());
        // Re-encoding gives back the very same bytes: v2 stores are not rewritten.
        let mut again = Vec::new();
        sample().encode(&mut again).unwrap();
        assert_eq!(again, v2);

        // Version 1: no transform byte.
        let mut v1 = v2[..v1_file_tail].to_vec();
        v1[7] = 1;
        v1.extend_from_slice(&1u32.to_le_bytes());
        v1.extend_from_slice(&0u32.to_le_bytes());
        let mut want = sample();
        want.files[0].transform = 0;
        assert_eq!(Index::decode(&v1).unwrap(), want);
    }
}
