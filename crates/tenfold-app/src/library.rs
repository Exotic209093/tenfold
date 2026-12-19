//! What this PC has: copies prepared here, downloads in progress and finished, and
//! games installed from them; and what the window should show when it opens.
//!
//! The records live in the settings file ([`Settings::prepared`],
//! [`Settings::downloads`], [`Settings::installs`]) and are added by the screens when
//! work starts and finishes (`record_*` below). [`library`] lists them with cheap
//! checks only: whether each folder exists and whether the files a copy's manifest
//! lists are there with the right sizes. Nothing but small index files is hashed, so
//! listing a library of tens of gigabytes stays quick, and "looks intact" means "the
//! right files with the right sizes": the Check files screen is what reads every byte.
//!
//! Records hold paths and copy identities ([`copy_id`]), never share links: a link
//! grants access to the owner's copy, so it lives only in the pending download it is
//! needed to resume ([`PendingDownload`]) and is dropped once that download finishes.
//!
//! Removing an entry ([`Settings::forget`]) only edits the list. Deleting a
//! downloaded copy's files is [`crate::ops::delete_download`], a separate, explicit
//! operation.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tenfold_share::manifest::MANIFEST_NAME;
use tenfold_share::read_manifest;
use tenfold_store::RestoreReport;

use crate::ops::{CleanPlan, Cleaned, PackPlan, Packed};
use crate::presets::Preset;
use crate::settings::{valid_path, PendingDownload, Settings, Unknown, MAX_RECORDS};

/// Seconds since 1970 (0 if the clock is before it).
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Largest `index.bin` [`copy_id`] hashes to identify a copy that has no manifest, so
/// that a listing stays cheap. [`index_id`] has no such limit.
const MAX_ID_HASH: u64 = 256 << 20;

#[cfg(test)]
thread_local! {
    static TEST_ID_HASH_CAP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The limit [`copy_id`] hashes up to: [`MAX_ID_HASH`], or a smaller one a test set on
/// its own thread ([`with_id_hash_cap`]), so an index "larger than the cap" needs no
/// hundreds of megabytes.
fn id_hash_cap() -> u64 {
    #[cfg(test)]
    if let Some(cap) = TEST_ID_HASH_CAP.with(std::cell::Cell::get) {
        return cap;
    }
    MAX_ID_HASH
}

/// Run `f` with [`copy_id`]'s hash limit set to `cap` on this thread.
#[cfg(test)]
pub(crate) fn with_id_hash_cap<T>(cap: u64, f: impl FnOnce() -> T) -> T {
    let before = TEST_ID_HASH_CAP.with(|c| c.replace(Some(cap)));
    let out = f();
    TEST_ID_HASH_CAP.with(|c| c.set(before));
    out
}

/// Identity of a copy: the BLAKE3 of its `index.bin` (64 hex digits), as its manifest
/// lists it, or computed from the file when there is no readable manifest and the
/// index is at most 256 MiB (a cheap check; larger gives `None`). `None` when the
/// folder holds no readable index. Two folders with the same id hold the same game
/// copy; a folder whose id changed holds another one.
pub fn copy_id(store: &Path) -> Option<String> {
    if let Some(id) = read_manifest(store)
        .ok()
        .and_then(|m| tenfold_share::lineage::manifest_copy_id(&m))
    {
        return Some(id);
    }
    hash_index(store, Some(id_hash_cap()))
}

/// The BLAKE3 of the copy's `index.bin` itself (64 hex digits), whatever its manifest
/// lists: what a copy holds now, also while its file list is out of date (an update
/// committed, its file list not yet written). Hashes the whole file, whatever its
/// size (a large game's index is hundreds of megabytes): call it on a job, never on
/// the window thread. `None` without a readable index.
pub fn index_id(store: &Path) -> Option<String> {
    hash_index(store, None)
}

/// BLAKE3 of `index.bin`, streamed; `None` when unreadable or larger than `cap`.
fn hash_index(store: &Path, cap: Option<u64>) -> Option<String> {
    let mut f = std::fs::File::open(store.join("index.bin")).ok()?;
    if let Some(cap) = cap {
        if f.metadata().ok()?.len() > cap {
            return None;
        }
    }
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut read = 0u64;
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                read += n as u64;
                if cap.is_some_and(|cap| read > cap) {
                    // It grew past the limit while being read.
                    return None;
                }
                h.update(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(tenfold_share::manifest::to_hex(h.finalize().as_bytes()))
}

fn valid_id(id: &str) -> bool {
    id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A copy prepared on this PC (from a game folder, or from another copy).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedRecord {
    pub store: PathBuf,
    /// The game folder it was made from; `None` when made from another copy whose game
    /// folder is not recorded.
    #[serde(default)]
    pub source: Option<PathBuf>,
    /// The leave-out patterns used (needed again to update it after a patch).
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub preset: Preset,
    /// Made with the Unreal texture transform.
    #[serde(default)]
    pub unreal: bool,
    #[serde(default)]
    pub created: u64,
    /// Last updated after a patch ([`crate::ops::update_copy`]).
    #[serde(default)]
    pub updated: Option<u64>,
    /// The [`copy_id`] of the copy as tenfold last made or updated it: a copy whose id
    /// differs now was changed by something else, and is not updated in place.
    #[serde(default)]
    pub copy_id: String,
    /// `exclude` is every pattern this copy's data was ever filtered with: true for a
    /// copy prepared from a game folder here, and for one cleaned from such a copy.
    /// False (the default, also for records from before this was kept) means the
    /// history is unknown, so an update could add files that were left out before.
    #[serde(default)]
    pub exclusions_complete: bool,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl PreparedRecord {
    pub(crate) fn is_valid(&self) -> bool {
        valid_path(&self.store).is_ok()
            && self.source.as_deref().is_none_or(|s| valid_path(s).is_ok())
            && self.exclude.len() <= 10_000
            && self.exclude.iter().all(|p| p.len() <= 4096)
            && valid_id(&self.copy_id)
    }
}

/// A download started on this PC. It holds no link (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub dir: PathBuf,
    /// The copy this folder holds, or, while unfinished, the copy it is being
    /// downloaded to hold ("" when not known).
    #[serde(default)]
    pub copy_id: String,
    #[serde(default)]
    pub started: u64,
    /// When all files were in and checked; `None` while unfinished.
    #[serde(default)]
    pub finished: Option<u64>,
    /// Started in an earlier download's folder (**Use earlier download**): the bytes of
    /// this copy that were already there. `None` for an ordinary download, and when an
    /// older settings file has no value or one that isn't a number (lenient: the record
    /// stays).
    #[serde(
        default,
        deserialize_with = "lenient_bytes",
        skip_serializing_if = "Option::is_none"
    )]
    pub reused_bytes: Option<u64>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// A byte count, or `None` for anything that isn't one.
fn lenient_bytes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let v = <serde_json::Value as serde::Deserialize>::deserialize(d)?;
    Ok(v.as_u64())
}

impl DownloadRecord {
    pub(crate) fn is_valid(&self) -> bool {
        valid_path(&self.dir).is_ok() && valid_id(&self.copy_id)
    }
}

/// An install of a downloaded copy into a game folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// The downloaded copy installed from.
    pub store: PathBuf,
    /// Its [`copy_id`] when the install started ("" if it could not be read: such a
    /// record is never continued automatically).
    #[serde(default)]
    pub copy_id: String,
    /// The game folder installed into.
    pub dest: PathBuf,
    #[serde(default)]
    pub started: u64,
    /// When it finished; `None`: started and not finished (stopped, failed or the app
    /// closed).
    #[serde(default)]
    pub finished: Option<u64>,
    /// Game files and bytes the finished install holds.
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl InstallRecord {
    pub(crate) fn is_valid(&self) -> bool {
        valid_path(&self.store).is_ok() && valid_path(&self.dest).is_ok() && valid_id(&self.copy_id)
    }
}

/// Whether two paths name the same folder, as far as can be told without touching the
/// disk: equal, or on Windows equal ignoring case and `/` versus `\`.
pub fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if cfg!(windows) {
        return norm(a) == norm(b);
    }
    false
}

/// A path as text for comparing: on Windows lower case with `\` separators; no
/// trailing separator.
fn norm(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    } else {
        s.trim_end_matches('/').to_string()
    }
}

/// Whether `a` and `b` are the same folder or one is inside the other (compared as
/// text, like [`same_path`]).
pub fn overlaps(a: &Path, b: &Path) -> bool {
    let (a, b) = (norm(a), norm(b));
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let inside = |x: &str, y: &str| {
        x == y || (x.starts_with(y) && x[y.len()..].starts_with(sep)) || y.is_empty()
    };
    inside(&a, &b) || inside(&b, &a)
}

/// Push `item` and keep only the newest [`MAX_RECORDS`].
fn push_capped<T>(list: &mut Vec<T>, item: T) {
    list.push(item);
    if list.len() > MAX_RECORDS {
        let extra = list.len() - MAX_RECORDS;
        list.drain(..extra);
    }
}

// ---------------------------------------------------------------------------- Recording

impl Settings {
    /// A copy was prepared from a game folder (call when [`crate::ops::pack`]
    /// succeeds). Its exclusion history is complete. Also makes it the copy offered on
    /// the Share screen.
    pub fn record_prepared(&mut self, plan: &PackPlan, _packed: &Packed) {
        self.prepared.retain(|r| !same_path(&r.store, &plan.store));
        push_capped(
            &mut self.prepared,
            PreparedRecord {
                store: plan.store.clone(),
                source: Some(plan.src.clone()),
                exclude: plan.exclude.clone(),
                preset: plan.preset,
                unreal: plan.unreal,
                created: now_secs(),
                updated: None,
                copy_id: copy_id(&plan.store).unwrap_or_default(),
                exclusions_complete: true,
                unknown: Unknown::default(),
            },
        );
        self.packed_store = Some(plan.store.clone());
    }

    /// A copy was made from another copy ([`crate::ops::clean`] succeeded). It
    /// inherits the game folder and patterns of the copy it came from when that copy is
    /// recorded and unchanged since; then its history is complete (the source's patterns
    /// plus the new ones), otherwise unknown.
    pub fn record_cleaned(&mut self, plan: &CleanPlan, cleaned: &Cleaned) {
        let src_id = copy_id(&plan.src);
        let parent = self
            .prepared
            .iter()
            .rev()
            .find(|r| {
                same_path(&r.store, &plan.src)
                    && !r.copy_id.is_empty()
                    && src_id.as_deref() == Some(r.copy_id.as_str())
            })
            .cloned();
        let mut exclude = parent
            .as_ref()
            .map(|r| r.exclude.clone())
            .unwrap_or_default();
        for p in &plan.exclude {
            if !exclude.contains(p) {
                exclude.push(p.clone());
            }
        }
        self.prepared.retain(|r| !same_path(&r.store, &plan.dst));
        push_capped(
            &mut self.prepared,
            PreparedRecord {
                store: plan.dst.clone(),
                source: parent.as_ref().and_then(|r| r.source.clone()),
                exclude,
                preset: plan.preset,
                unreal: cleaned.unreal,
                created: now_secs(),
                updated: None,
                copy_id: copy_id(&plan.dst).unwrap_or_default(),
                exclusions_complete: parent.is_some_and(|r| r.exclusions_complete),
                unknown: Unknown::default(),
            },
        );
        self.packed_store = Some(plan.dst.clone());
    }

    /// This app's update of a prepared copy committed (reported by
    /// [`crate::ops::update_copy_with`] as soon as the new index is in place, before the
    /// file list is written): the record takes the identity the update produced, but
    /// only if it still holds the identity the update started from. Never the identity
    /// found on disk. Returns whether the record changed.
    pub fn record_updated(&mut self, c: &crate::ops::Committed) -> bool {
        let Some(r) = self
            .prepared
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.store, &c.store))
        else {
            return false;
        };
        if r.copy_id != c.from || c.to.is_empty() {
            return false;
        }
        r.updated = Some(now_secs());
        r.copy_id = c.to.clone();
        true
    }

    /// A download started (or resumed) into `dir`, to hold the copy `copy` (its id
    /// from the checked manifest: [`tenfold_share::lineage::manifest_copy_id`]). Kept
    /// so that resuming later notices when the link now gives another copy.
    pub fn record_download_started(&mut self, dir: &Path, copy: Option<&str>) {
        let copy = copy.filter(|c| valid_id(c)).unwrap_or("").to_string();
        if let Some(r) = self
            .downloads
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.dir, dir))
        {
            // Another copy started here without reusing: no longer a reuse download.
            if r.copy_id != copy {
                r.reused_bytes = None;
            }
            r.copy_id = copy;
            r.finished = None;
            return;
        }
        push_capped(
            &mut self.downloads,
            DownloadRecord {
                dir: dir.to_path_buf(),
                copy_id: copy,
                started: now_secs(),
                finished: None,
                reused_bytes: None,
                unknown: Unknown::default(),
            },
        );
    }

    /// The download recorded in `dir` started from an earlier download's files:
    /// `bytes` of its copy were already there (call after
    /// [`Settings::record_download_started`]). Kept with the record, so Install and the
    /// finished line say so after a restart too.
    pub fn record_download_reused(&mut self, dir: &Path, bytes: u64) {
        if let Some(r) = self
            .downloads
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.dir, dir))
        {
            r.reused_bytes = Some(bytes);
        }
    }

    /// Bytes an earlier download had of the copy in `dir`, if it was a reuse download.
    pub fn download_reused(&self, dir: &Path) -> Option<u64> {
        self.downloads
            .iter()
            .rev()
            .find(|r| same_path(&r.dir, dir))
            .and_then(|r| r.reused_bytes)
    }

    /// A download finished and checked (its folder now holds the copy's manifest).
    /// Records the copy's id and makes it the copy offered on the Install screen.
    pub fn record_download_finished(&mut self, dir: &Path) {
        let id = copy_id(dir);
        self.record_download_started(dir, id.as_deref());
        if let Some(r) = self
            .downloads
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.dir, dir))
        {
            r.finished = Some(now_secs());
        }
        self.downloaded_store = Some(dir.to_path_buf());
    }

    /// The copy a download into `dir` was started for, if recorded.
    pub fn expected_copy(&self, dir: &Path) -> Option<&str> {
        self.downloads
            .iter()
            .rev()
            .find(|r| same_path(&r.dir, dir))
            .map(|r| r.copy_id.as_str())
            .filter(|c| !c.is_empty())
    }

    /// An install from `store` into `dest` is about to start (call before writing
    /// anything, from whichever screen started it). Records both paths and the copy's
    /// identity, and makes `store` the copy the app opens on, so reopening after an
    /// interruption returns to this install. Until
    /// [`Settings::record_install_finished`], it counts as unfinished.
    pub fn record_install_started(&mut self, store: &Path, dest: &Path) {
        self.installs
            .retain(|r| !(same_path(&r.store, store) && same_path(&r.dest, dest)));
        push_capped(
            &mut self.installs,
            InstallRecord {
                store: store.to_path_buf(),
                copy_id: copy_id(store).unwrap_or_default(),
                dest: dest.to_path_buf(),
                started: now_secs(),
                finished: None,
                files: 0,
                bytes: 0,
                unknown: Unknown::default(),
            },
        );
        self.downloaded_store = Some(store.to_path_buf());
    }

    /// An install from `store` into `dest` finished successfully (`report` from
    /// [`crate::ops::install`]). Call only after success: a stopped or failed install
    /// stays unfinished.
    pub fn record_install_finished(&mut self, store: &Path, dest: &Path, report: &RestoreReport) {
        let found = self
            .installs
            .iter()
            .rposition(|r| same_path(&r.store, store) && same_path(&r.dest, dest));
        if found.is_none() {
            self.record_install_started(store, dest);
        }
        if let Some(r) = self
            .installs
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.store, store) && same_path(&r.dest, dest))
        {
            r.finished = Some(now_secs());
            r.files = report.files;
            r.bytes = report.bytes;
        }
    }

    /// The newest install record for the copy now at `store`: same folder and the same
    /// copy, both identities known and equal. Two unknown identities never match.
    pub fn install_of(&self, store: &Path) -> Option<&InstallRecord> {
        let id = copy_id(store)?;
        self.installs
            .iter()
            .rev()
            .find(|r| same_path(&r.store, store) && r.copy_id == id)
    }

    /// Remove `entry` from the lists. Never deletes files. Returns whether anything was
    /// removed. Forgetting a download also stops it from being resumed on the next start
    /// (do not offer it while the download runs: the Download screen would record it
    /// again).
    pub fn forget(&mut self, entry: &EntryKey) -> bool {
        let before = self.prepared.len() + self.downloads.len() + self.installs.len();
        let mut cleared = false;
        match entry {
            EntryKey::Prepared(p) => {
                self.prepared.retain(|r| !same_path(&r.store, p));
                if self
                    .packed_store
                    .as_deref()
                    .is_some_and(|s| same_path(s, p))
                {
                    self.packed_store = None;
                    cleared = true;
                }
            }
            EntryKey::Download(p) => {
                self.downloads.retain(|r| !same_path(&r.dir, p));
                if self
                    .downloaded_store
                    .as_deref()
                    .is_some_and(|s| same_path(s, p))
                {
                    self.downloaded_store = None;
                    cleared = true;
                }
                if self.download.as_ref().is_some_and(|d| same_path(&d.dir, p)) {
                    self.download = None;
                    cleared = true;
                }
            }
            EntryKey::Installed { store, dest } => {
                self.installs
                    .retain(|r| !(same_path(&r.store, store) && same_path(&r.dest, dest)));
            }
        }
        cleared || before != self.prepared.len() + self.downloads.len() + self.installs.len()
    }
}

// ---------------------------------------------------------------------------- Opening

/// What the window shows when it opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opening {
    /// A download was under way or paused: the Download screen picks it up (as
    /// before). Start it with [`startup_download`], which applies the preferences first.
    ResumeDownload(PendingDownload),
    /// An install was started and did not finish, from the copy now at `store` (same
    /// identity): the Install screen, to review and continue into the same folder.
    /// Nothing is written until the user continues.
    ContinueInstall { store: PathBuf, dest: PathBuf },
    /// A downloaded copy not installed yet (or another copy now at a folder installed
    /// from before): the Install screen with a fresh review (as before).
    Install { store: PathBuf },
    /// The last downloaded copy has been installed and the game folder is still there:
    /// Home, showing the installed game, not the Install screen again.
    Installed(InstallRecord),
    /// Nothing to pick up.
    Home,
}

/// Decide what to show on opening from the saved settings, with cheap checks on disk
/// (folders present, a copy's identity). A downloaded copy that was deleted since
/// no longer opens Install; a game folder that was deleted since makes its copy
/// installable again; another copy at the same folder gets a fresh Install review;
/// an install is continued only when the copy's identity is known and unchanged.
pub fn opening(settings: &Settings) -> Opening {
    if let Some(d) = &settings.download {
        return Opening::ResumeDownload(d.clone());
    }
    let Some(store) = &settings.downloaded_store else {
        return Opening::Home;
    };
    if !looks_like_store(store) {
        // The copy is gone: only a finished install still worth showing remains.
        return settings
            .installs
            .iter()
            .rev()
            .find(|r| same_path(&r.store, store) && r.finished.is_some())
            .filter(|r| has_files(&r.dest))
            .map_or(Opening::Home, |r| Opening::Installed(r.clone()));
    }
    match settings.install_of(store) {
        Some(r) if r.finished.is_some() && has_files(&r.dest) => Opening::Installed(r.clone()),
        Some(r) if r.finished.is_none() => Opening::ContinueInstall {
            store: store.clone(),
            dest: r.dest.clone(),
        },
        _ => Opening::Install {
            store: store.clone(),
        },
    }
}

/// The Download flow for start-up: the download folder and options from the
/// preferences are applied first, then a pending download is picked up (see
/// [`crate::download::Download::resume_expecting`]: if its link now gives another copy
/// than the one recorded, it waits for review instead of continuing). `default_base`
/// is the app's standard download folder.
pub fn startup_download(settings: &Settings, default_base: PathBuf) -> crate::download::Download {
    let mut dl = crate::download::Download::new(settings.prefs.download_base(default_base));
    dl.set_options(&settings.prefs.download_options());
    if let Some(p) = &settings.download {
        dl.resume_expecting(p, settings.expected_copy(&p.dir).map(str::to_string));
    }
    dl
}

fn looks_like_store(dir: &Path) -> bool {
    dir.join("index.bin").is_file()
}

pub(crate) fn has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut rd| rd.next().is_some())
}

// ---------------------------------------------------------------------------- Library

/// Which list an entry is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A copy prepared here, to share.
    Prepared,
    /// A download not finished (running, paused or interrupted).
    Downloading,
    /// A downloaded copy, complete.
    Downloaded,
    /// A game installed from a downloaded copy.
    Installed,
}

/// What the cheap checks found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    /// Every file the copy's manifest lists is there with the right size (or, for an
    /// installed game, every game file of the copy is in the folder with the right
    /// size).
    Ok,
    /// The folder is there but cannot be compared: a copy without a manifest, or an
    /// installed game whose copy is gone, unreadable or since replaced by another copy.
    Present,
    /// The folder is gone (or, for a copy, holds no copy).
    Missing,
    /// Some files are missing or have the wrong size (normal for a download in
    /// progress; for anything else, a sign of damage or of files deleted by hand).
    Incomplete { missing: u64, wrong_size: u64 },
    /// It could not be read (for example access denied, or a damaged manifest).
    Unreadable(String),
}

/// Identifies an entry, to forget it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKey {
    Prepared(PathBuf),
    Download(PathBuf),
    Installed { store: PathBuf, dest: PathBuf },
}

/// One thing this PC has. It never holds a share link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// The folder: the copy's, or the game folder for [`Kind::Installed`].
    pub path: PathBuf,
    /// A short name: the game folder's name, else the folder's own name.
    pub name: String,
    /// Full size: the copy's files as its manifest lists them, or the installed game's
    /// bytes as recorded when the install finished. 0 when unknown.
    pub bytes: u64,
    /// Bytes already on disk (complete files plus `.part` downloads), for a download
    /// in progress; equal to `bytes` when complete.
    pub present_bytes: u64,
    pub health: Health,
    /// When it was made, started or installed (seconds since 1970; 0 unknown).
    pub when: u64,
    /// The game folder a prepared copy was made from, or the copy an installed game
    /// came from.
    pub from: Option<PathBuf>,
    /// A download the Download screen can resume (it is the pending one, whose link is
    /// saved); other unfinished downloads need their link pasted again.
    pub resumable: bool,
    pub key: EntryKey,
}

/// Everything this PC has, newest first within each kind, in the order prepared
/// copies, downloads (in progress, then finished), installed games. Cheap: see the
/// module docs.
pub fn library(settings: &Settings) -> Vec<Entry> {
    let mut out = Vec::new();

    // Prepared copies: the records, plus the last packed copy if it has none.
    let mut prepared: Vec<PreparedRecord> = settings.prepared.clone();
    if let Some(p) = &settings.packed_store {
        if !prepared.iter().any(|r| same_path(&r.store, p)) {
            prepared.push(PreparedRecord {
                store: p.clone(),
                source: None,
                exclude: Vec::new(),
                preset: settings.preset,
                unreal: false,
                created: 0,
                updated: None,
                copy_id: String::new(),
                exclusions_complete: false,
                unknown: Unknown::default(),
            });
        }
    }
    for r in prepared.iter().rev() {
        let c = check_copy(&r.store);
        out.push(Entry {
            kind: Kind::Prepared,
            path: r.store.clone(),
            name: r
                .source
                .as_deref()
                .map_or_else(|| folder_name(&r.store), folder_name),
            bytes: c.bytes,
            present_bytes: c.present,
            health: c.health,
            when: r.updated.unwrap_or(r.created),
            from: r.source.clone(),
            resumable: false,
            key: EntryKey::Prepared(r.store.clone()),
        });
    }

    // Downloads: the records, plus the pending one and the last downloaded copy.
    let mut downloads: Vec<DownloadRecord> = settings.downloads.clone();
    let mut extra = |dir: &PathBuf| {
        if !downloads.iter().any(|r| same_path(&r.dir, dir)) {
            downloads.push(DownloadRecord {
                dir: dir.clone(),
                copy_id: String::new(),
                started: 0,
                finished: None,
                reused_bytes: None,
                unknown: Unknown::default(),
            });
        }
    };
    if let Some(d) = &settings.downloaded_store {
        extra(d);
    }
    if let Some(p) = &settings.download {
        extra(&p.dir);
    }
    let pending = settings.download.as_ref().map(|p| p.dir.as_path());
    let mut finished = Vec::new();
    for r in downloads.iter().rev() {
        let c = check_copy(&r.dir);
        let is_pending = pending.is_some_and(|p| same_path(p, &r.dir));
        let in_progress =
            is_pending || (r.finished.is_none() && !(c.health == Health::Ok && c.manifest_saved));
        let e = Entry {
            kind: if in_progress {
                Kind::Downloading
            } else {
                Kind::Downloaded
            },
            path: r.dir.clone(),
            name: folder_name(&r.dir),
            bytes: c.bytes,
            present_bytes: c.present,
            health: c.health,
            when: r.finished.unwrap_or(r.started),
            from: None,
            resumable: is_pending,
            key: EntryKey::Download(r.dir.clone()),
        };
        if in_progress {
            out.push(e);
        } else {
            finished.push(e);
        }
    }
    out.extend(finished);

    // Installed games: finished installs only (one in progress is shown as Opening
    // or on the Install screen, not as installed).
    for r in settings
        .installs
        .iter()
        .rev()
        .filter(|r| r.finished.is_some())
    {
        out.push(Entry {
            kind: Kind::Installed,
            path: r.dest.clone(),
            name: folder_name(&r.dest),
            bytes: r.bytes,
            present_bytes: r.bytes,
            health: check_installed(&r.store, &r.dest, &r.copy_id),
            when: r.finished.unwrap_or(r.started),
            from: Some(r.store.clone()),
            resumable: false,
            key: EntryKey::Installed {
                store: r.store.clone(),
                dest: r.dest.clone(),
            },
        });
    }
    out
}

fn folder_name(p: &Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// What [`check_copy`] found.
struct CopyCheck {
    health: Health,
    bytes: u64,
    present: u64,
    /// The folder holds `manifest.json` itself (fetch saves it last, so a finished
    /// download has it and one in progress usually does not).
    manifest_saved: bool,
}

/// Compare a copy's folder with its manifest by presence and size only. A download in
/// progress has no `manifest.json` yet: then this reports `Present` with the bytes on
/// disk unknown (the Download screen measures them once it has checked the link).
fn check_copy(dir: &Path) -> CopyCheck {
    let missing = CopyCheck {
        health: Health::Missing,
        bytes: 0,
        present: 0,
        manifest_saved: false,
    };
    if !dir.is_dir() {
        return missing;
    }
    let manifest_saved = dir.join(MANIFEST_NAME).is_file();
    if !manifest_saved {
        let health = if looks_like_store(dir) || has_files(dir) {
            Health::Present
        } else {
            Health::Missing
        };
        return CopyCheck { health, ..missing };
    }
    let m = match read_manifest(dir) {
        Ok(m) => m,
        Err(e) => {
            return CopyCheck {
                health: Health::Unreadable(format!("{e:#}")),
                manifest_saved,
                ..missing
            }
        }
    };
    let (mut gone, mut wrong, mut present) = (0u64, 0u64, 0u64);
    for e in &m.files {
        match crate::space::file_len(dir, &e.path) {
            Some(n) if n == e.size => present = present.saturating_add(n),
            Some(_) => wrong += 1,
            None => {
                gone += 1;
                let part = crate::space::file_len(dir, &format!("{}.part", e.path));
                present = present.saturating_add(part.unwrap_or(0).min(e.size));
            }
        }
    }
    CopyCheck {
        health: if gone == 0 && wrong == 0 {
            Health::Ok
        } else {
            Health::Incomplete {
                missing: gone,
                wrong_size: wrong,
            }
        },
        bytes: m.total_bytes,
        present,
        manifest_saved,
    }
}

/// An installed game: the folder exists, and when its copy is still there, every game
/// file of the copy is in it with the right size (read from the copy's index, without
/// decoding anything).
fn check_installed(store: &Path, dest: &Path, recorded: &str) -> Health {
    if !has_files(dest) {
        return Health::Missing;
    }
    // Compare only with the copy it was installed from, never with a newer copy now
    // at the same folder.
    if !looks_like_store(store)
        || recorded.is_empty()
        || copy_id(store).as_deref() != Some(recorded)
    {
        return Health::Present;
    }
    let s = match tenfold_store::Store::open(store) {
        Ok(s) => s,
        Err(_) => return Health::Present,
    };
    let (mut gone, mut wrong) = (0u64, 0u64);
    for f in &s.index().files {
        match crate::space::file_len(dest, &f.path) {
            Some(n) if n == f.size => {}
            Some(_) => wrong += 1,
            None => gone += 1,
        }
    }
    if gone == 0 && wrong == 0 {
        Health::Ok
    } else {
        Health::Incomplete {
            missing: gone,
            wrong_size: wrong,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{self, Packed};
    use std::fs;
    use std::sync::Arc;
    use tenfold_store::NoProgress;

    fn game(dir: &Path) {
        for (p, n) in [
            ("Game/Content/data.bin", 200_000usize),
            ("Game/Binaries/game.exe", 30_000),
            ("readme.txt", 10),
        ] {
            let path = dir.join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                path,
                (0..n).map(|i| (i * 13 % 251) as u8).collect::<Vec<_>>(),
            )
            .unwrap();
        }
    }

    fn pack(t: &Path) -> (PackPlan, Packed) {
        let src = t.join("src");
        game(&src);
        let plan = PackPlan {
            src,
            store: t.join("store"),
            preset: Preset::Fast,
            exclude: vec!["Game/Saved".into()],
            unreal: false,
        };
        let packed = ops::pack(&plan, Arc::new(NoProgress)).unwrap();
        (plan, packed)
    }

    #[test]
    fn opening_follows_the_install_records() {
        let t = tempfile::tempdir().unwrap();
        let (plan, _) = pack(t.path());
        // Stand in for a finished download: the prepared copy, with its manifest.
        let store = plan.store.clone();
        let dest = t.path().join("game");
        let mut s = Settings::default();
        assert_eq!(opening(&s), Opening::Home);

        // A download under way wins over everything, as before.
        s.download = Some(PendingDownload {
            url: "http://127.0.0.1:1/t/manifest.json".into(),
            dir: t.path().join("dl"),
            paused: true,
        });
        assert!(matches!(opening(&s), Opening::ResumeDownload(_)));
        s.download = None;

        // Downloaded, never installed: Install, as before.
        s.record_download_finished(&store);
        assert_eq!(s.downloaded_store.as_deref(), Some(store.as_path()));
        assert_eq!(
            opening(&s),
            Opening::Install {
                store: store.clone()
            }
        );

        // Install started, app closed before it finished: continue it.
        s.record_install_started(&store, &dest);
        assert_eq!(
            opening(&s),
            Opening::ContinueInstall {
                store: store.clone(),
                dest: dest.clone()
            }
        );

        // Finished: Home shows it installed, not Install again.
        let report = ops::install(&store, &dest, &NoProgress).unwrap();
        s.record_install_finished(&store, &dest, &report);
        let Opening::Installed(r) = opening(&s) else {
            panic!("{:?}", opening(&s));
        };
        assert_eq!((r.files, r.bytes), (3, 230_010));
        assert_eq!(r.copy_id, copy_id(&store).unwrap());
        assert!(r.finished.is_some());

        // The game folder was deleted since: the copy can be installed again.
        fs::remove_dir_all(&dest).unwrap();
        assert_eq!(
            opening(&s),
            Opening::Install {
                store: store.clone()
            }
        );

        // Installed again, then the downloaded copy deleted: still Installed.
        let report = ops::install(&store, &dest, &NoProgress).unwrap();
        s.record_install_finished(&store, &dest, &report);
        ops::delete_download(&store).unwrap();
        assert!(matches!(opening(&s), Opening::Installed(_)));
        // Both deleted: Home.
        fs::remove_dir_all(&dest).unwrap();
        assert_eq!(opening(&s), Opening::Home);

        // An interrupted install whose copy is gone: Home too (nothing to continue from).
        s.record_install_started(&store, &dest);
        assert_eq!(opening(&s), Opening::Home);
    }

    #[test]
    fn a_new_copy_in_the_same_folder_is_not_installed() {
        let t = tempfile::tempdir().unwrap();
        let (plan, _) = pack(t.path());
        let store = plan.store.clone();
        let dest = t.path().join("game");
        let mut s = Settings::default();
        s.record_download_finished(&store);
        let report = ops::install(&store, &dest, &NoProgress).unwrap();
        s.record_install_finished(&store, &dest, &report);
        assert!(matches!(opening(&s), Opening::Installed(_)));
        // Another copy downloaded into the same folder later.
        ops::delete_download(&store).unwrap();
        fs::write(plan.src.join("readme.txt"), b"patched").unwrap();
        ops::pack(&plan, Arc::new(NoProgress)).unwrap();
        assert_eq!(opening(&s), Opening::Install { store });
    }

    /// The three restarts the window must handle: after stopping an install (review it),
    /// after a successful one (Home), after the copy at the same folder was replaced
    /// (a fresh Install), for an install started from a copy chosen by hand.
    #[test]
    fn restarts_after_an_install_from_a_chosen_copy() {
        let t = tempfile::tempdir().unwrap();
        let (plan, _) = pack(t.path());
        let store = plan.store.clone();
        let dest = t.path().join("game");
        // Nothing recorded about this copy: it was chosen on the Install screen.
        let mut s = Settings::default();
        s.record_install_started(&store, &dest);
        assert_eq!(s.downloaded_store.as_deref(), Some(store.as_path()));
        let saved = t.path().join("app.json");
        s.save(&saved).unwrap();
        // Stopped (the app closed before it finished): review, nothing is written.
        assert_eq!(
            opening(&Settings::load(&saved)),
            Opening::ContinueInstall {
                store: store.clone(),
                dest: dest.clone()
            }
        );
        assert!(!dest.exists());
        // Finished: Home.
        let report = ops::install(&store, &dest, &NoProgress).unwrap();
        s.record_install_finished(&store, &dest, &report);
        s.save(&saved).unwrap();
        assert!(matches!(
            opening(&Settings::load(&saved)),
            Opening::Installed(_)
        ));
        // Another copy at the same folder: a fresh Install, and the installed game is
        // not compared with the newer copy's sizes.
        ops::delete_download(&store).unwrap();
        fs::write(plan.src.join("Game/Content/data.bin"), b"much smaller").unwrap();
        ops::pack(&plan, Arc::new(NoProgress)).unwrap();
        assert_eq!(
            opening(&s),
            Opening::Install {
                store: store.clone()
            }
        );
        let lib = library(&s);
        let installed = lib.iter().find(|e| e.kind == Kind::Installed).unwrap();
        assert_eq!(installed.health, Health::Present);

        // An unfinished install whose recorded identity is unknown is never continued.
        let mut u = Settings::default();
        u.record_install_started(&store, &dest);
        u.installs[0].copy_id.clear();
        assert_eq!(
            opening(&u),
            Opening::Install {
                store: store.clone()
            }
        );
        assert!(u.install_of(&store).is_none());
    }

    #[test]
    fn cleaned_copies_inherit_a_known_history_only() {
        let t = tempfile::tempdir().unwrap();
        let (plan, packed) = pack(t.path());
        let clean = |s: &mut Settings, dst: &str| {
            let cp = CleanPlan {
                src: plan.store.clone(),
                dst: t.path().join(dst),
                preset: Preset::Fast,
                exclude: vec!["readme.txt".into()],
            };
            let c = ops::clean(&cp, Arc::new(NoProgress)).unwrap();
            s.record_cleaned(&cp, &c);
            s.prepared.last().unwrap().clone()
        };
        // From a copy prepared here: complete, both pattern sets, same game folder.
        let mut s = Settings::default();
        s.record_prepared(&plan, &packed);
        let r = clean(&mut s, "clean1");
        assert!(r.exclusions_complete);
        assert_eq!(r.exclude, ["Game/Saved", "readme.txt"]);
        assert_eq!(r.source.as_deref(), Some(plan.src.as_path()));
        assert_eq!(r.copy_id, copy_id(&t.path().join("clean1")).unwrap());
        assert!(ops::UpdatePlan::from_record(&r).is_ok());
        // From an unrecorded copy: history unknown, refused for update.
        let mut s = Settings::default();
        let r = clean(&mut s, "clean2");
        assert!(!r.exclusions_complete && r.source.is_none());
        assert!(ops::UpdatePlan::from_record(&r).is_err());
        // From a recorded copy that changed since: unknown too.
        let mut s = Settings::default();
        s.record_prepared(&plan, &packed);
        s.prepared[0].copy_id = "c".repeat(64);
        assert!(!clean(&mut s, "clean3").exclusions_complete);
    }

    #[test]
    fn download_records_keep_no_link() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("app.json");
        let dir = t.path().join("dl");
        let secret = "3f9c0a1b2c3d4e5f60718293a4b5c6d7";
        let json = serde_json::json!({
            "downloads": [{
                "dir": dir,
                "url": format!("https://h.example/{secret}/manifest.json"),
                "copy_id": "",
            }],
            "download": {
                "url": format!("https://h.example/{secret}/manifest.json"),
                "dir": dir,
            },
        });
        fs::write(&p, serde_json::to_vec(&json).unwrap()).unwrap();
        let s = Settings::load(&p);
        assert_eq!(s.downloads.len(), 1);
        // The pending download keeps its link (needed to resume), never shown.
        assert!(format!("{s:?}").contains("h.example"));
        assert!(!format!("{s:?}").contains(secret), "{s:?}");
        let lib = library(&s);
        assert!(!format!("{lib:?}").contains(secret));
        // Once finished, nothing keeps the link: not the record, not the file.
        let mut s = s;
        s.download = None;
        s.save(&p).unwrap();
        assert!(!fs::read_to_string(&p).unwrap().contains(secret));
    }

    #[test]
    fn a_copy_without_a_manifest_still_has_an_identity() {
        let t = tempfile::tempdir().unwrap();
        let (plan, _) = pack(t.path());
        let with = copy_id(&plan.store).unwrap();
        fs::remove_file(plan.store.join(MANIFEST_NAME)).unwrap();
        // The same id: the index's own hash, which is what the manifest lists.
        assert_eq!(copy_id(&plan.store).unwrap(), with);
        assert_eq!(copy_id(t.path()), None);
    }

    #[test]
    fn a_reuse_download_is_kept_with_its_record_and_old_files_load_without_it() {
        let t = tempfile::tempdir().unwrap();
        let dl = t.path().join("dl");
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let mut s = Settings::default();
        s.record_download_started(&dl, Some(&a));
        assert_eq!(s.download_reused(&dl), None);
        // An update downloaded into this folder from its earlier files.
        s.record_download_started(&dl, Some(&b));
        s.record_download_reused(&dl, 4096);
        // Resumed (after a restart, without the offer pinned): still a reuse.
        s.record_download_started(&dl, Some(&b));
        assert_eq!(s.download_reused(&dl), Some(4096));
        let p = t.path().join("app.json");
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p).download_reused(&dl), Some(4096));
        // Another copy downloaded here in full: no longer a reuse.
        s.record_download_started(&dl, Some(&a));
        assert_eq!(s.download_reused(&dl), None);
        // Not written at all for an ordinary download (older files look the same).
        s.save(&p).unwrap();
        let text = fs::read_to_string(&p).unwrap();
        assert!(!text.contains("reused_bytes"), "{text}");

        // An older file without the value, and a value that isn't a number: the record
        // loads, as not a reuse, and nothing is reported as reset.
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        v["downloads"][0]["reused_bytes"] = serde_json::json!("lots");
        fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
        let l = Settings::load_checked(&p);
        assert_eq!(l.problem, None);
        assert_eq!(l.settings.downloads.len(), 1);
        assert_eq!(l.settings.download_reused(&dl), None);
    }

    #[test]
    fn records_survive_the_settings_file() {
        let t = tempfile::tempdir().unwrap();
        let (plan, packed) = pack(t.path());
        let mut s = Settings::default();
        s.record_prepared(&plan, &packed);
        s.record_download_started(&t.path().join("dl"), None);
        s.record_install_started(&plan.store, &t.path().join("game"));
        let p = t.path().join("app.json");
        s.save(&p).unwrap();
        let l = Settings::load_checked(&p);
        assert_eq!(l.problem, None);
        assert_eq!(l.settings, s);
        assert_eq!(l.settings.prepared[0].exclude, ["Game/Saved"]);

        // A bad record is dropped on its own; the others stay.
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        v["installs"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"store": "relative", "dest": 5}));
        v["prepared"][0]["future"] = serde_json::json!(true);
        fs::write(&p, serde_json::to_vec(&v).unwrap()).unwrap();
        let l = Settings::load_checked(&p);
        assert_eq!(l.settings.installs.len(), 1);
        assert!(
            matches!(&l.problem, Some(crate::settings::LoadProblem::Reset { fields }) if fields == &["installs[1]"]),
            "{:?}",
            l.problem
        );
        // An unknown key inside a record survives a save.
        l.settings.save(&p).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["prepared"][0]["future"], true);
    }

    #[test]
    fn records_are_capped() {
        let mut s = Settings::default();
        let base = std::env::temp_dir();
        for i in 0..MAX_RECORDS + 5 {
            s.record_download_started(&base.join(format!("d{i}")), None);
        }
        assert_eq!(s.downloads.len(), MAX_RECORDS);
        assert_eq!(s.downloads[0].dir, base.join("d5"));
    }

    #[test]
    fn library_lists_with_cheap_checks_and_forgets_without_deleting() {
        let t = tempfile::tempdir().unwrap();
        let (plan, packed) = pack(t.path());
        let mut s = Settings::default();
        s.record_prepared(&plan, &packed);
        let store = plan.store.clone();

        // A finished download (a copy of the store), and one in progress.
        let done = t.path().join("dl-done");
        copy_dir(&store, &done);
        s.record_download_finished(&done);
        let part = t.path().join("dl-part");
        fs::create_dir_all(part.join("packs")).unwrap();
        fs::copy(store.join("index.bin"), part.join("index.bin")).unwrap();
        fs::write(part.join("packs/00000.pack.part"), b"abc").unwrap();
        s.download = Some(PendingDownload {
            url: "http://h/b/manifest.json".into(),
            dir: part.clone(),
            paused: false,
        });
        s.record_download_started(&part, None);

        // Installed from the finished download.
        let dest = t.path().join("game");
        let report = ops::install(&done, &dest, &NoProgress).unwrap();
        s.record_install_finished(&done, &dest, &report);

        let lib = library(&s);
        let kinds: Vec<Kind> = lib.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Prepared,
                Kind::Downloading,
                Kind::Downloaded,
                Kind::Installed
            ]
        );
        let prepared = &lib[0];
        assert_eq!(prepared.health, Health::Ok);
        assert_eq!(prepared.name, "src");
        assert_eq!(prepared.bytes, packed.store_bytes);
        assert_eq!(prepared.from.as_deref(), Some(plan.src.as_path()));
        assert_eq!(lib[1].health, Health::Present);
        assert!(lib[1].resumable && !lib[2].resumable);
        assert_eq!(lib[2].health, Health::Ok);
        assert_eq!(lib[2].present_bytes, lib[2].bytes);
        assert_eq!(lib[3].health, Health::Ok);
        assert_eq!(lib[3].bytes, 230_010);

        // Damage: a game file deleted, then a pack of the copy shortened.
        fs::remove_file(dest.join("readme.txt")).unwrap();
        let lib = library(&s);
        assert_eq!(
            lib[3].health,
            Health::Incomplete {
                missing: 1,
                wrong_size: 0
            }
        );
        let pack0 = done.join("packs/00000.pack");
        let len = fs::metadata(&pack0).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&pack0)
            .unwrap()
            .set_len(len - 1)
            .unwrap();
        let lib = library(&s);
        assert_eq!(
            lib[2].health,
            Health::Incomplete {
                missing: 0,
                wrong_size: 1
            }
        );
        // A copy that no longer opens cannot be compared with the game folder.
        assert_eq!(lib[3].health, Health::Present);
        // The copy gone: the installed game can only be seen to be present.
        fs::remove_dir_all(&done).unwrap();
        let lib = library(&s);
        assert_eq!(lib[2].health, Health::Missing);
        assert_eq!(lib[3].health, Health::Present);

        // Forget removes entries, never files.
        assert!(s.forget(&lib[0].key));
        assert!(store.join("index.bin").exists());
        assert_eq!(s.packed_store, None);
        assert!(s.forget(&lib[1].key));
        assert!(part.join("index.bin").exists());
        assert_eq!(s.download, None);
        assert!(s.forget(&lib[3].key));
        assert!(dest.join("Game").exists());
        assert!(!s.forget(&lib[3].key));
        assert_eq!(library(&s).len(), 1);
    }

    #[test]
    fn single_fields_are_listed_without_records() {
        // A settings file from before the library: the last packed and downloaded
        // copies still show up.
        let t = tempfile::tempdir().unwrap();
        let (plan, _) = pack(t.path());
        let s = Settings {
            packed_store: Some(plan.store.clone()),
            downloaded_store: Some(t.path().join("gone")),
            ..Settings::default()
        };
        let lib = library(&s);
        assert_eq!(lib.len(), 2);
        assert_eq!((lib[0].kind, &lib[0].health), (Kind::Prepared, &Health::Ok));
        assert_eq!(lib[1].health, Health::Missing);
    }

    #[test]
    fn paths_compare_as_windows_does() {
        assert!(same_path(Path::new("/a/b"), Path::new("/a/b")));
        if cfg!(windows) {
            assert!(same_path(
                Path::new("C:\\Games\\X"),
                Path::new("c:/games/x/")
            ));
        } else {
            assert!(!same_path(Path::new("/A"), Path::new("/a")));
        }
    }

    fn copy_dir(from: &Path, to: &Path) {
        for e in fs::read_dir(from).unwrap().flatten() {
            let dst = to.join(e.file_name());
            if e.path().is_dir() {
                copy_dir(&e.path(), &dst);
            } else {
                fs::create_dir_all(to).unwrap();
                fs::copy(e.path(), dst).unwrap();
            }
        }
    }
}
