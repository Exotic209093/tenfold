//! When to flash the taskbar button because a long job finished: plain logic, tested
//! on every system. The window feeds it each job's state every frame
//! ([`FinishWatch::update`]) and acts on the answer with `crate::win_taskbar`.
//!
//! A job counts from the first frame it is seen running until it succeeds. A pause, a
//! cancel or a failure forgets the start, so only a successful prepare, download, update,
//! install or full check that ran for [`crate::taskbar::LONG_JOB`] or more flashes, once,
//! and only when the user asked for it and the window is not in front
//! ([`crate::taskbar::should_flash`]). A download waiting to retry still counts as
//! running: the retry itself never flashes. The flash stops when the window comes to
//! the front.

use std::time::Instant;

use crate::taskbar::should_flash;

/// The jobs whose end can be worth a flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Prepare,
    Download,
    Install,
    Check,
    /// Updating a prepared copy after a game patch.
    Update,
}

impl JobKind {
    const ALL: [JobKind; 5] = [
        JobKind::Prepare,
        JobKind::Download,
        JobKind::Install,
        JobKind::Check,
        JobKind::Update,
    ];

    fn index(self) -> usize {
        match self {
            JobKind::Prepare => 0,
            JobKind::Download => 1,
            JobKind::Install => 2,
            JobKind::Check => 3,
            JobKind::Update => 4,
        }
    }
}

/// A job's state this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    /// Under way (also a download waiting to retry).
    Running,
    /// Finished successfully (may be reported on many frames; counts once).
    Succeeded,
    /// Idle, paused, cancelled or failed.
    Other,
}

/// What to do with the taskbar button this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attention {
    /// Start flashing.
    pub flash: bool,
    /// Stop a flash (the window came to the front).
    pub stop: bool,
}

/// Tracks how long each job has run (see the module docs).
#[derive(Debug, Default)]
pub struct FinishWatch {
    started: [Option<Instant>; 5],
    flashing: bool,
}

impl FinishWatch {
    /// Feed this frame's job states. `notify`: the user's setting; `focused`: the
    /// window is in front (unknown counts as in front, so nothing flashes by mistake).
    pub fn update(
        &mut self,
        now: Instant,
        jobs: &[(JobKind, JobState)],
        notify: bool,
        focused: bool,
    ) -> Attention {
        let mut out = Attention::default();
        for kind in JobKind::ALL {
            let state = jobs
                .iter()
                .find(|(k, _)| *k == kind)
                .map_or(JobState::Other, |(_, s)| *s);
            let slot = &mut self.started[kind.index()];
            match state {
                JobState::Running => {
                    slot.get_or_insert(now);
                }
                JobState::Succeeded => {
                    if let Some(t) = slot.take() {
                        if should_flash(notify, now.saturating_duration_since(t), focused) {
                            out.flash = true;
                        }
                    }
                }
                JobState::Other => *slot = None,
            }
        }
        if out.flash {
            self.flashing = true;
        } else if self.flashing && focused {
            self.flashing = false;
            out.stop = true;
        }
        out
    }

    /// A flash is under way (until the window comes to the front).
    pub fn flashing(&self) -> bool {
        self.flashing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A stand-in for the shell: counts what the window would ask of it.
    #[derive(Default)]
    struct FakeShell {
        flashes: u32,
        stops: u32,
    }

    impl FakeShell {
        fn apply(&mut self, a: Attention) {
            self.flashes += u32::from(a.flash);
            self.stops += u32::from(a.stop);
        }
    }

    fn run(secs: u64, notify: bool, focused: bool) -> FakeShell {
        let t0 = Instant::now();
        let mut w = FinishWatch::default();
        let mut shell = FakeShell::default();
        shell.apply(w.update(
            t0,
            &[(JobKind::Download, JobState::Running)],
            notify,
            focused,
        ));
        let end = t0 + Duration::from_secs(secs);
        // The finished state is drawn on many frames: one flash only.
        for i in 0..5 {
            let now = end + Duration::from_millis(i * 16);
            shell.apply(w.update(
                now,
                &[(JobKind::Download, JobState::Succeeded)],
                notify,
                focused,
            ));
        }
        shell
    }

    #[test]
    fn a_minute_or_more_flashes_once() {
        assert_eq!(run(59, true, false).flashes, 0);
        assert_eq!(run(60, true, false).flashes, 1);
        assert_eq!(run(600, true, false).flashes, 1);
    }

    #[test]
    fn only_when_asked_and_not_in_front() {
        assert_eq!(run(120, false, false).flashes, 0);
        assert_eq!(run(120, true, true).flashes, 0);
    }

    #[test]
    fn focus_stops_the_flash() {
        let t0 = Instant::now();
        let mut w = FinishWatch::default();
        let mut shell = FakeShell::default();
        let later = t0 + Duration::from_secs(90);
        shell.apply(w.update(t0, &[(JobKind::Install, JobState::Running)], true, false));
        shell.apply(w.update(
            later,
            &[(JobKind::Install, JobState::Succeeded)],
            true,
            false,
        ));
        assert!(w.flashing());
        shell.apply(w.update(
            later,
            &[(JobKind::Install, JobState::Succeeded)],
            true,
            false,
        ));
        assert_eq!(shell.stops, 0);
        shell.apply(w.update(
            later,
            &[(JobKind::Install, JobState::Succeeded)],
            true,
            true,
        ));
        assert_eq!((shell.flashes, shell.stops), (1, 1));
        assert!(!w.flashing());
        shell.apply(w.update(later, &[], true, true));
        assert_eq!(shell.stops, 1);
    }

    #[test]
    fn pause_cancel_and_failure_never_flash() {
        let t0 = Instant::now();
        let mut w = FinishWatch::default();
        let a = w.update(t0, &[(JobKind::Prepare, JobState::Running)], true, false);
        assert_eq!(a, Attention::default());
        // Cancelled or failed after two minutes: forgotten.
        let t1 = t0 + Duration::from_secs(120);
        w.update(t1, &[(JobKind::Prepare, JobState::Other)], true, false);
        // Started again and done 10 s later: short.
        w.update(t1, &[(JobKind::Prepare, JobState::Running)], true, false);
        let a = w.update(
            t1 + Duration::from_secs(10),
            &[(JobKind::Prepare, JobState::Succeeded)],
            true,
            false,
        );
        assert!(!a.flash);
    }

    #[test]
    fn jobs_are_counted_apart() {
        let t0 = Instant::now();
        let mut w = FinishWatch::default();
        w.update(t0, &[(JobKind::Check, JobState::Running)], true, false);
        let t1 = t0 + Duration::from_secs(70);
        let a = w.update(
            t1,
            &[
                (JobKind::Check, JobState::Running),
                (JobKind::Download, JobState::Running),
            ],
            true,
            false,
        );
        assert!(!a.flash);
        let a = w.update(
            t1 + Duration::from_secs(1),
            &[
                (JobKind::Check, JobState::Succeeded),
                (JobKind::Download, JobState::Succeeded),
            ],
            true,
            false,
        );
        // The check ran 71 s; the download 1 s. One flash for both.
        assert!(a.flash);
    }
}
