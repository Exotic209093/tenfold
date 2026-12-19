//! What this PC has: copies prepared here, downloads in progress and finished, and
//! games installed from them; and what the window should show when it opens.
//!
//! The records live in the settings file ([`Settings::prepared`],
//! [`Settings::downloads`], [`Settings::installs`]) and are added by the screens when
//! work starts and finishes (`record_*` below). [`library`] lists them with cheap
//! checks only: whether each folder exists and whether the files a copy's manifest
//! lists are there with the right sizes. Nothing is hashed, so listing a library of
//! tens of gigabytes takes milliseconds, and "looks intact" means "the right files with
//! the right sizes": the Check files screen is what reads every byte.
//!
//! Removing an entry ([`Settings::forget`]) only edits the list. Deleting a
//! downloaded copy's files is [`crate::ops::delete_download`], a separate, explicit
//! operation.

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

/// Identity of a copy: the BLAKE3 of its `index.bin` as its manifest lists it (64 hex
/// digits), or `None` without a readable manifest. Two folders with the same id hold
/// the same game copy; a folder whose id changed holds another one.
pub fn copy_id(store: &Path) -> Option<String> {
    let m = read_manifest(store).ok()?;
    m.files
        .iter()
        .find(|e| e.path == "index.bin")
        .map(|e| e.blake3.clone())
}

fn valid_id(id: &str) -> bool {
    id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A copy prepared on this PC (from a game folder, or from another copy).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedRecord {
    pub store: PathBuf,
    /// The game folder it was made from; `None` when made from another copy.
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
    /// Last updated after a patch ([`crate::update`]).
    #[serde(default)]
    pub updated: Option<u64>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl PreparedRecord {
    pub(crate) fn is_valid(&self) -> bool {
        valid_path(&self.store).is_ok()
            && self.source.as_deref().is_none_or(|s| valid_path(s).is_ok())
            && self.exclude.len() <= 10_000
            && self.exclude.iter().all(|p| p.len() <= 4096)
    }
}

/// A download started on this PC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadRecord {
    pub dir: PathBuf,
    /// The manifest URL.
    pub url: String,
    #[serde(default)]
    pub copy_id: String,
    #[serde(default)]
    pub started: u64,
    /// When all files were in and checked; `None` while unfinished.
    #[serde(default)]
    pub finished: Option<u64>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl DownloadRecord {
    pub(crate) fn is_valid(&self) -> bool {
        valid_path(&self.dir).is_ok() && self.url.len() <= 8192 && valid_id(&self.copy_id)
    }
}

/// An install of a downloaded copy into a game folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// The downloaded copy installed from.
    pub store: PathBuf,
    /// Its [`copy_id`] when the install started ("" if it had no manifest).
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
        let norm = |p: &Path| {
            p.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_lowercase()
        };
        return norm(a) == norm(b);
    }
    false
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
    /// succeeds). Also makes it the copy offered on the Share screen.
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
                unknown: Unknown::default(),
            },
        );
        self.packed_store = Some(plan.store.clone());
    }

    /// A copy was made from another copy ([`crate::ops::clean`] succeeded). It keeps
    /// the game folder of the copy it came from, if that is recorded.
    pub fn record_cleaned(&mut self, plan: &CleanPlan, cleaned: &Cleaned) {
        let source = self
            .prepared
            .iter()
            .rev()
            .find(|r| same_path(&r.store, &plan.src))
            .and_then(|r| r.source.clone());
        let mut exclude = self
            .prepared
            .iter()
            .rev()
            .find(|r| same_path(&r.store, &plan.src))
            .map(|r| r.exclude.clone())
            .unwrap_or_default();
        exclude.extend(plan.exclude.iter().cloned());
        self.prepared.retain(|r| !same_path(&r.store, &plan.dst));
        push_capped(
            &mut self.prepared,
            PreparedRecord {
                store: plan.dst.clone(),
                source,
                exclude,
                preset: plan.preset,
                unreal: cleaned.unreal,
                created: now_secs(),
                updated: None,
                unknown: Unknown::default(),
            },
        );
        self.packed_store = Some(plan.dst.clone());
    }

    /// A prepared copy was updated after a game patch.
    pub fn record_updated(&mut self, store: &Path) {
        if let Some(r) = self
            .prepared
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.store, store))
        {
            r.updated = Some(now_secs());
        }
    }

    /// A download started (or resumed) into `dir`.
    pub fn record_download_started(&mut self, url: &str, dir: &Path) {
        if let Some(r) = self
            .downloads
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.dir, dir))
        {
            r.url = url.to_string();
            r.finished = None;
            return;
        }
        push_capped(
            &mut self.downloads,
            DownloadRecord {
                dir: dir.to_path_buf(),
                url: url.to_string(),
                copy_id: String::new(),
                started: now_secs(),
                finished: None,
                unknown: Unknown::default(),
            },
        );
    }

    /// A download finished and checked (its folder now holds the copy's manifest).
    /// Also makes it the copy offered on the Install screen.
    pub fn record_download_finished(&mut self, url: &str, dir: &Path) {
        self.record_download_started(url, dir);
        if let Some(r) = self
            .downloads
            .iter_mut()
            .rev()
            .find(|r| same_path(&r.dir, dir))
        {
            r.finished = Some(now_secs());
            r.copy_id = copy_id(dir).unwrap_or_default();
        }
        self.downloaded_store = Some(dir.to_path_buf());
    }

    /// An install from `store` into `dest` started. Until
    /// [`Settings::record_install_finished`], reopening the app continues it.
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
    }

    /// An install from `store` into `dest` finished (`report` from
    /// [`crate::ops::install`]).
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

    /// The newest install record for the copy now at `store` (same folder, and same
    /// copy when both ids are known).
    pub fn install_of(&self, store: &Path) -> Option<&InstallRecord> {
        let id = copy_id(store);
        self.installs.iter().rev().find(|r| {
            same_path(&r.store, store)
                && match (&id, r.copy_id.as_str()) {
                    (Some(now), was) if !was.is_empty() => now == was,
                    _ => true,
                }
        })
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
    /// before).
    ResumeDownload(PendingDownload),
    /// An install was started and did not finish: the Install screen, to continue
    /// into the same folder.
    ContinueInstall { store: PathBuf, dest: PathBuf },
    /// A downloaded copy not installed yet: the Install screen (as before).
    Install { store: PathBuf },
    /// The last downloaded copy has been installed and the game folder is still there:
    /// Home, showing the installed game, not the Install screen again.
    Installed(InstallRecord),
    /// Nothing to pick up.
    Home,
}

/// Decide what to show on opening from the saved settings, with cheap checks on disk
/// (folders present, a manifest readable). A downloaded copy that was deleted since
/// no longer opens Install; a game folder that was deleted since makes its copy
/// installable again.
pub fn opening(settings: &Settings) -> Opening {
    if let Some(d) = &settings.download {
        return Opening::ResumeDownload(d.clone());
    }
    let Some(store) = &settings.downloaded_store else {
        return Opening::Home;
    };
    let store_there = looks_like_store(store);
    let record = settings.install_of(store);
    match record {
        Some(r) if r.finished.is_some() && has_files(&r.dest) => Opening::Installed(r.clone()),
        _ if !store_there => Opening::Home,
        Some(r) if r.finished.is_none() => Opening::ContinueInstall {
            store: store.clone(),
            dest: r.dest.clone(),
        },
        _ => Opening::Install {
            store: store.clone(),
        },
    }
}

fn looks_like_store(dir: &Path) -> bool {
    dir.join("index.bin").is_file()
}

fn has_files(dir: &Path) -> bool {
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
    /// installed game whose copy is gone.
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

/// One thing this PC has.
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
    /// The download link, for downloads.
    pub url: Option<String>,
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
            url: None,
            key: EntryKey::Prepared(r.store.clone()),
        });
    }

    // Downloads: the records, plus the pending one and the last downloaded copy.
    let mut downloads: Vec<DownloadRecord> = settings.downloads.clone();
    let mut extra = |dir: &PathBuf, url: &str| {
        if !downloads.iter().any(|r| same_path(&r.dir, dir)) {
            downloads.push(DownloadRecord {
                dir: dir.clone(),
                url: url.to_string(),
                copy_id: String::new(),
                started: 0,
                finished: None,
                unknown: Unknown::default(),
            });
        }
    };
    if let Some(d) = &settings.downloaded_store {
        extra(d, "");
    }
    if let Some(p) = &settings.download {
        extra(&p.dir, &p.url);
    }
    let pending = settings.download.as_ref().map(|p| p.dir.as_path());
    let mut finished = Vec::new();
    for r in downloads.iter().rev() {
        let c = check_copy(&r.dir);
        let in_progress = pending.is_some_and(|p| same_path(p, &r.dir))
            || (r.finished.is_none() && !(c.health == Health::Ok && c.manifest_saved));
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
            url: (!r.url.is_empty()).then(|| r.url.clone()),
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
            health: check_installed(&r.store, &r.dest),
            when: r.finished.unwrap_or(r.started),
            from: Some(r.store.clone()),
            url: None,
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
fn check_installed(store: &Path, dest: &Path) -> Health {
    if !has_files(dest) {
        return Health::Missing;
    }
    if !looks_like_store(store) {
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
        s.record_download_finished("http://x/manifest.json", &store);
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
        s.record_download_finished("u", &store);
        let report = ops::install(&store, &dest, &NoProgress).unwrap();
        s.record_install_finished(&store, &dest, &report);
        assert!(matches!(opening(&s), Opening::Installed(_)));
        // Another copy downloaded into the same folder later.
        ops::delete_download(&store).unwrap();
        fs::write(plan.src.join("readme.txt"), b"patched").unwrap();
        ops::pack(&plan, Arc::new(NoProgress)).unwrap();
        assert_eq!(opening(&s), Opening::Install { store });
    }

    #[test]
    fn records_survive_the_settings_file() {
        let t = tempfile::tempdir().unwrap();
        let (plan, packed) = pack(t.path());
        let mut s = Settings::default();
        s.record_prepared(&plan, &packed);
        s.record_download_started("http://h/t/manifest.json", &t.path().join("dl"));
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
            s.record_download_started("u", &base.join(format!("d{i}")));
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
        s.record_download_finished("http://h/a/manifest.json", &done);
        let part = t.path().join("dl-part");
        fs::create_dir_all(part.join("packs")).unwrap();
        fs::copy(store.join("index.bin"), part.join("index.bin")).unwrap();
        fs::write(part.join("packs/00000.pack.part"), b"abc").unwrap();
        s.download = Some(PendingDownload {
            url: "http://h/b/manifest.json".into(),
            dir: part.clone(),
            paused: false,
        });
        s.record_download_started("http://h/b/manifest.json", &part);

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
        assert_eq!(lib[1].url.as_deref(), Some("http://h/b/manifest.json"));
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
