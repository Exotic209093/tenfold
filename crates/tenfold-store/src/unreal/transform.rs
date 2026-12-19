//! File-level reversible transform for UE4 packages: BCn texture mips stored at the end
//! of the file are rewritten in place as byte planes (see `bcn`).
//!
//! The transform keeps the file length and only touches bytes outside the header and
//! the export payloads, which are everything the parser reads. Applying and undoing it
//! therefore find the same regions, so no side information is needed beyond a flag
//! saying whether it was applied.
//!
//! Each rewritten mip is a [`Region`] and inverts on its own, so a reader can undo only
//! the mips a read overlaps. The region table is built from the header
//! (`total_header_size` bytes) and the payloads of the `Texture2D` exports only, never
//! from bulk data: [`region_table_from`] fetches just those bytes, and
//! [`region_table_head`] builds the table from the first bytes of a file when they reach
//! the end of the last texture export (in cooked packages the exports precede the bulk
//! data, so the untouched prefix is enough).

use std::ops::Range;

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;

use super::bcn::{self, Mode};
use super::bcnmodel;
use super::package::{parse_summary_head, Package};
use super::probe;
use super::texture::{self, Bcn, Location, Texture};

/// Transform id recorded in the store index: each mip stored as byte planes.
pub const ID: u8 = 1;
/// Transform id of the BCn context model: each mip stored as an arithmetic-coded
/// stream (`bcnmodel`) followed by zeros, same length (see [`Region::undo`]).
pub const ID_MODEL: u8 = 2;

/// First byte of a model-coded region; a region that does not start with it is the
/// original mip, stored as is because the stream would not fit.
const MODEL_TAG: u8 = 0xB2;
/// Tag and the 32-bit little-endian stream length.
const MODEL_HEADER: usize = 5;

/// Which transform a writer applies to Unreal packages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// Packages are stored as they are.
    #[default]
    Off,
    /// Transform [`ID`]: byte planes, a permutation that undoes at memory speed.
    Planes,
    /// Transform [`ID_MODEL`]: the BCn context model, much smaller and much slower to
    /// undo (a few MB/s per core); meant for cold and share-only stores.
    Model,
}

/// Whether `id` is a transform this version can undo (0 is no transform).
pub fn known(id: u8) -> bool {
    matches!(id, 0 | ID | ID_MODEL)
}

/// Mips smaller than this are left alone: no measurable gain, and they are cheap to skip.
const MIN_BYTES: usize = 4096;

/// Leading bytes fetched first to read the package summary; the summary is a few KiB,
/// and a larger one is fetched again in full (up to [`MAX_SUMMARY`]).
const SUMMARY_PROBE: usize = 64 * 1024;
/// Largest summary [`region_table_from`] reads; a larger one is an error.
const MAX_SUMMARY: usize = 16 << 20;

/// One rewritten mip: a range of the file and what it takes to invert it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub kind: Bcn,
    pub blocks_x: usize,
    /// File range of the mip; the transform keeps it in place and the same length.
    pub range: Range<usize>,
}

impl Region {
    /// Invert this region of a file stored with transform `id` ([`ID`] or
    /// [`ID_MODEL`]): `stored` is its transformed bytes (`range.len()` of them), `out`
    /// receives the original bytes (same length).
    pub fn undo(&self, id: u8, stored: &[u8], out: &mut [u8]) -> Result<()> {
        ensure!(
            stored.len() == self.range.len() && out.len() == self.range.len(),
            "unreal: region of {} bytes given {} and {}",
            self.range.len(),
            stored.len(),
            out.len()
        );
        match id {
            ID => bcn::inverse(self.kind, self.blocks_x, Mode::PLANES, stored, out),
            ID_MODEL => {
                if stored.first() != Some(&MODEL_TAG) {
                    out.copy_from_slice(stored);
                    return Ok(());
                }
                let head = stored
                    .get(1..MODEL_HEADER)
                    .context("unreal: model region shorter than its header")?;
                let len = u32::from_le_bytes(head.try_into()?) as usize;
                let end = MODEL_HEADER
                    .checked_add(len)
                    .filter(|&e| e <= stored.len())
                    .context("unreal: model stream longer than its region")?;
                ensure!(
                    stored[end..].iter().all(|&b| b == 0),
                    "unreal: model region padding is not zero"
                );
                bcnmodel::decode(self.kind, self.blocks_x, &stored[MODEL_HEADER..end], out)
            }
            _ => bail!("unreal: unknown transform {id}"),
        }
    }

    /// The model-coded form of this region's original bytes `mip`, or None when it
    /// cannot be stored that way (the stream does not fit and the mip starts with the
    /// tag, so it cannot be stored as is either). Checked by decoding it again.
    fn model(&self, mip: &[u8]) -> Option<Vec<u8>> {
        let stream = bcnmodel::encode(self.kind, self.blocks_x, mip);
        let out = if MODEL_HEADER + stream.len() <= mip.len() {
            let mut out = vec![0u8; mip.len()];
            out[0] = MODEL_TAG;
            out[1..MODEL_HEADER].copy_from_slice(&u32::try_from(stream.len()).ok()?.to_le_bytes());
            out[MODEL_HEADER..MODEL_HEADER + stream.len()].copy_from_slice(&stream);
            out
        } else if mip.first() != Some(&MODEL_TAG) {
            mip.to_vec()
        } else {
            return None;
        };
        let mut back = vec![0u8; mip.len()];
        (self.undo(ID_MODEL, &out, &mut back).is_ok() && back == mip).then_some(out)
    }
}

/// File types the transform may apply to.
pub fn eligible_path(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("");
    ext.eq_ignore_ascii_case("uasset") || ext.eq_ignore_ascii_case("umap")
}

/// The regions of a parsed package: uncompressed end-of-file BCn mips of at least
/// `MIN_BYTES` that are exactly one mip of blocks and overlap neither the header nor
/// any export, sorted and disjoint (a mip overlapping an earlier one is dropped).
fn select(pkg: &Package, textures: impl IntoIterator<Item = Texture>) -> Vec<Region> {
    let protected = |r: &Range<usize>| {
        r.start < pkg.summary.total_header_size
            || pkg
                .exports
                .iter()
                .any(|e| r.start < e.serial_offset + e.serial_size && e.serial_offset < r.end)
    };
    let mut out = Vec::new();
    for t in textures {
        let Some(kind) = Bcn::from_pixel_format(&t.pixel_format) else {
            continue;
        };
        for m in t.mips {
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

/// The end-of-file BCn mips of `file` that the transform rewrites, sorted and disjoint
/// (empty for anything that does not parse as a package). Depends only on bytes the
/// transform never changes. [`apply`] and [`undo`] use exactly this table.
pub fn region_table(file: &[u8]) -> Vec<Region> {
    let Ok(pkg) = Package::parse(file) else {
        return Vec::new();
    };
    let (textures, _) = probe::textures(file, &pkg);
    select(&pkg, textures.into_iter().map(|t| t.texture))
}

/// [`region_table`] of a `file_len`-byte file without the whole file: `read` returns the
/// bytes of a range of the file (transformed or not; only untouched bytes are asked
/// for). Reads the summary, the header and the payload of each `Texture2D` export,
/// never bulk data; in total at most `file_len` bytes plus the summary.
///
/// When this returns `Ok`, the table equals [`region_table`] of the whole file. An
/// `Err` means the table is not known (a read failed, or the package is damaged or laid
/// out so that the header alone does not hold its tables); callers then treat the file
/// as all-or-nothing. A file that is not a package at all is also an `Err`: callers
/// only ask about files the transform was applied to.
pub fn region_table_from(
    file_len: usize,
    read: &mut dyn FnMut(Range<usize>) -> Result<Vec<u8>>,
) -> Result<Vec<Region>> {
    table_from(file_len, SUMMARY_PROBE, read)
}

/// [`region_table_from`], reading the first `probe` bytes for the summary.
fn table_from(
    file_len: usize,
    probe: usize,
    read: &mut dyn FnMut(Range<usize>) -> Result<Vec<u8>>,
) -> Result<Vec<Region>> {
    // Summary: from a probe of the start, or again from more bytes if it is larger.
    let mut len = probe.clamp(1, SUMMARY_PROBE).min(file_len);
    let (summary, mut head) = loop {
        let head = read(0..len)?;
        ensure!(head.len() == len, "unreal: short read of the summary");
        match parse_summary_head(&head, file_len) {
            Ok(s) => break (s, head),
            Err(e) if len >= file_len || len >= MAX_SUMMARY => return Err(e),
            Err(_) => len = (len * 16).min(file_len).min(MAX_SUMMARY),
        }
    };
    let header = summary.total_header_size;
    if head.len() < header {
        head = read(0..header)?;
        ensure!(head.len() == header, "unreal: short read of the header");
    }
    head.truncate(header);
    let pkg = Package::parse_head(&head, file_len)?;
    drop(head);
    // Texture exports, each read on its own; overlapping or repeated exports cannot
    // make this read more than the file's size.
    let mut budget = file_len;
    let mut textures = Vec::new();
    for e in pkg.exports.iter().filter(|e| e.class_name == "Texture2D") {
        budget = budget
            .checked_sub(e.serial_size)
            .context("unreal: texture exports larger than the file")?;
        let end = e.serial_offset + e.serial_size; // checked against file_len by the parse
        let payload = read(e.serial_offset..end)?;
        ensure!(
            payload.len() == e.serial_size,
            "unreal: short read of an export"
        );
        // A texture that does not parse has no regions, as in `region_table`.
        if let Ok(t) = texture::parse_payload(
            &payload,
            e.serial_offset,
            file_len,
            pkg.summary.bulk_data_start,
        ) {
            textures.push(t);
        }
    }
    Ok(select(&pkg, textures))
}

/// [`region_table_from`] reading from `head`, the first bytes of a `file_len`-byte
/// file. An error if the table needs bytes past `head`.
pub fn region_table_head(head: &[u8], file_len: usize) -> Result<Vec<Region>> {
    table_from(
        file_len,
        head.len(),
        &mut |r: Range<usize>| match head.get(r.clone()) {
            Some(b) => Ok(b.to_vec()),
            None => bail!(
                "unreal: region table needs bytes {}..{} past the {}-byte head",
                r.start,
                r.end,
                head.len()
            ),
        },
    )
}

/// The bytes a read of `range` needs from the stored (transformed) file: `range`
/// widened to the full extent of every region it overlaps (a region inverts only as a
/// whole). `regions` is a region table (sorted, disjoint). The mount's hot list and the
/// ingest hot pass both use this, so they agree on what a range needs.
pub fn read_extent(regions: &[Region], range: Range<u64>) -> Range<u64> {
    if range.start >= range.end {
        return range;
    }
    let first = regions.partition_point(|r| r.range.end as u64 <= range.start);
    let last = regions.partition_point(|r| (r.range.start as u64) < range.end);
    let mut out = range;
    if first < last {
        out.start = out.start.min(regions[first].range.start as u64);
        out.end = out.end.max(regions[last - 1].range.end as u64);
    }
    out
}

/// Length of the start of a package that [`apply`] never changes, so a reader can serve
/// it from the transformed bytes without undoing anything: every rewritten mip is
/// end-of-file bulk data, at the summary's `bulk_data_start` or later. `head` is the
/// first bytes of the (transformed or not) file and `file_len` its full length. Returns
/// 0 when the summary is not readable from `head`.
pub fn untouched_prefix(head: &[u8], file_len: usize) -> usize {
    parse_summary_head(head, file_len).map_or(0, |s| s.bulk_data_start.min(file_len))
}

/// Rewrite the BCn texture mips of a package in place. Returns whether anything changed;
/// the caller records [`ID`] for the file only then. Non-packages are left untouched.
pub fn apply(file: &mut [u8]) -> bool {
    let regions = region_table(file);
    for r in &regions {
        let planes = bcn::forward(r.kind, r.blocks_x, Mode::PLANES, &file[r.range.clone()]);
        file[r.range.clone()].copy_from_slice(&planes);
    }
    !regions.is_empty()
}

/// Undo [`apply`] on a file it was applied to.
pub fn undo(file: &mut [u8]) -> Result<()> {
    for r in region_table(file) {
        let planes = file[r.range.clone()].to_vec();
        r.undo(ID, &planes, &mut file[r.range.clone()])?;
    }
    Ok(())
}

/// Apply the transform `choice` asks for in place and return the id to record for the
/// file (0: unchanged). [`Choice::Model`] falls back to [`ID`] when some region cannot
/// be model-coded, so a file always has one transform. Regions are coded in parallel.
pub fn apply_choice(file: &mut [u8], choice: Choice) -> u8 {
    match choice {
        Choice::Off => 0,
        Choice::Planes => {
            if apply(file) {
                ID
            } else {
                0
            }
        }
        Choice::Model => {
            let regions = region_table(file);
            if regions.is_empty() {
                return 0;
            }
            let coded: Option<Vec<Vec<u8>>> = regions
                .par_iter()
                .map(|r| r.model(&file[r.range.clone()]))
                .collect();
            match coded {
                Some(coded) => {
                    for (r, c) in regions.iter().zip(coded) {
                        file[r.range.clone()].copy_from_slice(&c);
                    }
                    ID_MODEL
                }
                None => apply_choice(file, Choice::Planes),
            }
        }
    }
}

/// Undo transform `id` (as recorded in the index: 0, [`ID`] or [`ID_MODEL`]) on a
/// whole file. Model regions are decoded in parallel.
pub fn undo_id(file: &mut [u8], id: u8) -> Result<()> {
    match id {
        0 => Ok(()),
        ID => undo(file),
        ID_MODEL => {
            let regions = region_table(file);
            // The regions are sorted and disjoint: split the file into one slice each.
            let mut parts = Vec::with_capacity(regions.len());
            let mut rest: &mut [u8] = file;
            let mut at = 0;
            for r in &regions {
                let (_, tail) = std::mem::take(&mut rest).split_at_mut(r.range.start - at);
                let (mid, tail) = tail.split_at_mut(r.range.len());
                parts.push((r, mid));
                rest = tail;
                at = r.range.end;
            }
            parts.into_par_iter().try_for_each(|(r, mid)| {
                let stored = mid.to_vec();
                r.undo(ID_MODEL, &stored, mid)
            })
        }
        _ => bail!("unreal: unknown transform {id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unreal::synth::{texture_package, textures_package, TextureSpec};

    fn spec(kind: Bcn, width: u32, height: u32, eof_mips: usize) -> TextureSpec {
        TextureSpec {
            kind,
            width,
            height,
            eof_mips,
        }
    }

    /// Every package layout the tests use: one texture of each kind and size the
    /// round-trip test covers, plus packages with several textures.
    fn packages() -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            for (w, h) in [(128u32, 128u32), (200, 72), (512, 64), (7, 5)] {
                for eof in [0usize, 1, 3, 20] {
                    out.push((
                        format!("{kind:?} {w}x{h} eof {eof}"),
                        texture_package(kind, w, h, eof, 5),
                    ));
                }
            }
        }
        out.push(("mixed".into(), mixed_package()));
        out.push((
            "same kind".into(),
            textures_package(&[spec(Bcn::Bc1, 128, 128, 2); 6], 3),
        ));
        out
    }

    /// Five textures of every kind, with tiny mips that stay untransformed in between.
    fn mixed_package() -> Vec<u8> {
        textures_package(
            &[
                spec(Bcn::Bc1, 256, 128, 3),
                spec(Bcn::Bc3, 128, 128, 2),
                spec(Bcn::Bc5, 64, 64, 1),
                spec(Bcn::Bc4, 512, 64, 4),
                spec(Bcn::Bc1, 7, 5, 1),
                spec(Bcn::Bc3, 200, 72, 20),
            ],
            21,
        )
    }

    #[test]
    fn table_from_the_untouched_prefix_equals_the_whole_file_table() {
        for (what, orig) in packages() {
            let mut moved = orig.clone();
            apply(&mut moved);
            for file in [&orig, &moved] {
                let whole = region_table(file);
                let len = file.len();
                assert_eq!(region_table_head(file, len).unwrap(), whole, "{what}");
                let prefix = untouched_prefix(file, len);
                assert!(prefix > 0, "{what}");
                let head = &file[..prefix];
                assert_eq!(region_table_head(head, len).unwrap(), whole, "{what}");
                // Past the first read (a fixed-size probe for the summary, which may run
                // into bulk data but is parsed only up to the summary's end), every
                // read lies outside every region.
                let mut reads = Vec::new();
                let table = region_table_from(len, &mut |r| {
                    reads.push(r.clone());
                    Ok(file[r].to_vec())
                })
                .unwrap();
                assert_eq!(table, whole, "{what}");
                assert_eq!(reads[0], 0..SUMMARY_PROBE.min(len), "{what}");
                for r in &reads[1..] {
                    assert!(
                        whole
                            .iter()
                            .all(|g| r.end <= g.range.start || g.range.end <= r.start),
                        "{what}: read {r:?}"
                    );
                }
            }
        }
        // The multi-texture packages really have several regions.
        assert!(region_table(&mixed_package()).len() >= 6);
    }

    #[test]
    fn each_region_inverts_on_its_own() {
        for (what, orig) in packages() {
            let mut file = orig.clone();
            apply(&mut file);
            let table = region_table_head(&file, file.len()).unwrap();
            let mut rebuilt = file.clone();
            for r in &table {
                let mut out = vec![0u8; r.range.len()];
                r.undo(ID, &file[r.range.clone()], &mut out).unwrap();
                assert_eq!(out, orig[r.range.clone()], "{what} {r:?}");
                rebuilt[r.range.clone()].copy_from_slice(&out);
                // Wrong lengths are an error, not a panic.
                assert!(r
                    .undo(ID, &file[r.range.start..r.range.end - 1], &mut out)
                    .is_err());
            }
            assert_eq!(rebuilt, orig, "{what}");
        }
    }

    #[test]
    fn model_regions_invert_on_their_own() {
        for (what, orig) in packages() {
            let mut file = orig.clone();
            let id = apply_choice(&mut file, Choice::Model);
            assert_eq!(file.len(), orig.len());
            let table = region_table_head(&file, file.len()).unwrap();
            assert_eq!(table, region_table(&orig), "{what}");
            if table.is_empty() {
                assert_eq!((id, &file), (0, &orig), "{what}");
                continue;
            }
            assert_eq!(id, ID_MODEL, "{what}");
            for r in &table {
                let mut out = vec![0u8; r.range.len()];
                r.undo(ID_MODEL, &file[r.range.clone()], &mut out).unwrap();
                assert_eq!(out, orig[r.range.clone()], "{what} {r:?}");
                // Coded, not stored as is: synthetic mips have smooth endpoints.
                assert_eq!(file[r.range.start], MODEL_TAG, "{what} {r:?}");
                assert!(r
                    .undo(ID_MODEL, &file[r.range.start..r.range.end - 1], &mut out)
                    .is_err());
            }
            let mut whole = file.clone();
            undo_id(&mut whole, id).unwrap();
            assert_eq!(whole, orig, "{what}");
        }
    }

    #[test]
    fn model_stores_noise_as_is_or_falls_back_to_planes() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut noise = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect()
        };
        let r = Region {
            kind: Bcn::Bc1,
            blocks_x: 16,
            range: 0..4096,
        };
        // Noise does not shrink: stored as is when its first byte is not the tag.
        let mut mip = noise(4096);
        mip[0] = !MODEL_TAG;
        assert_eq!(r.model(&mip).unwrap(), mip);
        let mut out = vec![0u8; 4096];
        r.undo(ID_MODEL, &mip, &mut out).unwrap();
        assert_eq!(out, mip);
        // ... and cannot be stored at all when it is.
        mip[0] = MODEL_TAG;
        assert!(r.model(&mip).is_none());
        // Such a mip in a package: the whole file falls back to the plane transform.
        let orig = texture_package(Bcn::Bc1, 256, 128, 3, 4);
        let regions = region_table(&orig);
        let mut file = orig.clone();
        let first = regions[0].range.clone();
        let mut bad = noise(first.len());
        bad[0] = MODEL_TAG;
        file[first.clone()].copy_from_slice(&bad);
        let with_noise = file.clone();
        assert_eq!(apply_choice(&mut file, Choice::Model), ID);
        undo_id(&mut file, ID).unwrap();
        assert_eq!(file, with_noise);
    }

    #[test]
    fn damaged_model_regions_never_panic() {
        let orig = mixed_package();
        let mut file = orig.clone();
        assert_eq!(apply_choice(&mut file, Choice::Model), ID_MODEL);
        let table = region_table(&file);
        let mut out = Vec::new();
        for r in &table {
            let good = &file[r.range.clone()];
            out.resize(good.len(), 0);
            let len = u32::from_le_bytes(good[1..5].try_into().unwrap()) as usize;
            // Padding that is not zero, or a stream longer than the region: an error.
            let mut bad = good.to_vec();
            *bad.last_mut().unwrap() = 1;
            assert!(r.undo(ID_MODEL, &bad, &mut out).is_err());
            for n in [u32::MAX, good.len() as u32] {
                let mut bad = good.to_vec();
                bad[1..5].copy_from_slice(&n.to_le_bytes());
                assert!(r.undo(ID_MODEL, &bad, &mut out).is_err());
            }
            // Any flipped byte of the stream: an error or wrong bytes, never a panic.
            for i in (0..5 + len).step_by(7) {
                let mut bad = good.to_vec();
                bad[i] ^= 0x5A;
                let _ = r.undo(ID_MODEL, &bad, &mut out);
            }
            // Truncated streams (the rest zero, as padding).
            for keep in [5, 6, 9, 5 + len / 2, 4 + len] {
                let mut bad = good.to_vec();
                bad[keep..].fill(0);
                let _ = r.undo(ID_MODEL, &bad, &mut out);
            }
            // An unknown transform id is an error.
            assert!(r.undo(3, good, &mut out).is_err());
        }
        assert!(undo_id(&mut file.clone(), 7).is_err());
    }

    #[test]
    fn read_extent_covers_every_overlapped_region() {
        let region = |range: Range<usize>| Region {
            kind: Bcn::Bc1,
            blocks_x: 1,
            range,
        };
        let t = [region(100..200), region(200..300), region(500..900)];
        for (read, want) in [
            (0..50, 0..50),
            (0..101, 0..200),
            (150..160, 100..200),
            (199..201, 100..300),
            (300..500, 300..500),
            (299..501, 200..900),
            (600..1000, 500..1000),
            (950..960, 950..960),
            (40..40, 40..40),
            (0..u64::MAX, 0..u64::MAX),
        ] {
            assert_eq!(read_extent(&t, read.clone()), want, "{read:?}");
        }
        assert_eq!(read_extent(&[], 5..9), 5..9);
    }

    #[test]
    fn damaged_or_short_heads_never_disagree() {
        let mut good = mixed_package();
        apply(&mut good);
        let whole = region_table(&good);
        let len = good.len();
        let needed = untouched_prefix(&good, len);
        for cut in [0, 4, 10, 100, 300, 600, needed / 2, needed - 1] {
            assert!(region_table_head(&good[..cut], len).is_err(), "cut {cut}");
        }
        // A wrong file length never panics; a longer one changes no bounds check.
        for bad_len in [0, 1, needed, len - 1] {
            let _ = region_table_head(&good, bad_len);
        }
        for longer in [len + 1, usize::MAX] {
            assert_eq!(region_table_head(&good, longer).unwrap(), whole);
        }
        // Flipped header and export bytes: an error, or exactly the whole-file table of
        // the damaged file.
        let pkg = Package::parse(&good).unwrap();
        let exports: Vec<usize> = pkg.exports.iter().map(|e| e.serial_offset).collect();
        let mut positions: Vec<usize> = (0..pkg.summary.total_header_size).collect();
        for e in exports {
            positions.extend(e..e + 120);
        }
        for i in positions {
            for mask in [0xA5u8, 0x80, 0x01] {
                let mut bad = good.clone();
                bad[i] ^= mask;
                let want = region_table(&bad);
                for head in [bad.len(), untouched_prefix(&bad, bad.len())] {
                    if let Ok(t) = region_table_head(&bad[..head], bad.len()) {
                        assert_eq!(t, want, "flip {i} mask {mask:#x} head {head}");
                    }
                }
            }
        }
    }

    #[test]
    fn hostile_counts_do_not_allocate_or_read_without_bound() {
        // Raise every count field in the summary: no panic, no huge reads.
        let good = mixed_package();
        let s = Package::parse(&good).unwrap().summary;
        for at in (0..s.name_offset.min(400)).step_by(4) {
            let mut bad = good.clone();
            bad[at..at + 4].copy_from_slice(&0x003F_FFFFi32.to_le_bytes());
            let mut total = 0usize;
            let _ = region_table_from(bad.len(), &mut |r| {
                total += r.len();
                bad.get(r).map(<[u8]>::to_vec).context("past end")
            });
            // Summary (probe, then at most once more), header, texture exports.
            assert!(total <= 4 * bad.len(), "field at {at}: {total}");
        }
    }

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
                    assert_eq!(region_table(&file), region_table(&orig));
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
