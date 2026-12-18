//! Two-tier storage: rewrite a store with another codec or block size, without the
//! original files. Ingest fast into a hot store, repack later into a cold one.

use std::path::Path;

use anyhow::{ensure, Result};
use rayon::prelude::*;

use crate::order::Touch;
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
    let all: Vec<usize> = (0..src.index().files.len()).collect();
    let mut w = Writer::create(dst, opts)?;
    if let Some((codec, block_size)) = hot_tier {
        w = w.with_hot_tier(codec, block_size)?;
    }
    if !trace.is_empty() {
        w.add_hot_from_store(src, trace)?;
    }
    w.add_from_store(src, &all)?;
    let report = w.finish()?;
    verify_repack(src, &Store::open(dst)?)?;
    Ok(report)
}

/// Check that `dst` holds exactly the files of `src` (same paths, sizes and hashes, in
/// the same order) and that every file in `dst` decodes to its recorded BLAKE3 hash.
pub fn verify_repack(src: &Store, dst: &Store) -> Result<()> {
    let (a, b) = (&src.index().files, &dst.index().files);
    ensure!(
        a.len() == b.len(),
        "file count differs: {} vs {}",
        a.len(),
        b.len()
    );
    (0..a.len())
        .into_par_iter()
        .map_init(Vec::new, |buf, i| -> Result<()> {
            let (x, y) = (&a[i], &b[i]);
            ensure!(
                x.path == y.path && x.size == y.size && x.hash == y.hash,
                "metadata differs for {}",
                x.path
            );
            ensure!(dst.verify_file(i, buf)?, "{} failed BLAKE3 check", y.path);
            Ok(())
        })
        .collect()
}

/// Check that every file in `store` decodes to its recorded BLAKE3 hash. Returns the
/// number of files checked.
pub fn verify_store(store: &Store) -> Result<u64> {
    let files = &store.index().files;
    (0..files.len())
        .into_par_iter()
        .map_init(Vec::new, |buf, i| -> Result<()> {
            ensure!(
                store.verify_file(i, buf)?,
                "{} failed BLAKE3 check",
                files[i].path
            );
            Ok(())
        })
        .collect::<Result<()>>()?;
    Ok(files.len() as u64)
}
