//! `UTexture2D` cooked platform data: pixel format and where each mip's bytes live.
//!
//! Cooked layout inside the export payload (after the tagged properties):
//! `skip_offset:i32, size_x:i32, size_y:i32, slices:i32, pixel_format:FString,
//! first_mip:i32, num_mips:i32, mips...` where each mip is
//! `cooked:i32, bulk{flags:u32, elements:i32, size_on_disk:i32, offset:i64, [payload]},
//! size_x:i32, size_y:i32`. Mips flagged `PayloadAtEndOfFile` live at
//! `bulk_data_start + offset`; the rest are inline right after their bulk header.

use std::ops::Range;

use anyhow::{bail, ensure, Result};

use super::package::{Export, Package, Reader};

const BULK_AT_END: u32 = 1;
const BULK_COMPRESSED: u32 = 2;
const BULK_UNUSED: u32 = 1 << 5;
const BULK_SEPARATE_FILE: u32 = 1 << 8;
const MAX_MIPS: usize = 24;
const MAX_DIM: i32 = 1 << 15;

/// Block-compressed layouts the transform understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bcn {
    /// DXT1: one 8-byte colour block.
    Bc1,
    /// DXT5: 8-byte alpha block + 8-byte colour block.
    Bc3,
    /// One 8-byte alpha-style block.
    Bc4,
    /// Two 8-byte alpha-style blocks.
    Bc5,
}

impl Bcn {
    pub fn from_pixel_format(pf: &str) -> Option<Bcn> {
        Some(match pf {
            "PF_DXT1" => Bcn::Bc1,
            "PF_DXT5" => Bcn::Bc3,
            "PF_BC4" => Bcn::Bc4,
            "PF_BC5" => Bcn::Bc5,
            _ => return None,
        })
    }

    /// Bytes per 4x4 block.
    pub fn block_bytes(self) -> usize {
        match self {
            Bcn::Bc1 | Bcn::Bc4 => 8,
            Bcn::Bc3 | Bcn::Bc5 => 16,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Inline,
    EndOfFile,
    /// Stored in a sidecar file (`.ubulk`) or unused: no bytes in this package.
    Elsewhere,
}

#[derive(Clone, Debug)]
pub struct Mip {
    pub size_x: u32,
    pub size_y: u32,
    pub flags: u32,
    pub location: Location,
    /// Absolute file range of the payload (empty when `Elsewhere`).
    pub payload: Range<usize>,
}

impl Mip {
    pub fn compressed(&self) -> bool {
        self.flags & BULK_COMPRESSED != 0
    }
}

#[derive(Clone, Debug)]
pub struct Texture {
    pub pixel_format: String,
    pub size_x: u32,
    pub size_y: u32,
    pub mips: Vec<Mip>,
}

fn dim(v: i32) -> Result<u32> {
    ensure!((1..=MAX_DIM).contains(&v), "unreal: texture dimension {v}");
    Ok(v as u32)
}

/// Offset of the length prefix of the first `PF_*` FString in `payload`.
fn find_pixel_format(payload: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = payload[from..].windows(3).position(|w| w == b"PF_") {
        let p = from + i;
        from = p + 1;
        let Some(len_at) = p.checked_sub(4) else {
            continue;
        };
        let len = payload[len_at..p]
            .try_into()
            .map(i32::from_le_bytes)
            .unwrap_or(0);
        let Ok(len) = usize::try_from(len) else {
            continue;
        };
        if !(4..=40).contains(&len) {
            continue;
        }
        let Some(s) = payload.get(p..p + len) else {
            continue;
        };
        let ok = s[len - 1] == 0
            && s[..len - 1]
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || *c == b'_');
        if ok {
            return Some(len_at);
        }
    }
    None
}

/// Parse the platform data of a `Texture2D` export.
pub fn parse(file: &[u8], pkg: &Package, export: &Export) -> Result<Texture> {
    let end = export.serial_offset.saturating_add(export.serial_size);
    let Some(payload) = file.get(export.serial_offset..end) else {
        bail!("unreal: export outside file");
    };
    parse_payload(
        payload,
        export.serial_offset,
        file.len(),
        pkg.summary.bulk_data_start,
    )
}

/// [`parse`] from the export's own bytes: `payload` is the export, which starts at
/// file offset `serial_offset` in a `file_len`-byte package whose bulk data starts at
/// `bulk_data_start`. Reads nothing else, so the same export bytes give the same
/// texture whether or not the rest of the file is at hand.
pub fn parse_payload(
    payload: &[u8],
    serial_offset: usize,
    file_len: usize,
    bulk_data_start: usize,
) -> Result<Texture> {
    let Some(len_at) = find_pixel_format(payload) else {
        bail!("unreal: no pixel format in export");
    };
    ensure!(len_at >= 12, "unreal: pixel format too early");
    // Reads are confined to the export so the parse depends on nothing outside it.
    let mut r = Reader::new(payload, len_at - 12);
    let size_x = dim(r.i32()?)?;
    let size_y = dim(r.i32()?)?;
    r.skip(4)?; // slices
    let pixel_format = r.fstring()?;
    r.skip(4)?; // first mip
    let num_mips = r.i32()?;
    ensure!(
        (1..=MAX_MIPS as i32).contains(&num_mips),
        "unreal: {num_mips} mips"
    );
    let mut mips = Vec::new();
    for _ in 0..num_mips {
        r.skip(4)?; // cooked flag
        let flags = r.u32()?;
        let _elements = r.i32()?;
        let size = usize::try_from(r.i32()?)?;
        let offset = r.i64()?;
        let (location, payload) = if flags & (BULK_UNUSED | BULK_SEPARATE_FILE) != 0 {
            (Location::Elsewhere, 0..0)
        } else if flags & BULK_AT_END != 0 {
            let start = usize::try_from(offset)?
                .checked_add(bulk_data_start)
                .filter(|s| s.checked_add(size).is_some_and(|e| e <= file_len));
            let Some(start) = start else {
                bail!("unreal: end-of-file mip outside file");
            };
            (Location::EndOfFile, start..start + size)
        } else {
            let start = serial_offset + r.pos();
            r.skip(size)?;
            (Location::Inline, start..start + size)
        };
        mips.push(Mip {
            size_x: dim(r.i32()?)?,
            size_y: dim(r.i32()?)?,
            flags,
            location,
            payload,
        });
    }
    Ok(Texture {
        pixel_format,
        size_x,
        size_y,
        mips,
    })
}
