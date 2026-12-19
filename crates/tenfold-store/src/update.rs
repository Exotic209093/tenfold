//! Incremental update: bring a store in line with a changed source folder (a patched
//! game) by storing only what is new.
//!
//! Unchanged files keep their chunk lists. A file whose size and mtime match the index is
//! trusted without being read. Any other file is read and hashed: if the BLAKE3 matches
//! it is unchanged (only its mtime is refreshed), else it is chunked and only chunks the
//! store does not hold yet are appended, in new blocks in new pack files. Files that are
//! gone from the source are dropped from the index; their blocks stay until `gc`.
//!
//! Crash safety: new packs are written and fsynced first, then the new index replaces
//! the old one atomically (`index.prev` keeps the old one until the result has been
//! verified). A crash before the replace leaves the old index and store untouched; the
//! orphan packs are overwritten by the next run.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{ensure, Context, Result};

use crate::exclude::Exclude;
use crate::index::FileEntry;
use crate::progress::{self, Reporter, Tracker};
use crate::unreal::transform::Choice;
use crate::write::{
    cut, finish_commit, prepare_data, rollback_commit, Prepared, WriteOptions, Writer,
};
use crate::{scan_excluding, Order, Store};

#[derive(Clone, Copy, Debug, Default)]
pub struct UpdateOptions {
    /// Chunking, block size and codec for the new data. Use the values the store was
    /// built with so new chunks line up with the old ones.
    pub write: WriteOptions,
    /// Apply the Unreal package transform to new and changed files.
    pub unreal: Choice,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateReport {
    /// Files in the store after the update.
    pub files: u64,
    pub unchanged: u64,
    pub modified: u64,
    pub added: u64,
    pub removed: u64,
    /// Files that could not be read: existing ones are kept as they were, new ones skipped.
    pub unreadable: u64,
    /// Source bytes read (size+mtime matches are not read).
    pub bytes_reread: u64,
    /// Chunk bytes that were new to the store, before compression.
    pub new_unique_bytes: u64,
    pub new_blocks: u64,
    /// Compressed bytes appended in new pack files.
    pub new_pack_bytes: u64,
    /// Size of the new index (0 when nothing changed).
    pub index_bytes: u64,
    /// True when a new index was written.
    pub committed: bool,
    pub seconds: f64,
}

/// Update the store in `store` from the folder `src`. See the module docs.
pub fn update(store: &Path, src: &Path, opts: UpdateOptions) -> Result<UpdateReport> {
    update_with(store, src, opts, &Exclude::default(), None)
}

/// [`update`], leaving out the files `exclude` matches (as `ingest --exclude` did when
/// the store was made, so personal files stay out; a stored file that is excluded now
/// is removed from the index like a deleted one), with progress and cancel.
///
/// Progress phases: "update" (files read and chunked, as an ingest), then "verify"
/// (the new and changed files read back from the store). Cancel is checked before each
/// file in both phases. Cancelled before the commit, the store is untouched (new pack
/// files may stay behind unreferenced; the next update overwrites them); cancelled
/// while verifying, the previous index is restored. Either way the error is
/// [`crate::Cancelled`].
pub fn update_with(
    store: &Path,
    src: &Path,
    opts: UpdateOptions,
    exclude: &Exclude,
    progress: Option<Arc<dyn Reporter>>,
) -> Result<UpdateReport> {
    let t = Instant::now();
    // `Store::open` validates the index; the maps are dropped before anything is written.
    let before = Store::open(store)?.index().clone();
    let listing = scan_excluding(src, Order::Path, exclude)?;
    let (scanned, skipped) = (listing.files, listing.skipped);
    ensure!(
        skipped == 0,
        "{skipped} entries under {} could not be listed; refusing to update, since their files would be dropped",
        src.display()
    );

    let (w, old_files) = Writer::open_append(store, opts.write, before.clone())?;
    let mut w = w.with_unreal(opts.unreal);
    if let Some(p) = &progress {
        w = w.with_progress(p.clone());
    }
    let old_pos: HashMap<&str, usize> = old_files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), i))
        .collect();

    // Trust size+mtime; everything else is a candidate to read.
    let mut candidates = Vec::new();
    for f in &scanned {
        match old_pos.get(f.rel.as_str()) {
            Some(&i)
                if old_files[i].mtime != 0
                    && old_files[i].mtime == f.mtime
                    && old_files[i].size == f.size =>
            {
                w.keep_file(old_files[i].clone());
            }
            old => candidates.push((f, old.map(|&i| &old_files[i]))),
        }
    }

    let reread = AtomicU64::new(0);
    let unreadable = AtomicU64::new(0);
    let bounds = w.bounds();
    let unreal = w.unreal();
    let sizes: Vec<u64> = candidates.iter().map(|(f, _)| f.size).collect();
    w.add_batched("update", &sizes, |k| {
        let (f, old) = candidates[k];
        let Ok(data) = fs::read(src.join(&f.rel)) else {
            unreadable.fetch_add(1, Ordering::Relaxed);
            return Ok(old.map(|e| reuse(e, e.mtime)));
        };
        reread.fetch_add(data.len() as u64, Ordering::Relaxed);
        let Some(old) = old.filter(|e| e.size == data.len() as u64) else {
            return Ok(Some(prepare_data(
                f.rel.clone(),
                data,
                f.mtime,
                bounds,
                unreal,
            )));
        };
        let hash = *blake3::hash(&data).as_bytes();
        Ok(Some(if hash == old.hash {
            reuse(old, f.mtime)
        } else {
            cut(f.rel.clone(), data, hash, f.mtime, bounds, unreal)
        }))
    })?;

    // Keep the old order; new files go last, in path order.
    w.files_mut()
        .sort_by_key(|f| old_pos.get(f.path.as_str()).copied().unwrap_or(usize::MAX));

    let old_by_path: HashMap<&str, &FileEntry> =
        old_files.iter().map(|f| (f.path.as_str(), f)).collect();
    let mut report = UpdateReport {
        unreadable: unreadable.into_inner(),
        bytes_reread: reread.into_inner(),
        files: w.index().files.len() as u64,
        ..UpdateReport::default()
    };
    let mut to_verify = HashSet::new();
    let mut kept = HashSet::new();
    for f in &w.index().files {
        kept.insert(f.path.as_str());
        match old_by_path.get(f.path.as_str()) {
            None => {
                report.added += 1;
                to_verify.insert(f.path.clone());
            }
            Some(o) if o.hash != f.hash => {
                report.modified += 1;
                to_verify.insert(f.path.clone());
            }
            Some(_) => report.unchanged += 1,
        }
    }
    report.removed = old_files
        .iter()
        .filter(|f| !kept.contains(f.path.as_str()))
        .count() as u64;

    if *w.index() == before {
        report.seconds = t.elapsed().as_secs_f64();
        return Ok(report);
    }

    let done = w.commit()?;
    report.committed = true;
    report.new_unique_bytes = done.unique_bytes;
    report.new_blocks = done.blocks;
    report.new_pack_bytes = done.pack_bytes;
    report.index_bytes = done.index_bytes;
    let quiet: Arc<dyn Reporter> = Arc::new(progress::NoProgress);
    let reporter = progress.unwrap_or(quiet);
    if let Err(e) = verify_changed(store, &to_verify, &*reporter) {
        rollback_commit(store)?;
        return Err(e.context("update rolled back to the previous index"));
    }
    finish_commit(store)?;
    report.seconds = t.elapsed().as_secs_f64();
    Ok(report)
}

/// An unchanged file that is kept as is, with a refreshed mtime.
fn reuse(entry: &FileEntry, mtime: u64) -> Prepared {
    Prepared {
        rel: entry.path.clone(),
        data: Vec::new(),
        hash: entry.hash,
        transform: entry.transform,
        mtime,
        chunks: Vec::new(),
        reuse: Some(entry.clone()),
    }
}

/// Open the updated store and check that each of `paths` reads back to its hash
/// (progress phase "verify", cancel checked before each file).
fn verify_changed(store: &Path, paths: &HashSet<String>, reporter: &dyn Reporter) -> Result<()> {
    let s = Store::open(store)?;
    let found: Vec<usize> = paths
        .iter()
        .map(|p| {
            s.find(p)
                .with_context(|| format!("{p} missing after update"))
        })
        .collect::<Result<_>>()?;
    let total = found.iter().map(|&i| s.index().files[i].size).sum();
    let tracker = Tracker::new(reporter, "verify", total, found.len() as u64);
    let mut buf = Vec::new();
    for i in found {
        tracker.check()?;
        let f = &s.index().files[i];
        ensure!(
            s.verify_file(i, &mut buf)?,
            "{} failed BLAKE3 check",
            f.path
        );
        tracker.add(f.size, 1, Some(&f.path));
    }
    tracker.report(None);
    Ok(())
}
