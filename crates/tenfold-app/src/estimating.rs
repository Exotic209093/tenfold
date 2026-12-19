//! Time estimates on Prepare and Install, as the window shows them: one measurement at
//! a time for the inputs it was started for, a late result for other inputs never
//! shown, and the range and caveats in words.
//!
//! The measuring itself is [`crate::estimate`]; this module only keeps its state and
//! words, so both can be tested without a window.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use crate::errors::{Activity, Explained};
use crate::estimate::{Caveat, Estimate};
use crate::job::{Op, Shared};
use crate::presets::Preset;

/// What an estimate is shown as, in the window.
#[derive(Debug)]
pub enum View<'a> {
    /// No estimate: the button (also after Stop estimate).
    Ready,
    /// Measuring; `stopping` once Stop estimate was chosen.
    Measuring {
        stopping: bool,
    },
    Done(&'a Estimate),
    Failed(&'a Explained),
}

/// One screen's estimate, tied to the inputs (`K`) it was started for.
pub struct Estimator<K> {
    op: Op<Estimate>,
    key: Option<K>,
}

impl<K> Default for Estimator<K> {
    fn default() -> Self {
        Self {
            op: Op::Idle,
            key: None,
        }
    }
}

impl<K: PartialEq> Estimator<K> {
    /// Take a finished result, then drop the estimate (stopping a measurement still
    /// under way) when the inputs are no longer the ones it was started for: a late
    /// result for old inputs is never shown. `current` is None when the inputs do not
    /// allow an estimate. Returns true on a change.
    pub fn tick(&mut self, current: Option<&K>, during: Activity) -> bool {
        let mut changed = self.op.tick(during);
        if !matches!(self.op, Op::Idle) && self.key.as_ref() != current {
            self.discard();
            changed = true;
        }
        changed
    }

    /// Start measuring `key` with `work`, unless the same inputs are being measured
    /// already. A measurement for other inputs is stopped and dropped. Returns whether
    /// it started.
    pub fn start(
        &mut self,
        key: K,
        work: impl FnOnce(Arc<Shared>) -> Result<Estimate> + Send + 'static,
    ) -> bool {
        if self.op.running() {
            if self.key.as_ref() == Some(&key) {
                return false;
            }
            self.discard();
        }
        self.key = Some(key);
        self.op.start("estimate", work)
    }

    /// Stop estimate: ask the measurement to stop; the form comes back once it has.
    pub fn stop(&self) {
        self.op.cancel();
    }

    pub fn running(&self) -> bool {
        self.op.running()
    }

    /// The inputs of the estimate shown or under way.
    pub fn key(&self) -> Option<&K> {
        match self.op {
            Op::Idle => None,
            _ => self.key.as_ref(),
        }
    }

    pub fn view(&self) -> View<'_> {
        match &self.op {
            Op::Running(job) => View::Measuring {
                stopping: job.cancelling(),
            },
            Op::Done(e) => View::Done(e),
            Op::Failed(e) => View::Failed(e),
            Op::Idle | Op::Cancelled => View::Ready,
        }
    }

    /// Forget the estimate; a measurement under way is told to stop and its result is
    /// never read.
    pub fn discard(&mut self) {
        self.op.cancel();
        self.op = Op::Idle;
        self.key = None;
    }
}

/// The inputs a preparation estimate is for: any change makes it stale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareKey {
    pub src: PathBuf,
    /// The exclusion patterns in force, and what they leave in the copy.
    pub exclude: Vec<String>,
    pub files: usize,
    pub bytes: u64,
    pub preset: Preset,
    pub unreal: bool,
}

/// The inputs an installation estimate is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallKey {
    pub store: PathBuf,
    pub dest: PathBuf,
}

/// Which screen an estimate is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Task {
    /// Preparing; `few_files`: the folder has only a few files, so a short sample is
    /// said to be few files rather than few measurements.
    Prepare {
        few_files: bool,
    },
    Install,
}

/// Folders with fewer files than this are "a few files" in the caveat.
pub const FEW_FILES: usize = 8;

/// The estimate's range in one line, and the notes under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// `About 35–55 min · Estimated download 12–16 GB` (Install: the time only).
    pub line: String,
    pub notes: Vec<&'static str>,
}

/// How an estimate reads in the window.
pub fn shown(e: &Estimate, task: Task) -> Shown {
    let mut line = time_range(e.time.low, e.time.high);
    if let (Task::Prepare { .. }, Some((lo, hi))) = (task, e.size) {
        line.push_str(" · Estimated download ");
        line.push_str(&size_range(lo, hi));
    }
    let mut notes: Vec<&'static str> = e.caveats.iter().map(|&c| caveat(c, task)).collect();
    if matches!(task, Task::Prepare { .. }) {
        notes.push("Repeated data can make this faster and smaller.");
    }
    Shown { line, notes }
}

/// A caveat in the plan's words.
pub fn caveat(c: Caveat, task: Task) -> &'static str {
    match c {
        Caveat::FewSamples if task == (Task::Prepare { few_files: true }) => {
            "Only a few files were sampled."
        }
        Caveat::FewSamples => "Only a few samples were measured.",
        Caveat::UnrealNotMeasured => "Texture processing may add time.",
        Caveat::CacheMayFlatter => "Recently used files may read faster.",
        Caveat::WriteNotMeasured => "Drive write speed couldn't be measured.",
    }
}

/// A time range rounded outward to steps people say: whole minutes up to 10 min, five
/// minutes up to an hour, half hours up to 10 h, then hours. `About 35–55 min`,
/// `About 30 min – 1.5 h`, `Under 5 min`.
pub fn time_range(low: Duration, high: Duration) -> String {
    let (low, high) = (low.min(high), low.max(high));
    let low_min = low.as_secs() / 60;
    let high_min = high.as_secs().div_ceil(60).max(1);
    let step = match high_min {
        0..=10 => 1,
        11..=60 => 5,
        61..=600 => 30,
        _ => 60,
    };
    let lo = low_min / step * step;
    let mut hi = high_min.div_ceil(step) * step;
    if hi <= lo {
        hi = lo + step;
    }
    if lo == 0 {
        return format!("Under {}", minutes(hi));
    }
    if lo < 60 && hi < 60 {
        format!("About {lo}–{hi} min")
    } else if lo >= 60 {
        format!("About {}–{} h", hours(lo), hours(hi))
    } else {
        format!("About {} – {}", minutes(lo), minutes(hi))
    }
}

/// `45 min`, `1.5 h`, `12 h`.
fn minutes(m: u64) -> String {
    if m < 60 {
        format!("{m} min")
    } else {
        format!("{} h", hours(m))
    }
}

/// Whole or half hours: `1.5`, `3`.
fn hours(m: u64) -> String {
    if m.is_multiple_of(60) {
        (m / 60).to_string()
    } else {
        format!("{:.1}", m as f64 / 60.0)
    }
}

/// A size range in the unit of its high end, the low end rounded down and the high
/// end up (whole numbers from 10, one decimal below): `12–16 GB`, `0.8–1.3 GB`.
pub fn size_range(low: u64, high: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    let (low, high) = (low.min(high), low.max(high));
    let mut unit = 0;
    let mut div = 1024f64;
    while unit + 1 < UNITS.len() && high as f64 / div >= 1000.0 {
        div *= 1024.0;
        unit += 1;
    }
    let (l, h) = (low as f64 / div, high as f64 / div);
    let scale = if h < 10.0 { 10.0 } else { 1.0 };
    let lo = (l * scale).floor();
    let mut hi = (h * scale).ceil().max(1.0);
    if hi <= lo {
        hi = lo + 1.0;
    }
    let text = |v: f64| {
        if scale > 1.0 {
            format!("{:.1}", v / scale)
        } else {
            format!("{v:.0}")
        }
    };
    format!("{}–{} {}", text(lo), text(hi), UNITS[unit])
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;
    use crate::estimate::Span;

    fn min(m: f64) -> Duration {
        Duration::from_secs_f64(m * 60.0)
    }

    #[test]
    fn time_ranges_round_outward() {
        assert_eq!(time_range(min(37.2), min(52.1)), "About 35–55 min");
        assert_eq!(time_range(min(3.4), min(5.2)), "About 3–6 min");
        assert_eq!(time_range(min(0.2), min(0.9)), "Under 1 min");
        assert_eq!(time_range(min(0.5), min(4.0)), "Under 4 min");
        assert_eq!(time_range(min(95.0), min(170.0)), "About 1.5–3 h");
        assert_eq!(time_range(min(40.0), min(80.0)), "About 30 min – 1.5 h");
        assert_eq!(time_range(min(700.0), min(830.0)), "About 11–14 h");
        // Equal ends still give a range, and swapped ends are put in order.
        assert_eq!(time_range(min(20.0), min(20.0)), "About 20–25 min");
        assert_eq!(time_range(min(52.1), min(37.2)), "About 35–55 min");
    }

    #[test]
    fn time_ranges_round_outward_across_step_edges() {
        assert_eq!(time_range(min(9.9), min(10.1)), "About 5–15 min");
        assert_eq!(time_range(min(59.0), min(61.0)), "About 30 min – 1.5 h");
    }

    #[test]
    fn size_ranges_round_outward_in_the_high_unit() {
        const GB: u64 = 1 << 30;
        const MB: u64 = 1 << 20;
        assert_eq!(size_range(12 * GB + GB / 3, 15 * GB + GB / 2), "12–16 GB");
        assert_eq!(size_range(850 * MB, 1300 * MB), "0.8–1.3 GB");
        assert_eq!(size_range(10 * MB, 20 * MB), "10–20 MB");
        assert_eq!(size_range(2 * GB, 2 * GB), "2.0–2.1 GB");
        assert_eq!(size_range(0, 100), "0.0–0.1 KB");
    }

    fn estimate(caveats: Vec<Caveat>, size: Option<(u64, u64)>) -> Estimate {
        Estimate {
            time: Span {
                low: min(37.0),
                high: min(52.0),
            },
            size,
            bytes: 1,
            sample_bytes: 1,
            samples: 4,
            measured_for: Duration::from_secs(1),
            read_rate: None,
            work_rate: 1.0,
            write_rate: None,
            caveats,
        }
    }

    #[test]
    fn prepare_shows_time_and_size_with_every_caveat() {
        const GB: u64 = 1 << 30;
        let e = estimate(
            vec![
                Caveat::FewSamples,
                Caveat::UnrealNotMeasured,
                Caveat::CacheMayFlatter,
            ],
            Some((12 * GB, 16 * GB)),
        );
        let s = shown(&e, Task::Prepare { few_files: false });
        assert_eq!(s.line, "About 35–55 min · Estimated download 12–16 GB");
        assert_eq!(
            s.notes,
            [
                "Only a few samples were measured.",
                "Texture processing may add time.",
                "Recently used files may read faster.",
                "Repeated data can make this faster and smaller.",
            ]
        );
        let few = shown(&e, Task::Prepare { few_files: true });
        assert_eq!(few.notes[0], "Only a few files were sampled.");
    }

    #[test]
    fn install_shows_a_range_without_a_download_size() {
        // Even if a size were there, Install says the time only.
        let e = estimate(vec![Caveat::WriteNotMeasured], Some((1, 2)));
        let s = shown(&e, Task::Install);
        assert_eq!(s.line, "About 35–55 min");
        assert_eq!(s.notes, ["Drive write speed couldn't be measured."]);
    }

    /// A measurement that ends when told to (or when stopped), with `e` as its result.
    fn held(
        est: &mut Estimator<u32>,
        key: u32,
        e: Estimate,
    ) -> (bool, mpsc::Sender<()>, mpsc::Receiver<()>) {
        let (go, wait) = mpsc::channel::<()>();
        let (ended_tx, ended) = mpsc::channel::<()>();
        let started = est.start(key, move |s| {
            let end = Instant::now() + Duration::from_secs(10);
            let stopped = || tenfold_store::Reporter::cancelled(&*s);
            while Instant::now() < end && !stopped() && wait.try_recv().is_err() {
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = ended_tx.send(());
            if stopped() {
                anyhow::bail!(tenfold_store::Cancelled);
            }
            Ok(e)
        });
        (started, go, ended)
    }

    fn settle(est: &mut Estimator<u32>, key: Option<&u32>) {
        let end = Instant::now() + Duration::from_secs(10);
        while est.running() && Instant::now() < end {
            est.tick(key, Activity::Pack);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_late_result_for_old_inputs_is_not_shown() {
        let mut est = Estimator::default();
        let (started, go, ended) = held(&mut est, 1, estimate(vec![], None));
        assert!(started);
        assert!(matches!(est.view(), View::Measuring { stopping: false }));
        // The inputs change (another compression choice) while measuring.
        assert!(est.tick(Some(&2), Activity::Pack));
        assert!(matches!(est.view(), View::Ready));
        assert_eq!(est.key(), None);
        // The old worker finishes late: nothing of it shows.
        let _ = go.send(());
        ended.recv_timeout(Duration::from_secs(10)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        est.tick(Some(&2), Activity::Pack);
        assert!(matches!(est.view(), View::Ready));
    }

    #[test]
    fn a_shown_result_goes_when_the_inputs_change() {
        let mut est = Estimator::default();
        let (_, go, _) = held(&mut est, 1, estimate(vec![], None));
        let _ = go.send(());
        settle(&mut est, Some(&1));
        assert!(matches!(est.view(), View::Done(_)));
        assert!(!est.tick(Some(&1), Activity::Pack));
        assert!(matches!(est.view(), View::Done(_)));
        assert!(est.tick(None, Activity::Pack));
        assert!(matches!(est.view(), View::Ready));
    }

    #[test]
    fn the_same_inputs_are_not_measured_twice_at_once() {
        let mut est = Estimator::default();
        let (first, go, _) = held(&mut est, 7, estimate(vec![], None));
        assert!(first);
        let (second, _go2, _) = held(&mut est, 7, estimate(vec![], None));
        assert!(
            !second,
            "an overlapping estimate on the same inputs started"
        );
        let _ = go.send(());
        settle(&mut est, Some(&7));
        assert!(matches!(est.view(), View::Done(_)));
    }

    #[test]
    fn stop_estimate_returns_to_the_button() {
        let mut est = Estimator::default();
        let (_, _go, _) = held(&mut est, 3, estimate(vec![], None));
        est.stop();
        assert!(matches!(est.view(), View::Measuring { stopping: true }));
        settle(&mut est, Some(&3));
        assert!(matches!(est.view(), View::Ready));
    }

    #[test]
    fn a_failure_is_shown_for_its_inputs_only() {
        let mut est = Estimator::default();
        assert!(est.start(5, |_| anyhow::bail!("disk said no")));
        settle(&mut est, Some(&5));
        assert!(matches!(est.view(), View::Failed(_)));
        est.tick(Some(&6), Activity::Pack);
        assert!(matches!(est.view(), View::Ready));
    }
}
