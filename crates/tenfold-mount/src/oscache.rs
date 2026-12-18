//! Windows file-cache support for the mount: whether WinFsp lets the cache manager
//! serve reads (`--kernel-cache`), and the read plan of `--prewarm-os`, which reads
//! traced ranges through the mounted volume so they sit in the Windows cache.
//!
//! WinFsp enables caching for a file (`FO_CACHE_SUPPORTED`, so cached reads and fast
//! I/O never reach the file system process) only when the volume's `FileInfoTimeout`
//! is `FspTimeoutInfinity32` (`u32::MAX`), the open is not unbuffered, and the open
//! response does not set `DisableCache` (WinFsp `src/sys/create.c`). The user-mode
//! API never sets `DisableCache`, so caching is all or nothing per volume. The same
//! timeout also governs file, volume, directory and security info, because the
//! per-kind overrides apply only with their `*TimeoutValid` bits set, which the
//! `winfsp` crate's setters do not set.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
    /// `--writable`: caching is per volume, and passthrough files would be cached
    /// write-behind (the real file holds zeros until the lazy writer runs) and would
    /// not see changes made outside the mount (measured with WinFsp 2.2).
    Writable,
}

/// The kernel-cache decision: `Ok(())` = on, else why it is off.
pub fn kernel_cache(requested: bool, tracing: bool, writable: bool) -> Result<(), CacheOff> {
    if !requested {
        Err(CacheOff::Requested)
    } else if tracing {
        Err(CacheOff::Trace)
    } else if writable {
        Err(CacheOff::Writable)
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

/// Perform `plan` in order with `read(path, offset, buf)` (fills `buf`, or fails),
/// checking `stop` before each read. A failed read is counted and skipped.
pub fn run(
    plan: &[OsRead],
    stop: &AtomicBool,
    stats: &OsStats,
    mut read: impl FnMut(&str, u64, &mut [u8]) -> std::io::Result<()>,
) {
    let t0 = std::time::Instant::now();
    stats.planned.store(
        plan.iter().map(|r| r.range.end - r.range.start).sum(),
        Ordering::Relaxed,
    );
    let mut buf = vec![0u8; PIECE as usize];
    for r in plan {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let n = (r.range.end - r.range.start) as usize;
        match read(&r.path, r.range.start, &mut buf[..n]) {
            Ok(()) => {
                stats.reads.fetch_add(1, Ordering::Relaxed);
                stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(_) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    stats
        .ms
        .store(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
    stats.done.store(true, Ordering::Relaxed);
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
        let mut seen = Vec::new();
        run(&plan, &stop, &stats, |p, off, buf| {
            seen.push((p.to_string(), off, buf.len()));
            if p == "b" {
                Err(std::io::Error::other("x"))
            } else {
                Ok(())
            }
        });
        assert_eq!(
            seen,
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
        run(&plan, &stop, &stats, |_, _, _| panic!("read after stop"));
        assert!(!stats.done.load(Ordering::Relaxed));
        assert!(stats.report().contains("not finished"));
    }

    fn t(path: &str, r: Option<Range<u64>>) -> Touch {
        Touch {
            path: path.into(),
            range: r,
        }
    }

    #[test]
    fn cache_on_unless_off_or_tracing() {
        assert_eq!(kernel_cache(true, false, false), Ok(()));
        assert_eq!(kernel_cache(true, true, false), Err(CacheOff::Trace));
        assert_eq!(kernel_cache(true, false, true), Err(CacheOff::Writable));
        assert_eq!(kernel_cache(true, true, true), Err(CacheOff::Trace));
        assert_eq!(kernel_cache(false, false, false), Err(CacheOff::Requested));
        assert_eq!(kernel_cache(false, true, true), Err(CacheOff::Requested));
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
