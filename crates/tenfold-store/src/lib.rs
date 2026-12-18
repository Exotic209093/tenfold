//! tenfold-store: a content-addressed, deduplicating, compressed block store.
//!
//! Layout on disk:
//! ```text
//! <store>/index.bin        blocks, chunks and files (see `index`)
//! <store>/packs/00000.pack append-only compressed blocks
//! ```
//!
//! Write path: files are cut into content-defined chunks (FastCDC), each chunk is
//! named by its BLAKE3 hash and stored once. New chunks are packed into blocks of
//! ~256 KiB so neighbouring data compresses together, and blocks that do not shrink
//! are stored raw so they read at memory speed.

pub mod codec;
pub mod dedup;
pub mod dict;
pub mod exclude;
pub mod gc;
pub mod index;
pub mod io;
pub mod order;
pub mod progress;
pub mod read;
pub mod reader;
pub mod repack;
pub mod slim;
pub mod study;
pub mod tfz;
pub mod unreal;
pub mod update;
pub mod write;

use std::path::Path;

use anyhow::Result;
use walkdir::WalkDir;

pub use codec::Codec;
pub use exclude::Exclude;
pub use progress::{is_cancelled, Cancelled, NoProgress, Progress, Reporter};
pub use read::{clear_thread_caches, ReadMode, RestoreOptions, RestoreReport, Store};
pub use write::{IngestReport, WriteOptions, Writer};

/// A file found by `scan`, relative to the scanned root.
#[derive(Clone, Debug)]
pub struct SourceFile {
    /// Relative path with `/` separators.
    pub rel: String,
    pub size: u64,
    /// Modification time in nanoseconds since the Unix epoch (0 if unavailable).
    pub mtime: u64,
}

/// Order in which files are packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Group by extension: similar data shares blocks and compresses better.
    Extension,
    /// Keep directory order: better locality when reading one folder.
    Path,
}

/// List regular files under `root`. Returns the files and the number of entries that
/// were skipped (unreadable, or with a non-UTF-8 path).
pub fn scan(root: &Path, order: Order) -> Result<(Vec<SourceFile>, u64)> {
    let s = scan_excluding(root, order, &Exclude::default())?;
    Ok((s.files, s.skipped))
}

/// What [`scan_excluding`] found.
#[derive(Clone, Debug, Default)]
pub struct Scan {
    /// Files to store, in the requested order.
    pub files: Vec<SourceFile>,
    /// Entries skipped as unreadable or with a non-UTF-8 path.
    pub skipped: u64,
    /// Files the exclude patterns left out.
    pub excluded_files: u64,
    /// Bytes of those files.
    pub excluded_bytes: u64,
}

/// [`scan`] leaving out the files `exclude` matches (see [`exclude`]), counting them.
pub fn scan_excluding(root: &Path, order: Order, exclude: &Exclude) -> Result<Scan> {
    let mut out = Scan::default();
    for entry in WalkDir::new(root).follow_links(false) {
        let Ok(entry) = entry else {
            out.skipped += 1;
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root)?;
        let (Some(rel), Ok(meta)) = (rel.to_str(), entry.metadata()) else {
            out.skipped += 1;
            continue;
        };
        let rel = rel.replace('\\', "/");
        if exclude.is_excluded(&rel) {
            out.excluded_files += 1;
            out.excluded_bytes += meta.len();
            continue;
        }
        out.files.push(SourceFile {
            rel,
            size: meta.len(),
            mtime: mtime_nanos(&meta),
        });
    }
    match order {
        Order::Path => out.files.sort_by(|a, b| a.rel.cmp(&b.rel)),
        Order::Extension => out.files.sort_by(|a, b| {
            extension(&a.rel)
                .cmp(extension(&b.rel))
                .then_with(|| a.rel.cmp(&b.rel))
        }),
    }
    Ok(out)
}

/// Modification time of `meta` in nanoseconds since the Unix epoch, 0 if unavailable.
pub fn mtime_nanos(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

pub(crate) fn extension(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rsplit_once('.').map(|(_, e)| e).unwrap_or("")
}
