//! Running an operation off the UI thread, and the state machine every screen uses.
//!
//! A [`Job`] runs one closure on its own thread. The closure gets a [`Shared`], which is
//! the [`Reporter`] the library calls report progress to and check for cancel. The UI
//! only reads the latest progress and polls for the result, so it never waits. A panic
//! in the closure (or in a rayon task it runs) is caught and becomes an error.
//!
//! [`Op`] is the state of one screen's operation:
//!
//! ```text
//! Idle --start--> Running --finishes--> Done(T)
//!   ^                |  \--fails-----> Failed(Explained)
//!   |                \--cancel, then stops--> Cancelled
//!   \---- reset (from any state but Running) ----/
//! ```
//!
//! `start` is refused while Running; `cancel` only asks, the state changes once the
//! worker has stopped.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use tenfold_store::{is_cancelled, Progress, Reporter};

use crate::errors::{explain, panic_message, Activity, Explained, Panicked};
use crate::eta::Eta;

/// Progress and cancel shared between a job's worker and the UI.
#[derive(Default)]
pub struct Shared {
    cancel: AtomicBool,
    progress: Mutex<Option<Progress>>,
}

impl Shared {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// The latest progress reported.
    pub fn progress(&self) -> Option<Progress> {
        self.progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Reporter for Shared {
    fn update(&self, p: &Progress) {
        *self.progress.lock().unwrap_or_else(|p| p.into_inner()) = Some(p.clone());
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// How a job ended.
#[derive(Debug)]
pub enum Outcome<T> {
    Done(T),
    Cancelled,
    Failed(anyhow::Error),
}

/// One operation running on its own thread.
pub struct Job<T> {
    shared: Arc<Shared>,
    rx: Receiver<Outcome<T>>,
    started: Instant,
    eta: Eta,
    /// Phase the estimator is measuring (a new phase starts it over).
    eta_phase: &'static str,
}

impl<T: Send + 'static> Job<T> {
    /// Run `work` on a new thread named `name`.
    pub fn spawn(name: &str, work: impl FnOnce(Arc<Shared>) -> Result<T> + Send + 'static) -> Self {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel();
        let s = shared.clone();
        let spawned = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let outcome = match catch_unwind(AssertUnwindSafe(|| work(s))) {
                    Ok(Ok(v)) => Outcome::Done(v),
                    Ok(Err(e)) if is_cancelled(&e) => Outcome::Cancelled,
                    Ok(Err(e)) => Outcome::Failed(e),
                    Err(p) => Outcome::Failed(anyhow!(Panicked(panic_message(&*p)))),
                };
                // The UI may have gone away; nothing to do then.
                let _ = tx.send(outcome);
            });
        if let Err(e) = spawned {
            // No thread: report it as the job's result. The channel's sender went with
            // the closure, so make a new pair.
            let (tx, rx2) = mpsc::channel();
            let _ = tx.send(Outcome::Failed(anyhow!(e).context("start a worker thread")));
            return Self::with(shared, rx2);
        }
        Self::with(shared, rx)
    }
}

impl<T> Job<T> {
    fn with(shared: Arc<Shared>, rx: Receiver<Outcome<T>>) -> Self {
        Self {
            shared,
            rx,
            started: Instant::now(),
            eta: Eta::default(),
            eta_phase: "",
        }
    }

    /// Ask the worker to stop.
    pub fn cancel(&self) {
        self.shared.cancel();
    }

    pub fn cancelling(&self) -> bool {
        self.shared.cancelled()
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Forget the speed measured so far (after a speed limit changed), so the speed and
    /// time left come from the new rate only. Until the new window spans 1.5 s there is
    /// no estimate rather than a mixed one.
    pub fn restart_estimate(&mut self) {
        self.eta.reset();
    }

    /// The latest progress, with speed and time left for its phase (bytes based).
    pub fn progress(&mut self) -> Option<(Progress, Option<f64>, Option<Duration>)> {
        let p = self.shared.progress()?;
        if p.phase != self.eta_phase {
            self.eta.reset();
            self.eta_phase = p.phase;
        }
        self.eta.update(self.started.elapsed(), p.bytes_done);
        let speed = self.eta.speed();
        let left = self.eta.remaining(p.bytes_total);
        Some((p, speed, left))
    }

    /// The result, once the worker has finished.
    pub fn poll(&mut self) -> Option<Outcome<T>> {
        match self.rx.try_recv() {
            Ok(o) => Some(o),
            Err(TryRecvError::Empty) => None,
            // The worker ended without sending (cannot happen short of an abort).
            Err(TryRecvError::Disconnected) => Some(Outcome::Failed(anyhow!(Panicked(
                "the worker thread ended without a result".into()
            )))),
        }
    }

    /// Wait for the result (tests and shutdown only: blocks).
    pub fn wait(mut self, timeout: Duration) -> Option<Outcome<T>> {
        let end = Instant::now() + timeout;
        loop {
            if let Some(o) = self.poll() {
                return Some(o);
            }
            if Instant::now() >= end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The state of one screen's operation (see the module docs).
#[derive(Default)]
pub enum Op<T> {
    #[default]
    Idle,
    Running(Job<T>),
    Done(T),
    Cancelled,
    Failed(Explained),
}

impl<T: Send + 'static> Op<T> {
    /// Start `work` unless something is running. Returns whether it started.
    pub fn start(
        &mut self,
        name: &str,
        work: impl FnOnce(Arc<Shared>) -> Result<T> + Send + 'static,
    ) -> bool {
        if self.running() {
            return false;
        }
        *self = Op::Running(Job::spawn(name, work));
        true
    }
}

impl<T> Op<T> {
    pub fn running(&self) -> bool {
        matches!(self, Op::Running(_))
    }

    /// Ask a running operation to stop.
    pub fn cancel(&self) {
        if let Op::Running(j) = self {
            j.cancel();
        }
    }

    /// Move to the final state if the worker has finished. Returns true on a change.
    pub fn tick(&mut self, during: Activity) -> bool {
        self.tick_with(|e| explain(e, during))
    }

    /// [`Op::tick`] with its own explanation of a failure (an update's refusals, say).
    pub fn tick_with(&mut self, explain: impl FnOnce(&anyhow::Error) -> Explained) -> bool {
        let Op::Running(job) = self else {
            return false;
        };
        let Some(outcome) = job.poll() else {
            return false;
        };
        *self = match outcome {
            Outcome::Done(v) => Op::Done(v),
            Outcome::Cancelled => Op::Cancelled,
            Outcome::Failed(e) => Op::Failed(explain(&e)),
        };
        true
    }

    /// Back to Idle, unless running. Returns whether it did.
    pub fn reset(&mut self) -> bool {
        if self.running() {
            return false;
        }
        *self = Op::Idle;
        true
    }

    pub fn done(&self) -> Option<&T> {
        match self {
            Op::Done(v) => Some(v),
            _ => None,
        }
    }

    pub fn failed(&self) -> Option<&Explained> {
        match self {
            Op::Failed(e) => Some(e),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::Kind;
    use std::sync::mpsc::sync_channel;
    use tenfold_store::progress::check;

    const T: Duration = Duration::from_secs(10);

    fn settle<T>(op: &mut Op<T>) {
        let end = Instant::now() + T;
        while op.running() {
            op.tick(Activity::Pack);
            assert!(Instant::now() < end, "job did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn runs_to_done() {
        let mut op: Op<u32> = Op::default();
        assert!(!op.tick(Activity::Pack));
        assert!(op.start("t", |_| Ok(7)));
        settle(&mut op);
        assert_eq!(op.done(), Some(&7));
        assert!(op.reset());
        assert!(matches!(op, Op::Idle));
    }

    #[test]
    fn refuses_a_second_start_and_cancels() {
        let (go_tx, go_rx) = sync_channel::<()>(0);
        let mut op: Op<()> = Op::default();
        assert!(op.start("t", move |s| {
            go_rx.recv().unwrap();
            loop {
                check(&*s)?;
                std::thread::sleep(Duration::from_millis(1));
            }
        }));
        assert!(op.running());
        assert!(!op.start("t2", |_| Ok(())));
        assert!(!op.reset());
        go_tx.send(()).unwrap();
        op.cancel();
        settle(&mut op);
        assert!(matches!(op, Op::Cancelled));
    }

    #[test]
    fn errors_and_panics_become_failed() {
        let mut op: Op<()> = Op::default();
        op.start("t", |_| Err(anyhow!("nope")));
        settle(&mut op);
        let e = op.failed().unwrap();
        assert_eq!(e.kind, Kind::Other);
        assert_eq!(e.detail, "nope");

        let mut op: Op<()> = Op::default();
        op.start("t", |_| panic!("bug here"));
        settle(&mut op);
        let e = op.failed().unwrap();
        assert_eq!(e.kind, Kind::Internal);
        assert!(e.detail.contains("bug here"), "{}", e.detail);
    }

    #[test]
    fn panic_in_a_helper_thread_is_caught() {
        // The library's workers (scoped threads, rayon) hand a panic back to the
        // thread that started them, which is the job's.
        let mut op: Op<()> = Op::default();
        op.start("t", |_| {
            std::thread::scope(|s| {
                s.spawn(|| panic!("in a scoped worker"));
            });
            Ok(())
        });
        settle(&mut op);
        assert_eq!(op.failed().unwrap().kind, Kind::Internal);
    }

    #[test]
    fn progress_and_estimate() {
        let (go_tx, go_rx) = sync_channel::<()>(0);
        let mut job = Job::spawn("t", move |s| {
            s.update(&Progress {
                phase: "fetch",
                bytes_done: 10,
                bytes_total: 100,
                files_done: 1,
                files_total: 4,
                current: Some("a".into()),
            });
            go_rx.recv().unwrap();
            Ok(())
        });
        let end = Instant::now() + T;
        let p = loop {
            if let Some((p, _, _)) = job.progress() {
                break p;
            }
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!((p.phase, p.bytes_done, p.files_total), ("fetch", 10, 4));
        assert!(job.poll().is_none());
        go_tx.send(()).unwrap();
        assert!(matches!(job.wait(T), Some(Outcome::Done(()))));
    }
}
