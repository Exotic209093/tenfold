//! Block compression codecs.

use std::cell::RefCell;
use std::fmt;
use std::str::FromStr;

use anyhow::{anyhow, bail, ensure, Context, Result};

use crate::dict::Dict;

/// Compression used when writing new blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Lz4,
    Zstd(i32),
    /// tenfold's own codec: levels 1-9 (Huffman), 10-12 (context mixing, smallest).
    Tfz(u8),
}

impl FromStr for Codec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "lz4" => Ok(Codec::Lz4),
            "zstd" => Ok(Codec::Zstd(3)),
            "tfz" => Ok(Codec::Tfz(3)),
            _ if s.starts_with("tfz:") => {
                let level: u8 = s[4..].parse().context("invalid tfz level")?;
                ensure!(
                    (1..=crate::tfz::MAX_LEVEL).contains(&level),
                    "tfz level must be between 1 and {}",
                    crate::tfz::MAX_LEVEL
                );
                Ok(Codec::Tfz(level))
            }
            _ => {
                let level = s
                    .strip_prefix("zstd:")
                    .context("codec must be lz4, zstd, zstd:<level>, tfz or tfz:<level>")?;
                let level: i32 = level.parse().context("invalid zstd level")?;
                ensure!(
                    (-7..=22).contains(&level),
                    "zstd level must be between -7 and 22"
                );
                Ok(Codec::Zstd(level))
            }
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Codec::Lz4 => write!(f, "lz4"),
            Codec::Zstd(level) => write!(f, "zstd:{level}"),
            Codec::Tfz(level) => write!(f, "tfz:{level}"),
        }
    }
}

/// How one stored block is encoded. Persisted in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BlockCodec {
    Raw = 0,
    Lz4 = 1,
    Zstd = 2,
    Tfz = 3,
}

impl BlockCodec {
    pub fn from_u8(v: u8) -> Result<Self> {
        Ok(match v {
            0 => BlockCodec::Raw,
            1 => BlockCodec::Lz4,
            2 => BlockCodec::Zstd,
            3 => BlockCodec::Tfz,
            _ => bail!("unknown block codec {v}"),
        })
    }
}

/// Blocks that save less than this percentage are stored raw, so reading them is a
/// plain copy out of the memory-mapped pack. This keeps media and archives fast.
const MIN_SAVING_PERCENT: usize = 3;

thread_local! {
    static ZSTD_CCTX: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> =
        const { RefCell::new(None) };
    static ZSTD_DCTX: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
}

/// Compress one block, falling back to raw storage when compression does not pay.
pub fn compress(codec: Codec, data: &[u8]) -> Result<(BlockCodec, Vec<u8>)> {
    let (tag, out) = match codec {
        Codec::Lz4 => (BlockCodec::Lz4, lz4_flex::block::compress(data)),
        Codec::Zstd(level) => (
            BlockCodec::Zstd,
            ZSTD_CCTX.with(|cell| -> Result<Vec<u8>> {
                let mut slot = cell.borrow_mut();
                if slot.as_ref().map(|(l, _)| *l) != Some(level) {
                    *slot = Some((level, zstd::bulk::Compressor::new(level)?));
                }
                Ok(slot.as_mut().expect("set above").1.compress(data)?)
            })?,
        ),
        Codec::Tfz(level) => (BlockCodec::Tfz, crate::tfz::compress(data, level)),
    };
    if out.len() * 100 >= data.len() * (100 - MIN_SAVING_PERCENT) {
        return Ok((BlockCodec::Raw, data.to_vec()));
    }
    Ok((tag, out))
}

/// Like `compress`, offering a shared dictionary to the tfz codec (other codecs ignore
/// it). The flag says whether the stored block needs the dictionary to decode.
pub fn compress_with_dict(
    codec: Codec,
    data: &[u8],
    dict: Option<&Dict>,
) -> Result<(BlockCodec, Vec<u8>, bool)> {
    if let (Codec::Tfz(level), Some(dict)) = (codec, dict) {
        let (out, used) = crate::tfz::compress_with_dict(data, level, dict);
        if out.len() * 100 >= data.len() * (100 - MIN_SAVING_PERCENT) {
            return Ok((BlockCodec::Raw, data.to_vec(), false));
        }
        return Ok((BlockCodec::Tfz, out, used));
    }
    let (tag, out) = compress(codec, data)?;
    Ok((tag, out, false))
}

/// Decode a block into `dst`, which must be exactly the uncompressed length.
pub fn decompress_into(tag: BlockCodec, src: &[u8], dst: &mut [u8]) -> Result<()> {
    decompress_into_dict(tag, src, dst, None)
}

/// Like `decompress_into`, with the block's dictionary (only tfz blocks have one).
pub fn decompress_into_dict(
    tag: BlockCodec,
    src: &[u8],
    dst: &mut [u8],
    dict: Option<&Dict>,
) -> Result<()> {
    let n = match tag {
        BlockCodec::Raw => {
            ensure!(src.len() == dst.len(), "raw block length mismatch");
            dst.copy_from_slice(src);
            src.len()
        }
        BlockCodec::Lz4 => {
            lz4_flex::block::decompress_into(src, dst).map_err(|e| anyhow!("lz4: {e}"))?
        }
        BlockCodec::Tfz => {
            crate::tfz::decompress_dict(src, dst, dict)?;
            dst.len()
        }
        BlockCodec::Zstd => ZSTD_DCTX.with(|cell| -> Result<usize> {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Some(zstd::bulk::Decompressor::new()?);
            }
            Ok(slot
                .as_mut()
                .expect("set above")
                .decompress_to_buffer(src, dst)?)
        })?,
    };
    ensure!(
        n == dst.len(),
        "block decoded to {n} bytes, expected {}",
        dst.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codecs() {
        assert_eq!("lz4".parse::<Codec>().unwrap(), Codec::Lz4);
        assert_eq!("zstd".parse::<Codec>().unwrap(), Codec::Zstd(3));
        assert_eq!("zstd:19".parse::<Codec>().unwrap(), Codec::Zstd(19));
        assert!("zstd:99".parse::<Codec>().is_err());
        assert!("gzip".parse::<Codec>().is_err());
        assert_eq!("tfz".parse::<Codec>().unwrap(), Codec::Tfz(3));
        assert_eq!("tfz:7".parse::<Codec>().unwrap(), Codec::Tfz(7));
        assert!("tfz:0".parse::<Codec>().is_err());
        assert_eq!("tfz:10".parse::<Codec>().unwrap(), Codec::Tfz(10));
        assert_eq!("tfz:12".parse::<Codec>().unwrap(), Codec::Tfz(12));
        assert!("tfz:13".parse::<Codec>().is_err());
    }

    #[test]
    fn round_trips_every_codec() {
        let data = b"tenfold block ".repeat(5000);
        for codec in [
            Codec::Lz4,
            Codec::Zstd(1),
            Codec::Zstd(19),
            Codec::Tfz(1),
            Codec::Tfz(5),
            Codec::Tfz(10),
        ] {
            let (tag, out) = compress(codec, &data).unwrap();
            assert_ne!(tag, BlockCodec::Raw);
            let mut back = vec![0u8; data.len()];
            decompress_into(tag, &out, &mut back).unwrap();
            assert_eq!(back, data);
        }
    }

    #[test]
    fn incompressible_is_stored_raw() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let data: Vec<u8> = (0..100_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let (tag, out) = compress(Codec::Zstd(3), &data).unwrap();
        assert_eq!(tag, BlockCodec::Raw);
        assert_eq!(out, data);
    }
}
