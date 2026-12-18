//! A Cloudflare quick tunnel: a temporary public `https://<name>.trycloudflare.com`
//! address for the local server, made by `cloudflared tunnel --url <local>`.
//!
//! `cloudflared` has no machine-readable output for the address, so two sources are
//! used, whichever answers first:
//!
//! - Its log on stderr: after "Your quick Tunnel has been created! Visit it at ..." it
//!   prints the URL inside a text box. Any `https://<one label>.trycloudflare.com`
//!   word on any line is taken; `api.trycloudflare.com` (the service it asks for a
//!   tunnel, named in error messages) is not.
//! - Its metrics server: `GET /quicktunnel` answers `{"hostname":"<name>.trycloudflare.com"}`.
//!   The app picks a free local port and passes it with `--metrics`.
//!
//! The process is started without a console window, in a job object that ends it when
//! the app ends (even on a crash), and is stopped when sharing stops. Quick tunnels are
//! Cloudflare's free testing service: no uptime guarantee, a new address each time, at
//! most 200 requests in flight.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};

const DOMAIN: &str = "trycloudflare.com";
/// Log lines kept for the error details.
const LOG_LINES: usize = 40;

/// The tunnel URL in one line of `cloudflared` output, as `https://<host>`.
pub fn url_in_line(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("https://") {
        let start = from + i + "https://".len();
        let host: String = lower[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
            .collect();
        if let Some(h) = tunnel_host(&host) {
            return Some(format!("https://{h}"));
        }
        from = start;
    }
    None
}

/// `<label>.trycloudflare.com` (lower case) if `host` is one, the label being a valid
/// DNS label other than `api`.
fn tunnel_host(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let label = host.strip_suffix(DOMAIN)?.strip_suffix('.')?;
    let ok = !label.is_empty()
        && label.len() <= 63
        && label != "api"
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    ok.then_some(host)
}

/// The tunnel URL from the metrics server's `/quicktunnel` JSON body.
pub fn url_in_metrics(body: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Quick {
        hostname: String,
    }
    let q: Quick = serde_json::from_str(body.trim()).ok()?;
    tunnel_host(&q.hostname).map(|h| format!("https://{h}"))
}

/// Ask the metrics server at `addr` for the tunnel URL (one short HTTP/1.0 request).
pub fn query_metrics(addr: SocketAddr, timeout: Duration) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&addr, timeout).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    s.write_all(format!("GET /quicktunnel HTTP/1.0\r\nHost: {addr}\r\n\r\n").as_bytes())
        .ok()?;
    let mut resp = Vec::new();
    s.take(64 * 1024).read_to_end(&mut resp).ok()?;
    let resp = String::from_utf8_lossy(&resp);
    let (head, body) = resp.split_once("\r\n\r\n")?;
    let ok = head.starts_with("HTTP/1.") && head.split(' ').nth(1) == Some("200");
    if !ok {
        return None;
    }
    url_in_metrics(body)
}

/// Where `cloudflared` is: on PATH, or where its Windows installers put it.
pub fn find_cloudflared() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if cfg!(windows) {
        for (var, sub) in [
            ("ProgramFiles(x86)", "cloudflared"),
            ("ProgramFiles", "cloudflared"),
            ("LOCALAPPDATA", "Microsoft\\WinGet\\Links"),
        ] {
            if let Some(base) = std::env::var_os(var) {
                dirs.push(Path::new(&base).join(sub));
            }
        }
    }
    find_in(&dirs, name)
}

/// The first `dir/name` that is a file.
pub fn find_in(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// What the tunnel is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Starting,
    Ready(String),
    /// The process ended (with what it last logged).
    Exited(String),
}

/// A running `cloudflared` (or, in tests, any command that prints like it).
pub struct Tunnel {
    child: Child,
    #[cfg(windows)]
    _job: crate::win::KillOnClose,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    url: Mutex<Option<String>>,
    log: Mutex<VecDeque<String>>,
    stop: AtomicBool,
}

impl Tunnel {
    /// Start a quick tunnel to `local` (for example `http://127.0.0.1:50123`).
    pub fn start(cloudflared: &Path, local: &str) -> Result<Self> {
        // A free port for the metrics server (closed again before cloudflared binds it;
        // if something takes it in between, the log still gives the URL).
        let metrics = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .context("find a free local port")?;
        let mut cmd = Command::new(cloudflared);
        cmd.args(["tunnel", "--no-autoupdate", "--metrics"])
            .arg(metrics.to_string())
            .args(["--url", local]);
        Self::spawn(cmd, Some(metrics))
    }

    /// Run `cmd`, reading the URL from its stderr (and from the metrics server at
    /// `metrics`, if given).
    pub fn spawn(mut cmd: Command, metrics: Option<SocketAddr>) -> Result<Self> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("start {:?}", cmd.get_program()))?;
        #[cfg(windows)]
        let job = match crate::win::KillOnClose::new(&child) {
            Ok(j) => j,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).context("tie the tunnel process to the app");
            }
        };
        let shared = Arc::new(Shared::default());
        let stderr = child.stderr.take().context("no stderr pipe")?;
        let s = shared.clone();
        std::thread::Builder::new()
            .name("tunnel-log".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    if let Some(url) = url_in_line(&line) {
                        s.url
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(url);
                    }
                    let mut log = s.log.lock().unwrap_or_else(|p| p.into_inner());
                    if log.len() == LOG_LINES {
                        log.pop_front();
                    }
                    log.push_back(line);
                }
            })
            .context("start the tunnel log reader")?;
        if let Some(addr) = metrics {
            let s = shared.clone();
            std::thread::Builder::new()
                .name("tunnel-metrics".into())
                .spawn(move || {
                    // Ask every half second for up to two minutes, until a URL is known.
                    for _ in 0..240 {
                        if s.stop.load(Ordering::Relaxed) || s.url().is_some() {
                            return;
                        }
                        if let Some(url) = query_metrics(addr, Duration::from_secs(2)) {
                            s.url
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .get_or_insert(url);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                })
                .context("start the tunnel address poller")?;
        }
        Ok(Self {
            child,
            #[cfg(windows)]
            _job: job,
            shared,
        })
    }

    pub fn status(&mut self) -> Status {
        if let Ok(Some(code)) = self.child.try_wait() {
            let log = self.log();
            let last = log
                .iter()
                .rev()
                .find(|l| !l.trim().is_empty())
                .cloned()
                .unwrap_or_default();
            return Status::Exited(format!("cloudflared ended ({code}): {last}"));
        }
        match self.shared.url() {
            Some(u) => Status::Ready(u),
            None => Status::Starting,
        }
    }

    /// The last lines it logged.
    pub fn log(&self) -> Vec<String> {
        self.shared
            .log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// End the process and wait for it.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Shared {
    fn url(&self) -> Option<String> {
        self.url.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn url_from_log_lines() {
        // The box cloudflared prints (current format), with and without timestamps.
        let lines = [
            "2026-12-18T10:00:00Z INF +--------------------------------------------------------------------------------------------+",
            "2026-12-18T10:00:00Z INF |  Your quick Tunnel has been created! Visit it at (it may take some time to be reachable):  |",
            "2026-12-18T10:00:00Z INF |  https://quiet-river-maple-oak.trycloudflare.com                                           |",
        ];
        assert_eq!(url_in_line(lines[0]), None);
        assert_eq!(url_in_line(lines[1]), None);
        assert_eq!(
            url_in_line(lines[2]).as_deref(),
            Some("https://quiet-river-maple-oak.trycloudflare.com")
        );
        assert_eq!(
            url_in_line("|  HTTPS://Abc-1.TryCloudflare.com  |").as_deref(),
            Some("https://abc-1.trycloudflare.com")
        );
        assert_eq!(
            url_in_line("visit https://a.trycloudflare.com/path?x").as_deref(),
            Some("https://a.trycloudflare.com")
        );
    }

    #[test]
    fn other_links_are_not_the_tunnel() {
        for line in [
            "2026-12-18T10:00:00Z INF Requesting new quick Tunnel on trycloudflare.com...",
            "ERR failed to request quick Tunnel: Post \"https://api.trycloudflare.com/tunnel\": dial tcp: lookup",
            "INF Thank you for trying Cloudflare Tunnel. Read https://developers.cloudflare.com/cloudflare-one/connections/connect-apps",
            "INF https://trycloudflare.com",
            "INF https://a.b.trycloudflare.com",
            "INF https://-a.trycloudflare.com",
            "INF https://a.trycloudflare.com.evil.example",
            "INF http://a.trycloudflare.com",
            "",
        ] {
            assert_eq!(url_in_line(line), None, "{line}");
        }
        // A later valid URL on the same line after an invalid one is still found.
        assert_eq!(
            url_in_line("see https://api.trycloudflare.com then https://ok.trycloudflare.com")
                .as_deref(),
            Some("https://ok.trycloudflare.com")
        );
    }

    #[test]
    fn url_from_metrics() {
        assert_eq!(
            url_in_metrics("{\"hostname\":\"abc-def.trycloudflare.com\"}\n").as_deref(),
            Some("https://abc-def.trycloudflare.com")
        );
        assert_eq!(url_in_metrics("{\"hostname\":\"\"}"), None);
        assert_eq!(url_in_metrics("{\"hostname\":\"evil.example\"}"), None);
        assert_eq!(url_in_metrics("not json"), None);
    }

    #[test]
    fn metrics_query_against_a_local_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut req = [0u8; 1024];
            let n = s.read(&mut req).unwrap();
            assert!(String::from_utf8_lossy(&req[..n]).starts_with("GET /quicktunnel "));
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"hostname\":\"x-y.trycloudflare.com\"}")
                .unwrap();
        });
        assert_eq!(
            query_metrics(addr, Duration::from_secs(5)).as_deref(),
            Some("https://x-y.trycloudflare.com")
        );
        server.join().unwrap();
        // Nothing listening: no answer, no hang.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert_eq!(query_metrics(free, Duration::from_secs(2)), None);
    }

    #[test]
    fn finds_in_dirs() {
        let t = tempfile::tempdir().unwrap();
        let a = t.path().join("a");
        let b = t.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(b.join("tool.exe")).unwrap(); // a folder, not a file
        std::fs::write(a.join("tool.exe"), b"").unwrap();
        assert_eq!(
            find_in(&[b.clone(), a.clone()], "tool.exe"),
            Some(a.join("tool.exe"))
        );
        assert_eq!(find_in(&[b], "tool.exe"), None);
    }

    /// A stand-in for cloudflared that prints the box to stderr and then waits.
    fn fake(url_line: &str) -> Command {
        if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args([
                "/C",
                &format!("echo INF Starting tunnel 1>&2 & echo {url_line} 1>&2 & ping -n 60 127.0.0.1 >nul"),
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                &format!("echo 'INF Starting tunnel' >&2; echo '{url_line}' >&2; sleep 60"),
            ]);
            c
        }
    }

    fn wait_for(t: &mut Tunnel, want: impl Fn(&Status) -> bool) -> Status {
        let start = Instant::now();
        loop {
            let s = t.status();
            if want(&s) {
                return s;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "stuck at {s:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn process_gives_url_and_stops() {
        let mut t = Tunnel::spawn(
            fake("INF ^|  https://fake-tunnel.trycloudflare.com  ^|"),
            None,
        )
        .unwrap();
        let s = wait_for(&mut t, |s| !matches!(s, Status::Starting));
        assert_eq!(
            s,
            Status::Ready("https://fake-tunnel.trycloudflare.com".into())
        );
        assert!(t.log().iter().any(|l| l.contains("Starting tunnel")));
        let start = Instant::now();
        t.stop();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(matches!(t.status(), Status::Exited(_)));
    }

    #[test]
    fn process_that_ends_reports_it() {
        let cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args([
                "/C",
                "echo ERR failed to request quick Tunnel 1>&2 & exit 1",
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                "echo 'ERR failed to request quick Tunnel' >&2; exit 1",
            ]);
            c
        };
        let mut t = Tunnel::spawn(cmd, None).unwrap();
        let s = wait_for(&mut t, |s| matches!(s, Status::Exited(_)));
        // The log reader may still be catching up with the last line; the status is
        // what matters.
        assert!(matches!(s, Status::Exited(_)));
    }

    #[test]
    fn missing_program_is_an_error() {
        assert!(Tunnel::start(
            Path::new("no-such-cloudflared-here.exe"),
            "http://127.0.0.1:1"
        )
        .is_err());
    }
}
