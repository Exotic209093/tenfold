//! Convert a store's index to the slim form (format 5, see [`Index::make_slim`]) in
//! place, without touching the packs.
//!
//! Crash safety: the slim index is written and fsynced as `index.tmp`, the current one is
//! copied to `index.prev`, then `index.tmp` replaces `index.bin` atomically (the same
//! [`commit_index`] that `update` and `gc` use). The store is then reopened and its index
//! compared with the expected one (and, with `verify`, every file decoded and checked
//! against its BLAKE3); on any failure `index.prev` is put back. `index.prev` is removed
//! only after that. A crash at any point leaves either the old or the new index in
//! `index.bin`, and both open.

use std::fs;
use std::path::Path;
use std::time::Instant;

use anyhow::{ensure, Result};

use crate::index::Index;
use crate::repack::verify_store;
use crate::write::{commit_index, finish_commit, rollback_commit};
use crate::Store;

#[derive(Clone, Debug, Default)]
pub struct SlimReport {
    /// `index.bin` bytes before and after.
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// The index was slim already; nothing was written.
    pub already_slim: bool,
    /// Files decoded and checked (0 without `verify`).
    pub files_verified: u64,
    pub seconds: f64,
}

/// Rewrite the index of the store in `dir` in slim form. See the module docs.
pub fn make_slim(dir: &Path, verify: bool) -> Result<SlimReport> {
    let t = Instant::now();
    let bytes_before = fs::metadata(dir.join("index.bin"))?.len();
    let mut index: Index = Store::open(dir)?.index().clone();
    let mut report = SlimReport {
        bytes_before,
        bytes_after: bytes_before,
        ..SlimReport::default()
    };
    if index.slim {
        report.already_slim = true;
        report.seconds = t.elapsed().as_secs_f64();
        return Ok(report);
    }
    index.make_slim();
    report.bytes_after = commit_index(dir, &index)?;
    let checked = (|| -> Result<u64> {
        let s = Store::open(dir)?;
        ensure!(
            *s.index() == index,
            "the slim index does not read back as written"
        );
        if verify {
            verify_store(&s)
        } else {
            Ok(0)
        }
    })();
    match checked {
        Ok(n) => report.files_verified = n,
        Err(e) => {
            rollback_commit(dir)?;
            return Err(e.context("rolled back to the previous index"));
        }
    }
    finish_commit(dir)?;
    report.seconds = t.elapsed().as_secs_f64();
    Ok(report)
}
