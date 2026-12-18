//! `tenfold replay <trace> --root <dir>`: read every touch of a recorded trace, in
//! trace order, from a folder. The folder may be a native game install or a mounted
//! tenfold drive; both go through exactly the same code, so the two reports compare.
//!
//! Each file is opened on its first touch and kept open (up to `max_open` handles,
//! least recently used closed first), and open time is reported apart from read time,
//! because a per-file open is a known mount overhead. Reads are split into pieces of
//! [`PIECE`] bytes; one piece is one read request and one latency sample.

pub mod drop_cache;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use serde::Serialize;
use tenfold_store::io::{open_unbuffered, read_at, AlignedBuf, ALIGN};
use tenfold_store::order::{parse_trace, Touch};

/// Size of one read request. Whole-file touches and long ranges are read in pieces of
/// this size. 1 MiB is the block size of the load-order store, so on the mount one
/// whole-file piece costs about one block decode, and the latency percentiles stay
/// meaningful (a 64 MiB piece would hide every stall inside one sample). It is also
/// large enough that per-call overhead is small next to the transfer.
pub const PIECE: u64 = 1 << 20;

/// Default bound on open handles; past it the least recently used file is closed and
/// reopened (and counted again) on its next touch.
pub const DEFAULT_MAX_OPEN: usize = 512;

pub struct Options<'a> {
    pub trace: &'a Path,
    pub root: &'a Path,
    /// Open with FILE_FLAG_NO_BUFFERING; reads are widened to `ALIGN` boundaries.
    pub unbuffered: bool,
    pub threads: usize,
    pub max_open: usize,
}

#[derive(Serialize, Debug, Clone)]
pub struct Report {
    pub root: String,
    pub trace: String,
    pub unbuffered: bool,
    pub threads: usize,
    pub piece_bytes: u64,
    /// Lines in the trace.
    pub touches: u64,
    /// Distinct files opened at least once.
    pub files: u64,
    /// Successful opens (more than `files` when handles were closed under the cap).
    pub opens: u64,
    /// Read requests issued (one per piece).
    pub reads: u64,
    /// Requested bytes read: ranges clamped to the file, without alignment padding.
    pub bytes: u64,
    /// Distinct trace paths that could not be opened (missing, unreadable, or outside
    /// the root).
    pub missing_files: u64,
    /// Touches skipped because their file could not be opened.
    pub skipped_touches: u64,
    /// Touches abandoned after a read error.
    pub read_errors: u64,
    pub wall_s: f64,
    /// Requested bytes per second over wall time, in decimal MB (10^6 bytes).
    pub mb_per_s: f64,
    /// Time spent opening files, summed over threads.
    pub open_s: f64,
    pub read_p50_us: f64,
    pub read_p90_us: f64,
    pub read_p99_us: f64,
    pub read_max_us: f64,
}

impl Report {
    pub fn print(&self) {
        let mode = if self.unbuffered {
            "unbuffered"
        } else {
            "buffered"
        };
        println!(
            "replay {} ({} touches) from {}: {mode}, {} thread(s), {} KiB pieces",
            self.trace,
            self.touches,
            self.root,
            self.threads,
            self.piece_bytes >> 10
        );
        println!(
            "  files {}  opens {}  reads {}  bytes {} ({:.1} MB)",
            self.files,
            self.opens,
            self.reads,
            self.bytes,
            self.bytes as f64 / 1e6
        );
        println!(
            "  missing files {}  skipped touches {}  read errors {}",
            self.missing_files, self.skipped_touches, self.read_errors
        );
        let per_open = if self.opens > 0 {
            self.open_s * 1e3 / self.opens as f64
        } else {
            0.0
        };
        println!(
            "  wall {:.3} s  {:.1} MB/s  open time {:.3} s ({per_open:.3} ms per open)",
            self.wall_s, self.mb_per_s, self.open_s
        );
        println!(
            "  read latency us: p50 {:.0}  p90 {:.0}  p99 {:.0}  max {:.0}",
            self.read_p50_us, self.read_p90_us, self.read_p99_us, self.read_max_us
        );
    }
}

/// Called with (trace path, file offset, data) for every piece read. Tests use it to
/// check the bytes; the CLI passes none.
type Sink<'a> = Option<&'a (dyn Fn(&str, u64, &[u8]) + Sync)>;

pub fn run(opts: &Options) -> Result<Report> {
    let bytes =
        std::fs::read(opts.trace).with_context(|| format!("read {}", opts.trace.display()))?;
    let touches = parse_trace(&String::from_utf8_lossy(&bytes));
    let mut r = replay(&touches, opts, None);
    r.trace = opts.trace.display().to_string();
    Ok(r)
}

/// A trace path joined to the root, or None when it would leave the root (absolute,
/// drive-relative, or containing `..`).
fn resolve(root: &Path, rel: &str) -> Option<PathBuf> {
    let p = Path::new(rel);
    p.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| root.join(p))
}

struct Opened {
    file: File,
    len: u64,
}

/// Resolves once per open: Some = usable handle, None = cannot be opened.
type Slot = Arc<OnceLock<Option<Arc<Opened>>>>;

#[derive(Default)]
struct Handles {
    /// Live (or being opened) handles with their last-use tick.
    live: HashMap<String, (Slot, u64)>,
    tick: u64,
    ever_opened: HashSet<String>,
    missing: HashSet<String>,
}

struct Ctx<'a> {
    root: &'a Path,
    unbuffered: bool,
    max_open: usize,
    handles: Mutex<Handles>,
}

#[derive(Default)]
struct Stats {
    opens: u64,
    open_ns: u128,
    reads: u64,
    bytes: u64,
    skipped: u64,
    read_errors: u64,
    latencies_ns: Vec<u64>,
}

impl Ctx<'_> {
    /// The open handle for `path`, opening it if needed. None if it cannot be opened.
    fn handle(&self, path: &str, st: &mut Stats) -> Option<Arc<Opened>> {
        let slot = {
            let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
            if h.missing.contains(path) {
                return None;
            }
            h.tick += 1;
            let tick = h.tick;
            if let Some((slot, last)) = h.live.get_mut(path) {
                *last = tick;
                slot.clone()
            } else {
                while h.live.len() >= self.max_open {
                    let oldest = h
                        .live
                        .iter()
                        .min_by_key(|(_, (_, t))| *t)
                        .map(|(k, _)| k.clone());
                    match oldest {
                        // Workers still holding the Arc keep the file open until done.
                        Some(k) => h.live.remove(&k),
                        None => break,
                    };
                }
                let slot = Slot::default();
                h.live.insert(path.to_string(), (slot.clone(), tick));
                slot
            }
        };
        // Concurrent touches of the same new file wait here for one open.
        let mut opened_here = false;
        let got = slot
            .get_or_init(|| {
                opened_here = true;
                let t = Instant::now();
                let res = self.open(path);
                st.open_ns += t.elapsed().as_nanos();
                res.ok().map(Arc::new)
            })
            .clone();
        if opened_here {
            let mut h = self.handles.lock().unwrap_or_else(|e| e.into_inner());
            if got.is_some() {
                st.opens += 1;
                h.ever_opened.insert(path.to_string());
            } else {
                h.live.remove(path);
                h.missing.insert(path.to_string());
            }
        }
        got
    }

    fn open(&self, path: &str) -> io::Result<Opened> {
        let full = resolve(self.root, path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path leaves root"))?;
        let file = if self.unbuffered {
            open_unbuffered(&full)?
        } else {
            File::open(&full)?
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file"));
        }
        Ok(Opened {
            file,
            len: meta.len(),
        })
    }
}

/// Read `want` (already clamped to the file) into `buf` and return its bytes. Unbuffered
/// reads are widened to `ALIGN` boundaries; the padding is read but not returned.
fn read_piece<'b>(
    file: &File,
    unbuffered: bool,
    want: Range<u64>,
    buf: &'b mut AlignedBuf,
) -> io::Result<&'b [u8]> {
    let a = ALIGN as u64;
    let (start, end) = if unbuffered {
        let end = want.end.div_ceil(a).checked_mul(a).unwrap_or(want.end);
        (want.start / a * a, end)
    } else {
        (want.start, want.end)
    };
    let span = (end - start) as usize;
    let dst = &mut buf.as_mut_slice()[..span];
    let mut got = 0usize;
    // Stop once the requested part is in: an unbuffered read at EOF comes back short
    // and unaligned, and a further read from there would be rejected.
    while start + (got as u64) < want.end {
        let n = read_at(file, start + got as u64, &mut dst[got..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file shrank while reading",
            ));
        }
        got += n;
    }
    let from = (want.start - start) as usize;
    Ok(&dst[from..from + (want.end - want.start) as usize])
}

fn worker(ctx: &Ctx, touches: &[Touch], cursor: &AtomicUsize, sink: Sink) -> Stats {
    let mut st = Stats::default();
    // Room for one piece widened at both ends.
    let mut buf = AlignedBuf::new(PIECE as usize + 2 * ALIGN);
    loop {
        let i = cursor.fetch_add(1, Ordering::Relaxed);
        let Some(t) = touches.get(i) else { break };
        let Some(f) = ctx.handle(&t.path, &mut st) else {
            st.skipped += 1;
            continue;
        };
        let r = match &t.range {
            Some(r) => r.start.min(f.len)..r.end.min(f.len),
            None => 0..f.len,
        };
        let mut off = r.start;
        while off < r.end {
            let piece = off..r.end.min(off.saturating_add(PIECE));
            let t0 = Instant::now();
            let res = read_piece(&f.file, ctx.unbuffered, piece.clone(), &mut buf);
            let ns = t0.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            match res {
                Ok(data) => {
                    st.reads += 1;
                    st.bytes += piece.end - piece.start;
                    st.latencies_ns.push(ns);
                    if let Some(s) = sink {
                        s(&t.path, piece.start, data);
                    }
                }
                Err(_) => {
                    st.read_errors += 1;
                    break;
                }
            }
            off = piece.end;
        }
    }
    st
}

/// Nearest-rank percentile of sorted samples, in microseconds.
fn percentile_us(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1] as f64 / 1e3
}

fn replay(touches: &[Touch], opts: &Options, sink: Sink) -> Report {
    let threads = opts.threads.max(1);
    let ctx = Ctx {
        root: opts.root,
        unbuffered: opts.unbuffered,
        max_open: opts.max_open.max(1),
        handles: Mutex::new(Handles::default()),
    };
    let cursor = AtomicUsize::new(0);
    let t0 = Instant::now();
    let parts: Vec<Stats> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| s.spawn(|| worker(&ctx, touches, &cursor, sink)))
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("replay worker panicked"))
            .collect()
    });
    let wall = t0.elapsed().as_secs_f64();

    let mut total = Stats::default();
    for p in parts {
        total.opens += p.opens;
        total.open_ns += p.open_ns;
        total.reads += p.reads;
        total.bytes += p.bytes;
        total.skipped += p.skipped;
        total.read_errors += p.read_errors;
        total.latencies_ns.extend(p.latencies_ns);
    }
    total.latencies_ns.sort_unstable();
    let lat = &total.latencies_ns;
    let h = ctx.handles.into_inner().unwrap_or_else(|e| e.into_inner());
    Report {
        root: opts.root.display().to_string(),
        trace: String::new(),
        unbuffered: opts.unbuffered,
        threads,
        piece_bytes: PIECE,
        touches: touches.len() as u64,
        files: h.ever_opened.len() as u64,
        opens: total.opens,
        reads: total.reads,
        bytes: total.bytes,
        missing_files: h.missing.len() as u64,
        skipped_touches: total.skipped,
        read_errors: total.read_errors,
        wall_s: wall,
        mb_per_s: if wall > 0.0 {
            total.bytes as f64 / 1e6 / wall
        } else {
            0.0
        },
        open_s: total.open_ns as f64 / 1e9,
        read_p50_us: percentile_us(lat, 0.50),
        read_p90_us: percentile_us(lat, 0.90),
        read_p99_us: percentile_us(lat, 0.99),
        read_max_us: lat.last().map_or(0.0, |&n| n as f64 / 1e3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B_LEN: usize = 2 * PIECE as usize + 12_345;

    fn content(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
            .collect()
    }

    /// `<tmp>/root` with a.bin (10,000 B), b.bin (2 MiB + 12,345 B), c.bin (empty),
    /// sub/d.bin (5,000 B), and `<tmp>/escape.txt` outside the root.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.bin"), content(10_000, 1)).unwrap();
        std::fs::write(root.join("b.bin"), content(B_LEN, 2)).unwrap();
        std::fs::write(root.join("c.bin"), b"").unwrap();
        std::fs::write(root.join("sub/d.bin"), content(5_000, 3)).unwrap();
        std::fs::write(dir.path().join("escape.txt"), b"outside").unwrap();
        (dir, root)
    }

    const TRACE: &str = "a.bin\t100\t200\n\
        a.bin\t150\t200\n\
        b.bin\n\
        a.bin\t9900\t500\n\
        a.bin\t20000\t10\n\
        missing.bin\n\
        missing.bin\t0\t10\n\
        sub\\d.bin\t4095\t2\n\
        c.bin\n\
        ../escape.txt\n\
        b.bin\t1048000\t1000\n";

    type Seen = Vec<(String, u64, Vec<u8>)>;

    fn go(
        root: &Path,
        trace: &str,
        unbuffered: bool,
        threads: usize,
        max_open: usize,
    ) -> (Report, Seen) {
        let touches = parse_trace(trace);
        let seen = Mutex::new(Vec::new());
        let sink = |p: &str, off: u64, d: &[u8]| {
            seen.lock().unwrap().push((p.to_string(), off, d.to_vec()));
        };
        let opts = Options {
            trace: Path::new("t"),
            root,
            unbuffered,
            threads,
            max_open,
        };
        let r = replay(&touches, &opts, Some(&sink));
        let mut seen = seen.into_inner().unwrap();
        seen.sort();
        (r, seen)
    }

    #[test]
    fn counts_are_exact() {
        let (_d, root) = fixture();
        for unbuffered in [false, true] {
            let (r, seen) = go(&root, TRACE, unbuffered, 1, DEFAULT_MAX_OPEN);
            assert_eq!(r.touches, 11);
            assert_eq!(r.files, 4, "a, b, c, d");
            assert_eq!(r.opens, 4);
            assert_eq!(r.missing_files, 2, "missing.bin and ../escape.txt");
            assert_eq!(r.skipped_touches, 3);
            assert_eq!(r.read_errors, 0);
            // 200 + 200 (overlap re-read) + whole b + 100 (clamped) + 0 (past EOF)
            // + 2 + 0 (empty file) + 1000.
            assert_eq!(r.bytes, 200 + 200 + B_LEN as u64 + 100 + 2 + 1000);
            // b.bin whole = 3 pieces; every other non-empty touch is one piece.
            assert_eq!(r.reads, 1 + 1 + 3 + 1 + 1 + 1);
            assert_eq!(seen.len() as u64, r.reads);
            // Every returned byte matches the file.
            for (path, off, data) in &seen {
                let file = std::fs::read(root.join(path)).unwrap();
                let off = *off as usize;
                assert_eq!(&file[off..off + data.len()], &data[..], "{path} @ {off}");
            }
            assert!(r.read_max_us >= r.read_p50_us);
        }
    }

    #[test]
    fn buffered_unbuffered_and_threads_read_the_same_bytes() {
        let (_d, root) = fixture();
        let (base, base_seen) = go(&root, TRACE, false, 1, DEFAULT_MAX_OPEN);
        for (unbuffered, threads) in [(true, 1), (false, 4), (true, 4)] {
            let (r, seen) = go(&root, TRACE, unbuffered, threads, DEFAULT_MAX_OPEN);
            assert_eq!(r.bytes, base.bytes);
            assert_eq!(r.reads, base.reads);
            assert_eq!(r.files, base.files);
            assert_eq!(r.missing_files, base.missing_files);
            assert_eq!(r.skipped_touches, base.skipped_touches);
            assert_eq!(seen, base_seen, "unbuffered={unbuffered} threads={threads}");
        }
    }

    #[test]
    fn handle_cap_reopens_evicted_files() {
        let (_d, root) = fixture();
        let (r, _) = go(&root, "a.bin\nb.bin\na.bin\na.bin\n", false, 1, 1);
        assert_eq!(r.files, 2);
        assert_eq!(r.opens, 3, "a, b, a again after b closed it");
        let (r, _) = go(&root, "a.bin\nb.bin\na.bin\na.bin\n", false, 1, 2);
        assert_eq!(r.opens, 2);
    }

    #[test]
    fn hostile_trace_does_not_panic() {
        let (_d, root) = fixture();
        let mut text = String::from(
            "\t\t\t\n\
             C:/Windows/win.ini\n\
             /etc/passwd\n\
             \\\\server\\share\\x\n\
             a.bin\t18446744073709551615\t1\n\
             a.bin\t0\t18446744073709551615\n\
             a.bin\t-5\t10\n\
             a.bin\tx\ty\n\
             a\0b\n\
             sub\n\
             .\n\
             ..\n",
        );
        text.push_str(&"z".repeat(40_000));
        text.push('\n');
        // Pseudo-random bytes, including tabs, newlines and invalid UTF-8.
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut junk = Vec::new();
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            junk.push(match x % 8 {
                0 => b'\t',
                1 => b'\n',
                2 => b'.',
                3 => b'/',
                _ => (x >> 24) as u8,
            });
        }
        text.push_str(&String::from_utf8_lossy(&junk));
        for (unbuffered, threads) in [(false, 1), (true, 3)] {
            let (r, _) = go(&root, &text, unbuffered, threads, 4);
            // Only the four a.bin lines read anything, and each means the whole file:
            // an overflowing or malformed range is a whole-file touch (`parse_trace`),
            // and the huge length is clamped to the file.
            assert_eq!(r.bytes, 4 * 10_000);
            assert_eq!(r.read_errors, 0);
        }
    }

    #[test]
    fn run_reads_trace_file_and_tolerates_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("t.txt");
        std::fs::write(&trace, "\u{feff}a.bin\nb.bin\t0\t10\n").unwrap();
        let nowhere = dir.path().join("no-such-root");
        let r = run(&Options {
            trace: &trace,
            root: &nowhere,
            unbuffered: false,
            threads: 1,
            max_open: DEFAULT_MAX_OPEN,
        })
        .unwrap();
        assert_eq!((r.touches, r.missing_files, r.skipped_touches), (2, 2, 2));
        assert_eq!(r.bytes, 0);
        let json: serde_json::Value = serde_json::to_value(&r).unwrap();
        for k in [
            "files",
            "opens",
            "reads",
            "bytes",
            "missing_files",
            "wall_s",
            "mb_per_s",
        ] {
            assert!(json.get(k).is_some(), "{k}");
        }
        assert!(run(&Options {
            trace: &dir.path().join("absent.txt"),
            root: &nowhere,
            unbuffered: false,
            threads: 1,
            max_open: 1,
        })
        .is_err());
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let v: Vec<u64> = (1..=100).map(|i| i * 1000).collect();
        assert_eq!(percentile_us(&v, 0.50), 50.0);
        assert_eq!(percentile_us(&v, 0.99), 99.0);
        assert_eq!(percentile_us(&[], 0.5), 0.0);
        assert_eq!(percentile_us(&[7000], 0.9), 7.0);
    }
}
