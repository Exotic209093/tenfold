//! What each screen does, as plain functions over the library, run on a worker thread
//! by [`crate::job`]. Every long call takes the job's [`Reporter`] for progress and
//! cancel. Nothing here touches the UI, so the end-to-end test drives these same
//! functions.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tenfold_share::keep_awake::KeepAwake;
use tenfold_share::manifest::MANIFEST_NAME;
use tenfold_share::serve::{random_token, ServeEvents, ServeOptions, ServeStats, Server, Transfer};
use tenfold_share::RateLimit;
use tenfold_share::{
    check_store, fetch, fetch_manifest, read_manifest, write_manifest, write_manifest_reusing,
    CheckReport, FetchOptions, FetchReport, Manifest,
};
use tenfold_store::repack::{repack_opts, verify_store_with, RepackOptions, RepackReport};
use tenfold_store::unreal::transform::{Choice, ID_MODEL};
use tenfold_store::update::{update_with, UpdateOptions, UpdateReport};
use tenfold_store::{
    scan, scan_excluding, Exclude, IngestReport, Order, Reporter, RestoreOptions, RestoreReport,
    Store, Writer,
};

use crate::errors::NotAStore;
use crate::presets::Preset;
use crate::space::{self, Need};
use crate::tunnel::{self, Tunnel};

// ---------------------------------------------------------------------------- Pack

/// A game folder, as the Pack screen needs it.
#[derive(Clone, Debug, Default)]
pub struct SourceInfo {
    /// Every file (relative path, size), in path order.
    pub files: Vec<(String, u64)>,
    pub bytes: u64,
    /// Unreal Engine packages (`.uasset` / `.umap`) are present.
    pub unreal: bool,
    /// Entries that could not be read.
    pub skipped: u64,
}

/// Whether `path` is an Unreal Engine package.
pub fn is_unreal_package(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".uasset") || lower.ends_with(".umap")
}

/// List a game folder.
pub fn scan_source(src: &Path) -> Result<SourceInfo> {
    let (files, skipped) =
        scan(src, Order::Path).with_context(|| format!("read the folder {}", src.display()))?;
    let unreal = files.iter().any(|f| is_unreal_package(&f.rel));
    let bytes = files.iter().fold(0u64, |a, f| a.saturating_add(f.size));
    Ok(SourceInfo {
        files: files.into_iter().map(|f| (f.rel, f.size)).collect(),
        bytes,
        unreal,
        skipped,
    })
}

#[derive(Clone, Debug)]
pub struct PackPlan {
    pub src: PathBuf,
    pub store: PathBuf,
    pub preset: Preset,
    pub exclude: Vec<String>,
    pub unreal: bool,
}

#[derive(Clone, Debug)]
pub struct Packed {
    pub ingest: IngestReport,
    pub excluded_files: u64,
    pub excluded_bytes: u64,
    /// Files and bytes of the store, as listed in its new manifest.
    pub store_files: u64,
    pub store_bytes: u64,
}

/// A folder the store may be written into: missing, or empty.
pub fn check_new_store_dir(store: &Path) -> Result<()> {
    if store.exists() {
        let empty = fs::read_dir(store)
            .with_context(|| format!("read {}", store.display()))?
            .next()
            .is_none();
        if !empty {
            bail!(
                "the folder {} already has files in it: choose a new or empty folder for the store",
                store.display()
            );
        }
    }
    Ok(())
}

/// Pack `plan.src` into a new store at `plan.store`, then write its manifest. On failure
/// or cancel, what was written is removed again (the folder was missing or empty).
pub fn pack(plan: &PackPlan, progress: Arc<dyn Reporter>) -> Result<Packed> {
    check_new_store_dir(&plan.store)?;
    let existed = plan.store.exists();
    let result = (|| {
        let exclude = Exclude::new(&plan.exclude)?;
        let scan = scan_excluding(&plan.src, Order::Extension, &exclude)
            .with_context(|| format!("read the folder {}", plan.src.display()))?;
        if scan.files.is_empty() {
            bail!("there are no files to pack in {}", plan.src.display());
        }
        let mut w = Writer::create(&plan.store, plan.preset.write_options())?
            .with_unreal_transform(plan.unreal)
            .with_progress(progress.clone());
        w.add_files(&plan.src, &scan.files)?;
        let ingest = w.finish()?;
        let m = write_manifest(&plan.store, &*progress)?;
        Ok(Packed {
            ingest,
            excluded_files: scan.excluded_files,
            excluded_bytes: scan.excluded_bytes,
            store_files: m.total_files,
            store_bytes: m.total_bytes,
        })
    })();
    if result.is_err() {
        remove_partial_store(&plan.store, existed);
    }
    result
}

/// Undo a failed pack: remove the folder if we made it, else what we put in it.
fn remove_partial_store(store: &Path, existed: bool) {
    if !existed {
        let _ = fs::remove_dir_all(store);
        return;
    }
    if let Ok(rd) = fs::read_dir(store) {
        for e in rd.flatten() {
            let p = e.path();
            let _ = if p.is_dir() {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            };
        }
    }
}

/// Files and bytes of the stored (original) files in a store.
pub fn stored_files(store: &Store) -> Vec<(String, u64)> {
    store
        .index()
        .files
        .iter()
        .map(|f| (f.path.clone(), f.size))
        .collect()
}

/// Open the store at `dir`, marking failure as "not a store".
pub fn open_store(dir: &Path) -> Result<Store> {
    Store::open(dir).context(NotAStore(dir.display().to_string()))
}

#[derive(Clone, Debug)]
pub struct CleanPlan {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub preset: Preset,
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Cleaned {
    pub repack: RepackReport,
    /// The source used the Unreal transform, so the new store does too.
    pub unreal: bool,
    pub store_files: u64,
    pub store_bytes: u64,
}

/// Write a copy of the store at `plan.src` without the excluded files into `plan.dst`
/// (keeping the Unreal transform if the source used it), then its manifest.
pub fn clean(plan: &CleanPlan, progress: Arc<dyn Reporter>) -> Result<Cleaned> {
    check_new_store_dir(&plan.dst)?;
    let existed = plan.dst.exists();
    let result = (|| {
        let src = open_store(&plan.src)?;
        // Keep the texture transform the source store was built with.
        let unreal = store_transform(&src);
        let repack = repack_opts(
            &src,
            &plan.dst,
            plan.preset.write_options(),
            &RepackOptions {
                exclude: Exclude::new(&plan.exclude)?,
                progress: Some(progress.clone()),
                unreal,
                ..RepackOptions::default()
            },
        )?;
        drop(src);
        let m = write_manifest(&plan.dst, &*progress)?;
        Ok(Cleaned {
            repack,
            unreal: unreal != Choice::Off,
            store_files: m.total_files,
            store_bytes: m.total_bytes,
        })
    })();
    if result.is_err() {
        remove_partial_store(&plan.dst, existed);
    }
    result
}

/// Rewrite a store's manifest (after it changed, or when it has none).
pub fn update_manifest(dir: &Path, progress: &dyn Reporter) -> Result<Manifest> {
    open_store(dir)?;
    write_manifest(dir, progress)
}

/// The Unreal texture transform a store's files were written with.
fn store_transform(store: &Store) -> Choice {
    match store.index().files.iter().map(|f| f.transform).max() {
        None | Some(0) => Choice::Off,
        Some(ID_MODEL) => Choice::Model,
        Some(_) => Choice::Planes,
    }
}

// ---------------------------------------------------------------------------- Update

/// Bring a prepared copy up to date with its game folder after a patch.
#[derive(Clone, Debug)]
pub struct UpdatePlan {
    /// The prepared copy, updated in place.
    pub store: PathBuf,
    /// The patched game folder (only read).
    pub src: PathBuf,
    /// The leave-out patterns the copy was made with: give them again, or personal
    /// files that were left out would be added now.
    pub exclude: Vec<String>,
    /// Compression for the new data (the copy's own, normally).
    pub preset: Preset,
}

impl UpdatePlan {
    /// The plan for a recorded prepared copy: its game folder, patterns and
    /// compression. `None` when no game folder is recorded (a copy made from another
    /// copy before it was recorded): ask for the folder and the patterns then.
    pub fn from_record(r: &crate::library::PreparedRecord) -> Option<Self> {
        Some(Self {
            store: r.store.clone(),
            src: r.source.clone()?,
            exclude: r.exclude.clone(),
            preset: r.preset,
        })
    }
}

/// What [`update_copy`] did.
#[derive(Clone, Debug)]
pub struct UpdatedCopy {
    /// Files unchanged, modified, added and removed; new data stored.
    pub update: UpdateReport,
    /// Files and bytes of the copy, as its refreshed manifest lists them.
    pub store_files: u64,
    pub store_bytes: u64,
    /// What a friend who already has the previous copy downloads: the copy's files that
    /// are new or changed in the manifest (new packs and the index), and their bytes.
    pub fetch_files: u64,
    pub fetch_bytes: u64,
}

/// A copy that cannot be updated in place, with the reason in plain words (see
/// [`crate::errors::explain_update`]).
#[derive(Debug)]
pub struct UpdateRefused(pub String);

impl std::fmt::Display for UpdateRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UpdateRefused {}

/// Update the prepared copy at `plan.store` from the patched game folder `plan.src`:
/// only new data is stored, in new pack files (existing packs are never rewritten), then
/// the manifest is refreshed, reading only the new files. A friend who already has the
/// previous copy then downloads only the new and changed files (`fetch_files`).
///
/// Stop sharing the copy first: a running share keeps serving the old file list.
///
/// Refused ([`UpdateRefused`]) for what the engine's `update` cannot do: a copy with
/// a slim index or with shared dictionaries (the app never makes either; the command
/// line can), and a game folder that is missing or has entries that cannot be listed
/// (their files would be dropped from the copy). Progress phases "update", "verify",
/// then "manifest"; cancel leaves the copy as it was before (see
/// `tenfold_store::update::update_with`).
pub fn update_copy(plan: &UpdatePlan, progress: Arc<dyn Reporter>) -> Result<UpdatedCopy> {
    let store = open_store(&plan.store)?;
    if store.index().slim {
        bail!(UpdateRefused(
            "this copy was made with a slim index, which cannot be updated; prepare a new copy"
                .into()
        ));
    }
    if !store.index().dicts.is_empty() {
        bail!(UpdateRefused(
            "this copy uses shared dictionaries, which cannot be updated yet; prepare a new copy"
                .into()
        ));
    }
    let unreal = store_transform(&store);
    drop(store);
    if !plan.src.is_dir() {
        bail!(UpdateRefused(format!(
            "the game folder {} was not found",
            plan.src.display()
        )));
    }
    let exclude = Exclude::new(&plan.exclude)?;
    let previous = read_manifest(&plan.store).ok();
    let written_at = fs::metadata(plan.store.join(MANIFEST_NAME))
        .and_then(|m| m.modified())
        .ok();
    let update = update_with(
        &plan.store,
        &plan.src,
        UpdateOptions {
            write: plan.preset.write_options(),
            unreal,
        },
        &exclude,
        Some(progress.clone()),
    )
    .map_err(|e| {
        if format!("{e:#}").contains("could not be listed") {
            e.context(UpdateRefused(
                "some files in the game folder could not be read; close the game and try again"
                    .into(),
            ))
        } else {
            e
        }
    })?;
    let m = match (&previous, written_at) {
        (Some(prev), Some(at)) => write_manifest_reusing(&plan.store, prev, at, &*progress)?,
        _ => write_manifest(&plan.store, &*progress)?,
    };
    let (mut fetch_files, mut fetch_bytes) = (0u64, 0u64);
    for e in &m.files {
        let same = previous.as_ref().is_some_and(|p| {
            p.files
                .iter()
                .any(|o| o.path == e.path && o.blake3 == e.blake3)
        });
        if !same {
            fetch_files += 1;
            fetch_bytes += e.size;
        }
    }
    Ok(UpdatedCopy {
        update,
        store_files: m.total_files,
        store_bytes: m.total_bytes,
        fetch_files,
        fetch_bytes,
    })
}

// ---------------------------------------------------------------------------- Share

/// Transfers the server reported, newest last, and the latest totals.
#[derive(Default)]
pub struct ShareLog {
    inner: Mutex<ShareLogInner>,
}

#[derive(Default, Clone)]
pub struct ShareLogInner {
    pub transfers: Vec<Transfer>,
    pub completed_files: u64,
}

/// Transfers kept for display.
const KEEP_TRANSFERS: usize = 100;

impl ShareLog {
    pub fn snapshot(&self) -> ShareLogInner {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl ServeEvents for ShareLog {
    fn transfer(&self, t: &Transfer) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if t.complete && t.end > t.start {
            g.completed_files += 1;
        }
        if g.transfers.len() == KEEP_TRANSFERS {
            g.transfers.remove(0);
        }
        g.transfers.push(t.clone());
    }

    fn status(&self, _s: &ServeStats) {}
}

/// The public link, or why there is none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Public {
    /// No cloudflared, or the user chose not to use it.
    Off,
    Starting,
    Ready(String),
    Failed(String),
}

/// A store being served on 127.0.0.1, optionally through a quick tunnel.
pub struct Sharing {
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<()>>>,
    pub log: Arc<ShareLog>,
    tunnel: Option<Tunnel>,
    token: String,
    /// Page URL on this PC.
    pub local_url: String,
    pub files: u64,
    pub bytes: u64,
    /// The PC is being kept awake.
    pub awake: Arc<AtomicBool>,
}

/// How sharing runs (see [`crate::settings::Preferences::share_options`]). The default
/// is what [`Sharing::start`] has always done: no upload limit, keep the PC awake.
#[derive(Clone, Debug)]
pub struct ShareOptions {
    /// Upload limit shared by every connection; change it later with
    /// [`Sharing::set_upload_limit`] (or [`RateLimit::set`] on a clone).
    pub upload_limit: RateLimit,
    /// Keep the PC from sleeping while sharing.
    pub keep_awake: bool,
}

impl Default for ShareOptions {
    fn default() -> Self {
        Self {
            upload_limit: RateLimit::unlimited(),
            keep_awake: true,
        }
    }
}

impl Sharing {
    /// Serve `store` on a free local port with a new random token, keeping the PC awake;
    /// with `cloudflared`, also start a quick tunnel to it.
    pub fn start(store: &Path, cloudflared: Option<&Path>) -> Result<Self> {
        Self::start_with(store, cloudflared, &ShareOptions::default())
    }

    /// [`Sharing::start`] with options.
    pub fn start_with(
        store: &Path,
        cloudflared: Option<&Path>,
        opts: &ShareOptions,
    ) -> Result<Self> {
        let token = random_token()?;
        let server = Server::new(
            store,
            ServeOptions {
                bind: ([127, 0, 0, 1], 0).into(),
                token: Some(token.clone()),
                upload_limit: opts.upload_limit.clone(),
                ..ServeOptions::default()
            },
        )?;
        let keep_awake = opts.keep_awake;
        let manifest = read_manifest(store)?;
        let local_url = server.base_url()?;
        let server = Arc::new(server);
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(ShareLog::default());
        let awake = Arc::new(AtomicBool::new(false));
        let thread = {
            let (server, stop, log, awake) =
                (server.clone(), stop.clone(), log.clone(), awake.clone());
            std::thread::Builder::new()
                .name("serve".into())
                .spawn(move || {
                    // The request belongs to this thread and ends with it.
                    let keep = keep_awake.then(KeepAwake::start);
                    awake.store(
                        keep.as_ref().is_some_and(KeepAwake::active),
                        Ordering::Relaxed,
                    );
                    let r = server.run(&stop, &*log, Duration::from_secs(1));
                    drop(keep);
                    awake.store(false, Ordering::Relaxed);
                    r
                })
                .context("start the server thread")?
        };
        let mut sharing = Self {
            server,
            stop,
            thread: Some(thread),
            log,
            tunnel: None,
            token,
            local_url,
            files: manifest.total_files,
            bytes: manifest.total_bytes,
            awake,
        };
        if let Some(exe) = cloudflared {
            let origin = format!("http://{}", sharing.server.local_addr()?);
            sharing.tunnel = Some(Tunnel::start(exe, &origin)?);
        }
        Ok(sharing)
    }

    /// The link to send: the tunnel's https page URL.
    pub fn public(&mut self) -> Public {
        let token = self.token.clone();
        match self.tunnel.as_mut().map(Tunnel::status) {
            None => Public::Off,
            Some(tunnel::Status::Starting) => Public::Starting,
            Some(tunnel::Status::Ready(base)) => Public::Ready(format!("{base}/{token}/")),
            Some(tunnel::Status::Exited(why)) => Public::Failed(why),
        }
    }

    /// The tunnel's recent log, for error details.
    pub fn tunnel_log(&self) -> Vec<String> {
        self.tunnel.as_ref().map(Tunnel::log).unwrap_or_default()
    }

    pub fn stats(&self) -> ServeStats {
        self.server.stats()
    }

    /// Change the upload limit of the transfers under way and to come (bytes per
    /// second; `None` or `Some(0)` removes it). Takes effect within about 0.3 s.
    pub fn set_upload_limit(&self, bytes_per_sec: Option<u64>) {
        self.server.upload_limit().set(bytes_per_sec);
    }

    /// The current upload limit in bytes per second, `None` when unlimited.
    pub fn upload_limit(&self) -> Option<u64> {
        self.server.upload_limit().limit()
    }

    /// The server stopped by itself (an error); its result once.
    pub fn server_error(&mut self) -> Option<anyhow::Error> {
        if !self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        match self.thread.take()?.join() {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e),
            Err(p) => Some(anyhow::anyhow!(crate::errors::Panicked(
                crate::errors::panic_message(&*p)
            ))),
        }
    }

    /// Stop the tunnel and the server (transfers in progress end; downloads resume
    /// later from where they were).
    pub fn stop(&mut self) {
        if let Some(mut t) = self.tunnel.take() {
            t.stop();
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------- Download

/// Options for checking a link: fail within a minute or so rather than retrying for
/// many minutes like a download.
pub fn check_options() -> FetchOptions {
    FetchOptions {
        connect_timeout: Duration::from_secs(15),
        stall_timeout: Duration::from_secs(30),
        retries: 3,
        backoff_max: Duration::from_secs(8),
        ..FetchOptions::default()
    }
}

/// Fetch and check the manifest behind a pasted link.
pub fn check_link(manifest_url: &str, progress: &dyn Reporter) -> Result<Manifest> {
    fetch_manifest(manifest_url, &check_options(), progress)
}

/// What is in a download folder already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderState {
    /// Missing or empty.
    Empty,
    /// Holds (part of) this same download.
    SameDownload,
    /// Holds other files: not used, to keep from mixing two stores.
    Other,
}

pub fn folder_state(dir: &Path, m: &Manifest) -> FolderState {
    let Ok(rd) = fs::read_dir(dir) else {
        return FolderState::Empty;
    };
    if rd.into_iter().next().is_none() {
        return FolderState::Empty;
    }
    if read_manifest(dir).is_ok_and(|have| have == *m) {
        return FolderState::SameDownload;
    }
    let ours = m.files.iter().any(|e| {
        let p = dir.join(&e.path);
        space::file_len(dir, &format!("{}.part", e.path)).is_some()
            || fs::metadata(&p).is_ok_and(|md| md.is_file() && md.len() == e.size)
    });
    if ours {
        FolderState::SameDownload
    } else {
        FolderState::Other
    }
}

/// Room a download of `m` into `dir` still needs.
pub fn download_need(dir: &Path, m: &Manifest) -> Need {
    let files: Vec<(String, u64)> = m.files.iter().map(|e| (e.path.clone(), e.size)).collect();
    space::download_need(
        &files,
        |p| space::file_len(dir, p),
        |p| space::file_len(dir, &format!("{p}.part")),
    )
}

#[derive(Clone, Debug)]
pub struct Downloaded {
    pub fetch: FetchReport,
    pub check: CheckReport,
}

/// How a download runs (see [`crate::settings::Preferences::download_options`]). The
/// default is what [`download`] has always done: 2 connections, no limit, the PC may
/// sleep.
#[derive(Clone, Debug)]
pub struct DownloadOptions {
    /// Files downloaded at once (1 to 16; outside that it is clamped by the fetch).
    pub connections: usize,
    /// Speed limit shared by the connections. Clones share it: [`RateLimit::set`] on
    /// a clone changes a download that is running.
    pub limit: RateLimit,
    /// Keep the PC from sleeping while the download runs (the request belongs to the
    /// download's thread and ends with it).
    pub keep_awake: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            connections: FetchOptions::default().connections,
            limit: RateLimit::unlimited(),
            keep_awake: false,
        }
    }
}

/// Download (or resume) the store at `manifest_url` into `dir`, then check every file
/// against the manifest.
pub fn download(manifest_url: &str, dir: &Path, progress: &dyn Reporter) -> Result<Downloaded> {
    download_with(manifest_url, dir, &DownloadOptions::default(), progress)
}

/// [`download`] with options. Under a limit, progress counts the bytes received, so
/// speed and time left stay true.
pub fn download_with(
    manifest_url: &str,
    dir: &Path,
    opts: &DownloadOptions,
    progress: &dyn Reporter,
) -> Result<Downloaded> {
    let _awake = opts.keep_awake.then(KeepAwake::start);
    let fetch_opts = FetchOptions {
        connections: opts.connections,
        limit: opts.limit.clone(),
        ..FetchOptions::default()
    };
    let fetch = fetch(manifest_url, dir, &fetch_opts, progress)?;
    let check = check_store(dir, progress)?;
    if !check.is_ok() {
        bail!(
            "the downloaded files do not match the manifest: {} missing, {} incomplete, {} corrupt",
            check.missing.len(),
            check.incomplete.len(),
            check.corrupt.len()
        );
    }
    Ok(Downloaded { fetch, check })
}

/// How long to wait before retrying a download that ran out of retries (`attempt`
/// counts from 1): 15 s, 30 s, 1 min, 2 min, then every 5 min.
pub fn retry_delay(attempt: u32) -> Duration {
    let secs = 15u64.saturating_mul(1 << attempt.saturating_sub(1).min(5));
    Duration::from_secs(secs.min(300))
}

// ---------------------------------------------------------------------------- Install

/// A store about to be installed.
#[derive(Clone, Debug)]
pub struct StoreInfo {
    pub dir: PathBuf,
    pub files: Vec<(String, u64)>,
    pub bytes: u64,
    /// Distinct first path components, to match against game folders.
    pub tops: Vec<String>,
}

pub fn store_info(dir: &Path) -> Result<StoreInfo> {
    let store = open_store(dir)?;
    let files = stored_files(&store);
    let bytes = files.iter().fold(0u64, |a, (_, s)| a.saturating_add(*s));
    let tops = crate::steam::top_names(files.iter().map(|(p, _)| p.as_str()));
    Ok(StoreInfo {
        dir: dir.to_path_buf(),
        files,
        bytes,
        tops,
    })
}

/// Room an install of `info` into `dst` still needs (files already there are kept).
pub fn install_need(info: &StoreInfo, dst: &Path) -> Need {
    space::install_need(&info.files, |p| space::file_len(dst, p))
}

/// Whether `dst` has anything in it.
pub fn has_files(dst: &Path) -> bool {
    fs::read_dir(dst).is_ok_and(|mut rd| rd.next().is_some())
}

/// Restore the store at `store_dir` into `dst`, keeping files that are already correct
/// (so it also resumes an install that was stopped).
pub fn install(store_dir: &Path, dst: &Path, progress: &dyn Reporter) -> Result<RestoreReport> {
    let store = open_store(store_dir)?;
    store.restore_with(dst, RestoreOptions { resume: true }, progress)
}

/// What deleting a download removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    pub files: u64,
    pub bytes: u64,
    /// The folder itself was removed (it held nothing else).
    pub folder_removed: bool,
}

/// Delete a downloaded store: only the files its manifest lists (and their `.part`
/// downloads, the manifest, `index.prev`), then its folders if empty. Anything else
/// in the folder is left alone. Refuses a folder without a valid manifest.
pub fn delete_download(dir: &Path) -> Result<Deleted> {
    let m = read_manifest(dir).context(NotAStore(dir.display().to_string()))?;
    let mut d = Deleted::default();
    let mut remove = |p: PathBuf| -> Result<()> {
        match fs::metadata(&p) {
            Ok(md) if md.is_file() => {
                fs::remove_file(&p).with_context(|| format!("delete {}", p.display()))?;
                d.files += 1;
                d.bytes += md.len();
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("stat {}", p.display())),
        }
    };
    for e in &m.files {
        remove(dir.join(&e.path))?;
        remove(dir.join(format!("{}.part", e.path)))?;
    }
    remove(dir.join("index.prev"))?;
    remove(dir.join(MANIFEST_NAME))?;
    for sub in ["packs", "dicts"] {
        let _ = fs::remove_dir(dir.join(sub));
    }
    d.folder_removed = fs::remove_dir(dir).is_ok();
    Ok(d)
}

// ---------------------------------------------------------------------------- Verify

#[derive(Clone, Debug)]
pub struct Verified {
    /// Files decoded and found correct.
    pub files: u64,
    pub bytes: u64,
    /// The store's own files against its manifest, if it has one.
    pub manifest: Option<CheckReport>,
}

/// Decode every file of the store and check it, then check the store's files against
/// its manifest if there is one.
pub fn verify(dir: &Path, progress: &dyn Reporter) -> Result<Verified> {
    let store = open_store(dir)?;
    let bytes = store.index().logical_bytes();
    let files = verify_store_with(&store, progress)?;
    drop(store);
    let manifest = if dir.join(MANIFEST_NAME).exists() {
        Some(check_store(dir, progress)?)
    } else {
        None
    };
    Ok(Verified {
        files,
        bytes,
        manifest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tenfold_store::NoProgress;

    fn game(dir: &Path) {
        for (p, n) in [
            ("Game/Content/data.bin", 300_000usize),
            ("Game/Saved/Logs/run.log", 1000),
            ("Game/Binaries/game.exe", 50_000),
            ("readme.txt", 10),
        ] {
            let path = dir.join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let data: Vec<u8> = (0..n).map(|i| (i * 7 % 251) as u8).collect();
            fs::write(path, data).unwrap();
        }
    }

    #[test]
    fn scan_finds_unreal() {
        let t = tempfile::tempdir().unwrap();
        game(t.path());
        let s = scan_source(t.path()).unwrap();
        assert_eq!(s.files.len(), 4);
        assert!(!s.unreal);
        fs::write(t.path().join("Game/Content/Map.UMAP"), b"x").unwrap();
        assert!(scan_source(t.path()).unwrap().unreal);
        assert!(is_unreal_package("a/b.uasset"));
        assert!(!is_unreal_package("a/b.uexp"));
    }

    #[test]
    fn pack_cleans_up_after_failure() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let store = t.path().join("store");
        let plan = PackPlan {
            src: src.clone(),
            store: store.clone(),
            preset: Preset::Fast,
            exclude: vec![],
            unreal: false,
        };
        // Nothing to pack: an error, and no store folder left behind.
        assert!(pack(&plan, Arc::new(NoProgress)).is_err());
        assert!(!store.exists());
        // A folder with files in it is refused and kept.
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("mine.txt"), b"keep").unwrap();
        game(&src);
        let e = pack(&plan, Arc::new(NoProgress)).unwrap_err();
        assert!(e.to_string().contains("already has files"), "{e:#}");
        assert_eq!(fs::read(store.join("mine.txt")).unwrap(), b"keep");
    }

    #[test]
    fn pack_clean_verify_delete() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        game(&src);
        let store = t.path().join("store");
        let packed = pack(
            &PackPlan {
                src: src.clone(),
                store: store.clone(),
                preset: Preset::Fast,
                exclude: vec!["Game/Saved".into()],
                unreal: false,
            },
            Arc::new(NoProgress),
        )
        .unwrap();
        assert_eq!(packed.ingest.files, 3);
        assert_eq!((packed.excluded_files, packed.excluded_bytes), (1, 1000));
        assert!(store.join(MANIFEST_NAME).exists());

        let v = verify(&store, &NoProgress).unwrap();
        assert_eq!(v.files, 3);
        assert!(v.manifest.unwrap().is_ok());

        let cleaned_dir = t.path().join("clean");
        let c = clean(
            &CleanPlan {
                src: store.clone(),
                dst: cleaned_dir.clone(),
                preset: Preset::Fast,
                exclude: vec!["readme.txt".into()],
            },
            Arc::new(NoProgress),
        )
        .unwrap();
        assert!(!c.unreal);
        assert_eq!(c.repack.excluded_files, 1);
        let info = store_info(&cleaned_dir).unwrap();
        assert_eq!(info.files.len(), 2);
        assert_eq!(info.tops, ["Game"]);

        // Delete removes the store's files and leaves anything else.
        fs::write(cleaned_dir.join("notes.txt"), b"mine").unwrap();
        let d = delete_download(&cleaned_dir).unwrap();
        assert!(d.files >= 3 && !d.folder_removed);
        let left: Vec<_> = fs::read_dir(&cleaned_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, ["notes.txt"]);
        // No manifest: refused.
        assert!(delete_download(&cleaned_dir).is_err());
        let d = delete_download(&store).unwrap();
        assert!(d.folder_removed);
        assert!(!store.exists());
    }

    #[test]
    fn install_resumes_and_needs() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        game(&src);
        let store = t.path().join("store");
        pack(
            &PackPlan {
                src: src.clone(),
                store: store.clone(),
                preset: Preset::Fast,
                exclude: vec![],
                unreal: false,
            },
            Arc::new(NoProgress),
        )
        .unwrap();
        let info = store_info(&store).unwrap();
        let dst = t.path().join("dst");
        let n = install_need(&info, &dst);
        assert_eq!(n.to_write, info.bytes);
        assert!(!has_files(&dst));
        let r = install(&store, &dst, &NoProgress).unwrap();
        assert_eq!(r.written, 4);
        assert!(has_files(&dst));
        assert_eq!(install_need(&info, &dst).to_write, 0);
        // Again: everything kept.
        let r = install(&store, &dst, &NoProgress).unwrap();
        assert_eq!((r.written, r.skipped), (0, 4));
        assert_eq!(
            fs::read(dst.join("Game/Content/data.bin")).unwrap(),
            fs::read(src.join("Game/Content/data.bin")).unwrap()
        );
        // Not a store.
        let e = store_info(t.path()).unwrap_err();
        assert!(e.downcast_ref::<NotAStore>().is_some());
    }

    struct CancelNow;

    impl Reporter for CancelNow {
        fn update(&self, _: &tenfold_store::Progress) {}
        fn cancelled(&self) -> bool {
            true
        }
    }

    #[test]
    fn update_refuses_cancels_cleanly_and_leaves_out() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        game(&src);
        let store = t.path().join("store");
        pack(
            &PackPlan {
                src: src.clone(),
                store: store.clone(),
                preset: Preset::Fast,
                exclude: vec!["Game/Saved".into()],
                unreal: false,
            },
            Arc::new(NoProgress),
        )
        .unwrap();
        let plan = UpdatePlan {
            store: store.clone(),
            src: src.clone(),
            exclude: vec!["Game/Saved".into()],
            preset: Preset::Fast,
        };

        // Nothing changed: nothing to download.
        let up = update_copy(&plan, Arc::new(NoProgress)).unwrap();
        assert!(!up.update.committed);
        assert_eq!((up.fetch_files, up.fetch_bytes), (0, 0));

        // The game folder is gone: refused, in words the window can show.
        let gone = UpdatePlan {
            src: t.path().join("nowhere"),
            ..plan.clone()
        };
        let e = update_copy(&gone, Arc::new(NoProgress)).unwrap_err();
        assert!(e.downcast_ref::<UpdateRefused>().is_some(), "{e:#}");

        // Cancelled: the copy is exactly as before and still shares.
        fs::write(src.join("readme.txt"), b"patched readme").unwrap();
        let index = fs::read(store.join("index.bin")).unwrap();
        let manifest = fs::read(store.join(MANIFEST_NAME)).unwrap();
        let e = update_copy(&plan, Arc::new(CancelNow)).unwrap_err();
        assert!(tenfold_store::is_cancelled(&e), "{e:#}");
        assert_eq!(fs::read(store.join("index.bin")).unwrap(), index);
        assert_eq!(fs::read(store.join(MANIFEST_NAME)).unwrap(), manifest);
        assert!(check_store(&store, &NoProgress).unwrap().is_ok());

        // A pattern added later removes the file from the copy.
        let more = UpdatePlan {
            exclude: vec!["Game/Saved".into(), "readme.txt".into()],
            ..plan.clone()
        };
        let up = update_copy(&more, Arc::new(NoProgress)).unwrap();
        assert_eq!((up.update.removed, up.update.added), (1, 0));
        assert!(store_info(&store)
            .unwrap()
            .files
            .iter()
            .all(|(p, _)| p != "readme.txt"));
        assert!(check_store(&store, &NoProgress).unwrap().is_ok());

        // A slim copy (made by the command line) is refused.
        tenfold_store::slim::make_slim(&store, false).unwrap();
        tenfold_share::refresh_index_entry(&store, &NoProgress).unwrap();
        let e = update_copy(&plan, Arc::new(NoProgress)).unwrap_err();
        assert!(e.downcast_ref::<UpdateRefused>().is_some(), "{e:#}");
        assert!(crate::errors::explain_update(&e)
            .next
            .contains("slim index"));
    }

    #[test]
    fn retry_delays() {
        let d: Vec<u64> = (1..=8).map(|a| retry_delay(a).as_secs()).collect();
        assert_eq!(d, [15, 30, 60, 120, 240, 300, 300, 300]);
        assert_eq!(retry_delay(0).as_secs(), 15);
        assert_eq!(retry_delay(u32::MAX).as_secs(), 300);
    }
}
