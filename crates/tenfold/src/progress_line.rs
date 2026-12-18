//! A throttled one-line progress display on stderr for long commands.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use tenfold_store::{Progress, Reporter};

/// Prints at most every `INTERVAL_MS`, overwriting the line; `done` ends it.
pub struct ProgressLine {
    start: Instant,
    /// Milliseconds after `start` of the last line printed.
    last: AtomicU64,
    printed: AtomicBool,
    /// Width of the last line, to blank leftovers when a shorter one follows.
    width: Mutex<usize>,
}

const INTERVAL_MS: u64 = 500;

impl ProgressLine {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            last: AtomicU64::new(0),
            printed: AtomicBool::new(false),
            width: Mutex::new(0),
        }
    }

    /// End the line (if one was printed) so normal output starts on a fresh line.
    pub fn done(&self) {
        if self.printed.swap(false, Ordering::Relaxed) {
            eprintln!();
        }
    }

    fn print(&self, p: &Progress) {
        let secs = self.start.elapsed().as_secs_f64().max(0.001);
        let mut line = format!("{:<8}", p.phase);
        if p.bytes_total > 0 {
            line += &format!(
                " {:5.1}% {} / {}",
                100.0 * p.bytes_done as f64 / p.bytes_total as f64,
                size(p.bytes_done),
                size(p.bytes_total)
            );
        } else {
            line += &format!(" {}", size(p.bytes_done));
        }
        if p.files_total > 0 {
            line += &format!(", {}/{} files", p.files_done, p.files_total);
        }
        line += &format!(", {}/s", size((p.bytes_done as f64 / secs) as u64));
        if let Some(cur) = &p.current {
            let tail: String = cur
                .chars()
                .rev()
                .take(40)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            line += &format!("  {tail}");
        }
        let mut width = self.width.lock().unwrap_or_else(|e| e.into_inner());
        let pad = width.saturating_sub(line.chars().count());
        *width = line.chars().count();
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r{line}{}", " ".repeat(pad));
        let _ = err.flush();
        self.printed.store(true, Ordering::Relaxed);
    }
}

impl Reporter for ProgressLine {
    fn update(&self, p: &Progress) {
        let now = self.start.elapsed().as_millis() as u64;
        let last = self.last.load(Ordering::Relaxed);
        let finished = p.files_total > 0 && p.files_done == p.files_total;
        if (now.saturating_sub(last) >= INTERVAL_MS || finished)
            && self
                .last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.print(p);
        }
    }
}

fn size(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}
