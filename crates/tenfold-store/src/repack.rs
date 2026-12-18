//! Two-tier storage: rewrite a store with another codec or block size, without the
//! original files. Ingest fast into a hot store, repack later into a cold one.

use std::path::Path;
use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use rayon::prelude::*;

use crate::exclude::Exclude;
use crate::order::Touch;
use crate::progress::{NoProgress, Reporter, Tracker};
use crate::unreal::transform::Choice;
use crate::write::{IngestReport, WriteOptions, Writer};
use crate::{Codec, Store};

/// Rewrite every file of `src` into a new store at `dst` (missing or empty), keeping
/// the file order, so an access-ordered store stays access-ordered. Each file is
/// checked against its BLAKE3 hash while read from `src`, and the finished store is
/// reopened and every file verified against the hash recorded in `src`.
pub fn repack(src: &Store, dst: &Path, opts: WriteOptions) -> Result<IngestReport> {
    repack_hot(src, dst, opts, &[])
}

/// [`repack`] with a hot pass first (see [`Writer::add_hot_from_store`]): the chunks
/// `trace` reads go to the start of the new store in trace order, then every file
/// follows in the source order. Pass the trace a hot store was built with to keep its
/// hot layout; a plain path list puts those files first, whole. An empty trace is a
/// plain repack.
pub fn repack_hot(
    src: &Store,
    dst: &Path,
    opts: WriteOptions,
    trace: &[Touch],
) -> Result<IngestReport> {
    repack_tiered(src, dst, opts, trace, None)
}

/// [`repack_hot`] with the hot pass stored in its own codec and block size (see
/// [`Writer::with_hot_tier`]): a fast hot set in front of a strongly compressed rest.
pub fn repack_tiered(
    src: &Store,
    dst: &Path,
    opts: WriteOptions,
    trace: &[Touch],
    hot_tier: Option<(Codec, usize)>,
) -> Result<IngestReport> {
    Ok(repack_with(src, dst, opts, trace, hot_tier, &Exclude::default(), None)?.ingest)
}

/// What [`repack_with`] did.
#[derive(Clone, Debug, Default)]
pub struct RepackReport {
    pub ingest: IngestReport,
    /// Source files left out by the exclude patterns, and their bytes.
    pub excluded_files: u64,
    pub excluded_bytes: u64,
}

/// [`repack_tiered`] leaving out the source files `exclude` matches (see
/// [`crate::exclude`]), with optional progress and cancel (see
/// [`Writer::with_progress`]; the final verify reports as "verify"). The new store is
/// built only from the kept files, chunked and packed again, so data that only excluded
/// files held is not in its packs at all; data a kept file shares with an excluded one
/// stays, as part of the kept file. Trace lines naming excluded files are ignored.
pub fn repack_with(
    src: &Store,
    dst: &Path,
    opts: WriteOptions,
    trace: &[Touch],
    hot_tier: Option<(Codec, usize)>,
    exclude: &Exclude,
    progress: Option<Arc<dyn Reporter>>,
) -> Result<RepackReport> {
    repack_opts(
        src,
        dst,
        opts,
        &RepackOptions {
            trace,
            hot_tier,
            exclude: exclude.clone(),
            progress,
            unreal: Choice::Off,
            slim_index: false,
        },
    )
}

/// Everything a repack can vary besides the write options.
#[derive(Clone, Default)]
pub struct RepackOptions<'a> {
    /// Hot pass first (see [`repack_hot`]); empty for none.
    pub trace: &'a [Touch],
    /// Codec and block size of the hot pass (see [`Writer::with_hot_tier`]).
    pub hot_tier: Option<(Codec, usize)>,
    /// Source files to leave out (see [`repack_with`]).
    pub exclude: Exclude,
    /// Progress and cancel (see [`Writer::with_progress`]).
    pub progress: Option<Arc<dyn Reporter>>,
    /// Store Unreal packages with the texture transform (see
    /// [`Writer::with_unreal_transform`]). The source store hands out original bytes
    /// whether or not it used the transform, so without this a repack of a transformed
    /// store writes those files untransformed and gives up the transform's saving.
    pub unreal: Choice,
    /// Write the new store's index in slim form (see [`Writer::with_slim_index`]).
    pub slim_index: bool,
}

/// [`repack_with`] with every option, including the Unreal texture transform.
pub fn repack_opts(
    src: &Store,
    dst: &Path,
    opts: WriteOptions,
    how: &RepackOptions<'_>,
) -> Result<RepackReport> {
    let RepackOptions {
        trace,
        hot_tier,
        exclude,
        progress,
        unreal,
        slim_index,
    } = how;
    let (trace, hot_tier, progress) = (*trace, *hot_tier, progress.clone());
    let files = &src.index().files;
    let kept: Vec<usize> = (0..files.len())
        .filter(|&i| !exclude.is_excluded(&files[i].path))
        .collect();
    let excluded_files = (files.len() - kept.len()) as u64;
    let excluded_bytes = files
        .iter()
        .filter(|f| exclude.is_excluded(&f.path))
        .fold(0u64, |a, f| a.saturating_add(f.size));
    let mut w = Writer::create(dst, opts)?
        .with_unreal(*unreal)
        .with_slim_index(*slim_index);
    if let Some((codec, block_size)) = hot_tier {
        w = w.with_hot_tier(codec, block_size)?;
    }
    if let Some(p) = &progress {
        w = w.with_progress(p.clone());
    }
    if !trace.is_empty() {
        w.add_hot_from_store_files(src, &kept, trace)?;
    }
    w.add_from_store(src, &kept)?;
    let ingest = w.finish()?;
    let reporter: &dyn Reporter = match &progress {
        Some(p) => &**p,
        None => &NoProgress,
    };
    verify_repack_files(src, &kept, &Store::open(dst)?, reporter)?;
    Ok(RepackReport {
        ingest,
        excluded_files,
        excluded_bytes,
    })
}

/// Check that `dst` holds exactly the files of `src` (same paths, sizes and hashes, in
/// the same order) and that every file in `dst` decodes to its recorded BLAKE3 hash.
pub fn verify_repack(src: &Store, dst: &Store) -> Result<()> {
    let all: Vec<usize> = (0..src.index().files.len()).collect();
    verify_repack_files(src, &all, dst, &NoProgress)
}

/// Check that `dst` holds exactly the files `kept` of `src` (indexes into its file
/// list; same paths, sizes and hashes, in that order) and that every file in `dst`
/// decodes to its recorded BLAKE3 hash. Progress phase "verify", cancel per file.
pub fn verify_repack_files(
    src: &Store,
    kept: &[usize],
    dst: &Store,
    progress: &dyn Reporter,
) -> Result<()> {
    let (a, b) = (&src.index().files, &dst.index().files);
    ensure!(
        kept.len() == b.len(),
        "file count differs: {} vs {}",
        kept.len(),
        b.len()
    );
    let total = b.iter().fold(0u64, |acc, f| acc.saturating_add(f.size));
    let tracker = Tracker::new(progress, "verify", total, b.len() as u64);
    (0..b.len())
        .into_par_iter()
        .map_init(Vec::new, |buf, i| -> Result<()> {
            tracker.check()?;
            let x = a.get(kept[i]).context("file index out of range")?;
            let y = &b[i];
            ensure!(
                x.path == y.path && x.size == y.size && x.hash == y.hash,
                "metadata differs for {}",
                x.path
            );
            dst.read_file_parts(i, buf, |part| {
                tracker.check()?;
                tracker.add(part.len() as u64, 0, Some(&y.path));
                Ok(())
            })?;
            tracker.add(0, 1, Some(&y.path));
            Ok(())
        })
        .collect::<Result<()>>()?;
    tracker.report(None);
    Ok(())
}

/// Check that every file in `store` decodes to its recorded BLAKE3 hash. Returns the
/// number of files checked.
pub fn verify_store(store: &Store) -> Result<u64> {
    verify_store_with(store, &NoProgress)
}

/// [`verify_store`] reporting progress (phase "verify") and stopping when `progress`
/// asks: cancel is checked before each file and each 32 MiB part, so it takes effect
/// within one part per worker thread, and returns [`crate::Cancelled`]. Files are read
/// in parts ([`Store::read_file_parts`]), so memory does not grow with file size.
pub fn verify_store_with(store: &Store, progress: &dyn Reporter) -> Result<u64> {
    let files = &store.index().files;
    let total = files.iter().fold(0u64, |a, f| a.saturating_add(f.size));
    let tracker = Tracker::new(progress, "verify", total, files.len() as u64);
    (0..files.len())
        .into_par_iter()
        .map_init(Vec::new, |buf, i| -> Result<()> {
            tracker.check()?;
            let name = files[i].path.as_str();
            store.read_file_parts(i, buf, |part| {
                tracker.check()?;
                tracker.add(part.len() as u64, 0, Some(name));
                Ok(())
            })?;
            tracker.add(0, 1, Some(name));
            Ok(())
        })
        .collect::<Result<()>>()?;
    tracker.report(None);
    Ok(files.len() as u64)
}
