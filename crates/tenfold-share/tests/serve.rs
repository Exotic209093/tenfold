//! `serve` against `fetch` (including an interrupted and resumed transfer), HTTP
//! semantics on raw sockets, and hostile requests. Everything on 127.0.0.1.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tenfold_share::serve::{ServeEvents, ServeOptions, Server, Transfer};
use tenfold_share::{fetch, read_manifest, write_manifest, FetchOptions};
use tenfold_store::{
    is_cancelled, scan, Codec, NoProgress, Order, Progress, Reporter, Store, WriteOptions, Writer,
};

const TOKEN: &str = "test-token-0123456789";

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

/// A store whose first pack is a few MiB, with its manifest.
fn make_store(root: &Path) -> PathBuf {
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), noise(5 << 20, 1)).unwrap();
    fs::write(src.join("b.txt"), b"hello ".repeat(20_000)).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = root.join("store");
    let opts = WriteOptions {
        codec: Codec::Zstd(1),
        chunk_avg: 16 << 10,
        block_size: 256 << 10,
        pack_size: 4 << 20,
        batch_bytes: 8 << 20,
    };
    let mut w = Writer::create(&dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();
    write_manifest(&dir, &NoProgress).unwrap();
    dir
}

#[derive(Default)]
struct Log(Mutex<Vec<Transfer>>);

impl ServeEvents for Log {
    fn transfer(&self, t: &Transfer) {
        self.0.lock().unwrap().push(t.clone());
    }
}

struct Running {
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    log: Arc<Log>,
    thread: Option<std::thread::JoinHandle<()>>,
    addr: SocketAddr,
}

impl Running {
    fn start(store: &Path, tweak: impl FnOnce(&mut ServeOptions)) -> Self {
        let mut opts = ServeOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            token: Some(TOKEN.into()),
            max_connections: 4,
            header_timeout: Duration::from_millis(800),
            idle_timeout: Duration::from_secs(3),
            write_timeout: Duration::from_secs(5),
            ..ServeOptions::default()
        };
        tweak(&mut opts);
        let server = Arc::new(Server::new(store, opts).unwrap());
        let addr = server.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Log::default());
        let (s, st, l) = (server.clone(), stop.clone(), log.clone());
        let thread = std::thread::spawn(move || {
            s.run(&st, &*l, Duration::from_millis(100)).unwrap();
        });
        Self {
            server,
            stop,
            log,
            thread: Some(thread),
            addr,
        }
    }

    fn url(&self, rest: &str) -> String {
        format!("{}{rest}", self.server.base_url().unwrap())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Response: status code, lowercase headers, body (read to EOF).
struct Resp {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn raw(addr: SocketAddr, request: &[u8]) -> Resp {
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(request).unwrap();
    let mut all = Vec::new();
    let _ = c.read_to_end(&mut all);
    parse(&all).unwrap_or_else(|| panic!("no response to {:?}", String::from_utf8_lossy(request)))
}

fn parse(all: &[u8]) -> Option<Resp> {
    let end = all.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = String::from_utf8_lossy(&all[..end]);
    let mut lines = head.split("\r\n");
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Some(Resp {
        status,
        headers,
        body: all[end..].to_vec(),
    })
}

fn get(addr: SocketAddr, path: &str, extra: &str) -> Resp {
    raw(
        addr,
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{extra}Connection: close\r\n\r\n")
            .as_bytes(),
    )
}

fn fetch_opts() -> FetchOptions {
    FetchOptions {
        connections: 1,
        connect_timeout: Duration::from_secs(5),
        stall_timeout: Duration::from_secs(5),
        retries: 3,
        backoff_start: Duration::from_millis(10),
        backoff_max: Duration::from_millis(50),
        max_redirects: 3,
        verify: true,
        ..FetchOptions::default()
    }
}

/// Cancels after `cancelled()` has been asked `n` times.
struct CancelAfter(AtomicU64);

impl Reporter for CancelAfter {
    fn update(&self, _: &Progress) {}
    fn cancelled(&self) -> bool {
        if self.0.load(Ordering::Relaxed) <= 1 {
            return true;
        }
        self.0.fetch_sub(1, Ordering::Relaxed);
        false
    }
}

#[test]
fn fetch_from_serve_resumes_an_interrupted_transfer() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, |_| {});
    let url = srv.url("manifest.json");
    let dst = tmp.path().join("got");
    let pack = store.join("packs/00000.pack");
    let size = fs::metadata(&pack).unwrap().len();

    // Cancel part way into the first pack (index.bin is fetched first and is small).
    let mut cancel_at = 6;
    loop {
        let err = fetch(
            &url,
            &dst,
            &fetch_opts(),
            &CancelAfter(AtomicU64::new(cancel_at)),
        )
        .expect_err("cancelled");
        assert!(is_cancelled(&err), "{err:#}");
        let part = fs::metadata(dst.join("packs/00000.pack.part")).map_or(0, |m| m.len());
        if part > 0 && part < size {
            break;
        }
        assert!(cancel_at < 400, "never stopped inside the first pack");
        cancel_at += 6;
        let _ = fs::remove_dir_all(&dst);
    }
    let r = fetch(&url, &dst, &fetch_opts(), &NoProgress).unwrap();
    assert_eq!(r.verified_files, 2);
    let m = read_manifest(&store).unwrap();
    for e in &m.files {
        assert_eq!(
            fs::read(store.join(&e.path)).unwrap(),
            fs::read(dst.join(&e.path)).unwrap()
        );
    }
    Store::open(&dst).unwrap();
    // The server saw the resumed request and served it to the end.
    let log = srv.log.0.lock().unwrap().clone();
    assert!(
        log.iter()
            .any(|t| t.path == "packs/00000.pack" && t.start > 0 && t.end == size && t.complete),
        "{log:?}"
    );
    // And a rerun downloads nothing.
    let r = fetch(&url, &dst, &fetch_opts(), &NoProgress).unwrap();
    assert_eq!(r.received_bytes, 0);
}

#[test]
fn http_semantics() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let exe = tmp.path().join("tool.bin");
    fs::write(&exe, b"tool bytes").unwrap();
    let srv = Running::start(&store, |o| {
        o.extra_files = vec![("tool.exe".into(), exe.clone())]
    });
    let a = srv.addr;
    let pack = fs::read(store.join("packs/00000.pack")).unwrap();
    let size = pack.len();
    let m = read_manifest(&store).unwrap();
    let etag = format!(
        "\"{}\"",
        m.files
            .iter()
            .find(|e| e.path == "packs/00000.pack")
            .unwrap()
            .blake3
    );
    let p = format!("/{TOKEN}/packs/00000.pack");

    let r = get(a, &format!("/{TOKEN}/"), "");
    assert_eq!(r.status, 200);
    let page = String::from_utf8(r.body).unwrap();
    assert!(
        page.contains(&format!(
            "tenfold fetch http://localhost/{TOKEN}/manifest.json"
        )),
        "{page}"
    );
    assert!(page.contains("files/tool.exe"));

    let r = get(a, &p, "");
    assert_eq!((r.status, r.body.len()), (200, size));
    assert_eq!(r.headers["accept-ranges"], "bytes");
    assert_eq!(r.headers["etag"], etag);
    assert_eq!(r.headers["content-length"], size.to_string());

    let r = get(a, &p, "Range: bytes=10-19\r\n");
    assert_eq!(r.status, 206);
    assert_eq!(r.headers["content-range"], format!("bytes 10-19/{size}"));
    assert_eq!(r.body, &pack[10..20]);

    let r = get(a, &p, "Range: bytes=-5\r\n");
    assert_eq!((r.status, &r.body[..]), (206, &pack[size - 5..]));

    let r = get(a, &p, &format!("Range: bytes={size}-\r\n"));
    assert_eq!(r.status, 416);
    assert_eq!(r.headers["content-range"], format!("bytes */{size}"));

    // If-Range with the current ETag resumes; with another validator sends it all.
    let r = get(a, &p, &format!("Range: bytes=100-\r\nIf-Range: {etag}\r\n"));
    assert_eq!((r.status, r.body.len()), (206, size - 100));
    let r = get(a, &p, "Range: bytes=100-\r\nIf-Range: \"other\"\r\n");
    assert_eq!((r.status, r.body.len()), (200, size));
    let r = get(a, &p, "Range: bytes=0-1,5-6\r\n");
    assert_eq!((r.status, r.body.len()), (200, size));

    let r = raw(
        a,
        format!("HEAD {p} HTTP/1.1\r\nConnection: close\r\n\r\n").as_bytes(),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.headers["content-length"], size.to_string());
    assert!(r.body.is_empty());

    let r = get(a, &format!("/{TOKEN}/files/tool.exe"), "");
    assert_eq!((r.status, &r.body[..]), (200, &b"tool bytes"[..]));
    let r = get(a, &format!("/{TOKEN}/manifest.json"), "");
    assert_eq!(r.body, fs::read(store.join("manifest.json")).unwrap());

    // Outside the token, or not in the table: a bare 404.
    for bad in [
        "/".to_string(),
        "/packs/00000.pack".into(),
        "/wrong-token-0123456789/manifest.json".into(),
        format!("/{TOKEN}/packs/../index.bin"),
        format!("/{TOKEN}/packs/"),
        format!("/{TOKEN}/index.prev"),
        format!("/{TOKEN}//index.bin"),
        format!("/{TOKEN}x/index.bin"),
    ] {
        let r = get(a, &bad, "");
        assert_eq!((r.status, r.body.len()), (404, 0), "{bad}");
    }
    let r = get(a, &format!("/{TOKEN}"), "");
    assert_eq!(r.status, 301);
    assert_eq!(r.headers["location"], format!("/{TOKEN}/"));

    // Keep-alive: two requests on one connection.
    let mut c = TcpStream::connect(a).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let one = format!("GET /{TOKEN}/index.bin HTTP/1.1\r\nHost: x\r\n\r\n");
    let two = format!("GET /{TOKEN}/index.bin HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    c.write_all(format!("{one}{two}").as_bytes()).unwrap();
    let mut all = Vec::new();
    c.read_to_end(&mut all).unwrap();
    let text = String::from_utf8_lossy(&all);
    assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 2);
}

#[test]
fn page_escapes_a_hostile_host_header() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, |_| {});
    let r = raw(
        srv.addr,
        format!("GET /{TOKEN}/ HTTP/1.1\r\nHost: x\"><script>alert(1)</script>\r\nConnection: close\r\n\r\n").as_bytes(),
    );
    let page = String::from_utf8(r.body).unwrap();
    assert!(!page.contains("<script"), "{page}");
    assert!(page.contains(&format!("{}manifest.json", srv.server.base_url().unwrap())));
}

#[test]
fn hostile_requests_get_errors_and_the_server_keeps_working() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, |_| {});
    let a = srv.addr;
    let ok = format!("/{TOKEN}/index.bin");

    let cases: Vec<(Vec<u8>, u16)> = vec![
        (b"\x00\x01\x02garbage\r\n\r\n".to_vec(), 400),
        (b"GET\r\n\r\n".to_vec(), 400),
        (format!("POST {ok} HTTP/1.1\r\nContent-Length: 0\r\n\r\n").into_bytes(), 405),
        (format!("DELETE {ok} HTTP/1.1\r\n\r\n").into_bytes(), 405),
        (format!("GET {ok} HTTP/2.0\r\n\r\n").into_bytes(), 505),
        (format!("GET http://x{ok} HTTP/1.1\r\n\r\n").into_bytes(), 400),
        (format!("GET {ok} HTTP/1.1\r\nContent-Length: 10\r\n\r\n0123456789").into_bytes(), 413),
        (format!("GET {ok} HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").into_bytes(), 413),
        (format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(3000)).into_bytes(), 414),
        (format!("GET {ok} HTTP/1.1\r\nX: {}\r\n\r\n", "b".repeat(9000)).into_bytes(), 431),
        (format!("GET {ok} HTTP/1.1\r\n{}\r\n", "X: y\r\n".repeat(70)).into_bytes(), 431),
        (format!("GET {ok} HTTP/1.1\r\nBad Header: x\r\n\r\n").into_bytes(), 400),
        (format!("GET {ok}\u{e9} HTTP/1.1\r\n\r\n").into_bytes(), 400),
        (format!("GET {ok} HTTP/1.1\r\nRange: bytes=99999999999999999999999999-\r\nConnection: close\r\n\r\n").into_bytes(), 200),
    ];
    for (req, want) in &cases {
        let r = raw(a, req);
        assert_eq!(
            r.status,
            *want,
            "{:?}",
            String::from_utf8_lossy(&req[..req.len().min(80)])
        );
    }
    let r = raw(a, format!("POST {ok} HTTP/1.1\r\n\r\n").as_bytes());
    assert_eq!(r.headers["allow"], "GET, HEAD");

    // Random bytes never crash it.
    for i in 0..200usize {
        let mut junk = noise(1 + (i * 37) % 600, 7 + i as u64);
        if i % 3 == 0 {
            junk.extend_from_slice(b"\r\n\r\n");
        }
        let mut c = TcpStream::connect(a).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let _ = c.write_all(&junk);
        let _ = c.shutdown(std::net::Shutdown::Write);
        let mut sink = Vec::new();
        let _ = c.read_to_end(&mut sink);
    }
    assert_eq!(get(a, &ok, "").status, 200);
}

#[test]
fn slow_heads_time_out_and_connections_are_capped() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, |_| {});
    let a = srv.addr;

    // A head that never finishes is dropped after the header timeout, unanswered.
    let mut slow = TcpStream::connect(a).unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    slow.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap();
    let t = std::time::Instant::now();
    let mut buf = Vec::new();
    let _ = slow.read_to_end(&mut buf);
    assert!(buf.is_empty());
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());

    // Four idle connections fill the cap; a fifth gets 503.
    let idle: Vec<TcpStream> = (0..4).map(|_| TcpStream::connect(a).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let r = get(a, &format!("/{TOKEN}/index.bin"), "");
    assert_eq!(r.status, 503);
    drop(idle);
    // Once they close, service resumes.
    let mut ok = false;
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if get(a, &format!("/{TOKEN}/index.bin"), "").status == 200 {
            ok = true;
            break;
        }
    }
    assert!(ok);
}

#[test]
fn refuses_to_start_on_a_missing_or_stale_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let opts = || ServeOptions {
        bind: "127.0.0.1:0".parse().unwrap(),
        ..ServeOptions::default()
    };
    let mut pack = fs::read(store.join("packs/00000.pack")).unwrap();
    pack.push(0);
    fs::write(store.join("packs/00000.pack"), &pack).unwrap();
    let err = Server::new(&store, opts()).err().expect("stale");
    assert!(format!("{err:#}").contains("tenfold manifest"), "{err:#}");
    fs::remove_file(store.join("manifest.json")).unwrap();
    let err = Server::new(&store, opts()).err().expect("missing");
    assert!(format!("{err:#}").contains("tenfold manifest"), "{err:#}");
    write_manifest(&store, &NoProgress).unwrap();
    let bad = |o: &mut ServeOptions| o.token = Some("short".into());
    let mut o = opts();
    bad(&mut o);
    assert!(Server::new(&store, o).is_err());
    let mut o = opts();
    o.extra_files = vec![("../x".into(), store.join("index.bin"))];
    assert!(Server::new(&store, o).is_err());
    assert!(Server::new(&store, opts()).is_ok());
}

#[test]
fn without_a_token_the_store_is_at_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, |o| o.token = None);
    assert_eq!(get(srv.addr, "/", "").status, 200);
    assert_eq!(get(srv.addr, "/manifest.json", "").status, 200);
    let dst = tmp.path().join("got");
    fetch(&srv.url("manifest.json"), &dst, &fetch_opts(), &NoProgress).unwrap();
    Store::open(&dst).unwrap();
}

#[test]
fn stop_returns_promptly_with_open_connections() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let mut srv = Running::start(&store, |o| o.idle_timeout = Duration::from_secs(30));
    // One idle connection, one half-sent request.
    let _idle = TcpStream::connect(srv.addr).unwrap();
    let mut half = TcpStream::connect(srv.addr).unwrap();
    half.write_all(b"GET / HTTP/1.1\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let t = std::time::Instant::now();
    srv.stop.store(true, Ordering::Relaxed);
    srv.thread.take().unwrap().join().unwrap();
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[test]
fn lineage_is_served_when_it_belongs_to_the_copy() {
    use tenfold_share::lineage::{manifest_copy_id, Lineage, LINEAGE_NAME};
    use tenfold_share::{fetch_lineage, write_lineage};
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let m = read_manifest(&store).unwrap();
    let id = manifest_copy_id(&m).unwrap();

    // None yet: the fetch says so (404), not an error.
    let srv = Running::start(&store, |_| {});
    let url = srv.url("manifest.json");
    assert_eq!(
        fetch_lineage(&url, &m, &fetch_opts(), &NoProgress).unwrap(),
        None
    );
    drop(srv);

    let l = Lineage::successor(&id, &"a".repeat(64), None, vec!["x".into()]).unwrap();
    write_lineage(&store, &l).unwrap();
    let srv = Running::start(&store, |_| {});
    let url = srv.url("manifest.json");
    assert_eq!(
        fetch_lineage(&url, &m, &fetch_opts(), &NoProgress).unwrap(),
        Some(l.clone())
    );
    assert_eq!(
        get(srv.addr, &format!("/{TOKEN}/{LINEAGE_NAME}"), "").status,
        200
    );
    // Without the token: nothing.
    assert_eq!(get(srv.addr, &format!("/{LINEAGE_NAME}"), "").status, 404);
    drop(srv);

    // A lineage for another copy is neither written nor served.
    let other = Lineage::successor(&"b".repeat(64), &id, None, vec![]).unwrap();
    assert!(write_lineage(&store, &other).is_err());
    fs::write(store.join(LINEAGE_NAME), other.to_json().unwrap()).unwrap();
    let srv = Running::start(&store, |_| {});
    assert_eq!(
        get(srv.addr, &format!("/{TOKEN}/{LINEAGE_NAME}"), "").status,
        404
    );
    let url = srv.url("manifest.json");
    assert_eq!(
        fetch_lineage(&url, &m, &fetch_opts(), &NoProgress).unwrap(),
        None
    );
    // Hostile bytes are not served either.
    drop(srv);
    fs::write(store.join(LINEAGE_NAME), b"{not json").unwrap();
    let srv = Running::start(&store, |_| {});
    assert_eq!(
        get(srv.addr, &format!("/{TOKEN}/{LINEAGE_NAME}"), "").status,
        404
    );
}
