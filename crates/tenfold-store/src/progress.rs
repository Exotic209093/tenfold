//! Progress reporting and cancellation for long operations (ingest, restore, verify,
//! manifest, fetch).
//!
//! A caller passes a [`Reporter`]. Workers count finished work in a [`Tracker`] with
//! atomics and call [`Reporter::update`] at most every [`Tracker::INTERVAL`] (plus once
//! at the end), never while holding a lock the hot path needs. [`Reporter::cancelled`] is
//! polled between units of work (a file, a part of a file, a network read); a cancelled
//! operation returns an error that [`is_cancelled`] recognises.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A snapshot of an operation's progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// What is running: "ingest", "hot", "copy", "restore", "verify", "manifest", "fetch".
    pub phase: &'static str,
    pub bytes_done: u64,
    /// 0 when unknown.
    pub bytes_total: u64,
    pub files_done: u64,
    /// 0 when unknown.
    pub files_total: u64,
    /// The item most recently worked on (a relative path), if any.
    pub current: Option<String>,
}

/// Receives progress and answers whether to stop. Called from worker threads.
pub trait Reporter: Send + Sync {
    /// A new snapshot. Keep it cheap: it runs on a worker thread.
    fn update(&self, progress: &Progress);
    /// Return true to stop the operation at the next check.
    fn cancelled(&self) -> bool {
        false
    }
}

/// Reports nothing and never cancels.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoProgress;

impl Reporter for NoProgress {
    fn update(&self, _: &Progress) {}
}

/// The error a cancelled operation returns (possibly wrapped in context; use
/// [`is_cancelled`] to test for it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Whether `err`, or any error in its chain, is [`Cancelled`].
pub fn is_cancelled(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.is::<Cancelled>())
}

/// Shared counters for one phase of an operation. `Sync`: workers call [`Tracker::add`]
/// concurrently; only one of them at a time forwards a snapshot to the reporter.
pub struct Tracker<'a> {
    reporter: &'a dyn Reporter,
    phase: &'static str,
    bytes_total: u64,
    files_total: u64,
    bytes_done: AtomicU64,
    files_done: AtomicU64,
    start: Instant,
    /// Nanoseconds after `start` of the last snapshot sent (u64::MAX = none yet).
    last: AtomicU64,
}

impl<'a> Tracker<'a> {
    /// Least time between two snapshots sent by [`Tracker::add`].
    pub const INTERVAL: Duration = Duration::from_millis(100);

    pub fn new(
        reporter: &'a dyn Reporter,
        phase: &'static str,
        bytes_total: u64,
        files_total: u64,
    ) -> Self {
        Self {
            reporter,
            phase,
            bytes_total,
            files_total,
            bytes_done: AtomicU64::new(0),
            files_done: AtomicU64::new(0),
            start: Instant::now(),
            last: AtomicU64::new(u64::MAX),
        }
    }

    pub fn reporter(&self) -> &'a dyn Reporter {
        self.reporter
    }

    /// Count `bytes` and `files` as done, and send a snapshot naming `current` if the last
    /// one is older than [`Tracker::INTERVAL`].
    pub fn add(&self, bytes: u64, files: u64, current: Option<&str>) {
        self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
        self.files_done.fetch_add(files, Ordering::Relaxed);
        let now = self.elapsed_nanos();
        let last = self.last.load(Ordering::Relaxed);
        let due = last == u64::MAX || now.saturating_sub(last) >= Self::INTERVAL.as_nanos() as u64;
        // Only the thread that wins the exchange reports, so snapshots stay throttled.
        if due
            && self
                .last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.reporter.update(&self.snapshot(current));
        }
    }

    /// Take back bytes counted by [`Tracker::add`] (work that has to be redone).
    pub fn sub_bytes(&self, bytes: u64) {
        let mut cur = self.bytes_done.load(Ordering::Relaxed);
        loop {
            let new = cur.saturating_sub(bytes);
            match self.bytes_done.compare_exchange_weak(
                cur,
                new,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Send a snapshot now (for example at the end of the phase).
    pub fn report(&self, current: Option<&str>) {
        self.last.store(self.elapsed_nanos(), Ordering::Relaxed);
        self.reporter.update(&self.snapshot(current));
    }

    /// `Err(Cancelled)` if the reporter asks to stop.
    pub fn check(&self) -> anyhow::Result<()> {
        check(self.reporter)
    }

    pub fn snapshot(&self, current: Option<&str>) -> Progress {
        Progress {
            phase: self.phase,
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total,
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total,
            current: current.map(str::to_string),
        }
    }

    fn elapsed_nanos(&self) -> u64 {
        // u64 nanoseconds last 584 years; u64::MAX is reserved for "never".
        u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX - 1)
    }
}

/// `Err(Cancelled)` if `reporter` asks to stop.
pub fn check(reporter: &dyn Reporter) -> anyhow::Result<()> {
    if reporter.cancelled() {
        return Err(Cancelled.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    struct Log(Mutex<Vec<Progress>>, AtomicBool);

    impl Reporter for Log {
        fn update(&self, p: &Progress) {
            self.0.lock().unwrap().push(p.clone());
        }
        fn cancelled(&self) -> bool {
            self.1.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn throttles_and_counts() {
        let log = Log(Mutex::new(Vec::new()), AtomicBool::new(false));
        let t = Tracker::new(&log, "test", 100, 10);
        for _ in 0..10 {
            t.add(10, 1, Some("a"));
        }
        // The first add reports, the rest fall inside the interval.
        assert_eq!(log.0.lock().unwrap().len(), 1);
        t.report(None);
        let last = log.0.lock().unwrap().last().cloned().unwrap();
        assert_eq!((last.bytes_done, last.files_done), (100, 10));
        assert_eq!((last.bytes_total, last.files_total), (100, 10));
        assert_eq!(last.phase, "test");
    }

    #[test]
    fn cancelled_is_recognised_through_context() {
        let log = Log(Mutex::new(Vec::new()), AtomicBool::new(true));
        let err = check(&log).context("restore x").unwrap_err();
        assert!(is_cancelled(&err));
        assert!(!is_cancelled(&anyhow::anyhow!("other")));
        assert!(check(&NoProgress).is_ok());
    }
}
