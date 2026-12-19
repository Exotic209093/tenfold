//! `fetch` and `check_store` against a tiny HTTP server on 127.0.0.1 that can serve
//! ranges, ignore them, drop or stall connections, corrupt data and redirect.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tenfold_share::{check_store, fetch, write_manifest, FetchOptions, RateLimit};
use tenfold_store::{
    is_cancelled, scan, Codec, NoProgress, Order, Progress, Reporter, Store, WriteOptions, Writer,
};

#[derive(Clone, Debug)]
enum Behavior {
    /// Honour ranges.
    Normal,
    /// Always 200 with the whole file.
    IgnoreRange,
    /// Send this many body bytes, then close the connection (the first `times` requests).
    DropAfter(usize, u32),
    /// Send this many body bytes, then go silent for the duration (first `times`).
    Stall(usize, Duration, u32),
    /// Flip one byte of the body (the first `times` requests; u32::MAX = always).
    Corrupt(u32),
    /// 302 to another path.
    Redirect(String),
    /// Answer with this status and no body.
    Status(u16),
}

#[derive(Default)]
struct State {
    files: Mutex<HashMap<String, Vec<u8>>>,
    behavior: Mutex<HashMap<String, Behavior>>,
    /// (path, Range start) of every request.
    log: Mutex<Vec<(String, Option<u64>)>>,
}

struct Server {
    base: String,
    state: Arc<State>,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if sp.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(conn) = conn else { continue };
                let st = st.clone();
                std::thread::spawn(move || {
                    let _ = handle(conn, &st);
                });
            }
        });
        Self {
            base: format!("http://{addr}/"),
            state,
            stop,
            addr,
        }
    }

    fn put(&self, path: &str, data: Vec<u8>) {
        self.state
            .files
            .lock()
            .unwrap()
            .insert(path.to_string(), data);
    }

    fn behave(&self, path: &str, b: Behavior) {
        self.state
            .behavior
            .lock()
            .unwrap()
            .insert(path.to_string(), b);
    }

    fn log(&self) -> Vec<(String, Option<u64>)> {
        self.state.log.lock().unwrap().clone()
    }

    fn clear_log(&self) {
        self.state.log.lock().unwrap().clear();
    }

    /// Serve every file of the store folder `dir` (its manifest and the files it lists).
    fn serve_store(&self, dir: &Path) {
        let m = tenfold_share::read_manifest(dir).unwrap();
        self.put(
            "manifest.json",
            fs::read(dir.join("manifest.json")).unwrap(),
        );
        for e in &m.files {
            self.put(&e.path, fs::read(dir.join(&e.path)).unwrap());
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
    }
}

fn handle(mut conn: TcpStream, st: &State) -> std::io::Result<()> {
    let mut reader = BufReader::new(conn.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .trim_start_matches('/')
        .to_string();
    let mut range = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" {
            break;
        }
        let lower = h.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("range: bytes=") {
            range = v.trim().trim_end_matches('-').parse::<u64>().ok();
        }
    }
    st.log.lock().unwrap().push((path.clone(), range));
    let behavior = {
        let mut map = st.behavior.lock().unwrap();
        let b = map.get(&path).cloned().unwrap_or(Behavior::Normal);
        // Count down the limited behaviours.
        let next = match &b {
            Behavior::DropAfter(n, t) if *t > 1 => Some(Behavior::DropAfter(*n, t - 1)),
            Behavior::Stall(n, d, t) if *t > 1 => Some(Behavior::Stall(*n, *d, t - 1)),
            Behavior::Corrupt(t) if *t > 1 && *t != u32::MAX => Some(Behavior::Corrupt(t - 1)),
            Behavior::DropAfter(..) | Behavior::Stall(..) => Some(Behavior::Normal),
            Behavior::Corrupt(1) => Some(Behavior::Normal),
            _ => None,
        };
        if let Some(n) = next {
            map.insert(path.clone(), n);
        }
        b
    };
    let data = st.files.lock().unwrap().get(&path).cloned();
    match &behavior {
        Behavior::Redirect(to) => {
            return write!(
                conn,
                "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        Behavior::Status(s) => {
            return write!(
                conn,
                "HTTP/1.1 {s} X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        _ => {}
    }
    let Some(mut data) = data else {
        return write!(
            conn,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    };
    if let Behavior::Corrupt(_) = behavior {
        let mid = data.len() / 2;
        data[mid] ^= 0x55;
    }
    let len = data.len() as u64;
    let start = match (&behavior, range) {
        (Behavior::IgnoreRange, _) | (_, None) => None,
        (_, Some(s)) => Some(s),
    };
    let body: &[u8] = match start {
        Some(s) if s >= len => {
            return write!(
                conn,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
        Some(s) => {
            write!(
                conn,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{}/{len}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                len - 1,
                len - s
            )?;
            &data[s as usize..]
        }
        None => {
            write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
            )?;
            &data[..]
        }
    };
    match behavior {
        Behavior::DropAfter(n, _) => {
            conn.write_all(&body[..n.min(body.len())])?;
            conn.flush()?;
            conn.shutdown(std::net::Shutdown::Both)
        }
        Behavior::Stall(n, d, _) => {
            conn.write_all(&body[..n.min(body.len())])?;
            conn.flush()?;
            std::thread::sleep(d);
            conn.write_all(&body[n.min(body.len())..])
        }
        _ => conn.write_all(body),
    }
}

fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

/// A store with several packs and its manifest, in `root/store`; returns its folder.
fn make_store(root: &Path) -> std::path::PathBuf {
    let src = root.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.bin"), noise(300_000, 1)).unwrap();
    fs::write(src.join("sub/b.bin"), noise(200_000, 2)).unwrap();
    fs::write(src.join("c.txt"), b"hello ".repeat(20_000)).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = root.join("store");
    let opts = WriteOptions {
        codec: Codec::Zstd(1),
        chunk_avg: 4096,
        block_size: 64 << 10,
        pack_size: 160 << 10,
        batch_bytes: 1 << 20,
    };
    let mut w = Writer::create(&dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();
    write_manifest(&dir, &NoProgress).unwrap();
    dir
}

fn opts() -> FetchOptions {
    FetchOptions {
        connections: 2,
        connect_timeout: Duration::from_secs(5),
        stall_timeout: Duration::from_millis(700),
        retries: 3,
        backoff_start: Duration::from_millis(10),
        backoff_max: Duration::from_millis(50),
        max_redirects: 3,
        verify: true,
        ..FetchOptions::default()
    }
}

fn assert_same_store(a: &Path, b: &Path) {
    let m = tenfold_share::read_manifest(a).unwrap();
    for e in &m.files {
        assert_eq!(
            fs::read(a.join(&e.path)).unwrap(),
            fs::read(b.join(&e.path)).unwrap(),
            "{}",
            e.path
        );
        assert!(!b.join(format!("{}.part", e.path)).exists());
    }
    Store::open(b).unwrap();
}

#[test]
fn fetch_downloads_and_a_rerun_downloads_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let m = tenfold_share::read_manifest(&store).unwrap();
    assert!(m.files.len() >= 4, "want several packs: {}", m.files.len());
    let srv = Server::start();
    srv.serve_store(&store);
    let dst = tmp.path().join("got");
    let url = format!("{}manifest.json", srv.base);

    let r = fetch(&url, &dst, &opts(), &NoProgress).unwrap();
    assert_eq!(r.downloaded, m.total_files);
    assert_eq!(r.skipped, 0);
    assert_eq!(r.received_bytes, m.total_bytes);
    assert_eq!(r.verified_files, 3);
    assert_same_store(&store, &dst);
    assert!(check_store(&dst, &NoProgress).unwrap().is_ok());

    srv.clear_log();
    let r = fetch(&url, &dst, &opts(), &NoProgress).unwrap();
    assert_eq!(
        (r.downloaded, r.skipped, r.received_bytes),
        (0, m.total_files, 0)
    );
    let paths: Vec<String> = srv.log().into_iter().map(|(p, _)| p).collect();
    assert_eq!(paths, ["manifest.json"]);
}

#[test]
fn dropped_connection_resumes_with_a_range() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    srv.behave("packs/00000.pack", Behavior::DropAfter(50_000, 2));
    let dst = tmp.path().join("got");
    let r = fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap();
    assert!(r.retries >= 2, "{r:?}");
    let starts: Vec<Option<u64>> = srv
        .log()
        .into_iter()
        .filter(|(p, _)| p == "packs/00000.pack")
        .map(|(_, r)| r)
        .collect();
    assert_eq!(starts, [None, Some(50_000), Some(100_000)]);
    assert_same_store(&store, &dst);
}

#[test]
fn resume_and_retry_behave_the_same_under_a_speed_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    srv.behave("packs/00000.pack", Behavior::DropAfter(50_000, 2));
    srv.behave("packs/00001.pack", Behavior::Corrupt(1));
    let dst = tmp.path().join("got");
    let url = format!("{}manifest.json", srv.base);
    let o = FetchOptions {
        limit: RateLimit::new(Some(4 << 20)),
        ..opts()
    };
    let r = fetch(&url, &dst, &o, &NoProgress).unwrap();
    assert!(r.retries >= 3, "{r:?}");
    let starts: Vec<Option<u64>> = srv
        .log()
        .into_iter()
        .filter(|(p, _)| p == "packs/00000.pack")
        .map(|(_, r)| r)
        .collect();
    assert_eq!(starts, [None, Some(50_000), Some(100_000)]);
    assert_same_store(&store, &dst);
    // A rerun under the limit downloads nothing.
    let r = fetch(&url, &dst, &o, &NoProgress).unwrap();
    assert_eq!(r.received_bytes, 0);
}

#[test]
fn stalled_connection_is_dropped_and_resumed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    srv.behave(
        "packs/00001.pack",
        Behavior::Stall(30_000, Duration::from_secs(4), 1),
    );
    let dst = tmp.path().join("got");
    let r = fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap();
    assert!(r.retries >= 1);
    assert!(srv
        .log()
        .iter()
        .any(|(p, r)| p == "packs/00001.pack" && r.is_some_and(|s| s >= 30_000)));
    assert_same_store(&store, &dst);
}

#[test]
fn server_ignoring_ranges_restarts_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    srv.behave("packs/00000.pack", Behavior::IgnoreRange);
    let dst = tmp.path().join("got");
    fs::create_dir_all(dst.join("packs")).unwrap();
    // A correct first half already on disk: the 200 reply must replace, not append.
    let pack = fs::read(store.join("packs/00000.pack")).unwrap();
    fs::write(dst.join("packs/00000.pack.part"), &pack[..pack.len() / 2]).unwrap();
    fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap();
    assert!(srv
        .log()
        .iter()
        .any(|(p, r)| p == "packs/00000.pack" && *r == Some(pack.len() as u64 / 2)));
    assert_same_store(&store, &dst);
}

#[test]
fn corrupt_part_files_are_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    let dst = tmp.path().join("got");
    fs::create_dir_all(dst.join("packs")).unwrap();
    let p0 = fs::metadata(store.join("packs/00000.pack")).unwrap().len() as usize;
    // Full length but wrong, and longer than the file.
    fs::write(dst.join("packs/00000.pack.part"), vec![7u8; p0]).unwrap();
    fs::write(dst.join("packs/00001.pack.part"), vec![7u8; 10 << 20]).unwrap();
    // A wrong file already at its final name is replaced too.
    fs::write(dst.join("index.bin"), b"not an index").unwrap();
    // So is one of the right size with other content.
    let p1 = fs::metadata(store.join("packs/00002.pack")).unwrap().len() as usize;
    fs::write(dst.join("packs/00002.pack"), vec![9u8; p1]).unwrap();
    let r = fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap();
    assert_eq!(r.skipped, 0);
    assert_same_store(&store, &dst);
}

#[test]
fn corrupt_downloads_retry_then_give_up() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    let url = format!("{}manifest.json", srv.base);

    srv.behave("packs/00000.pack", Behavior::Corrupt(1));
    let dst = tmp.path().join("once");
    fetch(&url, &dst, &opts(), &NoProgress).unwrap();
    assert_same_store(&store, &dst);

    srv.behave("packs/00000.pack", Behavior::Corrupt(u32::MAX));
    let dst = tmp.path().join("always");
    let err = fetch(&url, &dst, &opts(), &NoProgress).unwrap_err();
    assert!(format!("{err:#}").contains("BLAKE3"), "{err:#}");
    assert!(!dst.join("packs/00000.pack").exists());
}

#[test]
fn missing_file_is_a_prompt_error_and_redirects_are_followed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    srv.behave(
        "go/manifest.json",
        Behavior::Redirect("/manifest.json".into()),
    );
    let dst = tmp.path().join("got");
    // The redirect target's folder is the base: files come from "/".
    fetch(
        &format!("{}go/manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .expect_err("files are relative to the URL given, /go/, where none exist");

    let dst = tmp.path().join("got2");
    srv.behave("packs/00000.pack", Behavior::Status(404));
    let err = fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("404"), "{err:#}");

    srv.behave(
        "packs/00000.pack",
        Behavior::Redirect("/packs/00000.pack.real".into()),
    );
    srv.put(
        "packs/00000.pack.real",
        fs::read(store.join("packs/00000.pack")).unwrap(),
    );
    fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap();
    assert_same_store(&store, &dst);
}

#[test]
fn hostile_manifests_are_rejected_without_writing_outside() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    let good = String::from_utf8(fs::read(store.join("manifest.json")).unwrap()).unwrap();
    let dst = tmp.path().join("deep/got");
    let cases = [
        good.replacen("packs/00000.pack", "../escape.pack", 1),
        good.replacen("packs/00000.pack", "/abs/00000.pack", 1),
        good.replacen("packs/00000.pack", "C:/x/00000.pack", 1),
        good.replacen("packs/00000.pack", "packs/../../escape.pack", 1),
        good.replacen("packs/00000.pack", "packs/00000.exe", 1),
        good.replacen("\"version\": 1", "\"version\": 9", 1),
        "{".repeat(100),
    ];
    for (i, c) in cases.iter().enumerate() {
        assert_ne!(c, &good, "case {i} did not change the manifest");
        srv.put("manifest.json", c.clone().into_bytes());
        assert!(
            fetch(
                &format!("{}manifest.json", srv.base),
                &dst,
                &opts(),
                &NoProgress
            )
            .is_err(),
            "case {i}"
        );
    }
    // Over the size cap: refused while reading, not parsed.
    srv.put("manifest.json", vec![b' '; (16 << 20) + 10]);
    let err = fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("limit"), "{err:#}");
    // A size far beyond the data: never allocated, the download just comes up short.
    let m = tenfold_share::read_manifest(&store).unwrap();
    let e = m
        .files
        .iter()
        .find(|e| e.path == "packs/00000.pack")
        .unwrap();
    let huge = good
        .replacen(
            &format!("\"size\": {}", e.size),
            "\"size\": 1000000000000000",
            1,
        )
        .replacen(
            &format!("\"total_bytes\": {}", m.total_bytes),
            &format!(
                "\"total_bytes\": {}",
                m.total_bytes - e.size + 1_000_000_000_000_000
            ),
            1,
        );
    srv.put("manifest.json", huge.into_bytes());
    assert!(fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress
    )
    .is_err());
    assert!(!tmp.path().join("escape.pack").exists());
    assert!(!tmp.path().join("deep/escape.pack").exists());
}

struct CancelAt(AtomicBool);

impl Reporter for CancelAt {
    fn update(&self, p: &Progress) {
        if p.bytes_done > 0 {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[test]
fn fetch_can_be_cancelled_and_resumed() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Server::start();
    srv.serve_store(&store);
    srv.behave(
        "packs/00000.pack",
        Behavior::Stall(10_000, Duration::from_millis(300), 1),
    );
    let dst = tmp.path().join("got");
    let url = format!("{}manifest.json", srv.base);
    let err = fetch(&url, &dst, &opts(), &CancelAt(AtomicBool::new(false))).unwrap_err();
    assert!(is_cancelled(&err), "{err:#}");
    assert!(Store::open(&dst).is_err());
    fetch(&url, &dst, &opts(), &NoProgress).unwrap();
    assert_same_store(&store, &dst);
}

#[test]
fn check_reports_missing_incomplete_corrupt_and_extra() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let r = check_store(&store, &NoProgress).unwrap();
    assert!(r.is_ok());
    assert_eq!(r.ok, r.files);
    assert!(r.extra.is_empty(), "{:?}", r.extra);

    let p1 = fs::read(store.join("packs/00001.pack")).unwrap();
    fs::write(store.join("packs/00001.pack"), &p1[..p1.len() - 10]).unwrap();
    let mut p2 = fs::read(store.join("packs/00002.pack")).unwrap();
    p2[5] ^= 1;
    fs::write(store.join("packs/00002.pack"), &p2).unwrap();
    fs::remove_file(store.join("packs/00000.pack")).unwrap();
    fs::write(store.join("packs/00003.pack.part"), b"x").unwrap();
    fs::write(store.join("index.prev"), b"x").unwrap();

    let r = check_store(&store, &NoProgress).unwrap();
    assert!(!r.is_ok());
    assert_eq!(r.missing, ["packs/00000.pack"]);
    assert_eq!(r.incomplete.len(), 1);
    assert_eq!(r.incomplete[0].path, "packs/00001.pack");
    assert_eq!(r.corrupt.len(), 1);
    assert_eq!(r.corrupt[0].path, "packs/00002.pack");
    assert_eq!(r.extra, ["index.prev", "packs/00003.pack.part"]);

    // The manifest in the folder is untrusted too.
    let good = fs::read_to_string(store.join("manifest.json")).unwrap();
    fs::write(
        store.join("manifest.json"),
        good.replacen("index.bin", "../index.bin", 1),
    )
    .unwrap();
    assert!(check_store(&store, &NoProgress).is_err());
    fs::write(store.join("manifest.json"), vec![b' '; (16 << 20) + 1]).unwrap();
    assert!(check_store(&store, &NoProgress).is_err());
}

#[test]
fn slim_conversion_refreshes_the_manifest_and_the_store_fetches() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let before = tenfold_share::read_manifest(&store).unwrap();

    tenfold_store::slim::make_slim(&store, false).unwrap();
    // A manifest written before the conversion no longer matches index.bin: the check
    // flags it (the slim index is shorter, so it shows as incomplete), not silently ok.
    let stale = check_store(&store, &NoProgress).unwrap();
    assert!(!stale.is_ok());
    let flagged: Vec<&str> = stale
        .incomplete
        .iter()
        .chain(&stale.corrupt)
        .map(|p| p.path.as_str())
        .collect();
    assert_eq!(flagged, ["index.bin"]);

    assert!(tenfold_share::refresh_index_entry(&store, &NoProgress).unwrap());
    let after = tenfold_share::read_manifest(&store).unwrap();
    assert_eq!(
        after,
        tenfold_share::build_manifest(&store, &NoProgress).unwrap()
    );
    assert_eq!(after.files[1..], before.files[1..], "packs unchanged");
    assert!(after.total_bytes < before.total_bytes);
    assert!(check_store(&store, &NoProgress).unwrap().is_ok());

    let srv = Server::start();
    srv.serve_store(&store);
    let dst = tmp.path().join("got");
    let r = fetch(
        &format!("{}manifest.json", srv.base),
        &dst,
        &opts(),
        &NoProgress,
    )
    .unwrap();
    assert_eq!(r.verified_files, 3);
    assert_same_store(&store, &dst);
    assert!(Store::open(&dst).unwrap().index().slim);

    // No manifest: nothing to refresh.
    fs::remove_file(dst.join("manifest.json")).unwrap();
    assert!(!tenfold_share::refresh_index_entry(&dst, &NoProgress).unwrap());
}

#[test]
fn a_reusing_manifest_rereads_only_what_changed_since() {
    use tenfold_share::{build_manifest, build_manifest_reusing, read_manifest};
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let prev = read_manifest(&store).unwrap();
    let at = fs::metadata(store.join("manifest.json"))
        .unwrap()
        .modified()
        .unwrap();
    // Nothing changed: the same manifest as a full one.
    let full = build_manifest(&store, &NoProgress).unwrap();
    assert_eq!(
        build_manifest_reusing(&store, &prev, at, &NoProgress).unwrap(),
        full
    );

    // A pack rewritten with the same size after the manifest: read again.
    let p0 = store.join("packs/00000.pack");
    let mut data = fs::read(&p0).unwrap();
    data[10] ^= 1;
    fs::write(&p0, &data).unwrap();
    let f = fs::File::options().write(true).open(&p0).unwrap();
    f.set_modified(at + Duration::from_secs(10)).unwrap();
    drop(f);
    let m = build_manifest_reusing(&store, &prev, at, &NoProgress).unwrap();
    assert_eq!(m, build_manifest(&store, &NoProgress).unwrap());
    assert_ne!(m, prev);

    // The contract: a file that looks untouched (same size, not newer) keeps its hash,
    // which is why this is only for stores that grew by `update`.
    let f = fs::File::options().write(true).open(&p0).unwrap();
    f.set_modified(at - Duration::from_secs(10)).unwrap();
    drop(f);
    let m = build_manifest_reusing(&store, &prev, at, &NoProgress).unwrap();
    let e = m
        .files
        .iter()
        .find(|e| e.path == "packs/00000.pack")
        .unwrap();
    let old = prev
        .files
        .iter()
        .find(|e| e.path == "packs/00000.pack")
        .unwrap();
    assert_eq!(e.blake3, old.blake3);
}
