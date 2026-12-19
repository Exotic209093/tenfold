//! A small HTTP/1.1 server for exactly one store, for a short-lived personal transfer
//! (see `docs/sharing.md`). It is meant to face the internet behind a tunnel or a
//! forwarded port, so every request is treated as hostile:
//!
//! - Only GET and HEAD. Requests resolve through an exact-match table built at start-up
//!   from `manifest.json` (URL path to file); request text is never joined onto a
//!   filesystem path. No directory listings.
//! - Everything lives under `/<token>/` unless the token is turned off; anything else
//!   is a bare 404. The token is compared in constant time.
//! - Caps on connections, request-line and header size and header count; a deadline
//!   for receiving the request head, an idle timeout between keep-alive requests and a
//!   write timeout. Requests with a body are refused.
//! - Single-range `Range` requests (206, 416, `Content-Range`), `Accept-Ranges`, strong
//!   `ETag` from the manifest's BLAKE3, `If-Range` honoured, files streamed through a
//!   fixed buffer.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};

use crate::limit::RateLimit;
use crate::lineage::{read_lineage, LINEAGE_NAME};
use crate::manifest::{read_manifest, to_hex, Manifest, MANIFEST_NAME};

/// Longest request line accepted (414 past it).
pub const MAX_REQUEST_LINE: usize = 2048;
/// Longest request head (request line plus headers) accepted (431 past it).
pub const MAX_HEAD: usize = 8192;
/// Most header lines accepted (431 past it).
pub const MAX_HEADERS: usize = 64;
/// Requests served on one connection before it is closed.
const MAX_REQUESTS_PER_CONNECTION: u32 = 1000;
/// Longest a connection thread blocks in a read before checking for a stop.
const STOP_POLL: Duration = Duration::from_millis(250);
/// Rejected (over-cap) connections kept open briefly to deliver their 503.
const MAX_CLOSING: usize = 64;
/// Size of the buffer files are streamed through.
const SEND_BUF: usize = 64 << 10;

/// Settings for [`Server`].
#[derive(Clone, Debug)]
pub struct ServeOptions {
    /// Address to listen on. Default 127.0.0.1:8080: a tunnel client connects locally.
    pub bind: SocketAddr,
    /// Path prefix every URL needs (`/<token>/...`). `None` serves at `/`.
    pub token: Option<String>,
    /// Base URL to print and put on the page (for example the tunnel's https URL),
    /// instead of one built from the request's `Host` header.
    pub public_url: Option<String>,
    /// Extra downloads listed on the page, served at `/<token>/files/<name>`.
    pub extra_files: Vec<(String, PathBuf)>,
    /// Connections served at once; more are answered 503 and closed.
    pub max_connections: usize,
    /// Time allowed to receive a request's line and headers once it has started.
    pub header_timeout: Duration,
    /// Time a kept-alive connection may wait for its next request.
    pub idle_timeout: Duration,
    /// Time allowed for one write to the client to make progress.
    pub write_timeout: Duration,
    /// Upload speed limit shared by all connections (unlimited by default). Keep a
    /// clone, or use [`Server::upload_limit`], to change it while serving.
    pub upload_limit: RateLimit,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 8080)),
            token: None,
            public_url: None,
            extra_files: Vec::new(),
            max_connections: 32,
            header_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(60),
            upload_limit: RateLimit::unlimited(),
        }
    }
}

/// A new random token: 32 hex digits (128 bits) from the operating system's random
/// source.
pub fn random_token() -> Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| anyhow::anyhow!("OS random source failed: {e}"))?;
    Ok(b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    }))
}

/// One finished or aborted response body (store file, manifest, extra file).
#[derive(Clone, Debug, PartialEq)]
pub struct Transfer {
    /// URL path below the token, for example `packs/00000.pack`.
    pub path: String,
    /// Byte range served, `start..end` (end exclusive).
    pub start: u64,
    pub end: u64,
    /// Bytes actually written to the socket.
    pub sent: u64,
    pub seconds: f64,
    pub client: SocketAddr,
    /// Whether the whole range was sent.
    pub complete: bool,
}

/// Running totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServeStats {
    /// Body bytes sent since start.
    pub bytes_sent: u64,
    /// Requests answered (any status).
    pub requests: u64,
    /// Connections open now.
    pub connections: u64,
}

/// What the server tells its operator. Called from connection threads.
pub trait ServeEvents: Send + Sync {
    /// A response body finished or was aborted.
    fn transfer(&self, t: &Transfer);
    /// Totals, about every `status_every` passed to [`Server::run`].
    fn status(&self, _s: &ServeStats) {}
}

/// What a URL path resolves to.
#[derive(Clone, Debug)]
enum Route {
    Page,
    Bytes {
        data: Arc<Vec<u8>>,
        etag: String,
        mime: &'static str,
    },
    File {
        path: PathBuf,
        size: u64,
        etag: Option<String>,
        mime: &'static str,
    },
}

/// The server. Build with [`Server::new`], then [`Server::run`] until stopped.
pub struct Server {
    listener: TcpListener,
    opts: ServeOptions,
    /// Path below the token (no leading `/`; "" is the page) to what it serves.
    routes: HashMap<String, Route>,
    manifest: Manifest,
    bytes_sent: AtomicU64,
    requests: AtomicU64,
    connections: AtomicUsize,
}

impl Server {
    /// Check `store_dir` against its `manifest.json` (every listed file present with the
    /// listed size; hashes are not recomputed, run `tenfold manifest --check` for that),
    /// build the route table and bind. Errors if the manifest is missing or stale.
    pub fn new(store_dir: &Path, opts: ServeOptions) -> Result<Self> {
        let manifest = read_manifest(store_dir).context(
            "no valid manifest.json in the store folder: run `tenfold manifest <store>` first",
        )?;
        let mut routes = HashMap::new();
        routes.insert(String::new(), Route::Page);
        let manifest_bytes = fs::read(store_dir.join(MANIFEST_NAME))?;
        routes.insert(
            MANIFEST_NAME.to_string(),
            Route::Bytes {
                etag: format!("\"{}\"", to_hex(blake3::hash(&manifest_bytes).as_bytes())),
                data: Arc::new(manifest_bytes),
                mime: "application/json",
            },
        );
        // The copy's lineage (see `crate::lineage`), when it has a valid one for this
        // manifest: lets a friend reuse an earlier download. Optional; never fatal.
        if let Ok(Some(l)) = read_lineage(store_dir) {
            if l.belongs_to(&manifest) {
                if let Ok(bytes) = l.to_json() {
                    routes.insert(
                        LINEAGE_NAME.to_string(),
                        Route::Bytes {
                            etag: format!("\"{}\"", to_hex(blake3::hash(&bytes).as_bytes())),
                            data: Arc::new(bytes),
                            mime: "application/json",
                        },
                    );
                }
            }
        }
        for e in &manifest.files {
            let path = store_dir.join(&e.path);
            let size = fs::metadata(&path).map(|m| m.len()).ok();
            ensure!(
                size == Some(e.size),
                "manifest.json is stale: {} is {}, the manifest says {} bytes. Run `tenfold manifest <store>` again",
                e.path,
                size.map_or("missing".to_string(), |s| format!("{s} bytes")),
                e.size
            );
            routes.insert(
                e.path.clone(),
                Route::File {
                    path,
                    size: e.size,
                    etag: Some(format!("\"{}\"", e.blake3)),
                    mime: "application/octet-stream",
                },
            );
        }
        for (name, path) in &opts.extra_files {
            ensure!(
                valid_extra_name(name),
                "extra file name {name:?} must be letters, digits, '.', '-' or '_'"
            );
            let size = fs::metadata(path)
                .with_context(|| format!("extra file {}", path.display()))?
                .len();
            ensure!(
                routes
                    .insert(
                        format!("files/{name}"),
                        Route::File {
                            path: path.clone(),
                            size,
                            etag: None,
                            mime: "application/octet-stream",
                        },
                    )
                    .is_none(),
                "extra file {name} listed twice"
            );
        }
        if let Some(t) = &opts.token {
            ensure!(
                t.len() >= 8
                    && t.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "token must be at least 8 letters, digits, '-' or '_'"
            );
        }
        if let Some(u) = &opts.public_url {
            ensure!(
                u.starts_with("http://") || u.starts_with("https://"),
                "public URL must start with http:// or https://"
            );
        }
        ensure!(
            opts.max_connections >= 1,
            "max connections must be at least 1"
        );
        let listener =
            TcpListener::bind(opts.bind).with_context(|| format!("listen on {}", opts.bind))?;
        Ok(Self {
            listener,
            opts,
            routes,
            manifest,
            bytes_sent: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            connections: AtomicUsize::new(0),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// The URL of the page (ending in `/`): `public_url` or `http://<bound address>`,
    /// plus the token.
    pub fn base_url(&self) -> Result<String> {
        let root = match &self.opts.public_url {
            Some(u) => u.trim_end_matches('/').to_string(),
            None => format!("http://{}", self.local_addr()?),
        };
        Ok(match &self.opts.token {
            Some(t) => format!("{root}/{t}/"),
            None => format!("{root}/"),
        })
    }

    /// The upload limit every connection shares: [`RateLimit::set`] on it changes the
    /// speed of the transfers under way within a fraction of a second.
    pub fn upload_limit(&self) -> &RateLimit {
        &self.opts.upload_limit
    }

    pub fn stats(&self) -> ServeStats {
        ServeStats {
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            connections: self.connections.load(Ordering::Relaxed) as u64,
        }
    }

    /// Accept and serve connections until `stop` is set (checked every 25 ms), then
    /// stop accepting, shut down every open connection (a transfer in progress ends as
    /// aborted, which `fetch` resumes later) and return once their threads have
    /// finished. Calls `events.status` about every `status_every`.
    pub fn run(
        &self,
        stop: &AtomicBool,
        events: &dyn ServeEvents,
        status_every: Duration,
    ) -> Result<()> {
        self.listener.set_nonblocking(true)?;
        let mut last_status = Instant::now();
        // Rejected connections being closed gently (see `busy`), drained each turn.
        let mut closing: Vec<(TcpStream, Instant)> = Vec::new();
        // A handle on every open connection, to shut them down on stop. Locked only
        // when a connection opens or closes, and once at stop.
        let live: Mutex<HashMap<u64, TcpStream>> = Mutex::new(HashMap::new());
        let mut next_id = 0u64;
        std::thread::scope(|s| -> Result<()> {
            let live = &live;
            let result = loop {
                if stop.load(Ordering::Relaxed) {
                    break Ok(());
                }
                closing.retain_mut(|(c, until)| drain(c, *until));
                match self.listener.accept() {
                    Ok((conn, client)) => {
                        let n = self.connections.fetch_add(1, Ordering::Relaxed) + 1;
                        if n > self.opts.max_connections {
                            self.connections.fetch_sub(1, Ordering::Relaxed);
                            if let Some(c) = busy(conn) {
                                if closing.len() < MAX_CLOSING {
                                    let until = Instant::now() + Duration::from_millis(500);
                                    closing.push((c, until));
                                }
                            }
                            continue;
                        }
                        let id = next_id;
                        next_id += 1;
                        if let Ok(handle) = conn.try_clone() {
                            lock(live).insert(id, handle);
                        }
                        s.spawn(move || {
                            let _ = self.connection(conn, client, stop, events);
                            lock(live).remove(&id);
                            self.connections.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    Err(e)
                        if e.kind() == ErrorKind::WouldBlock || is_transient_accept_error(&e) =>
                    {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    Err(e) => break Err(e).context("accept"),
                }
                if last_status.elapsed() >= status_every {
                    last_status = Instant::now();
                    events.status(&self.stats());
                }
            };
            // Unblock every connection thread; the scope then waits for them.
            for c in lock(live).values() {
                let _ = c.shutdown(Shutdown::Both);
            }
            result
        })
    }

    /// Serve requests on one connection until it closes, errs or times out.
    fn connection(
        &self,
        mut conn: TcpStream,
        client: SocketAddr,
        stop: &AtomicBool,
        events: &dyn ServeEvents,
    ) -> std::io::Result<()> {
        conn.set_nonblocking(false)?;
        conn.set_write_timeout(Some(self.opts.write_timeout))?;
        let _ = conn.set_nodelay(true);
        let mut buf = Vec::with_capacity(1024);
        for served in 0..MAX_REQUESTS_PER_CONNECTION {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let req = match read_head(&mut conn, &mut buf, &self.opts, stop) {
                Ok(Some(head)) => parse_request(&head),
                Ok(None) => break,
                Err(HeadError::TooLong(status)) => Err(status),
                Err(HeadError::Closed) => break,
            };
            self.requests.fetch_add(1, Ordering::Relaxed);
            let req = match req {
                Ok(r) => r,
                Err(status) => {
                    simple(&mut conn, status, true)?;
                    linger(&mut conn);
                    return Ok(());
                }
            };
            let close = !req.keep_alive || served + 1 == MAX_REQUESTS_PER_CONNECTION;
            let mut cx = Reply {
                conn: &mut conn,
                req: &req,
                client,
                close,
                stop,
                events,
            };
            self.respond(&mut cx)?;
            if close {
                break;
            }
        }
        let _ = conn.shutdown(Shutdown::Both);
        Ok(())
    }

    fn respond(&self, cx: &mut Reply) -> std::io::Result<()> {
        let (req, close) = (cx.req, cx.close);
        let conn = &mut *cx.conn;
        let Some(rel) = self.strip_token(&req.path) else {
            return simple(conn, Status::NotFound, close);
        };
        // `/<token>` without the slash: send the browser to the page.
        if rel.is_none() {
            let to = format!("{}/", req.path);
            let head = format!(
                "HTTP/1.1 301 Moved Permanently\r\nLocation: {to}\r\nContent-Length: 0\r\n{}\r\n",
                conn_header(close)
            );
            return conn.write_all(head.as_bytes());
        }
        let rel = rel.unwrap_or_default();
        let Some(route) = self.routes.get(rel) else {
            return simple(conn, Status::NotFound, close);
        };
        match route {
            Route::Page => {
                let page = self.page(req.host.as_deref());
                let etag = format!("\"{}\"", to_hex(blake3::hash(page.as_bytes()).as_bytes()));
                let mime = "text/html; charset=utf-8";
                self.send_bytes(cx, rel, page.as_bytes(), &etag, mime)
            }
            Route::Bytes { data, etag, mime } => self.send_bytes(cx, rel, data, etag, mime),
            Route::File {
                path,
                size,
                etag,
                mime,
            } => {
                let range = pick_range(req, *size, etag.as_deref());
                let (start, end) = match range {
                    Ok(r) => r,
                    Err(()) => return unsatisfiable(conn, *size, close),
                };
                let mut file = match File::open(path) {
                    Ok(f) => f,
                    Err(_) => return simple(conn, Status::Unavailable, true),
                };
                // The file must still be what the manifest describes.
                if file.metadata().map(|m| m.len()).ok() != Some(*size) {
                    return simple(conn, Status::Unavailable, true);
                }
                let partial = (start, end) != (0, *size);
                let head = response_head(partial, start, end, *size, etag.as_deref(), mime, close);
                conn.write_all(head.as_bytes())?;
                if req.head_only {
                    return Ok(());
                }
                file.seek(SeekFrom::Start(start))?;
                let t0 = Instant::now();
                let mut sent = 0u64;
                let mut out = vec![0u8; SEND_BUF];
                let mut result = Ok(());
                let limit = &self.opts.upload_limit;
                while start + sent < end {
                    if cx.stop.load(Ordering::Relaxed) {
                        result = Err(std::io::Error::other("server stopping"));
                        break;
                    }
                    let want = (end - start - sent).min(limit.chunk(SEND_BUF) as u64) as usize;
                    if let Err(e) = file.read_exact(&mut out[..want]) {
                        result = Err(e);
                        break;
                    }
                    if let Err(e) = conn.write_all(&out[..want]) {
                        result = Err(e);
                        break;
                    }
                    sent += want as u64;
                    self.bytes_sent.fetch_add(want as u64, Ordering::Relaxed);
                    if !limit.consume(want as u64, &|| cx.stop.load(Ordering::Relaxed)) {
                        result = Err(std::io::Error::other("server stopping"));
                        break;
                    }
                }
                cx.events.transfer(&Transfer {
                    path: rel.to_string(),
                    start,
                    end,
                    sent,
                    seconds: t0.elapsed().as_secs_f64(),
                    client: cx.client,
                    complete: result.is_ok(),
                });
                result
            }
        }
    }

    /// Send an in-memory body (page, manifest), honouring `Range`.
    fn send_bytes(
        &self,
        cx: &mut Reply,
        rel: &str,
        data: &[u8],
        etag: &str,
        mime: &str,
    ) -> std::io::Result<()> {
        let (req, close, client, events) = (cx.req, cx.close, cx.client, cx.events);
        let conn = &mut *cx.conn;
        let size = data.len() as u64;
        let (start, end) = match pick_range(req, size, Some(etag)) {
            Ok(r) => r,
            Err(()) => return unsatisfiable(conn, size, close),
        };
        let partial = (start, end) != (0, size);
        let head = response_head(partial, start, end, size, Some(etag), mime, close);
        conn.write_all(head.as_bytes())?;
        if req.head_only {
            return Ok(());
        }
        let t0 = Instant::now();
        let mut body = &data[start as usize..end as usize];
        let limit = &self.opts.upload_limit;
        let mut sent = 0u64;
        let mut r = Ok(());
        while !body.is_empty() {
            let (now, rest) = body.split_at(limit.chunk(SEND_BUF).min(body.len()));
            if let Err(e) = conn.write_all(now) {
                r = Err(e);
                break;
            }
            sent += now.len() as u64;
            self.bytes_sent
                .fetch_add(now.len() as u64, Ordering::Relaxed);
            body = rest;
            if !limit.consume(now.len() as u64, &|| cx.stop.load(Ordering::Relaxed)) {
                r = Err(std::io::Error::other("server stopping"));
                break;
            }
        }
        if !rel.is_empty() {
            events.transfer(&Transfer {
                path: rel.to_string(),
                start,
                end,
                sent,
                seconds: t0.elapsed().as_secs_f64(),
                client,
                complete: r.is_ok(),
            });
        }
        r
    }

    /// `Some(Some(rest))` for `/<token>/<rest>`, `Some(None)` for `/<token>` alone (to
    /// redirect), `None` when the token does not match.
    fn strip_token<'p>(&self, path: &'p str) -> Option<Option<&'p str>> {
        let p = path.strip_prefix('/')?;
        let Some(token) = &self.opts.token else {
            return Some(Some(p));
        };
        let (first, rest) = match p.split_once('/') {
            Some((f, r)) => (f, Some(r)),
            None => (p, None),
        };
        if !ct_eq(first.as_bytes(), token.as_bytes()) {
            return None;
        }
        Some(rest)
    }

    /// The HTML page: what this is, size, file count, the fetch command and extras.
    fn page(&self, host: Option<&str>) -> String {
        let base = match (&self.opts.public_url, host.filter(|h| valid_host(h))) {
            (Some(u), _) => u.trim_end_matches('/').to_string(),
            (None, Some(h)) => format!("http://{h}"),
            (None, None) => self.local_addr().map_or_else(
                |_| "http://localhost".to_string(),
                |a| format!("http://{a}"),
            ),
        };
        let base = match &self.opts.token {
            Some(t) => format!("{base}/{t}/"),
            None => format!("{base}/"),
        };
        let cmd = format!("tenfold fetch {base}{MANIFEST_NAME} <folder>");
        let mut extras = String::new();
        for (name, _) in &self.opts.extra_files {
            let _ = write!(
                extras,
                "<li><a href=\"files/{n}\">{n}</a></li>",
                n = html(name)
            );
        }
        let extras = if extras.is_empty() {
            String::new()
        } else {
            format!("<h2>Downloads</h2><ul>{extras}</ul>")
        };
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>tenfold store</title></head>\
             <body><h1>tenfold store</h1>\
             <p>A compressed game store: {files} files, {size}. Download it with tenfold \
             (resumable, every file checked by BLAKE3):</p>\
             <pre>{cmd}</pre>\
             <p>Then restore the game files with <code>tenfold restore &lt;folder&gt; &lt;game folder&gt; --resume</code>.</p>\
             {extras}</body></html>\n",
            files = self.manifest.total_files,
            size = html(&human(self.manifest.total_bytes)),
            cmd = html(&cmd),
        )
    }
}

/// One request being answered.
struct Reply<'a> {
    conn: &'a mut TcpStream,
    req: &'a Request,
    client: SocketAddr,
    /// Close the connection after this response.
    close: bool,
    stop: &'a AtomicBool,
    events: &'a dyn ServeEvents,
}

/// A parsed request.
#[derive(Debug, Default)]
struct Request {
    head_only: bool,
    path: String,
    keep_alive: bool,
    host: Option<String>,
    range: Option<String>,
    if_range: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    BadRequest,
    NotFound,
    MethodNotAllowed,
    PayloadTooLarge,
    UriTooLong,
    HeadersTooLarge,
    Unavailable,
    VersionNotSupported,
}

impl Status {
    fn line(self) -> &'static str {
        match self {
            Status::BadRequest => "400 Bad Request",
            Status::NotFound => "404 Not Found",
            Status::MethodNotAllowed => "405 Method Not Allowed",
            Status::PayloadTooLarge => "413 Content Too Large",
            Status::UriTooLong => "414 URI Too Long",
            Status::HeadersTooLarge => "431 Request Header Fields Too Large",
            Status::Unavailable => "503 Service Unavailable",
            Status::VersionNotSupported => "505 HTTP Version Not Supported",
        }
    }
}

enum HeadError {
    /// The client closed or timed out before a full head arrived.
    Closed,
    TooLong(Status),
}

/// Read one request head (up to and including the blank line) into a String, leaving
/// any bytes after it in `buf`. `Ok(None)`: the connection closed or went idle cleanly
/// before a new request started.
fn read_head(
    conn: &mut TcpStream,
    buf: &mut Vec<u8>,
    opts: &ServeOptions,
    stop: &AtomicBool,
) -> Result<Option<String>, HeadError> {
    let mut deadline: Option<Instant> = None;
    let idle_until = Instant::now() + opts.idle_timeout;
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = find_head_end(buf) {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            buf.drain(..end);
            return Ok(Some(head));
        }
        if buf.len() >= MAX_HEAD {
            let line_end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
            let status = if line_end > MAX_REQUEST_LINE {
                Status::UriTooLong
            } else {
                Status::HeadersTooLarge
            };
            return Err(HeadError::TooLong(status));
        }
        if !buf.contains(&b'\n') && buf.len() > MAX_REQUEST_LINE {
            return Err(HeadError::TooLong(Status::UriTooLong));
        }
        // Before the first byte the idle timeout applies, after it the head deadline.
        let until = match deadline {
            Some(d) => d,
            None if buf.is_empty() => idle_until,
            None => {
                let d = Instant::now() + opts.header_timeout;
                deadline = Some(d);
                d
            }
        };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(HeadError::Closed)
            };
        }
        if stop.load(Ordering::Relaxed) {
            return Err(HeadError::Closed);
        }
        // Short slices, so a stop is noticed within STOP_POLL even on a silent client.
        if conn.set_read_timeout(Some(left.min(STOP_POLL))).is_err() {
            return Err(HeadError::Closed);
        }
        let cap = (MAX_HEAD - buf.len()).min(chunk.len());
        match conn.read(&mut chunk[..cap]) {
            Ok(0) => {
                return if buf.is_empty() {
                    Ok(None)
                } else {
                    Err(HeadError::Closed)
                }
            }
            Ok(n) => {
                if buf.is_empty() && deadline.is_none() {
                    deadline = Some(Instant::now() + opts.header_timeout);
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
                ) => {}
            Err(_) => {
                return if buf.is_empty() {
                    Ok(None)
                } else {
                    Err(HeadError::Closed)
                }
            }
        }
    }
}

/// End (exclusive) of the head: after the first `\r\n\r\n` (or `\n\n`).
fn find_head_end(buf: &[u8]) -> Option<usize> {
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn parse_request(head: &str) -> Result<Request, Status> {
    let mut lines = head.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let line = lines.next().ok_or(Status::BadRequest)?;
    if line.len() > MAX_REQUEST_LINE {
        return Err(Status::UriTooLong);
    }
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Status::BadRequest);
    };
    let http11 = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        v if v.starts_with("HTTP/") => return Err(Status::VersionNotSupported),
        _ => return Err(Status::BadRequest),
    };
    if !target.starts_with('/') || target.bytes().any(|b| b <= b' ' || b >= 0x7f) {
        return Err(Status::BadRequest);
    }
    let path = target
        .split(['?', '#'])
        .next()
        .unwrap_or(target)
        .to_string();
    let mut req = Request {
        path,
        keep_alive: http11,
        ..Request::default()
    };
    let mut count = 0;
    for l in lines {
        if l.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_HEADERS {
            return Err(Status::HeadersTooLarge);
        }
        if l.starts_with([' ', '\t']) {
            return Err(Status::BadRequest); // obsolete line folding
        }
        let (name, value) = l.split_once(':').ok_or(Status::BadRequest)?;
        if name.is_empty() || name.bytes().any(|b| !b.is_ascii_graphic() || b == b':') {
            return Err(Status::BadRequest);
        }
        let value = value.trim();
        match name.to_ascii_lowercase().as_str() {
            "host" => req.host = Some(value.to_string()),
            "range" => req.range = Some(value.to_string()),
            "if-range" => req.if_range = Some(value.to_string()),
            "connection" => {
                let v = value.to_ascii_lowercase();
                if v.split(',').any(|t| t.trim() == "close") {
                    req.keep_alive = false;
                } else if v.split(',').any(|t| t.trim() == "keep-alive") {
                    req.keep_alive = true;
                }
            }
            "content-length" => {
                if value.parse::<u64>().map_or(true, |n| n > 0) {
                    return Err(Status::PayloadTooLarge);
                }
            }
            "transfer-encoding" => return Err(Status::PayloadTooLarge),
            _ => {}
        }
    }
    req.head_only = match method {
        "GET" => false,
        "HEAD" => true,
        _ => return Err(Status::MethodNotAllowed),
    };
    Ok(req)
}

/// The byte range to send: the whole thing unless a valid single `Range` applies (and
/// `If-Range`, if present, names the current ETag). `Err` = unsatisfiable (416).
fn pick_range(req: &Request, size: u64, etag: Option<&str>) -> Result<(u64, u64), ()> {
    let Some(spec) = &req.range else {
        return Ok((0, size));
    };
    if let Some(ir) = &req.if_range {
        // A date or another validator: the client's copy may differ; send it all.
        if etag != Some(ir.as_str()) {
            return Ok((0, size));
        }
    }
    match parse_range(spec, size) {
        RangeSpec::Ignore => Ok((0, size)),
        RangeSpec::Unsatisfiable => Err(()),
        RangeSpec::Range(s, e) => Ok((s, e)),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    /// Missing, malformed or several ranges: serve the whole file (allowed by RFC 9110).
    Ignore,
    Unsatisfiable,
    /// `start..end`, end exclusive.
    Range(u64, u64),
}

fn parse_range(spec: &str, size: u64) -> RangeSpec {
    let Some(set) = spec.trim().strip_prefix("bytes=") else {
        return RangeSpec::Ignore;
    };
    if set.contains(',') {
        return RangeSpec::Ignore;
    }
    let Some((a, b)) = set.trim().split_once('-') else {
        return RangeSpec::Ignore;
    };
    let (a, b) = (a.trim(), b.trim());
    let digits = |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|c| c.is_ascii_digit());
    if a.is_empty() {
        // Suffix: the last `b` bytes.
        if !digits(b) {
            return RangeSpec::Ignore;
        }
        let Ok(n) = b.parse::<u64>() else {
            return RangeSpec::Ignore;
        };
        if n == 0 || size == 0 {
            return RangeSpec::Unsatisfiable;
        }
        return RangeSpec::Range(size - n.min(size), size);
    }
    if !digits(a) || !(b.is_empty() || digits(b)) {
        return RangeSpec::Ignore;
    }
    let (Ok(s), e) = (a.parse::<u64>(), b.parse::<u64>().ok()) else {
        return RangeSpec::Ignore;
    };
    if let Some(e) = e {
        if e < s {
            return RangeSpec::Ignore;
        }
    }
    if s >= size {
        return RangeSpec::Unsatisfiable;
    }
    let end = e.map_or(size, |e| e.saturating_add(1).min(size));
    RangeSpec::Range(s, end)
}

fn response_head(
    partial: bool,
    start: u64,
    end: u64,
    size: u64,
    etag: Option<&str>,
    mime: &str,
    close: bool,
) -> String {
    let mut h = String::new();
    if partial {
        let _ = write!(
            h,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{size}\r\n",
            end - 1
        );
    } else {
        h.push_str("HTTP/1.1 200 OK\r\n");
    }
    let _ = write!(
        h,
        "Content-Length: {}\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n",
        end - start
    );
    if let Some(e) = etag {
        let _ = write!(h, "ETag: {e}\r\n");
    }
    h.push_str(conn_header(close));
    h.push_str("\r\n");
    h
}

fn conn_header(close: bool) -> &'static str {
    if close {
        "Connection: close\r\n"
    } else {
        "Connection: keep-alive\r\n"
    }
}

fn unsatisfiable(conn: &mut TcpStream, size: u64, close: bool) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nAccept-Ranges: bytes\r\nContent-Length: 0\r\n{}\r\n",
        conn_header(close)
    );
    conn.write_all(head.as_bytes())
}

/// A status with an empty body and no detail.
fn simple(conn: &mut TcpStream, status: Status, close: bool) -> std::io::Result<()> {
    let allow = if status == Status::MethodNotAllowed {
        "Allow: GET, HEAD\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {}\r\n{allow}Content-Length: 0\r\n{}\r\n",
        status.line(),
        conn_header(close)
    );
    conn.write_all(head.as_bytes())
}

/// Over the connection cap: a short 503, best effort, without blocking the accept loop.
/// Close after an error response without losing it: stop sending, then read and drop
/// what the client still sends (at most 64 KiB or 500 ms), so unread request bytes do
/// not make the close a reset that discards the response on the client's side.
fn linger(conn: &mut TcpStream) {
    let _ = conn.shutdown(Shutdown::Write);
    let until = Instant::now() + Duration::from_millis(500);
    let mut sink = [0u8; 4096];
    let mut total = 0;
    while total < 64 << 10 {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || conn.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match conn.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    let _ = conn.shutdown(Shutdown::Both);
}

/// Over the connection cap: send a short 503 without blocking the accept loop, stop
/// sending, and return the connection (non-blocking) to be drained by [`drain`] for a
/// moment, so the 503 is not lost to a reset. `None` if the client is already gone.
fn busy(mut conn: TcpStream) -> Option<TcpStream> {
    conn.set_nonblocking(true).ok()?;
    // Fits any socket buffer; a client that cannot take 100 bytes gets nothing.
    let _ = conn.write(
        b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 5\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
    conn.shutdown(Shutdown::Write).ok()?;
    Some(conn)
}

/// Read and drop what a rejected client sends; false (drop it) once it closes, errs,
/// has sent 64 KiB in one turn, or `until` has passed.
fn drain(conn: &mut TcpStream, until: Instant) -> bool {
    if Instant::now() >= until {
        return false;
    }
    let mut sink = [0u8; 4096];
    for _ in 0..16 {
        match conn.read(&mut sink) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
    false
}

fn is_transient_accept_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::TimedOut
    )
}

/// Lock, ignoring poison (the map stays usable if a connection thread panicked).
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Constant-time equality (the length is not secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

fn valid_extra_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && !n.starts_with('.')
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// A `Host` header safe to echo: host name or address characters and a port.
fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 255
        && h.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

fn html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn human(b: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} bytes")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        use RangeSpec::*;
        assert_eq!(parse_range("bytes=0-", 10), Range(0, 10));
        assert_eq!(parse_range("bytes=5-", 10), Range(5, 10));
        assert_eq!(parse_range("bytes=2-4", 10), Range(2, 5));
        assert_eq!(parse_range("bytes=2-400", 10), Range(2, 10));
        assert_eq!(parse_range("bytes=-3", 10), Range(7, 10));
        assert_eq!(parse_range("bytes=-30", 10), Range(0, 10));
        assert_eq!(parse_range("bytes=10-", 10), Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 10), Unsatisfiable);
        assert_eq!(parse_range("bytes=0-", 0), Unsatisfiable);
        for ignore in [
            "",
            "bytes=",
            "bytes=-",
            "bytes=4-2",
            "bytes=0-1,3-4",
            "items=0-1",
            "bytes=a-b",
            "bytes=+1-2",
            "bytes=99999999999999999999999-",
        ] {
            assert_eq!(parse_range(ignore, 10), Ignore, "{ignore}");
        }
    }

    #[test]
    fn requests() {
        let r =
            parse_request("GET /t/x?y=1 HTTP/1.1\r\nHost: a:1\r\nRange: bytes=1-\r\n\r\n").unwrap();
        assert_eq!(
            (r.path.as_str(), r.keep_alive, r.head_only),
            ("/t/x", true, false)
        );
        assert_eq!(r.range.as_deref(), Some("bytes=1-"));
        let r = parse_request("HEAD / HTTP/1.0\r\n\r\n").unwrap();
        assert!(r.head_only && !r.keep_alive);
        let bad = [
            ("POST / HTTP/1.1\r\n\r\n", Status::MethodNotAllowed),
            ("GET / HTTP/2.0\r\n\r\n", Status::VersionNotSupported),
            ("GET http://x/ HTTP/1.1\r\n\r\n", Status::BadRequest),
            ("GET / HTTP/1.1 extra\r\n\r\n", Status::BadRequest),
            ("GET /a\u{7f} HTTP/1.1\r\n\r\n", Status::BadRequest),
            (
                "GET / HTTP/1.1\r\nContent-Length: 5\r\n\r\n",
                Status::PayloadTooLarge,
            ),
            (
                "GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
                Status::PayloadTooLarge,
            ),
            ("GET / HTTP/1.1\r\n folded\r\n\r\n", Status::BadRequest),
            ("GET / HTTP/1.1\r\nno colon\r\n\r\n", Status::BadRequest),
            ("", Status::BadRequest),
        ];
        for (h, want) in bad {
            assert_eq!(parse_request(h).unwrap_err(), want, "{h:?}");
        }
        let many = format!(
            "GET / HTTP/1.1\r\n{}\r\n",
            "X: y\r\n".repeat(MAX_HEADERS + 1)
        );
        assert_eq!(parse_request(&many).unwrap_err(), Status::HeadersTooLarge);
        assert!(parse_request("GET / HTTP/1.1\r\nContent-Length: 0\r\n\r\n").is_ok());
    }

    #[test]
    fn helpers() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(valid_extra_name("tenfold.exe"));
        assert!(!valid_extra_name("../x"));
        assert!(!valid_extra_name(".hidden"));
        assert!(valid_host("example.org:8080"));
        assert!(valid_host("[::1]:80"));
        assert!(!valid_host("x\"><script>"));
        assert_eq!(
            html("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        let t = random_token().unwrap();
        assert_eq!(t.len(), 32);
        assert_ne!(t, random_token().unwrap());
    }
}
