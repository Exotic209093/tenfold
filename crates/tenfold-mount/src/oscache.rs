//! Windows file-cache support for the mount: whether WinFsp lets the cache manager
//! serve reads (`--kernel-cache`), the read plan of `--prewarm-os`, which reads
//! traced ranges through the mounted volume so they sit in the Windows cache,
//! `--open-ahead`, which opens each traced file once on several threads so the
//! on-access scanner's first-open check is paid at mount, and [`Settle`], which tells
//! when all of the background phases have finished.
//!
//! WinFsp enables caching for a file (`FO_CACHE_SUPPORTED`, so cached reads and fast
//! I/O never reach the file system process) only when the volume's `FileInfoTimeout`
//! is `FspTimeoutInfinity32` (`u32::MAX`), the open is not unbuffered, and the open
//! response does not set `DisableCache` (WinFsp `src/sys/create.c`). The user-mode
//! API never sets `DisableCache` itself; the mount sets it for `--writable` files
//! from its Open/Create handlers (the response is reachable through
//! `FspFileSystemGetOperationContext`), so their reads and writes always reach the
//! real files while store files stay cached. Without it, passthrough files were
//! cached write-behind (the real file held zeros until the lazy writer ran) and
//! missed changes made outside the mount (measured with WinFsp 2.2). The same
//! timeout also governs file, volume, directory and security info, because the
//! per-kind overrides apply only with their `*TimeoutValid` bits set, which the
//! `winfsp` crate's setters do not set.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tenfold_store::order::Touch;

/// `FspTimeoutInfinity32`: info never expires and file data goes through the cache
/// manager.
pub const INFINITE: u32 = u32::MAX;

/// File-info timeout without kernel caching (milliseconds).
pub const UNCACHED_MS: u32 = 1000;

/// Why kernel caching is off, if it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheOff {
    /// `--kernel-cache false`.
    Requested,
    /// `--trace`: the trace must log the program's reads, not the cache manager's.
    Trace,
}

/// The kernel-cache decision: `Ok(())` = on, else why it is off.
pub fn kernel_cache(requested: bool, tracing: bool) -> Result<(), CacheOff> {
    if !requested {
        Err(CacheOff::Requested)
    } else if tracing {
        Err(CacheOff::Trace)
    } else {
        Ok(())
    }
}

/// The volume's `FileInfoTimeout` for a kernel-cache decision.
pub fn file_info_timeout(cache: Result<(), CacheOff>) -> u32 {
    if cache.is_ok() {
        INFINITE
    } else {
        UNCACHED_MS
    }
}

/// Largest single read `--prewarm-os` issues.
pub const PIECE: u64 = 1 << 20;

/// One read of the `--prewarm-os` plan: a store path and a byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsRead {
    pub path: String,
    pub range: Range<u64>,
}

/// The reads `--prewarm-os` makes, in trace order: each touch clamped to its file
/// (`size_of` gives the size of a trace path, None for a path not in the store; a
/// touch without a range is the whole file), split into pieces of at most [`PIECE`],
/// bytes already planned skipped (per file, at piece granularity of the ranges given),
/// stopping once `budget` bytes are planned.
pub fn plan(touches: &[Touch], size_of: impl Fn(&str) -> Option<u64>, budget: u64) -> Vec<OsRead> {
    let mut out = Vec::new();
    let mut done: HashMap<String, Vec<Range<u64>>> = HashMap::new();
    let mut total = 0u64;
    for t in touches {
        let Some(size) = size_of(&t.path) else {
            continue;
        };
        let r = t.range.clone().unwrap_or(0..size);
        let (start, end) = (r.start.min(size), r.end.min(size));
        let seen = done.entry(crate::hot::path_key(&t.path)).or_default();
        let mut pos = start;
        while pos < end {
            if total >= budget {
                return out;
            }
            // Skip what an earlier line already covered.
            if let Some(c) = seen.iter().find(|c| c.start <= pos && pos < c.end) {
                pos = c.end;
                continue;
            }
            let next_seen = seen
                .iter()
                .filter(|c| c.start > pos)
                .map(|c| c.start)
                .min()
                .unwrap_or(u64::MAX);
            let stop = end
                .min(pos.saturating_add(PIECE))
                .min(next_seen)
                .min(pos.saturating_add(budget - total));
            out.push(OsRead {
                path: t.path.clone(),
                range: pos..stop,
            });
            seen.push(pos..stop);
            total += stop - pos;
            pos = stop;
        }
    }
    out
}

/// `--prewarm-os` counters, printed at unmount.
#[derive(Default)]
pub struct OsStats {
    pub reads: AtomicU64,
    pub bytes: AtomicU64,
    pub errors: AtomicU64,
    /// Planned bytes.
    pub planned: AtomicU64,
    /// Milliseconds the reads took once started; 0 until done.
    pub ms: AtomicU64,
    pub done: AtomicBool,
}

impl OsStats {
    pub fn report(&self) -> String {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let state = if self.done.load(Ordering::Relaxed) {
            format!("{:.2} s", g(&self.ms) as f64 / 1000.0)
        } else {
            "not finished".into()
        };
        format!(
            "prewarm-os: {} reads, {:.1} of {:.1} MiB planned read through the volume, {}, errors {}",
            g(&self.reads),
            g(&self.bytes) as f64 / (1 << 20) as f64,
            g(&self.planned) as f64 / (1 << 20) as f64,
            state,
            g(&self.errors)
        )
    }
}

/// Run `f` on every item on `threads` threads (at least one, at most one per item),
/// each with its own state from `init`. Items are claimed in order, so one thread runs
/// them in order and more threads start the earliest first. `stop` is checked before
/// each item. Returns when all claimed items are done.
pub fn run_parallel<T: Sync, S>(
    items: &[T],
    threads: usize,
    stop: &AtomicBool,
    init: impl Fn() -> S + Sync,
    f: impl Fn(&mut S, &T) + Sync,
) {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut state = init();
        while !stop.load(Ordering::Relaxed) {
            let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            f(&mut state, item);
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads.clamp(1, items.len().max(1)) {
            // A thread that cannot be started leaves its share to the others.
            let _ = std::thread::Builder::new()
                .name("tenfold-os-worker".into())
                .spawn_scoped(s, work);
        }
        work();
    });
}

/// Perform `plan` with `read(state, path, offset, buf)` (fills `buf`, or fails) on
/// `threads` threads, claimed in plan order (see [`run_parallel`]); each thread keeps
/// its own `state` from `init` (an open file). A failed read is counted and skipped.
pub fn run<S>(
    plan: &[OsRead],
    threads: usize,
    stop: &AtomicBool,
    stats: &OsStats,
    init: impl Fn() -> S + Sync,
    read: impl Fn(&mut S, &str, u64, &mut [u8]) -> std::io::Result<()> + Sync,
) {
    let t0 = Instant::now();
    stats.planned.store(
        plan.iter().map(|r| r.range.end - r.range.start).sum(),
        Ordering::Relaxed,
    );
    run_parallel(
        plan,
        threads,
        stop,
        || (init(), vec![0u8; PIECE as usize]),
        |(state, buf), r| {
            let n = (r.range.end - r.range.start) as usize;
            match read(state, &r.path, r.range.start, &mut buf[..n]) {
                Ok(()) => {
                    stats.reads.fetch_add(1, Ordering::Relaxed);
                    stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        },
    );
    if !stop.load(Ordering::Relaxed) {
        stats
            .ms
            .store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        stats.done.store(true, Ordering::Relaxed);
    }
}

/// The files open-ahead opens: each trace path in the store (`known`), once, in order
/// of first touch.
pub fn open_list(touches: &[Touch], known: impl Fn(&str) -> bool) -> Vec<String> {
    let mut seen = HashSet::new();
    touches
        .iter()
        .filter(|t| known(&t.path) && seen.insert(crate::hot::path_key(&t.path)))
        .map(|t| t.path.clone())
        .collect()
}

/// Open-ahead counters, printed at unmount.
#[derive(Default)]
pub struct OpenStats {
    pub opened: AtomicU64,
    pub errors: AtomicU64,
    pub planned: AtomicU64,
    pub threads: AtomicU64,
    /// Milliseconds the opens took once started; valid when `done`.
    pub ms: AtomicU64,
    pub done: AtomicBool,
}

impl OpenStats {
    pub fn report(&self) -> String {
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let state = if self.done.load(Ordering::Relaxed) {
            format!("{:.2} s", g(&self.ms) as f64 / 1000.0)
        } else {
            "not finished".into()
        };
        format!(
            "open-ahead: {} of {} files opened on {} threads, {}, errors {}",
            g(&self.opened),
            g(&self.planned),
            g(&self.threads),
            state,
            g(&self.errors)
        )
    }
}

/// Open (and close) every file of `files` once with `open`, on `threads` threads, so
/// an on-access scanner sees each file before the program does.
pub fn open_ahead(
    files: &[String],
    threads: usize,
    stop: &AtomicBool,
    stats: &OpenStats,
    open: impl Fn(&str) -> std::io::Result<()> + Sync,
) {
    let t0 = Instant::now();
    stats.planned.store(files.len() as u64, Ordering::Relaxed);
    stats.threads.store(
        threads.clamp(1, files.len().max(1)) as u64,
        Ordering::Relaxed,
    );
    run_parallel(
        files,
        threads,
        stop,
        || (),
        |_, path| match open(path) {
            Ok(()) => {
                stats.opened.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
            }
        },
    );
    if !stop.load(Ordering::Relaxed) {
        stats
            .ms
            .store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        stats.done.store(true, Ordering::Relaxed);
    }
}

/// When the mount is settled: every background phase (block prewarm, open-ahead, OS
/// prewarm) has finished. Each phase calls [`Settle::finish`] once, also when it gives up.
pub struct Settle {
    start: Instant,
    pending: AtomicUsize,
    /// Milliseconds from `start` to the last phase finishing; `u64::MAX` until then.
    ms: AtomicU64,
}

impl Settle {
    pub fn new(start: Instant, phases: usize) -> Self {
        Self {
            start,
            pending: AtomicUsize::new(phases),
            ms: AtomicU64::new(u64::MAX),
        }
    }

    /// Mark one phase finished. The call that finishes the last one gets the time
    /// since `start` (zero if `start` is still ahead); every other call gets None.
    pub fn finish(&self) -> Option<Duration> {
        let left = self.pending.fetch_sub(1, Ordering::AcqRel);
        if left != 1 {
            if left == 0 {
                // More calls than phases: undo, and stay settled.
                self.pending.store(0, Ordering::Release);
            }
            return None;
        }
        // Whole milliseconds, so the settled line and the unmount report agree.
        let ms = Instant::now()
            .saturating_duration_since(self.start)
            .as_millis() as u64;
        self.ms.store(ms, Ordering::Relaxed);
        Some(Duration::from_millis(ms))
    }

    /// The time to settle, once settled.
    pub fn settled(&self) -> Option<Duration> {
        match self.ms.load(Ordering::Relaxed) {
            u64::MAX => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_reads_in_order_counts_errors_and_stops() {
        let plan = plan(
            &[
                t("a", Some(0..(1 << 20) + 3)),
                t("b", None),
                t("a", Some(5..7)),
            ],
            sizes,
            u64::MAX,
        );
        let stats = OsStats::default();
        let stop = AtomicBool::new(false);
        let seen = std::sync::Mutex::new(Vec::new());
        run(
            &plan,
            1,
            &stop,
            &stats,
            || (),
            |_, p, off, buf| {
                seen.lock().unwrap().push((p.to_string(), off, buf.len()));
                if p == "b" {
                    Err(std::io::Error::other("x"))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(
            seen.into_inner().unwrap(),
            [
                ("a".to_string(), 0, 1 << 20),
                ("a".to_string(), 1 << 20, 3),
                ("b".to_string(), 0, 100)
            ]
        );
        assert_eq!(stats.reads.load(Ordering::Relaxed), 2);
        assert_eq!(stats.errors.load(Ordering::Relaxed), 1);
        assert_eq!(stats.bytes.load(Ordering::Relaxed), (1 << 20) + 3);
        assert!(stats.done.load(Ordering::Relaxed));
        assert!(stats.report().contains("errors 1"), "{}", stats.report());

        let stats = OsStats::default();
        stop.store(true, Ordering::Relaxed);
        run(
            &plan,
            4,
            &stop,
            &stats,
            || (),
            |_, _, _, _| panic!("read after stop"),
        );
        assert!(!stats.done.load(Ordering::Relaxed));
        assert!(stats.report().contains("not finished"));
    }

    #[test]
    fn run_parallel_does_each_item_once_with_per_thread_state() {
        let items: Vec<usize> = (0..1000).collect();
        let stop = AtomicBool::new(false);
        let done: Vec<AtomicUsize> = items.iter().map(|_| AtomicUsize::new(0)).collect();
        let states = AtomicUsize::new(0);
        run_parallel(
            &items,
            8,
            &stop,
            || states.fetch_add(1, Ordering::Relaxed),
            |_, &i| {
                done[i].fetch_add(1, Ordering::Relaxed);
            },
        );
        assert!(done.iter().all(|c| c.load(Ordering::Relaxed) == 1));
        let n = states.load(Ordering::Relaxed);
        assert!((1..=8).contains(&n), "{n} thread states");
        // Never more threads than items; zero threads still runs on the caller's.
        let states = AtomicUsize::new(0);
        let count = AtomicUsize::new(0);
        run_parallel(
            &items[..2],
            0,
            &stop,
            || states.fetch_add(1, Ordering::Relaxed),
            |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
            },
        );
        assert_eq!(count.load(Ordering::Relaxed), 2);
        assert_eq!(states.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn run_parallel_stops_between_items() {
        let items: Vec<usize> = (0..10_000).collect();
        let stop = AtomicBool::new(false);
        let count = AtomicUsize::new(0);
        run_parallel(
            &items,
            4,
            &stop,
            || (),
            |_, _| {
                if count.fetch_add(1, Ordering::Relaxed) == 10 {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        );
        // Each thread finishes at most the item it already claimed.
        assert!(count.load(Ordering::Relaxed) <= 11 + 4);
    }

    #[test]
    fn open_list_keeps_first_touch_order_once_per_file() {
        let got = open_list(
            &[
                t("b", Some(0..10)),
                t("missing", None),
                t("A", None),
                t("/b", Some(20..30)),
                t("a", Some(1..2)),
                t("e", None),
            ],
            |p| sizes(p).is_some(),
        );
        assert_eq!(got, ["b", "A", "e"]);
    }

    #[test]
    fn open_ahead_counts_and_reports() {
        let files: Vec<String> = ["a", "b", "bad", "c"].map(String::from).to_vec();
        let stats = OpenStats::default();
        let stop = AtomicBool::new(false);
        open_ahead(&files, 3, &stop, &stats, |p| {
            if p == "bad" {
                Err(std::io::ErrorKind::NotFound.into())
            } else {
                Ok(())
            }
        });
        assert_eq!(stats.opened.load(Ordering::Relaxed), 3);
        assert_eq!(stats.errors.load(Ordering::Relaxed), 1);
        let r = stats.report();
        assert!(
            r.starts_with("open-ahead: 3 of 4 files opened on 3 threads, "),
            "{r}"
        );
        assert!(r.ends_with("errors 1"), "{r}");

        let stats = OpenStats::default();
        stop.store(true, Ordering::Relaxed);
        open_ahead(&files, 2, &stop, &stats, |_| panic!("open after stop"));
        assert!(stats
            .report()
            .contains("0 of 4 files opened on 2 threads, not finished"));
    }

    #[test]
    fn settle_reports_once_when_the_last_phase_finishes() {
        let s = Settle::new(Instant::now(), 3);
        assert!(s.finish().is_none());
        assert!(s.finish().is_none());
        assert!(s.settled().is_none());
        let took = s.finish();
        assert!(took.is_some());
        assert_eq!(s.settled(), took);
        // Extra calls never report again.
        assert!(s.finish().is_none());
        assert!(s.finish().is_none());
        assert!(s.settled().is_some());
        // A start in the future gives zero, not a panic.
        let later = Instant::now() + Duration::from_secs(60);
        let s = Settle::new(later, 1);
        assert_eq!(s.finish(), Some(Duration::ZERO));
    }

    fn t(path: &str, r: Option<Range<u64>>) -> Touch {
        Touch {
            path: path.into(),
            range: r,
        }
    }

    #[test]
    fn cache_on_unless_off_or_tracing() {
        assert_eq!(kernel_cache(true, false), Ok(()));
        assert_eq!(kernel_cache(true, true), Err(CacheOff::Trace));
        assert_eq!(kernel_cache(false, false), Err(CacheOff::Requested));
        assert_eq!(kernel_cache(false, true), Err(CacheOff::Requested));
        assert_eq!(file_info_timeout(Ok(())), u32::MAX);
        assert_eq!(file_info_timeout(Err(CacheOff::Trace)), 1000);
    }

    fn sizes(p: &str) -> Option<u64> {
        match crate::hot::path_key(p).as_str() {
            "a" => Some(3 << 20),
            "b" => Some(100),
            "e" => Some(0),
            _ => None,
        }
    }

    #[test]
    fn plan_clamps_splits_and_skips_unknown() {
        let p = plan(
            &[
                t("A", Some(0..(2 << 20) + 5)),
                t("missing", None),
                t("b", Some(50..1000)),
                t("e", None),
                t("b", Some(200..300)),
            ],
            sizes,
            u64::MAX,
        );
        let got: Vec<_> = p
            .iter()
            .map(|r| (r.path.as_str(), r.range.clone()))
            .collect();
        assert_eq!(
            got,
            [
                ("A", 0..1 << 20),
                ("A", 1 << 20..2 << 20),
                ("A", 2 << 20..(2 << 20) + 5),
                ("b", 50..100),
            ]
        );
    }

    #[test]
    fn plan_skips_bytes_already_planned() {
        let p = plan(
            &[
                t("a", Some(100..200)),
                t("A", Some(0..300)),
                t("/a", Some(150..160)),
            ],
            sizes,
            u64::MAX,
        );
        let got: Vec<_> = p.iter().map(|r| r.range.clone()).collect();
        assert_eq!(got, [100..200, 0..100, 200..300]);
    }

    #[test]
    fn plan_stops_at_budget() {
        let p = plan(&[t("a", None), t("b", None)], sizes, (1 << 20) + 10);
        let got: Vec<_> = p.iter().map(|r| r.range.clone()).collect();
        assert_eq!(got, [0..1 << 20, 1 << 20..(1 << 20) + 10]);
        assert!(plan(&[t("a", None)], sizes, 0).is_empty());
    }
}
