//! A byte-rate limit shared by every connection of a download ([`crate::fetch`]) or of
//! a server ([`crate::serve`]), changeable while transfers run.
//!
//! It is a token bucket. Each transfer reads or writes at most [`RateLimit::chunk`]
//! bytes at a time (50 ms worth at the current rate) and then pays for them with
//! [`RateLimit::consume`], which sleeps while the bucket is in debt. Sleeps are cut into
//! slices of at most [`SLICE`], and between slices the caller's cancel flag and the
//! current limit are read again, so a cancel, or a raised or removed limit, takes effect
//! within one slice. A lowered limit takes effect within [`BURST`] plus one slice: on
//! a change the bucket is clamped to the new rate's burst either way.
//!
//! Over any span of `T` seconds a limit of `r` bytes per second lets through at most
//! `r * T + burst + n * chunk` bytes, where `burst` is `max(r / 4, 16 KiB)` and `n` the
//! number of connections. The limit is unlimited by default (`None` or `Some(0)`), and
//! then costs one atomic load per read or write.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longest single sleep while throttled.
pub const SLICE: Duration = Duration::from_millis(50);
/// Bytes that may go at once after an idle spell, as time at the current rate.
pub const BURST: Duration = Duration::from_millis(250);
/// Smallest burst, in bytes.
const MIN_BURST: f64 = 16.0 * 1024.0;
/// Smallest chunk handed out under a limit, in bytes.
const MIN_CHUNK: u64 = 1024;

/// A shared, adjustable byte-rate limit. Clones share the same limit and bucket: keep
/// one to change the limit of the transfers that were given the others.
#[derive(Clone, Default)]
pub struct RateLimit(Arc<Inner>);

#[derive(Default)]
struct Inner {
    /// Bytes per second; 0 means unlimited.
    rate: AtomicU64,
    bucket: Mutex<Bucket>,
}

#[derive(Default)]
struct Bucket {
    /// Bytes that may go now (negative: debt being slept off).
    tokens: f64,
    last: Option<Instant>,
}

impl Bucket {
    /// Add what `rate` earned since the last call, up to its burst.
    fn refill(&mut self, rate: u64) {
        let now = Instant::now();
        if let Some(last) = self.last {
            let earned = now.saturating_duration_since(last).as_secs_f64() * rate as f64;
            self.tokens = (self.tokens + earned).min(burst(rate));
        }
        self.last = Some(now);
    }
}

fn burst(rate: u64) -> f64 {
    (rate as f64 * BURST.as_secs_f64()).max(MIN_BURST)
}

impl RateLimit {
    /// A limit of `bytes_per_sec`; `None` or `Some(0)` is unlimited.
    pub fn new(bytes_per_sec: Option<u64>) -> Self {
        let l = Self::default();
        l.set(bytes_per_sec);
        l
    }

    /// No limit (the default).
    pub fn unlimited() -> Self {
        Self::default()
    }

    /// Change the limit for every transfer sharing it; `None` or `Some(0)` removes it.
    pub fn set(&self, bytes_per_sec: Option<u64>) {
        let new = bytes_per_sec.unwrap_or(0);
        let mut b = lock(&self.0.bucket);
        let old = self.0.rate.swap(new, Ordering::Relaxed);
        if old != 0 {
            b.refill(old);
        }
        if new == 0 {
            b.tokens = 0.0;
            b.last = None;
        } else {
            // Neither an old debt nor an old allowance outlasts the change by more than
            // the new rate's burst.
            let cap = burst(new);
            b.tokens = b.tokens.clamp(-cap, cap);
            if b.last.is_none() {
                b.last = Some(Instant::now());
            }
        }
    }

    /// The current limit in bytes per second, or `None` when unlimited.
    pub fn limit(&self) -> Option<u64> {
        match self.0.rate.load(Ordering::Relaxed) {
            0 => None,
            r => Some(r),
        }
    }

    /// How many bytes to move in one read or write, at most `max`: all of it when
    /// unlimited, else about 50 ms worth at the current rate (at least 1 KiB).
    pub fn chunk(&self, max: usize) -> usize {
        match self.0.rate.load(Ordering::Relaxed) {
            0 => max,
            r => {
                let c = (r / 20).max(MIN_CHUNK);
                usize::try_from(c).map_or(max, |c| c.min(max)).max(1)
            }
        }
    }

    /// Pay for `n` bytes that were just moved: sleep, in slices of at most [`SLICE`],
    /// until the bucket is out of debt. Returns false, without waiting further, as soon
    /// as `cancelled` returns true (it is asked between slices).
    pub fn consume(&self, n: u64, cancelled: &dyn Fn() -> bool) -> bool {
        let rate = self.0.rate.load(Ordering::Relaxed);
        if rate == 0 {
            return true;
        }
        {
            let mut b = lock(&self.0.bucket);
            b.refill(rate);
            b.tokens -= n as f64;
        }
        loop {
            let rate = self.0.rate.load(Ordering::Relaxed);
            if rate == 0 {
                return true;
            }
            let wait = {
                let mut b = lock(&self.0.bucket);
                b.refill(rate);
                if b.tokens >= 0.0 {
                    return true;
                }
                Duration::from_secs_f64(-b.tokens / rate as f64)
            };
            if cancelled() {
                return false;
            }
            std::thread::sleep(wait.min(SLICE));
        }
    }
}

impl fmt::Debug for RateLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.limit() {
            None => f.write_str("RateLimit(unlimited)"),
            Some(r) => write!(f, "RateLimit({r} B/s)"),
        }
    }
}

/// Lock, ignoring poison (the bucket is plain numbers, valid in any state).
fn lock(m: &Mutex<Bucket>) -> std::sync::MutexGuard<'_, Bucket> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// `kib` KiB per second as a limit in bytes per second; 0 is unlimited (`None`).
pub fn from_kib(kib: u64) -> Option<u64> {
    (kib > 0).then(|| kib.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_waits() {
        let l = RateLimit::default();
        assert_eq!(l.limit(), None);
        assert_eq!(l.chunk(1 << 20), 1 << 20);
        let t = Instant::now();
        for _ in 0..1000 {
            assert!(l.consume(1 << 30, &|| false));
        }
        assert!(t.elapsed() < Duration::from_secs(1));
        assert_eq!(RateLimit::new(Some(0)).limit(), None);
        assert_eq!(from_kib(0), None);
        assert_eq!(from_kib(2), Some(2048));
        assert_eq!(from_kib(u64::MAX), Some(u64::MAX));
    }

    #[test]
    fn chunks_follow_the_rate() {
        let l = RateLimit::new(Some(1 << 20));
        assert_eq!(l.chunk(1 << 20), (1 << 20) / 20);
        assert_eq!(l.chunk(100), 100);
        l.set(Some(10));
        assert_eq!(l.chunk(1 << 20), 1024);
        l.set(None);
        assert_eq!(l.chunk(4096), 4096);
        assert_eq!(format!("{l:?}"), "RateLimit(unlimited)");
        l.set(Some(5));
        assert_eq!(format!("{l:?}"), "RateLimit(5 B/s)");
    }

    #[test]
    fn rate_is_bounded_from_above() {
        // 200 KiB/s; move 300 KiB in 4 KiB pieces. The burst (50 KiB) may go at once,
        // the rest takes at least 250 KiB / 200 KiB/s = 1.25 s. Only a lower bound on
        // time: a loaded machine may be slower, never faster.
        let rate = 200 * 1024;
        let l = RateLimit::new(Some(rate));
        let t = Instant::now();
        let mut moved = 0u64;
        while moved < 300 * 1024 {
            let n = l.chunk(4096) as u64;
            assert!(l.consume(n, &|| false));
            moved += n;
        }
        let min = (moved as f64 - burst(rate)) / rate as f64;
        assert!(
            t.elapsed().as_secs_f64() >= min * 0.95,
            "{:?} < {min}",
            t.elapsed()
        );
    }

    #[test]
    fn cancel_and_raise_end_a_wait_within_a_slice() {
        let l = RateLimit::new(Some(1024));
        // 10 s of debt.
        let t = Instant::now();
        let flag = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                flag.store(true, Ordering::Relaxed);
            });
            assert!(!l.consume(10 * 1024 + 16 * 1024, &|| flag.load(Ordering::Relaxed)));
        });
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());

        let l2 = l.clone();
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                l2.set(None);
            });
            assert!(l.consume(10 * 1024, &|| false));
        });
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[test]
    fn lowering_clamps_the_allowance() {
        let l = RateLimit::new(Some(100 << 20));
        std::thread::sleep(Duration::from_millis(20));
        // The old rate's burst (25 MiB) must not carry over to the new rate.
        l.set(Some(64 * 1024));
        let t = Instant::now();
        assert!(l.consume(16 * 1024 + 64 * 1024, &|| false));
        // 64 KiB of debt at 64 KiB/s: about a second.
        assert!(
            t.elapsed() >= Duration::from_millis(900),
            "{:?}",
            t.elapsed()
        );
    }
}
