//! Split a package file into regions and measure how well each compresses.

use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::Result;

use super::package::Package;
use super::texture::{self, Bcn, Location, Texture};
use crate::tfz;

/// Block size used for all compressibility measurements.
pub const BLOCK: usize = 256 * 1024;

/// A labelled, non-overlapping part of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub range: Range<usize>,
    pub category: String,
}

/// Replace whatever covers `range` with `category`.
fn paint(segs: &mut Vec<Segment>, range: Range<usize>, category: &str) {
    if range.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(segs.len() + 2);
    for s in segs.drain(..) {
        if s.range.end <= range.start || s.range.start >= range.end {
            out.push(s);
            continue;
        }
        if s.range.start < range.start {
            out.push(Segment {
                range: s.range.start..range.start,
                category: s.category.clone(),
            });
        }
        if s.range.end > range.end {
            out.push(Segment {
                range: range.end..s.range.end,
                category: s.category,
            });
        }
    }
    out.push(Segment {
        range,
        category: category.to_owned(),
    });
    out.sort_by_key(|s| s.range.start);
    *segs = out;
}

/// A texture export with its parsed platform data.
pub struct FoundTexture {
    pub export: usize,
    pub texture: Texture,
}

/// Parse every `Texture2D` export; failures are returned as messages.
pub fn textures(file: &[u8], pkg: &Package) -> (Vec<FoundTexture>, Vec<String>) {
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for (i, e) in pkg.exports.iter().enumerate() {
        if e.class_name != "Texture2D" {
            continue;
        }
        match texture::parse(file, pkg, e) {
            Ok(texture) => found.push(FoundTexture { export: i, texture }),
            Err(err) => errors.push(err.to_string()),
        }
    }
    (found, errors)
}

/// Label every byte of `file`. Texture mips get `tex-inline:<fmt>` / `tex-eof:<fmt>`.
pub fn segments(file: &[u8]) -> Result<(Vec<Segment>, Vec<String>)> {
    let pkg = Package::parse(file)?;
    let s = &pkg.summary;
    let mut segs = vec![Segment {
        range: 0..file.len(),
        category: "gap".into(),
    }];
    paint(&mut segs, s.bulk_data_start..file.len(), "bulk-other");
    paint(&mut segs, 0..s.total_header_size, "header");
    for e in &pkg.exports {
        let cat = if e.class_name == "Texture2D" {
            "tex-props".to_owned()
        } else {
            format!("export:{}", e.class_name)
        };
        paint(
            &mut segs,
            e.serial_offset..e.serial_offset + e.serial_size,
            &cat,
        );
    }
    let (tex, errors) = textures(file, &pkg);
    for t in &tex {
        for m in &t.texture.mips {
            let kind = match m.location {
                Location::Inline => "tex-inline",
                Location::EndOfFile => "tex-eof",
                Location::Elsewhere => continue,
            };
            let kind = format!("{kind}:{}", t.texture.pixel_format);
            paint(&mut segs, m.payload.clone(), &kind);
        }
    }
    Ok((segs, errors))
}

/// Compressed size of `data` as tfz blocks at `level`.
pub fn compressed_size(data: &[u8], level: u8) -> usize {
    data.chunks(BLOCK)
        .map(|b| tfz::compress(b, level).len())
        .sum()
}

/// Per-category (raw bytes, tfz bytes) for one file, plus texture parse errors.
/// Per-region (raw bytes, compressed bytes), keyed by region name.
pub type RegionTotals = BTreeMap<String, (u64, u64)>;

pub fn analyze(file: &[u8], level: u8) -> Result<(RegionTotals, Vec<String>)> {
    let (segs, errors) = segments(file)?;
    let mut buf: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for s in segs {
        buf.entry(s.category)
            .or_default()
            .extend_from_slice(&file[s.range]);
    }
    let out = buf
        .into_iter()
        .map(|(k, v)| {
            let c = compressed_size(&v, level);
            (k, (v.len() as u64, c as u64))
        })
        .collect();
    Ok((out, errors))
}

/// One block-compressed mip level ready for transform experiments.
pub struct BcnMip {
    pub kind: Bcn,
    pub blocks_x: usize,
    pub bytes: Range<usize>,
}

/// All uncompressed BCn mip payloads (inline and end-of-file) in a file.
pub fn bcn_mips(file: &[u8]) -> Result<Vec<BcnMip>> {
    let pkg = Package::parse(file)?;
    let (tex, _) = textures(file, &pkg);
    let mut out = Vec::new();
    for t in tex {
        let Some(kind) = Bcn::from_pixel_format(&t.texture.pixel_format) else {
            continue;
        };
        for m in t.texture.mips {
            if m.compressed() || m.payload.is_empty() {
                continue;
            }
            let blocks_x = (m.size_x as usize).div_ceil(4);
            let blocks_y = (m.size_y as usize).div_ceil(4);
            if m.payload.len() == blocks_x * blocks_y * kind.block_bytes() {
                out.push(BcnMip {
                    kind,
                    blocks_x,
                    bytes: m.payload,
                });
            }
        }
    }
    Ok(out)
}
