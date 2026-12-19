//! Resumable download of a store over HTTP(S), driven by its `manifest.json`.
//!
//! Each listed file is downloaded to `<path>.part`, resumed with a `Range` request
//! after any failure, checked by size and BLAKE3, and only then renamed to its real
//! name. Files already present and correct are skipped, so running the same fetch
//! again resumes it and a finished fetch downloads nothing. The manifest and the server
//! are untrusted: see [`crate::manifest::Manifest::parse`]; a server that ignores
//! `Range` (200 instead of 206), sends a wrong `Content-Range`, too many bytes, or
//! corrupt data costs a restart of that file, never a corrupt result.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use tenfold_store::progress::{Progress, Tracker};
use tenfold_store::repack::verify_store_with;
use tenfold_store::{is_cancelled, Cancelled, Reporter, Store};
use ureq::http::Response;
use ureq::{Agent, Body};

use crate::limit::RateLimit;
use crate::lineage::{Lineage, LINEAGE_NAME, MAX_LINEAGE_BYTES};
use crate::manifest::{hash_file, save_manifest, Manifest, ManifestEntry, MAX_MANIFEST_BYTES};

/// Settings for [`fetch`].
#[derive(Clone, Debug)]
pub struct FetchOptions {
    /// Files downloaded at once (at least 1, at most 16).
    pub connections: usize,
    /// Time to establish a connection (DNS not included).
    pub connect_timeout: Duration,
    /// Longest wait for the response headers or for any single read of the body: a
    /// connection that delivers nothing for this long is dropped and resumed.
    pub stall_timeout: Duration,
    /// Failed attempts in a row, without any byte received, before a file gives up.
    pub retries: u32,
    /// First wait after a failure; doubles after each failure up to `backoff_max`, and
    /// starts over once data flows again.
    pub backoff_start: Duration,
    pub backoff_max: Duration,
    /// Redirects followed per request (an https-to-http redirect is always refused).
    pub max_redirects: u32,
    /// After downloading, decode every file of the store and check its BLAKE3.
    pub verify: bool,
    /// Download speed limit shared by all connections (unlimited by default). Keep a
    /// clone to change it while the fetch runs: see [`RateLimit`].
    pub limit: RateLimit,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            connections: 2,
            connect_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(60),
            retries: 10,
            backoff_start: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            max_redirects: 5,
            verify: false,
            limit: RateLimit::unlimited(),
        }
    }
}

/// What [`fetch`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchReport {
    /// Files the manifest lists, and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Files already present and correct, not downloaded again.
    pub skipped: u64,
    /// Files downloaded (completed) by this run.
    pub downloaded: u64,
    /// Bytes received over the network by this run.
    pub received_bytes: u64,
    /// Failed attempts that were retried (network errors, stalls, short or corrupt
    /// data, ignored ranges).
    pub retries: u64,
    /// Files of the store decoded and checked (only with `verify`).
    pub verified_files: u64,
}

/// Download the store whose manifest is at `manifest_url` into `dir`, then open it (and
/// with `opts.verify`, verify every file in it). Files are fetched from the manifest's
/// folder: `https://host/a/manifest.json` gives `https://host/a/packs/00000.pack`. The
/// manifest is saved as `dir/manifest.json` once every file is in place.
///
/// Progress phase "fetch" (bytes of files done or downloaded so far; files
/// completed), then "verify". Cancel is checked before each request, between network
/// reads, every 100 ms of a backoff wait and every 50 ms while held back by
/// `opts.limit`, so it takes effect within one read: at most `stall_timeout` on a dead
/// connection, and at most `connect_timeout` while connecting. It returns
/// [`Cancelled`]; `.part` files stay and the next fetch resumes them.
///
/// Under a speed limit the bytes reported are the bytes received and written: progress
/// and speed stay true, they just grow at the limited rate.
pub fn fetch(
    manifest_url: &str,
    dir: &Path,
    opts: &FetchOptions,
    progress: &dyn Reporter,
) -> Result<FetchReport> {
    let base = base_url(manifest_url)?;
    let agent = agent(opts);
    let client = Client {
        agent: &agent,
        opts,
        retries: AtomicU64::new(0),
        received: AtomicU64::new(0),
    };
    let manifest = client.get_manifest(manifest_url, progress)?;
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;

    let tracker = Tracker::new(
        progress,
        "fetch",
        manifest.total_bytes,
        manifest.total_files,
    );
    let stop = Stop {
        inner: progress,
        failed: AtomicBool::new(false),
    };
    let stop_tracker = Forward {
        tracker: &tracker,
        stop: &stop,
    };
    let skipped = AtomicU64::new(0);
    let downloaded = AtomicU64::new(0);
    let next = AtomicUsize::new(0);
    let first_err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = opts.connections.clamp(1, 16).min(manifest.files.len());
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(e) = manifest.files.get(i) else {
                    return;
                };
                if stop.cancelled() {
                    return;
                }
                let url = format!("{base}{}", e.path);
                match client.fetch_file(&url, dir, e, &stop_tracker) {
                    Ok(true) => {
                        downloaded.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(false) => {
                        skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(err) => {
                        let mut slot = first_err.lock().unwrap_or_else(|p| p.into_inner());
                        // A worker stopped by another's failure reports Cancelled; keep
                        // the real error.
                        let replace = match &*slot {
                            None => true,
                            Some(prev) => is_cancelled(prev) && !is_cancelled(&err),
                        };
                        if replace {
                            *slot = Some(err);
                        }
                        stop.failed.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    if let Some(err) = first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(err);
    }
    tracker.report(None);
    save_manifest(dir, &manifest)?;
    let store = Store::open(dir).context("downloaded files do not open as a store")?;
    let verified_files = if opts.verify {
        verify_store_with(&store, progress)?
    } else {
        0
    };
    Ok(FetchReport {
        files: manifest.total_files,
        bytes: manifest.total_bytes,
        skipped: skipped.into_inner(),
        downloaded: downloaded.into_inner(),
        received_bytes: client.received.into_inner(),
        retries: client.retries.into_inner(),
        verified_files,
    })
}

/// Download and check only the manifest at `manifest_url` (to show the size of a store
/// before fetching it). Retries like [`fetch`]; cancel through `progress`.
pub fn fetch_manifest(
    manifest_url: &str,
    opts: &FetchOptions,
    progress: &dyn Reporter,
) -> Result<Manifest> {
    base_url(manifest_url)?;
    let agent = agent(opts);
    let client = Client {
        agent: &agent,
        opts,
        retries: AtomicU64::new(0),
        received: AtomicU64::new(0),
    };
    client.get_manifest(manifest_url, progress)
}

/// Fetch the optional `lineage.json` next to the manifest at `manifest_url` (see
/// [`crate::lineage`]) and keep it only if it describes `manifest`. `Ok(None)` when the
/// server has none (404 or 410, as from a static host or an older server) or it is
/// for another copy. One attempt, no retries: without it there is simply no reuse
/// offer. Capped at [`crate::lineage::MAX_LINEAGE_BYTES`].
pub fn fetch_lineage(
    manifest_url: &str,
    manifest: &Manifest,
    opts: &FetchOptions,
    progress: &dyn Reporter,
) -> Result<Option<Lineage>> {
    let url = format!("{}{LINEAGE_NAME}", base_url(manifest_url)?);
    tenfold_store::progress::check(progress)?;
    let agent = agent(opts);
    let client = Client {
        agent: &agent,
        opts,
        retries: AtomicU64::new(0),
        received: AtomicU64::new(0),
    };
    let shown = redact_url(&url);
    let resp = match client.get(&url, 0) {
        Ok(r) => r,
        Err(Failure::Retry(e) | Failure::Fatal(e)) => return Err(e),
    };
    match resp.status().as_u16() {
        404 | 410 => return Ok(None),
        200 => {}
        s => bail!("GET {shown}: status {s}"),
    }
    let bytes = resp
        .into_body()
        .into_with_config()
        .limit(MAX_LINEAGE_BYTES)
        .read_to_vec()
        .with_context(|| format!("read {shown}"))?;
    let l = Lineage::parse(&bytes).with_context(|| format!("lineage at {shown}"))?;
    Ok(l.belongs_to(manifest).then_some(l))
}

/// `url` safe to show or log: scheme, host and the last path segment, with the rest of
/// the path (where a share's access token is) and any query left out.
/// `https://h.example/3f9c.../packs/00000.pack?sig=x` gives
/// `https://h.example/…/00000.pack`.
pub fn redact_url(url: &str) -> String {
    let Ok((scheme, rest)) = split_scheme(url) else {
        return "(link)".into();
    };
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    // Drop credentials in the authority, if any.
    let host = host.rsplit('@').next().unwrap_or(host);
    let last = path.rsplit('/').next().unwrap_or("");
    let inner = path.trim_matches('/').contains('/') || (path.len() > 1 && last.is_empty());
    match (last.is_empty(), inner) {
        (true, false) => format!("{scheme}://{host}/"),
        (true, true) => format!("{scheme}://{host}/…/"),
        (false, false) => format!("{scheme}://{host}/{last}"),
        (false, true) => format!("{scheme}://{host}/…/{last}"),
    }
}

/// Context on the error of a download that kept failing with errors worth retrying
/// (connection lost, timeouts, server busy) until its retries ran out. The thing that
/// failed is named inside. Anything else is final: running the same fetch again later
/// is worth it after this error, not after the others. Test with [`gave_up`].
#[derive(Debug)]
pub struct GaveUp(pub String);

impl std::fmt::Display for GaveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "giving up on {} after repeated network failures", self.0)
    }
}

/// Whether `err` is a fetch that ran out of retries ([`GaveUp`]).
pub fn gave_up(err: &anyhow::Error) -> bool {
    err.downcast_ref::<GaveUp>().is_some()
}

/// The folder URL of `manifest_url` (ending in `/`), without query or fragment.
fn base_url(manifest_url: &str) -> Result<String> {
    let (scheme, _) = split_scheme(manifest_url)?;
    let end = manifest_url.find(['?', '#']).unwrap_or(manifest_url.len());
    let path_part = &manifest_url[..end];
    let after_scheme = scheme.len() + 3;
    let slash = path_part[after_scheme..]
        .rfind('/')
        .map(|i| i + after_scheme)
        .context("manifest URL has no path (expected .../manifest.json)")?;
    Ok(path_part[..=slash].to_string())
}

/// ("http" | "https", rest after "://"), case-insensitive scheme.
fn split_scheme(url: &str) -> Result<(&'static str, &str)> {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    if lower.starts_with("https://") {
        Ok(("https", &url[8..]))
    } else if lower.starts_with("http://") {
        Ok(("http", &url[7..]))
    } else {
        bail!("only http:// and https:// links are supported")
    }
}

/// Resolve a `Location` header against the URL that returned it. Refuses a change from
/// https to http and anything but http(s).
pub fn redirect_target(current: &str, location: &str) -> Result<String> {
    let (cur_scheme, rest) = split_scheme(current)?;
    let location = location.trim();
    ensure!(!location.is_empty(), "empty redirect");
    let target = if location.contains("://") {
        location.to_string()
    } else if let Some(net) = location.strip_prefix("//") {
        format!("{cur_scheme}://{net}")
    } else {
        let host_end = rest.find('/').unwrap_or(rest.len());
        let origin = &current[..current.len() - rest.len() + host_end];
        if location.starts_with('/') {
            format!("{origin}{location}")
        } else {
            let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
            let dir_end = rest[..path_end].rfind('/').map_or(host_end, |i| i + 1);
            let prefix = &current[..current.len() - rest.len() + dir_end];
            if dir_end == host_end {
                format!("{prefix}/{location}")
            } else {
                format!("{prefix}{location}")
            }
        }
    };
    let (new_scheme, _) = split_scheme(&target)?;
    ensure!(
        !(cur_scheme == "https" && new_scheme == "http"),
        "refusing redirect from https to http: {}",
        redact_url(&target)
    );
    Ok(target)
}

fn agent(opts: &FetchOptions) -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(opts.connect_timeout))
        .timeout_recv_response(Some(opts.stall_timeout))
        .timeout_per_read(Some(opts.stall_timeout))
        .user_agent(concat!("tenfold/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

/// A failed attempt: retried, or final.
enum Failure {
    Retry(anyhow::Error),
    Fatal(anyhow::Error),
}

struct Client<'a> {
    agent: &'a Agent,
    opts: &'a FetchOptions,
    retries: AtomicU64,
    received: AtomicU64,
}

impl Client<'_> {
    /// GET `url` (with `Range: bytes=<from>-` when `from > 0`), following redirects.
    fn get(&self, url: &str, from: u64) -> Result<Response<Body>, Failure> {
        let mut url = url.to_string();
        for _ in 0..=self.opts.max_redirects {
            let shown = redact_url(&url);
            let mut req = self.agent.get(&url);
            if from > 0 {
                req = req.header("Range", format!("bytes={from}-"));
            }
            let resp = req
                .call()
                .map_err(|e| classify(anyhow!(e).context(format!("GET {shown}"))))?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        Failure::Fatal(anyhow!("redirect without Location from {shown}"))
                    })?;
                url = redirect_target(&url, loc).map_err(Failure::Fatal)?;
                continue;
            }
            return Ok(resp);
        }
        let shown = redact_url(&url);
        Err(Failure::Fatal(anyhow!("too many redirects from {shown}")))
    }

    fn get_manifest(&self, url: &str, progress: &dyn Reporter) -> Result<Manifest> {
        let shown = redact_url(url);
        let mut backoff = Backoff::new(self.opts);
        loop {
            tenfold_store::progress::check(progress)?;
            let attempt = (|| -> Result<Manifest, Failure> {
                let resp = self.get(url, 0)?;
                let status = resp.status().as_u16();
                check_status(status, url)?;
                if status != 200 {
                    return Err(Failure::Fatal(anyhow!(
                        "GET {shown}: unexpected status {status}"
                    )));
                }
                let bytes = resp
                    .into_body()
                    .into_with_config()
                    .limit(MAX_MANIFEST_BYTES)
                    .read_to_vec()
                    .map_err(|e| match e {
                        ureq::Error::BodyExceedsLimit(_) => Failure::Fatal(anyhow!(
                            "manifest at {shown} is over the {MAX_MANIFEST_BYTES} byte limit"
                        )),
                        e => Failure::Retry(anyhow!(e).context(format!("read {shown}"))),
                    })?;
                Manifest::parse(&bytes)
                    .with_context(|| format!("manifest at {shown}"))
                    .map_err(Failure::Fatal)
            })();
            match attempt {
                Ok(m) => return Ok(m),
                Err(Failure::Fatal(e)) => return Err(e),
                Err(Failure::Retry(e)) => {
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    if !backoff.fail(false) {
                        return Err(e.context(GaveUp("the manifest".into())));
                    }
                    backoff.wait(progress)?;
                }
            }
        }
    }

    /// Make `dir/<e.path>` complete and verified. Returns whether it was downloaded
    /// (false: it was already there).
    fn fetch_file(
        &self,
        url: &str,
        dir: &Path,
        e: &ManifestEntry,
        tracker: &Forward,
    ) -> Result<bool> {
        let hash = e.hash()?;
        let dst = dir.join(&e.path);
        let part = PathBuf::from(format!("{}.part", dst.display()));
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        // Already complete?
        if let Ok(m) = fs::symlink_metadata(&dst) {
            if m.is_file() && m.len() == e.size {
                let (h, read) = hash_file(&dst, tracker.tracker, &e.path)?;
                if h == hash && read == e.size {
                    tracker.tracker.add(0, 1, Some(&e.path));
                    return Ok(false);
                }
                tracker.tracker.sub_bytes(read);
            }
        }
        // Bytes of this file currently counted in the tracker.
        let mut counted = 0u64;
        // Longest the `.part` file has been: only growing past it counts as progress
        // (resets the failure count), so a server whose file never matches cannot keep
        // us re-downloading the same bytes forever.
        let mut best = 0u64;
        let mut backoff = Backoff::new(self.opts);
        loop {
            tracker.check()?;
            let have = match fs::metadata(&part) {
                Ok(m) if m.len() <= e.size => m.len(),
                Ok(_) => truncate(&part)?,
                Err(err) if err.kind() == ErrorKind::NotFound => 0,
                Err(err) => return Err(err).with_context(|| format!("stat {}", part.display())),
            };
            recount(tracker.tracker, &mut counted, have);
            if have == e.size {
                let (h, read) = hash_file(&part, &Tracker::new(&Quiet, "", 0, 0), &e.path)?;
                if h == hash && read == e.size {
                    File::options().write(true).open(&part)?.sync_all()?;
                    rename_retrying(&part, &dst)
                        .with_context(|| format!("move {} into place", dst.display()))?;
                    tracker.tracker.add(0, 1, Some(&e.path));
                    return Ok(true);
                }
                // Corrupt: start over.
                truncate(&part)?;
                recount(tracker.tracker, &mut counted, 0);
                self.retries.fetch_add(1, Ordering::Relaxed);
                if !backoff.fail(false) {
                    bail!("{} keeps failing its BLAKE3 check after download", e.path);
                }
                backoff.wait(tracker)?;
                continue;
            }
            best = best.max(have);
            let attempt = self.download(url, &part, have, e.size, tracker, &mut counted);
            let now = fs::metadata(&part).map_or(0, |m| m.len());
            let progressed = now > best;
            best = best.max(now);
            match attempt {
                Ok(()) => {
                    // Stream ended: complete (checked next turn) or short (resumed).
                    if !progressed && now < e.size {
                        self.retries.fetch_add(1, Ordering::Relaxed);
                        if !backoff.fail(false) {
                            return Err(anyhow!("the server keeps sending no data")
                                .context(GaveUp(e.path.clone())));
                        }
                        backoff.wait(tracker)?;
                    }
                }
                Err(Failure::Fatal(err)) => return Err(err),
                Err(Failure::Retry(err)) => {
                    self.retries.fetch_add(1, Ordering::Relaxed);
                    if !backoff.fail(progressed) {
                        return Err(err.context(GaveUp(e.path.clone())));
                    }
                    backoff.wait(tracker)?;
                }
            }
        }
    }

    /// One request for `url` from byte `have`, appending to `part`. Ok when the body
    /// ended cleanly (the file may still be short).
    fn download(
        &self,
        url: &str,
        part: &Path,
        have: u64,
        size: u64,
        tracker: &Forward,
        counted: &mut u64,
    ) -> Result<(), Failure> {
        let resp = self.get(url, have)?;
        let shown = redact_url(url);
        let status = resp.status().as_u16();
        check_status(status, url)?;
        let start = match status {
            206 => {
                let cr = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let (s, e, total) = parse_content_range(cr).ok_or_else(|| {
                    Failure::Retry(anyhow!("{shown}: bad Content-Range {cr:?}; restarting"))
                })?;
                if s != have || e >= size || total.is_some_and(|t| t != size) {
                    // Not the bytes asked for: start the file over.
                    truncate(part).map_err(Failure::Fatal)?;
                    recount(tracker.tracker, counted, 0);
                    return Err(Failure::Retry(anyhow!(
                        "{shown}: server sent range {cr:?} for bytes={have}-; restarting"
                    )));
                }
                s
            }
            // A full body: the server ignored the range (or none was sent). A stated
            // length other than the manifest's means another file: don't write it.
            200 => {
                let len = resp
                    .headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok());
                if len.is_some_and(|l| l != size) {
                    return Err(Failure::Retry(anyhow!(
                        "{shown}: server has {} bytes, the manifest says {size}",
                        len.unwrap_or(0)
                    )));
                }
                0
            }
            416 => {
                truncate(part).map_err(Failure::Fatal)?;
                recount(tracker.tracker, counted, 0);
                return Err(Failure::Retry(anyhow!(
                    "{shown}: range not satisfiable; restarting"
                )));
            }
            _ => {
                return Err(Failure::Fatal(anyhow!(
                    "GET {shown}: unexpected status {status}"
                )))
            }
        };
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(part)
            .with_context(|| format!("open {}", part.display()))
            .map_err(Failure::Fatal)?;
        // Drop anything past `start` (all of it for a full body), then append.
        out.set_len(start)
            .and_then(|_| out.seek(SeekFrom::Start(start)))
            .with_context(|| format!("resize {}", part.display()))
            .map_err(Failure::Fatal)?;
        recount(tracker.tracker, counted, start);
        let mut pos = start;
        let mut reader = resp.into_body().into_reader();
        let mut buf = vec![0u8; 256 << 10];
        let limit = &self.opts.limit;
        loop {
            tracker.check().map_err(Failure::Fatal)?;
            let want = limit.chunk(buf.len());
            let n = match reader.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    let _ = out.flush();
                    return Err(Failure::Retry(
                        anyhow!(err).context(format!("{shown}: connection failed at byte {pos}")),
                    ));
                }
            };
            self.received.fetch_add(n as u64, Ordering::Relaxed);
            if pos + n as u64 > size {
                truncate(part).map_err(Failure::Fatal)?;
                recount(tracker.tracker, counted, 0);
                return Err(Failure::Retry(anyhow!(
                    "{shown}: server sent more than {size} bytes; restarting"
                )));
            }
            out.write_all(&buf[..n])
                .with_context(|| format!("write {}", part.display()))
                .map_err(Failure::Fatal)?;
            pos += n as u64;
            recount(tracker.tracker, counted, pos);
            if !limit.consume(n as u64, &|| tracker.stop.cancelled()) {
                let _ = out.flush();
                return Err(Failure::Fatal(Cancelled.into()));
            }
        }
        out.flush()
            .with_context(|| format!("write {}", part.display()))
            .map_err(Failure::Fatal)?;
        Ok(())
    }
}

/// Final for client errors that a retry cannot fix; retried for the rest.
fn check_status(status: u16, url: &str) -> Result<(), Failure> {
    let shown = redact_url(url);
    match status {
        200..=299 => Ok(()),
        408 | 425 | 429 | 500..=599 => Err(Failure::Retry(anyhow!("GET {shown}: status {status}"))),
        416 => Ok(()),
        _ => Err(Failure::Fatal(anyhow!("GET {shown}: status {status}"))),
    }
}

/// Transport errors are retried, except ones that cannot change.
fn classify(e: anyhow::Error) -> Failure {
    let fatal = e.chain().any(|c| {
        matches!(
            c.downcast_ref::<ureq::Error>(),
            Some(ureq::Error::BadUri(_) | ureq::Error::InvalidProxyUrl)
        )
    });
    if fatal {
        Failure::Fatal(e)
    } else {
        Failure::Retry(e)
    }
}

/// `bytes S-E/T` or `bytes S-E/*` -> (S, E, Some(T) or None).
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = v.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (s, e) = range.split_once('-')?;
    let s: u64 = s.trim().parse().ok()?;
    let e: u64 = e.trim().parse().ok()?;
    if e < s {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse().ok()?),
    };
    Some((s, e, total))
}

fn truncate(path: &Path) -> Result<u64> {
    File::create(path).with_context(|| format!("truncate {}", path.display()))?;
    Ok(0)
}

/// Make the tracker count `now` bytes for this file instead of `*counted`.
fn recount(tracker: &Tracker, counted: &mut u64, now: u64) {
    if now > *counted {
        tracker.add(now - *counted, 0, None);
    } else if now < *counted {
        tracker.sub_bytes(*counted - now);
    }
    *counted = now;
}

fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied && tries < 40 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            r => return r,
        }
    }
}

/// Exponential backoff with a cap on consecutive failures without progress.
struct Backoff {
    next: Duration,
    start: Duration,
    max: Duration,
    failures: u32,
    limit: u32,
}

impl Backoff {
    fn new(opts: &FetchOptions) -> Self {
        Self {
            next: opts.backoff_start,
            start: opts.backoff_start,
            max: opts.backoff_max,
            failures: 0,
            limit: opts.retries,
        }
    }

    /// Record a failure (`progressed`: data arrived first, which resets the count and
    /// the delay). Returns whether another attempt is allowed.
    fn fail(&mut self, progressed: bool) -> bool {
        if progressed {
            self.failures = 0;
            self.next = self.start;
        }
        self.failures += 1;
        self.failures <= self.limit
    }

    /// Sleep the current delay in 100 ms steps (checking for cancel), then double it.
    fn wait(&mut self, r: &dyn Reporter) -> Result<()> {
        let until = Instant::now() + self.next;
        while Instant::now() < until {
            tenfold_store::progress::check(r)?;
            std::thread::sleep(
                until
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100)),
            );
        }
        self.next = (self.next * 2).min(self.max);
        Ok(())
    }
}

/// Cancels when the caller cancels or another worker failed.
struct Stop<'a> {
    inner: &'a dyn Reporter,
    failed: AtomicBool,
}

impl Stop<'_> {
    fn cancelled(&self) -> bool {
        self.failed.load(Ordering::Relaxed) || self.inner.cancelled()
    }
}

/// The fetch tracker plus the shared stop flag, as one reporter for checks and waits.
struct Forward<'a> {
    tracker: &'a Tracker<'a>,
    stop: &'a Stop<'a>,
}

impl Forward<'_> {
    fn check(&self) -> Result<()> {
        if self.stop.cancelled() {
            return Err(Cancelled.into());
        }
        Ok(())
    }
}

impl Reporter for Forward<'_> {
    fn update(&self, p: &Progress) {
        self.tracker.reporter().update(p);
    }
    fn cancelled(&self) -> bool {
        self.stop.cancelled()
    }
}

/// Reports nothing, never cancels (for hashing a finished `.part`).
struct Quiet;

impl Reporter for Quiet {
    fn update(&self, _: &Progress) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_urls() {
        assert_eq!(
            base_url("https://h.example/a/b/manifest.json?sig=1").unwrap(),
            "https://h.example/a/b/"
        );
        assert_eq!(
            base_url("HTTP://127.0.0.1:8080/manifest.json").unwrap(),
            "HTTP://127.0.0.1:8080/"
        );
        assert!(base_url("ftp://h/manifest.json").is_err());
        assert!(base_url("file:///c:/x/manifest.json").is_err());
        assert!(base_url("https://h.example").is_err());
    }

    #[test]
    fn redirects() {
        let cur = "https://a.example/s/packs/00000.pack";
        assert_eq!(
            redirect_target(cur, "https://cdn.example/x").unwrap(),
            "https://cdn.example/x"
        );
        assert_eq!(
            redirect_target(cur, "//cdn.example/x").unwrap(),
            "https://cdn.example/x"
        );
        assert_eq!(
            redirect_target(cur, "/y/z").unwrap(),
            "https://a.example/y/z"
        );
        assert_eq!(
            redirect_target(cur, "00001.pack").unwrap(),
            "https://a.example/s/packs/00001.pack"
        );
        assert_eq!(
            redirect_target("http://a.example", "x").unwrap(),
            "http://a.example/x"
        );
        assert!(redirect_target(cur, "http://cdn.example/x").is_err());
        assert!(redirect_target(cur, "HTTP://cdn.example/x").is_err());
        assert!(redirect_target(cur, "file:///etc/passwd").is_err());
        assert!(redirect_target(cur, "").is_err());
        // http to https is fine.
        assert!(redirect_target("http://a/x", "https://b/y").is_ok());
    }

    #[test]
    fn urls_are_redacted_for_messages() {
        let token = "3f9c0a1b2c3d4e5f60718293a4b5c6d7";
        for (url, want) in [
            (
                format!("https://h.example/{token}/manifest.json"),
                "https://h.example/…/manifest.json",
            ),
            (
                format!("http://127.0.0.1:8080/{token}/packs/00000.pack?sig=abc"),
                "http://127.0.0.1:8080/…/00000.pack",
            ),
            (
                format!("https://h.example/{token}/"),
                "https://h.example/…/",
            ),
            (
                "https://h.example/manifest.json".into(),
                "https://h.example/manifest.json",
            ),
            ("https://user:pw@h.example/".into(), "https://h.example/"),
            ("https://h.example".into(), "https://h.example/"),
            (format!("ftp://h/{token}"), "(link)"),
        ] {
            let got = redact_url(&url);
            assert_eq!(got, want, "{url}");
            assert!(!got.contains(token) && !got.contains("sig") && !got.contains("pw"));
        }
        let e = base_url(&format!("ftp://h/{token}/manifest.json")).unwrap_err();
        assert!(!format!("{e:#}").contains(token));
    }

    #[test]
    fn content_ranges() {
        assert_eq!(parse_content_range("bytes 5-9/10"), Some((5, 9, Some(10))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, 9, None)));
        for bad in [
            "",
            "bytes",
            "bytes 9-5/10",
            "items 0-1/2",
            "bytes a-b/c",
            "bytes 1-2",
        ] {
            assert_eq!(parse_content_range(bad), None, "{bad}");
        }
    }
}
