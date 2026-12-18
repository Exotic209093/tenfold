//! Speed and time remaining from progress samples.
//!
//! The speed is measured over a sliding window (the last 20 seconds by default), so it
//! follows a connection that slows down or recovers without being thrown by one fast or
//! slow second. Until there is enough of a window there is no estimate, rather than a
//! wild one.

use std::collections::VecDeque;
use std::time::Duration;

/// Shortest span of samples that gives an estimate.
const MIN_SPAN: Duration = Duration::from_millis(1500);

/// Sliding-window speed and time-remaining estimator. Feed it `(time, bytes done)`.
#[derive(Clone, Debug)]
pub struct Eta {
    window: Duration,
    /// (time since some fixed start, bytes done), oldest first.
    samples: VecDeque<(Duration, u64)>,
}

impl Default for Eta {
    fn default() -> Self {
        Self::new(Duration::from_secs(20))
    }
}

impl Eta {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            samples: VecDeque::new(),
        }
    }

    /// Forget all samples (after a pause, or when a new phase starts).
    pub fn reset(&mut self) {
        self.samples.clear();
    }

    /// Record that `done` bytes were done at time `at`. A count that goes down (a file
    /// restarted) or a clock that goes back starts the window over.
    pub fn update(&mut self, at: Duration, done: u64) {
        if let Some(&(t, d)) = self.samples.back() {
            if done < d || at < t {
                self.samples.clear();
            } else if at == t {
                self.samples.pop_back();
            }
        }
        self.samples.push_back((at, done));
        // Keep one sample at or before the window start, so the span covers the window.
        while self.samples.len() > 2 && at.saturating_sub(self.samples[1].0) >= self.window {
            self.samples.pop_front();
        }
    }

    /// Bytes per second over the window, once it spans at least 1.5 seconds.
    pub fn speed(&self) -> Option<f64> {
        let (&(t0, d0), &(t1, d1)) = (self.samples.front()?, self.samples.back()?);
        let span = t1.saturating_sub(t0);
        if span < MIN_SPAN {
            return None;
        }
        Some((d1 - d0) as f64 / span.as_secs_f64())
    }

    /// Time left to reach `total`, at the current speed. None without an estimate or
    /// while nothing moves.
    pub fn remaining(&self, total: u64) -> Option<Duration> {
        let speed = self.speed()?;
        let done = self.samples.back()?.1;
        let left = total.saturating_sub(done);
        if left == 0 {
            return Some(Duration::ZERO);
        }
        if speed <= 0.0 {
            return None;
        }
        let secs = left as f64 / speed;
        // Over a year is no estimate.
        (secs < 365.0 * 86400.0).then(|| Duration::from_secs_f64(secs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(secs: f64) -> Duration {
        Duration::from_secs_f64(secs)
    }

    #[test]
    fn no_estimate_until_enough_time() {
        let mut e = Eta::default();
        assert_eq!(e.speed(), None);
        e.update(s(0.0), 0);
        e.update(s(1.0), 1000);
        assert_eq!(e.speed(), None);
        assert_eq!(e.remaining(10_000), None);
        e.update(s(2.0), 2000);
        assert_eq!(e.speed(), Some(1000.0));
        assert_eq!(e.remaining(10_000), Some(s(8.0)));
    }

    #[test]
    fn window_follows_a_slowdown() {
        let mut e = Eta::new(Duration::from_secs(10));
        // 100 s at 1000 bytes/s, then 30 s at 100 bytes/s.
        let mut done = 0;
        for t in 0..=100 {
            done = t * 1000;
            e.update(s(t as f64), done);
        }
        assert_eq!(e.speed(), Some(1000.0));
        for t in 101..=130 {
            done += 100;
            e.update(s(t as f64), done);
        }
        let v = e.speed().unwrap();
        assert!((v - 100.0).abs() < 1.0, "{v}");
    }

    #[test]
    fn going_backwards_restarts() {
        let mut e = Eta::default();
        e.update(s(0.0), 0);
        e.update(s(5.0), 5000);
        e.update(s(6.0), 1000);
        assert_eq!(e.speed(), None);
        e.update(s(8.0), 3000);
        assert_eq!(e.speed(), Some(1000.0));
    }

    #[test]
    fn stalled_or_done() {
        let mut e = Eta::default();
        e.update(s(0.0), 500);
        e.update(s(3.0), 500);
        assert_eq!(e.speed(), Some(0.0));
        assert_eq!(e.remaining(1000), None);
        assert_eq!(e.remaining(500), Some(Duration::ZERO));
        e.reset();
        assert_eq!(e.speed(), None);
    }

    #[test]
    fn same_instant_replaces() {
        let mut e = Eta::default();
        e.update(s(0.0), 0);
        e.update(s(2.0), 100);
        e.update(s(2.0), 200);
        assert_eq!(e.speed(), Some(100.0));
    }
}
