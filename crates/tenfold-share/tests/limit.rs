//! Speed limits on `serve` (upload) and `fetch` (download), against the real server on
//! 127.0.0.1.
//!
//! This machine and CI machines may be busy, so every timing check bounds the rate from
//! above (a transfer must never be faster than its limit allows, plus a stated slack)
//! and gives generous time for anything that must finish. Nothing assumes a quiet
//! machine.
//!
//! Stated bounds, from `tenfold_share::limit`: over `T` seconds at most
//! `rate * T + burst + connections * chunk` bytes, burst = max(rate / 4, 16 KiB),
//! chunk = max(rate / 20, 1 KiB); a change takes effect within 0.25 s + 50 ms.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tenfold_share::limit::RateLimit;
use tenfold_share::serve::{ServeEvents, ServeOptions, Server, Transfer};
use tenfold_share::{fetch, read_manifest, write_manifest, FetchOptions};
use tenfold_store::{
    is_cancelled, scan, Codec, NoProgress, Order, Progress, Reporter, Store, WriteOptions, Writer,
};

const TOKEN: &str = "limit-token-0123456789";
const KIB: u64 = 1024;
/// Allowance for bytes in flight in socket buffers and progress reported late.
const SLACK: u64 = 256 * KIB;
/// Time a change is given to take effect before measuring (stated: 0.3 s).
const GRACE: Duration = Duration::from_millis(600);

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

/// A store whose one pack holds about 6 MiB of incompressible data.
fn make_store(root: &Path) -> PathBuf {
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), noise(6 << 20, 7)).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = root.join("store");
    let opts = WriteOptions {
        codec: Codec::Zstd(1),
        chunk_avg: 16 << 10,
        block_size: 256 << 10,
        pack_size: 64 << 20,
        batch_bytes: 8 << 20,
    };
    let mut w = Writer::create(&dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();
    write_manifest(&dir, &NoProgress).unwrap();
    dir
}

struct Quiet;

impl ServeEvents for Quiet {
    fn transfer(&self, _: &Transfer) {}
}

struct Running {
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    addr: SocketAddr,
}

impl Running {
    fn start(store: &Path, upload_limit: RateLimit) -> Self {
        let opts = ServeOptions {
            bind: "127.0.0.1:0".parse().unwrap(),
            token: Some(TOKEN.into()),
            write_timeout: Duration::from_secs(30),
            upload_limit,
            ..ServeOptions::default()
        };
        let server = Arc::new(Server::new(store, opts).unwrap());
        let addr = server.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (server.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            s.run(&st, &Quiet, Duration::from_millis(100)).unwrap();
        });
        Self {
            server,
            stop,
            thread: Some(thread),
            addr,
        }
    }

    fn url(&self, rest: &str) -> String {
        format!("{}{rest}", self.server.base_url().unwrap())
    }

    fn stop(&mut self) -> Duration {
        let t = Instant::now();
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            h.join().unwrap();
        }
        t.elapsed()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Most bytes a limit of `rate` may let through in `secs`, with `conns` connections.
fn allowed(rate: u64, secs: f64, conns: u64) -> u64 {
    let burst = (rate / 4).max(16 * KIB);
    let chunk = (rate / 20).max(KIB);
    (rate as f64 * secs) as u64 + burst + conns * chunk + SLACK
}

/// A raw GET of the pack, read on a thread; shares the bytes received so far.
struct Reader {
    got: Arc<Mutex<u64>>,
    thread: std::thread::JoinHandle<u64>,
}

fn read_pack(addr: SocketAddr) -> Reader {
    let got = Arc::new(Mutex::new(0u64));
    let g = got.clone();
    let thread = std::thread::spawn(move || {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        write!(
            c,
            "GET /{TOKEN}/packs/00000.pack HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut buf = vec![0u8; 16 << 10];
        let mut total = 0u64;
        loop {
            match c.read(&mut buf) {
                Ok(0) | Err(_) => return total,
                Ok(n) => {
                    total += n as u64;
                    *g.lock().unwrap() = total;
                }
            }
        }
    });
    Reader { got, thread }
}

impl Reader {
    fn got(&self) -> u64 {
        *self.got.lock().unwrap()
    }
}

#[test]
fn upload_limit_bounds_the_rate_and_follows_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let pack_size = fs::metadata(store.join("packs/00000.pack")).unwrap().len();
    let limit = RateLimit::new(Some(128 * KIB));
    let mut srv = Running::start(&store, limit.clone());
    assert_eq!(srv.server.upload_limit().limit(), Some(128 * KIB));

    // At 128 KiB/s: never faster than the limit.
    let t = Instant::now();
    let r = read_pack(srv.addr);
    std::thread::sleep(Duration::from_millis(1500));
    let (got, secs) = (r.got(), t.elapsed().as_secs_f64());
    assert!(got > 0, "nothing arrived");
    assert!(
        got <= allowed(128 * KIB, secs, 1),
        "{got} bytes in {secs:.2}s at 128 KiB/s"
    );

    // Lowered to 32 KiB/s: after the grace time, the rate follows.
    limit.set(Some(32 * KIB));
    std::thread::sleep(GRACE);
    let (b1, t1) = (r.got(), Instant::now());
    std::thread::sleep(Duration::from_secs(2));
    let (b2, secs) = (r.got(), t1.elapsed().as_secs_f64());
    assert!(
        b2 - b1 <= allowed(32 * KIB, secs, 1),
        "{} bytes in {secs:.2}s at 32 KiB/s",
        b2 - b1
    );

    // Removed: the rest (over a minute at 32 KiB/s) arrives promptly.
    limit.set(None);
    let t = Instant::now();
    let total = r.thread.join().unwrap();
    assert!(total >= pack_size, "{total} of {pack_size}");
    assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());

    // A stop with a throttled transfer under way is still prompt.
    limit.set(Some(16 * KIB));
    let r = read_pack(srv.addr);
    let t = Instant::now();
    while r.got() == 0 {
        assert!(t.elapsed() < Duration::from_secs(30), "no data");
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = srv.stop();
    assert!(took < Duration::from_secs(3), "stop took {took:?}");
    let total = r.thread.join().unwrap();
    assert!(
        total < pack_size,
        "a throttled transfer should not have finished"
    );
}

/// Records the latest progress of a fetch, and cancels on request.
#[derive(Default)]
struct Watch {
    bytes: Mutex<u64>,
    cancel: AtomicBool,
}

impl Reporter for Watch {
    fn update(&self, p: &Progress) {
        if p.phase == "fetch" {
            *self.bytes.lock().unwrap() = p.bytes_done;
        }
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

impl Watch {
    fn bytes(&self) -> u64 {
        *self.bytes.lock().unwrap()
    }
}

fn fetch_opts(limit: RateLimit) -> FetchOptions {
    FetchOptions {
        connections: 2,
        connect_timeout: Duration::from_secs(10),
        stall_timeout: Duration::from_secs(20),
        retries: 3,
        backoff_start: Duration::from_millis(10),
        backoff_max: Duration::from_millis(50),
        limit,
        ..FetchOptions::default()
    }
}

fn same_store(a: &Path, b: &Path) {
    for e in &read_manifest(a).unwrap().files {
        assert_eq!(
            fs::read(a.join(&e.path)).unwrap(),
            fs::read(b.join(&e.path)).unwrap(),
            "{}",
            e.path
        );
    }
    Store::open(b).unwrap();
}

#[test]
fn download_limit_bounds_the_rate_and_follows_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, RateLimit::unlimited());
    let url = srv.url("manifest.json");
    let dst = tmp.path().join("got");
    let limit = RateLimit::new(Some(256 * KIB));
    let watch = Arc::new(Watch::default());
    let (w, u, d, opts) = (
        watch.clone(),
        url.clone(),
        dst.clone(),
        fetch_opts(limit.clone()),
    );
    let t = Instant::now();
    let run = std::thread::spawn(move || fetch(&u, &d, &opts, &*w));

    std::thread::sleep(Duration::from_millis(1500));
    let (got, secs) = (watch.bytes(), t.elapsed().as_secs_f64());
    assert!(got > 0, "nothing arrived");
    assert!(
        got <= allowed(256 * KIB, secs, 2),
        "{got} bytes in {secs:.2}s at 256 KiB/s"
    );

    limit.set(Some(48 * KIB));
    std::thread::sleep(GRACE);
    let (b1, t1) = (watch.bytes(), Instant::now());
    std::thread::sleep(Duration::from_secs(2));
    let (b2, secs) = (watch.bytes(), t1.elapsed().as_secs_f64());
    assert!(
        b2 - b1 <= allowed(48 * KIB, secs, 2),
        "{} bytes in {secs:.2}s at 48 KiB/s",
        b2 - b1
    );

    // Zero means unlimited: the rest (two minutes at 48 KiB/s) arrives promptly.
    limit.set(Some(0));
    assert_eq!(limit.limit(), None);
    let t = Instant::now();
    let report = run.join().unwrap().unwrap();
    assert!(t.elapsed() < Duration::from_secs(30), "{:?}", t.elapsed());
    assert_eq!(report.received_bytes, report.bytes);
    same_store(&store, &dst);
}

#[test]
fn a_throttled_download_cancels_promptly_and_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let store = make_store(tmp.path());
    let srv = Running::start(&store, RateLimit::unlimited());
    let url = srv.url("manifest.json");
    let dst = tmp.path().join("got");
    let watch = Arc::new(Watch::default());
    let (w, u, d) = (watch.clone(), url.clone(), dst.clone());
    let run = std::thread::spawn(move || {
        let r = fetch(&u, &d, &fetch_opts(RateLimit::new(Some(16 * KIB))), &*w);
        (r, Instant::now())
    });
    let t = Instant::now();
    while watch.bytes() == 0 {
        assert!(t.elapsed() < Duration::from_secs(30), "no data");
        std::thread::sleep(Duration::from_millis(20));
    }
    let asked = Instant::now();
    watch.cancel.store(true, Ordering::Relaxed);
    let (r, ended) = run.join().unwrap();
    let err = r.unwrap_err();
    assert!(is_cancelled(&err), "{err:#}");
    // Stated: within 50 ms plus one network read; generous for a loaded machine.
    let took = ended.duration_since(asked);
    assert!(took < Duration::from_secs(3), "cancel took {took:?}");
    let part = dst.join("packs/00000.pack.part");
    let kept = fs::metadata(&part).map_or(0, |m| m.len());

    // Resumed without a limit: only the missing bytes are fetched.
    let r = fetch(&url, &dst, &fetch_opts(RateLimit::unlimited()), &NoProgress).unwrap();
    assert!(
        r.received_bytes <= r.bytes - kept,
        "{} received, {kept} were kept",
        r.received_bytes
    );
    same_store(&store, &dst);
}
