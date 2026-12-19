//! The Download screen's flow, without the UI: paste a link, check it, choose a
//! folder, download with pause/resume and automatic retry, and finish with the
//! manifest check.
//!
//! ```text
//! Idle --check--> Checking --ok--> Ready --start--> Running --ok--> Done
//!                    |               ^                 |  \--pause--> Paused --start--> Running
//!                    |               |                 \--network failure--> Waiting --time--> Running
//!                    \--error--> Failed <--other error-/
//! ```
//!
//! A link checked while resuming (the app reopened during a download) goes on to
//! Running by itself, and a network failure while checking it waits and tries again
//! like the download does. [`Download::pending`] is what to save so that a restart
//! resumes; [`Download::finished`] the store to offer for installing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tenfold_share::Manifest;

use crate::errors::{explain, Activity, Explained, Kind};
use crate::format;
use crate::job::{Job, Outcome};
use crate::link;
use crate::ops::{self, DownloadOptions, Downloaded, FolderState};
use crate::reuse::ReuseOffer;
use crate::settings::PendingDownload;
use crate::space::{self, Need};
use tenfold_share::lineage::manifest_copy_id;

/// A checked link and a folder to download it into. `Debug` leaves the link out (it
/// is a secret).
#[derive(Clone)]
pub struct Prepared {
    pub url: String,
    pub dir: PathBuf,
    pub manifest: Arc<Manifest>,
    pub folder: FolderState,
    pub need: Need,
    /// Free space on the folder's drive (None if it could not be read).
    pub free: Option<u64>,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("url", &tenfold_share::redact_url(&self.url))
            .field("dir", &self.dir)
            .field("folder", &self.folder)
            .field("need", &self.need)
            .field("free", &self.free)
            .finish_non_exhaustive()
    }
}

impl Prepared {
    fn new(url: String, dir: PathBuf, manifest: Arc<Manifest>) -> Self {
        let folder = ops::folder_state(&dir, &manifest);
        let need = ops::download_need(&dir, &manifest);
        let free = space::free_space(&dir).ok();
        Self {
            url,
            dir,
            manifest,
            folder,
            need,
            free,
        }
    }

    /// Why the download cannot start in this folder, in plain words: a heading
    /// sentence, then what to do.
    pub fn blocker(&self) -> Option<String> {
        if self.dir.as_os_str().is_empty() {
            return Some(
                "Choose a download folder. Use the suggested folder or choose an empty one.".into(),
            );
        }
        if self.folder == FolderState::Other {
            return Some(
                "This folder contains other files. Choose a new or empty folder, or the folder \
                 for this unfinished download."
                    .into(),
            );
        }
        match self.free {
            Some(free) if !self.need.fits(free) => Some(format!(
                "Not enough space to download. {} needed · {} free. Free up {} or choose another drive.",
                format::bytes(self.need.required),
                format::bytes(free),
                format::bytes(self.need.required - free)
            )),
            _ => None,
        }
    }
}

pub enum Stage {
    Idle,
    Checking(Job<Manifest>),
    Ready(Prepared),
    Running {
        job: Job<Downloaded>,
        prepared: Prepared,
        /// Automatic retries so far (0 on a start by the user).
        attempt: u32,
    },
    Paused(Prepared),
    /// Waiting to try again after a network failure.
    Waiting {
        until: Instant,
        attempt: u32,
        error: Explained,
        /// None: the link itself is to be checked again.
        prepared: Option<Prepared>,
    },
    Done {
        prepared: Prepared,
        result: Downloaded,
    },
    Failed {
        error: Explained,
        prepared: Option<Prepared>,
    },
}

/// The Download screen's state and what the user typed.
pub struct Download {
    pub stage: Stage,
    /// The link as pasted.
    pub link: String,
    /// The folder as typed or chosen; empty for the suggested one.
    pub dir: String,
    /// Where new downloads go by default (a folder per store is made inside).
    pub base_dir: PathBuf,
    /// Go on to download once the link is checked (resuming after a restart).
    auto_start: bool,
    /// A pinned offer to put the new copy into an earlier download's folder.
    reuse: Option<ReuseOffer>,
    /// Bytes of the copy already in the folder when a reuse download first started
    /// (the earlier download's matching files); `None` for an ordinary download.
    reused_bytes: Option<u64>,
    /// Resuming after a restart: the copy the download was started for.
    expected: Option<String>,
    /// The resumed link now gives another copy than the one recorded.
    link_changed: bool,
    /// The user asked to pause (so a cancel ends in Paused, not Failed).
    pausing: bool,
    /// Link whose check is under way (normalised).
    checking_url: String,
    /// The saved download being picked up after a restart, until it runs again (so
    /// it stays saved while its link cannot be reached yet).
    resuming: Option<PendingDownload>,
    /// Connections, speed limit and keep-awake for downloads (default: as before).
    options: DownloadOptions,
}

impl Download {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            stage: Stage::Idle,
            link: String::new(),
            dir: String::new(),
            base_dir,
            auto_start: false,
            reuse: None,
            reused_bytes: None,
            expected: None,
            link_changed: false,
            pausing: false,
            checking_url: String::new(),
            resuming: None,
            options: DownloadOptions::default(),
        }
    }

    /// The options the next start uses (the limit is the live one).
    pub fn options(&self) -> &DownloadOptions {
        &self.options
    }

    /// Use these connections and keep-awake choice from the next start on, and their
    /// speed limit at once (a running download slows down or speeds up within about
    /// 0.3 s; see [`Download::set_download_limit`]).
    pub fn set_options(&mut self, opts: &DownloadOptions) {
        self.options.connections = opts.connections;
        self.options.keep_awake = opts.keep_awake;
        self.set_download_limit(opts.limit.limit());
    }

    /// Change the download speed limit, also of a download that is running (bytes per
    /// second; `None` or `Some(0)` removes it). The time-left estimate starts over, so
    /// it is not mixed from two speeds.
    pub fn set_download_limit(&mut self, bytes_per_sec: Option<u64>) {
        let before = self.options.limit.limit();
        self.options.limit.set(bytes_per_sec);
        if self.options.limit.limit() != before {
            if let Stage::Running { job, .. } = &mut self.stage {
                job.restart_estimate();
            }
        }
    }

    /// Pick up a download that was under way (or paused) when the app closed: check
    /// its link again and, unless it was paused, carry on by itself.
    pub fn resume(&mut self, p: &PendingDownload) {
        self.link = p.url.clone();
        self.dir = p.dir.display().to_string();
        if self.begin_check().is_ok() {
            self.auto_start = !p.paused;
            self.resuming = Some(p.clone());
        }
    }

    /// [`Download::resume`], knowing the copy the download was started for
    /// ([`crate::settings::Settings::expected_copy`]). If the link now gives another copy,
    /// it does not carry on by itself: it stops at Ready with [`Download::link_changed`]
    /// set, for the user to review. `None` behaves as [`Download::resume`].
    pub fn resume_expecting(&mut self, p: &PendingDownload, expected: Option<String>) {
        self.resume(p);
        self.expected = expected;
        self.link_changed = false;
    }

    pub fn busy(&self) -> bool {
        matches!(self.stage, Stage::Checking(_) | Stage::Running { .. })
    }

    /// A download saved when the app closed is being picked up (its link checked
    /// again), and whether it then goes on by itself (it was not paused).
    pub fn resuming(&self) -> Option<bool> {
        self.resuming.as_ref().map(|r| !r.paused)
    }

    /// Check the pasted link (fetch its manifest). Err with a message for a link that
    /// is not one.
    pub fn check(&mut self) -> Result<(), String> {
        if self.busy() {
            return Err("tenfold is already working on this link. Wait for it, or pause or cancel it first.".into());
        }
        self.resuming = None;
        self.begin_check()
    }

    fn begin_check(&mut self) -> Result<(), String> {
        if self.busy() {
            return Err("tenfold is already working on this link. Wait for it, or pause or cancel it first.".into());
        }
        let url = link::manifest_url(&self.link).map_err(|e| e.to_string())?;
        self.checking_url = url.clone();
        self.auto_start = false;
        self.stage = Stage::Checking(Job::spawn("check-link", move |s| {
            ops::check_link(&url, &*s)
        }));
        Ok(())
    }

    /// The folder for `m`: the one typed, else `<base>/game-<id>` with an id from the
    /// store's index, so the same store (even under a new link) goes to the same
    /// folder and resumes there.
    ///
    /// With a reuse offer pinned ([`Download::set_reuse`]) for this copy, and no folder
    /// typed, the offer's folder (an earlier download of the same game).
    pub fn folder_for(&self, m: &Manifest) -> PathBuf {
        if self.dir.trim().is_empty() {
            if let Some(o) = &self.reuse {
                if manifest_copy_id(m).as_deref() == Some(o.new_copy.as_str()) {
                    return o.dir.clone();
                }
            }
        }
        folder_for(&self.dir, &self.base_dir, m)
    }

    /// Pin a reuse offer from [`crate::reuse::reuse_preview`] (the user chose **Use
    /// earlier download**), or drop it (`None`: the new copy gets its own folder, as
    /// before). The folder shown is recomputed. A typed folder or a resumed download
    /// still wins. The offer is checked again when the download starts.
    pub fn set_reuse(&mut self, offer: Option<ReuseOffer>) {
        let old = self.reuse.take();
        match &offer {
            Some(o) => self.dir = o.dir.display().to_string(),
            None => {
                // Back to the copy's own folder, unless the user typed another one.
                if old
                    .is_some_and(|o| crate::library::same_path(Path::new(self.dir.trim()), &o.dir))
                {
                    self.dir.clear();
                }
            }
        }
        self.reuse = offer;
        self.refresh();
        if self.dir.trim().is_empty() {
            if let Some(p) = self.prepared() {
                self.dir = p.dir.display().to_string();
            }
        }
    }

    /// For a download started in an earlier download's folder, the bytes of the new
    /// copy that were already there at its first start (not downloaded).
    pub fn reused_bytes(&self) -> Option<u64> {
        self.reused_bytes
    }

    /// The pinned reuse offer, if any.
    pub fn reuse(&self) -> Option<&ReuseOffer> {
        self.reuse.as_ref()
    }

    /// After [`Download::resume_expecting`]: the link now gives another copy than the
    /// download was started for, so it waits (Ready) for the user to review it.
    pub fn link_changed(&self) -> bool {
        self.link_changed
    }

    /// Recompute the folder checks (after the folder changed, or space was freed).
    pub fn refresh(&mut self) {
        let dir = match &self.stage {
            Stage::Ready(p) | Stage::Paused(p) => Some(self.folder_for(&p.manifest)),
            _ => None,
        };
        match &mut self.stage {
            Stage::Ready(p) | Stage::Paused(p) => {
                let dir = dir.unwrap_or_else(|| p.dir.clone());
                *p = Prepared::new(p.url.clone(), dir, p.manifest.clone());
            }
            Stage::Failed {
                prepared: Some(p), ..
            } => {
                *p = Prepared::new(p.url.clone(), p.dir.clone(), p.manifest.clone());
            }
            _ => {}
        }
    }

    /// The prepared download the stage holds, if any.
    pub fn prepared(&self) -> Option<&Prepared> {
        match &self.stage {
            Stage::Ready(p) | Stage::Paused(p) => Some(p),
            Stage::Running { prepared, .. } | Stage::Done { prepared, .. } => Some(prepared),
            Stage::Waiting { prepared, .. } | Stage::Failed { prepared, .. } => prepared.as_ref(),
            Stage::Idle | Stage::Checking(_) => None,
        }
    }

    /// Start (or resume, or retry now). Err with the reason it cannot.
    pub fn start(&mut self) -> Result<(), String> {
        let attempt = match &self.stage {
            Stage::Waiting { attempt, .. } => *attempt,
            _ => 0,
        };
        // A pinned offer is checked again when the download first starts from the
        // review. Once it has run, the folder holds part of the new copy (no longer the
        // earlier one complete), and resuming, retrying or trying again carries on there.
        let first_start = matches!(self.stage, Stage::Ready(_));
        if let Stage::Waiting { prepared: None, .. } = self.stage {
            // Still need the link checked: check now, then go on.
            self.begin_check()?;
            self.auto_start = true;
            return Ok(());
        }
        let p = match &self.stage {
            Stage::Ready(p) | Stage::Paused(p) => p.clone(),
            Stage::Waiting {
                prepared: Some(p), ..
            }
            | Stage::Failed {
                prepared: Some(p), ..
            } => p.clone(),
            _ => {
                return Err(
                    "Check your link first. Choose Check link to see the download size.".into(),
                )
            }
        };
        // Folder and space may have changed since the check.
        let p = Prepared::new(p.url, p.dir, p.manifest);
        if let Some(o) = self.reuse.as_ref().filter(|_| first_start) {
            if crate::library::same_path(&o.dir, &p.dir) {
                if let Err(why) = o.revalidate(&p.manifest) {
                    // Back to the copy's own folder (see `set_reuse`).
                    self.stage = Stage::Ready(p);
                    self.set_reuse(None);
                    return Err(why.to_string());
                }
            }
        }
        if let Some(why) = p.blocker() {
            self.stage = Stage::Ready(p);
            return Err(why);
        }
        if first_start {
            let reusing = self
                .reuse
                .as_ref()
                .is_some_and(|o| crate::library::same_path(&o.dir, &p.dir));
            // Measured by hash against the folder's own file list (`download_need`).
            self.reused_bytes = reusing.then_some(p.need.present);
        }
        self.pausing = false;
        self.resuming = None;
        let (url, dir) = (p.url.clone(), p.dir.clone());
        let options = self.options.clone();
        self.stage = Stage::Running {
            job: Job::spawn("download", move |s| {
                ops::download_with(&url, &dir, &options, &*s)
            }),
            prepared: p,
            attempt,
        };
        Ok(())
    }

    /// Pause a running download (it stops within a few seconds; the next start
    /// resumes it), or stop waiting for a retry.
    pub fn pause(&mut self) {
        match &self.stage {
            Stage::Running { job, .. } => {
                self.pausing = true;
                job.cancel();
            }
            Stage::Waiting {
                prepared: Some(p), ..
            } => self.stage = Stage::Paused(p.clone()),
            Stage::Waiting { prepared: None, .. } | Stage::Checking(_) => {
                if let Stage::Checking(job) = &self.stage {
                    job.cancel();
                }
                self.auto_start = false;
                if let Some(r) = &mut self.resuming {
                    r.paused = true;
                }
                self.stage = Stage::Idle;
            }
            _ => {}
        }
    }

    /// Forget the current link and start over (not while running).
    pub fn reset(&mut self) {
        if !self.busy() {
            self.stage = Stage::Idle;
            self.auto_start = false;
            self.resuming = None;
        }
    }

    /// Advance: collect finished jobs, start a due retry. Call often (every frame).
    pub fn tick(&mut self) {
        match &mut self.stage {
            Stage::Checking(job) => {
                let Some(outcome) = job.poll() else { return };
                let url = self.checking_url.clone();
                match outcome {
                    Outcome::Done(m) => {
                        let m = Arc::new(m);
                        let p_manifest = m.clone();
                        let dir = self.folder_for(&m);
                        // Show the folder that will be used, so it can be seen and changed.
                        if self.dir.trim().is_empty() {
                            self.dir = dir.display().to_string();
                        }
                        let p = Prepared::new(url, dir, m);
                        self.stage = Stage::Ready(p);
                        if let Some(exp) = self.expected.take() {
                            if manifest_copy_id(&p_manifest).as_deref() != Some(exp.as_str()) {
                                self.link_changed = true;
                                self.auto_start = false;
                            }
                        }
                        if self.auto_start {
                            self.auto_start = false;
                            // A blocker leaves it Ready with the reason shown.
                            let _ = self.start();
                        }
                    }
                    Outcome::Cancelled => self.stage = Stage::Idle,
                    Outcome::Failed(e) => {
                        let error = explain(&e, Activity::CheckLink);
                        if self.auto_start && error.kind == Kind::Network {
                            self.stage = Stage::Waiting {
                                until: Instant::now() + ops::retry_delay(1),
                                attempt: 1,
                                error,
                                prepared: None,
                            };
                        } else {
                            self.auto_start = false;
                            self.stage = Stage::Failed {
                                error,
                                prepared: None,
                            };
                        }
                    }
                }
            }
            Stage::Running {
                job,
                prepared,
                attempt,
            } => {
                let Some(outcome) = job.poll() else { return };
                let prepared = prepared.clone();
                let attempt = *attempt;
                self.stage = match outcome {
                    Outcome::Done(result) => Stage::Done { prepared, result },
                    Outcome::Cancelled => Stage::Paused(prepared),
                    Outcome::Failed(e) => {
                        let error = explain(&e, Activity::Download);
                        if error.kind == Kind::Network && !self.pausing {
                            let attempt = attempt + 1;
                            Stage::Waiting {
                                until: Instant::now() + ops::retry_delay(attempt),
                                attempt,
                                error,
                                prepared: Some(prepared),
                            }
                        } else {
                            Stage::Failed {
                                error,
                                prepared: Some(prepared),
                            }
                        }
                    }
                };
                self.pausing = false;
            }
            Stage::Waiting { until, .. } if Instant::now() >= *until => {
                // A blocker (say the disk filled up) leaves it Ready with the reason.
                let _ = self.start();
            }
            _ => {}
        }
    }

    /// Time until the next automatic retry.
    pub fn retry_in(&self) -> Option<Duration> {
        match &self.stage {
            Stage::Waiting { until, .. } => Some(until.saturating_duration_since(Instant::now())),
            _ => None,
        }
    }

    /// What to save so a restart resumes: the download under way, paused or failed,
    /// or the one being picked up after a restart.
    pub fn pending(&self) -> Option<PendingDownload> {
        let (p, paused) = match &self.stage {
            Stage::Running { prepared, .. } => (prepared, false),
            Stage::Waiting {
                prepared: Some(p), ..
            } => (p, false),
            Stage::Paused(p) => (p, true),
            Stage::Failed {
                prepared: Some(p), ..
            } => (p, true),
            _ => return self.resuming.clone(),
        };
        Some(PendingDownload {
            url: p.url.clone(),
            dir: p.dir.clone(),
            paused,
        })
    }

    /// The downloaded and checked store, once done.
    pub fn finished(&self) -> Option<&Path> {
        match &self.stage {
            Stage::Done { prepared, .. } => Some(&prepared.dir),
            _ => None,
        }
    }
}

/// The folder for a download of `m`: `typed` if not empty, else `<base>/game-<id>`
/// with an id from the store's index (see [`Download::folder_for`]).
pub fn folder_for(typed: &str, base: &Path, m: &Manifest) -> PathBuf {
    let typed = typed.trim();
    if !typed.is_empty() {
        return PathBuf::from(typed);
    }
    let id = m
        .files
        .iter()
        .find(|e| e.path == "index.bin")
        .map_or("store", |e| &e.blake3[..e.blake3.len().min(8)]);
    base.join(format!("game-{id}"))
}

/// `%USERPROFILE%\Downloads\tenfold` (or `~/Downloads/tenfold`).
pub fn default_base_dir() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Downloads").join("tenfold")
}
