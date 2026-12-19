//! What the app's taskbar button shows, decided from the jobs' state: plain functions,
//! tested on every system. On Windows, `crate::win_taskbar` puts the result on the
//! button (`ITaskbarList3`) and flashes it when a long job finishes.
//!
//! | Job state | Taskbar |
//! | --- | --- |
//! | Nothing running, or finished | no progress |
//! | Running with a known total | green bar, done of total |
//! | Running, total unknown yet (checking a link, starting) | moving green bar |
//! | Paused, or waiting to retry a lost connection | yellow bar where it stopped |
//! | Failed | red bar where it stopped |
//!
//! A retry wait is yellow, not red: the download screen shows it calmly as something
//! that sorts itself out, and the taskbar agrees.

use std::time::Duration;

use tenfold_store::Progress;

use crate::download::Stage;
use crate::job::Op;

/// What the taskbar button shows. Fractions are `(done, total)` with `total > 0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskbarState {
    /// No progress shown.
    #[default]
    None,
    /// Working, amount unknown.
    Indeterminate,
    /// Working: green.
    Normal(u64, u64),
    /// Paused or waiting: yellow.
    Paused(u64, u64),
    /// Failed: red.
    Error(u64, u64),
}

/// `(done, total)` from a progress snapshot, with `done` capped at `total`; `None`
/// without a total.
fn fraction(p: Option<&Progress>) -> Option<(u64, u64)> {
    let p = p?;
    (p.bytes_total > 0).then(|| (p.bytes_done.min(p.bytes_total), p.bytes_total))
}

/// A running job with this progress (`None`: none reported yet).
pub fn running(p: Option<&Progress>) -> TaskbarState {
    match fraction(p) {
        Some((d, t)) => TaskbarState::Normal(d, t),
        None => TaskbarState::Indeterminate,
    }
}

/// One screen's operation ([`Op`]) and its latest progress. A cancelled operation
/// shows nothing (the user stopped it); a failed one is red, full width when its
/// progress is not known (`last` is the progress before it ended, if kept).
pub fn for_op<T>(op: &Op<T>, last: Option<&Progress>) -> TaskbarState {
    match op {
        Op::Running(_) => running(last),
        Op::Failed(_) => {
            let (d, t) = fraction(last).unwrap_or((1, 1));
            TaskbarState::Error(d, t)
        }
        Op::Idle | Op::Done(_) | Op::Cancelled => TaskbarState::None,
    }
}

/// The Download screen. `p` is the running job's progress; for a paused or waiting
/// download the bar stays where the bytes on disk are.
pub fn for_download(stage: &Stage, p: Option<&Progress>) -> TaskbarState {
    let on_disk = |need: &crate::space::Need| {
        let total = need.total.max(1);
        (need.present.min(total), total)
    };
    match stage {
        Stage::Idle | Stage::Ready(_) | Stage::Done { .. } => TaskbarState::None,
        Stage::Checking(_) => TaskbarState::Indeterminate,
        Stage::Running { .. } => running(p),
        Stage::Paused(prep)
        | Stage::Waiting {
            prepared: Some(prep),
            ..
        } => {
            let (d, t) = on_disk(&prep.need);
            TaskbarState::Paused(d, t)
        }
        Stage::Waiting { prepared: None, .. } => TaskbarState::Paused(0, 1),
        Stage::Failed { prepared, .. } => {
            let (d, t) = prepared.as_ref().map_or((1, 1), |p| on_disk(&p.need));
            TaskbarState::Error(d, t)
        }
    }
}

/// One state for several jobs at once (the window has one taskbar button): a failure
/// first, then the running ones with their amounts added up, then a pause, then work of
/// unknown size.
pub fn combine(states: &[TaskbarState]) -> TaskbarState {
    if let Some(e) = states.iter().find(|s| matches!(s, TaskbarState::Error(..))) {
        return *e;
    }
    let (mut done, mut total, mut any) = (0u64, 0u64, false);
    for s in states {
        if let TaskbarState::Normal(d, t) = s {
            done = done.saturating_add(*d);
            total = total.saturating_add(*t);
            any = true;
        }
    }
    if any {
        return TaskbarState::Normal(done, total);
    }
    if let Some(p) = states
        .iter()
        .find(|s| matches!(s, TaskbarState::Paused(..)))
    {
        return *p;
    }
    if states.contains(&TaskbarState::Indeterminate) {
        return TaskbarState::Indeterminate;
    }
    TaskbarState::None
}

/// A job that ran at least this long is "long": its end is worth a flash.
pub const LONG_JOB: Duration = Duration::from_secs(60);

/// Whether to draw attention to the window when a job ends: the user asked for it
/// (`notify_when_done` in the settings), the job ran at least [`LONG_JOB`], and the
/// window is not the one in front (then the user already sees the result).
pub fn should_flash(notify_when_done: bool, ran_for: Duration, window_focused: bool) -> bool {
    notify_when_done && ran_for >= LONG_JOB && !window_focused
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::{Explained, Kind};
    use crate::job::Job;
    use std::sync::Arc;

    fn prog(done: u64, total: u64) -> Progress {
        Progress {
            phase: "fetch",
            bytes_done: done,
            bytes_total: total,
            files_done: 0,
            files_total: 0,
            current: None,
        }
    }

    #[test]
    fn running_jobs() {
        assert_eq!(running(None), TaskbarState::Indeterminate);
        assert_eq!(running(Some(&prog(5, 0))), TaskbarState::Indeterminate);
        assert_eq!(running(Some(&prog(5, 10))), TaskbarState::Normal(5, 10));
        // Never past the end.
        assert_eq!(running(Some(&prog(50, 10))), TaskbarState::Normal(10, 10));
    }

    #[test]
    fn operations() {
        let failed: Op<()> = Op::Failed(Explained {
            kind: Kind::Other,
            summary: String::new(),
            next: String::new(),
            detail: String::new(),
        });
        assert_eq!(for_op(&failed, None), TaskbarState::Error(1, 1));
        assert_eq!(
            for_op(&failed, Some(&prog(3, 4))),
            TaskbarState::Error(3, 4)
        );
        for done in [Op::Idle, Op::Done(()), Op::Cancelled] {
            assert_eq!(for_op(&done, Some(&prog(3, 4))), TaskbarState::None);
        }
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let running: Op<()> = Op::Running(Job::spawn("t", move |_| {
            let _ = rx.recv();
            Ok(())
        }));
        assert_eq!(
            for_op(&running, Some(&prog(1, 2))),
            TaskbarState::Normal(1, 2)
        );
        drop(tx);
    }

    #[test]
    fn downloads() {
        use crate::download::Prepared;
        use crate::ops::FolderState;
        use crate::space::Need;
        use std::time::Instant;
        let prep = Prepared {
            url: "u".into(),
            dir: std::env::temp_dir(),
            manifest: Arc::new(tenfold_share::Manifest {
                format: String::new(),
                version: 1,
                total_files: 0,
                total_bytes: 0,
                files: Vec::new(),
            }),
            folder: FolderState::Empty,
            need: Need {
                total: 100,
                present: 40,
                to_write: 60,
                required: 60,
            },
            free: None,
        };
        let err = Explained {
            kind: Kind::Network,
            summary: String::new(),
            next: String::new(),
            detail: String::new(),
        };
        assert_eq!(for_download(&Stage::Idle, None), TaskbarState::None);
        assert_eq!(
            for_download(&Stage::Ready(prep.clone()), None),
            TaskbarState::None
        );
        assert_eq!(
            for_download(&Stage::Paused(prep.clone()), None),
            TaskbarState::Paused(40, 100)
        );
        let waiting = Stage::Waiting {
            until: Instant::now(),
            attempt: 1,
            error: err.clone(),
            prepared: Some(prep.clone()),
        };
        assert_eq!(for_download(&waiting, None), TaskbarState::Paused(40, 100));
        let waiting_link = Stage::Waiting {
            until: Instant::now(),
            attempt: 1,
            error: err.clone(),
            prepared: None,
        };
        assert_eq!(
            for_download(&waiting_link, None),
            TaskbarState::Paused(0, 1)
        );
        let failed = Stage::Failed {
            error: err.clone(),
            prepared: Some(prep.clone()),
        };
        assert_eq!(for_download(&failed, None), TaskbarState::Error(40, 100));
        let failed = Stage::Failed {
            error: err,
            prepared: None,
        };
        assert_eq!(for_download(&failed, None), TaskbarState::Error(1, 1));
    }

    #[test]
    fn several_jobs() {
        use TaskbarState::*;
        assert_eq!(combine(&[]), None);
        assert_eq!(combine(&[None, Indeterminate]), Indeterminate);
        assert_eq!(combine(&[Paused(1, 2), Indeterminate]), Paused(1, 2));
        assert_eq!(
            combine(&[Normal(1, 2), Paused(1, 2), Normal(3, 4)]),
            Normal(4, 6)
        );
        assert_eq!(combine(&[Normal(1, 2), Error(0, 1)]), Error(0, 1));
    }

    #[test]
    fn flashing() {
        assert!(should_flash(true, LONG_JOB, false));
        assert!(!should_flash(false, LONG_JOB, false));
        assert!(!should_flash(
            true,
            LONG_JOB - Duration::from_secs(1),
            false
        ));
        assert!(!should_flash(true, LONG_JOB * 10, true));
    }
}
