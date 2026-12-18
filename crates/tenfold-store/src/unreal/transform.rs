//! File-level reversible transform for UE4 packages: BCn texture mips stored at the end
//! of the file are rewritten in place as byte planes (see `bcn`).
//!
//! The transform keeps the file length and only touches bytes outside the header and
//! the export payloads, which are everything the parser reads. Applying and undoing it
//! therefore find the same regions, so no side information is needed beyond a flag
//! saying whether it was applied.

use std::ops::Range;

use anyhow::Result;

use super::bcn::{self, Mode};
use super::package::Package;
use super::probe;
use super::texture::{Bcn, Location};

/// Transform id recorded in the store index.
pub const ID: u8 = 1;

/// Mips smaller than this are left alone: no measurable gain, and they are cheap to skip.
const MIN_BYTES: usize = 4096;

struct Region {
    kind: Bcn,
    blocks_x: usize,
    range: Range<usize>,
}

/// File types the transform may apply to.
pub fn eligible_path(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("");
    ext.eq_ignore_ascii_case("uasset") || ext.eq_ignore_ascii_case("umap")
}

/// The end-of-file BCn mips of `file` that the transform rewrites, sorted and disjoint.
/// Depends only on bytes the transform never changes.
fn regions(file: &[u8]) -> Vec<Region> {
    let Ok(pkg) = Package::parse(file) else {
        return Vec::new();
    };
    let (textures, _) = probe::textures(file, &pkg);
    let protected = |r: &Range<usize>| {
        r.start < pkg.summary.total_header_size
            || pkg
                .exports
                .iter()
                .any(|e| r.start < e.serial_offset + e.serial_size && e.serial_offset < r.end)
    };
    let mut out = Vec::new();
    for t in textures {
        let Some(kind) = Bcn::from_pixel_format(&t.texture.pixel_format) else {
            continue;
        };
        for m in t.texture.mips {
            let (bx, by) = (
                (m.size_x as usize).div_ceil(4),
                (m.size_y as usize).div_ceil(4),
            );
            let exact = m.payload.len() == bx * by * kind.block_bytes();
            if m.location == Location::EndOfFile
                && !m.compressed()
                && exact
                && m.payload.len() >= MIN_BYTES
                && !protected(&m.payload)
            {
                out.push(Region {
                    kind,
                    blocks_x: bx,
                    range: m.payload,
                });
            }
        }
    }
    out.sort_by_key(|r| r.range.start);
    let mut end = 0;
    out.retain(|r| {
        let keep = r.range.start >= end;
        if keep {
            end = r.range.end;
        }
        keep
    });
    out
}

/// Length of the start of a package that [`apply`] never changes, so a reader can serve
/// it from the transformed bytes without undoing anything: every rewritten mip is
/// end-of-file bulk data, at the summary's `bulk_data_start` or later. `head` is the
/// first bytes of the (transformed or not) file and `file_len` its full length. Returns
/// 0 when the summary is not readable from `head`.
pub fn untouched_prefix(head: &[u8], file_len: usize) -> usize {
    super::package::parse_summary_head(head, file_len)
        .map_or(0, |s| s.bulk_data_start.min(file_len))
}

/// Rewrite the BCn texture mips of a package in place. Returns whether anything changed;
/// the caller records [`ID`] for the file only then. Non-packages are left untouched.
pub fn apply(file: &mut [u8]) -> bool {
    let regions = regions(file);
    for r in &regions {
        let planes = bcn::forward(r.kind, r.blocks_x, Mode::PLANES, &file[r.range.clone()]);
        file[r.range.clone()].copy_from_slice(&planes);
    }
    !regions.is_empty()
}

/// Undo [`apply`] on a file it was applied to.
pub fn undo(file: &mut [u8]) -> Result<()> {
    for r in regions(file) {
        let planes = file[r.range.clone()].to_vec();
        bcn::inverse(
            r.kind,
            r.blocks_x,
            Mode::PLANES,
            &planes,
            &mut file[r.range],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unreal::synth::texture_package;

    #[test]
    fn round_trips_every_format_and_layout() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            for (w, h) in [(128u32, 128u32), (200, 72), (512, 64), (7, 5)] {
                for eof in [0usize, 1, 3, 20] {
                    let orig = texture_package(kind, w, h, eof, 5);
                    let mut file = orig.clone();
                    let changed = apply(&mut file);
                    assert_eq!(file.len(), orig.len());
                    assert_eq!(changed, file != orig, "{kind:?} {w}x{h} eof {eof}");
                    if w >= 128 && eof > 0 {
                        assert!(changed, "{kind:?} {w}x{h} eof {eof}");
                    }
                    // Header and exports are untouched, so the same regions are found.
                    assert_eq!(regions(&file).len(), regions(&orig).len());
                    undo(&mut file).unwrap();
                    assert_eq!(file, orig, "{kind:?} {w}x{h} eof {eof}");
                }
            }
        }
    }

    #[test]
    fn non_packages_and_damaged_packages_are_left_alone() {
        let mut junk: Vec<u8> = (0..5000u32).map(|i| (i * 31 % 251) as u8).collect();
        let copy = junk.clone();
        assert!(!apply(&mut junk));
        assert_eq!(junk, copy);
        undo(&mut junk).unwrap();
        assert_eq!(junk, copy);

        let good = texture_package(Bcn::Bc3, 128, 128, 4, 9);
        for cut in [0, 10, 100, 300, 600, good.len() / 2, good.len() - 1] {
            let mut part = good[..cut].to_vec();
            let before = part.clone();
            let changed = apply(&mut part);
            undo(&mut part).unwrap();
            assert_eq!(part, before, "cut {cut} changed {changed}");
        }
        // Flipping header bytes must never panic.
        let export_start = Package::parse(&good).unwrap().exports[0].serial_offset;
        for i in (0..400).chain(export_start..export_start + 300) {
            let mut bad = good.clone();
            bad[i] ^= 0xA5;
            let before = bad.clone();
            apply(&mut bad);
            undo(&mut bad).unwrap();
            assert_eq!(bad, before, "flip {i}");
        }
    }

    #[test]
    fn untouched_prefix_covers_only_unchanged_bytes() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc5] {
            let orig = texture_package(kind, 256, 128, 5, 11);
            let mut file = orig.clone();
            assert!(apply(&mut file));
            let first_change = orig.iter().zip(&file).position(|(a, b)| a != b).unwrap();
            for head in [file.len(), 4096.min(file.len())] {
                let p = untouched_prefix(&file[..head], file.len());
                assert!(p > 0 && p <= first_change, "{kind:?} head {head}: {p}");
                assert_eq!(p, untouched_prefix(&orig[..head], orig.len()));
            }
        }
        // Not a package, or too little of it: nothing is known to be untouched.
        assert_eq!(untouched_prefix(&[0u8; 64], 1 << 20), 0);
        let pkg = texture_package(Bcn::Bc1, 128, 128, 2, 1);
        assert_eq!(untouched_prefix(&pkg[..16], pkg.len()), 0);
    }

    #[test]
    fn transformed_textures_compress_smaller() {
        let orig = texture_package(Bcn::Bc3, 256, 256, 6, 3);
        let mut file = orig.clone();
        assert!(apply(&mut file));
        let plain = probe::compressed_size(&orig, 5);
        let planar = probe::compressed_size(&file, 5);
        assert!(planar < plain, "{planar} !< {plain}");
    }

    /// Real-file check: `TENFOLD_UNREAL_FILE=<path to .uasset/.umap> cargo test --release
    /// -p tenfold-store --lib real_file -- --ignored --nocapture`
    #[test]
    #[ignore = "needs TENFOLD_UNREAL_FILE"]
    fn real_file_round_trips() {
        let Ok(path) = std::env::var("TENFOLD_UNREAL_FILE") else {
            return;
        };
        let orig = std::fs::read(path).unwrap();
        let mut file = orig.clone();
        let changed = apply(&mut file);
        println!("changed: {changed}");
        undo(&mut file).unwrap();
        assert_eq!(file, orig);
    }
}
