//! Reusing an earlier download for an updated copy of the same game.
//!
//! After the owner updates a copy ([`crate::ops::update_copy`]), the new copy keeps
//! every pack of the old one, so a friend who downloaded the old copy needs only the
//! new and changed files, if the new copy goes into the old folder. Choosing that
//! folder wrongly would replace an unrelated download, so an offer is made only when
//! it is proven safe:
//!
//! - The link's copy has a lineage ([`tenfold_share::Lineage`], served next to its
//!   manifest) that belongs to its manifest and lists the earlier copy's identity as a
//!   predecessor. Shared bytes alone are never taken as proof.
//! - The earlier download is recorded as finished, is not the pending download, still
//!   holds that copy (its saved manifest has the recorded identity and every file the
//!   right size), and its game's top-level folders are among the new copy's.
//! - The folder is not redirected (no symbolic link or junction in its path or for its
//!   `packs` folder) and does not overlap a game folder installed into, a prepared
//!   copy, a prepared copy's game folder, or another download.
//! - Exactly one folder qualifies (more is ambiguous: no offer).
//!
//! The window offers it as an unchecked choice; [`crate::download::Download::set_reuse`]
//! pins it, and starting the download revalidates it ([`ReuseOffer::revalidate`]).
//! Everything downloaded is still checked against the new manifest by BLAKE3, so a
//! file that differs is downloaded again, never kept.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use tenfold_share::lineage::manifest_copy_id;
use tenfold_share::{read_manifest, Lineage, Manifest};
use tenfold_store::Reporter;

use crate::library::{overlaps, same_path};
use crate::settings::Settings;

/// A safe earlier download to put the new copy into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReuseOffer {
    /// The earlier download's folder.
    pub dir: PathBuf,
    /// The copy it holds (as recorded and found on disk).
    pub previous_copy: String,
    /// The copy the link gives.
    pub new_copy: String,
    /// Bytes of the new copy already there (same path and hash in the folder's
    /// manifest, file present with the right size).
    pub reusable_bytes: u64,
    /// Bytes still to download (`total_bytes - reusable_bytes`), before any file found
    /// damaged is downloaded again.
    pub remaining_bytes: u64,
    pub total_bytes: u64,
}

/// What the preview found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReusePreview {
    Offer(ReuseOffer),
    /// More than one earlier download qualifies: no offer (the new folder is used).
    Ambiguous {
        candidates: Vec<PathBuf>,
    },
    /// Nothing safe to reuse (no lineage, no proven predecessor, or the predecessor's
    /// folder failed a check).
    None,
}

/// Why a pinned offer no longer holds when the download starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReuseInvalid {
    /// The link now gives another copy than the one the offer was for.
    LinkChanged,
    /// The earlier folder is gone, or no longer holds the earlier copy complete.
    FolderChanged,
    /// The folder's path now goes through a link or junction.
    Redirected,
}

impl fmt::Display for ReuseInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ReuseInvalid::LinkChanged => {
                "The link now gives a different copy. Check the earlier download again \
                 before reusing it."
            }
            ReuseInvalid::FolderChanged => {
                "The earlier download changed or was removed, so it can't be reused. The \
                 download goes into a new folder."
            }
            ReuseInvalid::Redirected => {
                "The earlier download's folder now points somewhere else, so it can't be \
                 reused. The download goes into a new folder."
            }
        })
    }
}

impl std::error::Error for ReuseInvalid {}

impl ReuseOffer {
    /// Check again, just before starting, that the offer still holds for `manifest`
    /// (the link's copy as checked now): same new copy, folder not redirected, and the
    /// folder still holds the earlier copy complete.
    pub fn revalidate(&self, manifest: &Manifest) -> Result<(), ReuseInvalid> {
        if manifest_copy_id(manifest).as_deref() != Some(self.new_copy.as_str()) {
            return Err(ReuseInvalid::LinkChanged);
        }
        if redirected(&self.dir) {
            return Err(ReuseInvalid::Redirected);
        }
        if holds_complete(&self.dir, &self.previous_copy).is_none() {
            return Err(ReuseInvalid::FolderChanged);
        }
        Ok(())
    }
}

/// Fetch the link's lineage and preview reuse (network: run it on a job after the link
/// was checked). Any failure to get a lineage means no offer, never an error the
/// download depends on.
pub fn check_reuse(
    manifest_url: &str,
    settings: &Settings,
    manifest: &Manifest,
    progress: &dyn Reporter,
) -> Result<ReusePreview> {
    let lineage = match tenfold_share::fetch_lineage(
        manifest_url,
        manifest,
        &crate::ops::check_options(),
        progress,
    ) {
        Ok(l) => l,
        Err(e) if tenfold_store::is_cancelled(&e) => return Err(e),
        Err(_) => None,
    };
    Ok(reuse_preview(settings, manifest, lineage.as_ref()))
}

/// Read-only preview: which earlier download, if any, can safely hold the copy whose
/// manifest is `manifest` and lineage `lineage` (see the module docs).
pub fn reuse_preview(
    settings: &Settings,
    manifest: &Manifest,
    lineage: Option<&Lineage>,
) -> ReusePreview {
    let Some(lineage) = lineage.filter(|l| l.belongs_to(manifest)) else {
        return ReusePreview::None;
    };
    let Some(new_copy) = manifest_copy_id(manifest) else {
        return ReusePreview::None;
    };
    // Folders a reused download must stay clear of.
    let mut avoid: Vec<&Path> = Vec::new();
    for r in &settings.installs {
        avoid.push(&r.dest);
    }
    for r in &settings.prepared {
        avoid.push(&r.store);
        if let Some(s) = &r.source {
            avoid.push(s);
        }
    }
    if let Some(p) = &settings.packed_store {
        avoid.push(p);
    }
    if let Some(p) = &settings.download {
        avoid.push(&p.dir);
    }

    let mut offers: Vec<ReuseOffer> = Vec::new();
    for r in settings.downloads.iter().rev() {
        if r.finished.is_none() || r.copy_id.is_empty() || !lineage.descends_from(&r.copy_id) {
            continue;
        }
        if offers.iter().any(|o| same_path(&o.dir, &r.dir)) {
            continue;
        }
        let clashes = avoid.iter().any(|a| overlaps(a, &r.dir))
            || settings
                .downloads
                .iter()
                .any(|o| !same_path(&o.dir, &r.dir) && overlaps(&o.dir, &r.dir));
        if clashes || redirected(&r.dir) {
            continue;
        }
        let Some(have) = holds_complete(&r.dir, &r.copy_id) else {
            continue;
        };
        // Same game: its top-level folders are among the new copy's.
        let roots_ok = !lineage.roots.is_empty()
            && crate::ops::store_info(&r.dir).is_ok_and(|info| {
                !info.tops.is_empty() && info.tops.iter().all(|t| lineage.roots.contains(t))
            });
        if !roots_ok {
            continue;
        }
        let reusable = manifest
            .files
            .iter()
            .filter(|e| {
                have.files
                    .iter()
                    .any(|h| h.path == e.path && h.blake3 == e.blake3 && h.size == e.size)
            })
            .fold(0u64, |a, e| a.saturating_add(e.size));
        offers.push(ReuseOffer {
            dir: r.dir.clone(),
            previous_copy: r.copy_id.clone(),
            new_copy: new_copy.clone(),
            reusable_bytes: reusable,
            remaining_bytes: manifest.total_bytes.saturating_sub(reusable),
            total_bytes: manifest.total_bytes,
        });
    }
    match offers.len() {
        0 => ReusePreview::None,
        1 => ReusePreview::Offer(offers.remove(0)),
        _ => ReusePreview::Ambiguous {
            candidates: offers.into_iter().map(|o| o.dir).collect(),
        },
    }
}

/// The folder's saved manifest, if it is copy `id` with every listed file present at
/// its size.
fn holds_complete(dir: &Path, id: &str) -> Option<Manifest> {
    let m = read_manifest(dir).ok()?;
    if manifest_copy_id(&m).as_deref() != Some(id) {
        return None;
    }
    m.files
        .iter()
        .all(|e| crate::space::file_len(dir, &e.path) == Some(e.size))
        .then_some(m)
}

/// Whether `dir`, or its `packs` folder, is reached through a symbolic link or
/// junction: the folder itself is a link, or resolving the whole path gives another
/// path than the one written.
pub fn redirected(dir: &Path) -> bool {
    let Ok(abs) = std::path::absolute(dir) else {
        return true;
    };
    for p in [abs.clone(), abs.join("packs")] {
        match std::fs::symlink_metadata(&p) {
            // On Windows `is_symlink` is true for junctions too.
            Ok(m) if m.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) if p != abs => {}
            Err(_) => return true,
        }
    }
    match std::fs::canonicalize(&abs) {
        Ok(real) => !same_path(&strip_verbatim(&real), &abs),
        Err(_) => true,
    }
}

/// `\\?\C:\x` as `C:\x` (what `canonicalize` returns on Windows).
fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        Some(rest) => PathBuf::from(format!(r"\\{}", &rest[4..])),
        None => p.to_path_buf(),
    }
}
