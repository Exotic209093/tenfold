//! `--trace`: log the byte ranges the mount serves, in first-read order, as
//! [`trace_line`] lines (`path<TAB>offset<TAB>length`).
//!
//! Reads are logged at [`PAGE`] granularity: each (file, page) once, the first time a
//! read covers it, with consecutive new pages of one read coalesced into one line.

use std::collections::HashMap;
use std::io::{self, Write};
use std::ops::Range;

use tenfold_store::order::trace_line;

/// Trace granularity in bytes.
pub const PAGE: u64 = 64 * 1024;

/// The pages already logged, per file. Sparse: memory grows with the pages read, not
/// with the file size, so a huge (or hostile) file size allocates nothing up front.
#[derive(Default)]
pub struct PageLog {
    /// (file, page / 64) -> bit per page.
    words: HashMap<(usize, u64), u64>,
}

impl PageLog {
    /// Mark the pages that a read of `len` bytes at `offset` covers, clamped to the
    /// file `size`, and return the byte ranges of the pages not logged before:
    /// page-aligned starts, ends clamped to `size`, consecutive pages coalesced.
    pub fn mark(&mut self, file: usize, size: u64, offset: u64, len: u64) -> Vec<Range<u64>> {
        let end = offset.saturating_add(len).min(size);
        let mut runs: Vec<Range<u64>> = Vec::new();
        if offset >= end {
            return runs;
        }
        let last = (end - 1) / PAGE;
        for page in offset / PAGE..=last {
            let bits = self.words.entry((file, page / 64)).or_insert(0);
            let bit = 1u64 << (page % 64);
            if *bits & bit != 0 {
                continue;
            }
            *bits |= bit;
            let start = page * PAGE;
            let stop = start.saturating_add(PAGE).min(size);
            match runs.last_mut() {
                Some(r) if r.end == start => r.end = stop,
                _ => runs.push(start..stop),
            }
        }
        runs
    }
}

/// A trace log: the page set plus the output it appends lines to.
pub struct TraceLog<W: Write> {
    pages: PageLog,
    out: W,
}

impl<W: Write> TraceLog<W> {
    pub fn new(out: W) -> Self {
        Self {
            pages: PageLog::default(),
            out,
        }
    }

    /// Log a read of `len` bytes at `offset` of store file `file` (`path`, `size`
    /// bytes). New lines are written with one `write_all` and flushed, so the log
    /// survives the process being killed. Returns how many lines were written.
    pub fn record(
        &mut self,
        file: usize,
        path: &str,
        size: u64,
        offset: u64,
        len: u64,
    ) -> io::Result<usize> {
        let runs = self.pages.mark(file, size, offset, len);
        if runs.is_empty() {
            return Ok(0);
        }
        let mut text = String::new();
        for r in &runs {
            text.push_str(&trace_line(path, Some(r)));
            text.push('\n');
        }
        self.out.write_all(text.as_bytes())?;
        self.out.flush()?;
        Ok(runs.len())
    }

    pub fn get_ref(&self) -> &W {
        &self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tenfold_store::order::{parse_trace, Touch};

    #[test]
    fn pages_logged_once_coalesced_and_clamped() {
        let mut log = PageLog::default();
        let size = 300_000;
        assert_eq!(log.mark(0, size, 0, 100), vec![0..PAGE]);
        // Pages 0-3: page 0 is old, 1-3 are new and coalesce.
        assert_eq!(log.mark(0, size, 60_000, 200_000), vec![PAGE..4 * PAGE]);
        assert!(log.mark(0, size, 10, 10).is_empty());
        // The last page ends at the file size.
        assert_eq!(log.mark(0, size, 290_000, 1 << 20), vec![4 * PAGE..size]);
        // Nothing past EOF, nothing for empty reads, no overflow at u64::MAX.
        assert!(log.mark(0, size, size, 10).is_empty());
        assert!(log.mark(0, size, 5, 0).is_empty());
        assert!(log.mark(0, u64::MAX, u64::MAX - 1, u64::MAX).len() == 1);
        // Another file has its own pages.
        assert_eq!(log.mark(1, size, 0, 1), vec![0..PAGE]);
    }

    #[test]
    fn new_pages_split_around_old_ones() {
        let mut log = PageLog::default();
        let size = 10 * PAGE;
        log.mark(3, size, 2 * PAGE, 1);
        log.mark(3, size, 5 * PAGE, 1);
        assert_eq!(
            log.mark(3, size, 0, size),
            [0..2 * PAGE, 3 * PAGE..5 * PAGE, 6 * PAGE..size]
        );
    }

    #[test]
    fn huge_offsets_allocate_nothing_up_front() {
        let mut log = PageLog::default();
        let r = log.mark(0, u64::MAX, 1 << 62, 2 * PAGE);
        assert_eq!(r, vec![(1 << 62)..(1 << 62) + 2 * PAGE]);
        assert!(log.words.len() <= 2);
    }

    #[test]
    fn trace_log_lines_parse_back() {
        let mut t = TraceLog::new(Vec::new());
        assert_eq!(t.record(0, "Dir/a.pak", 200_000, 0, 10).unwrap(), 1);
        assert_eq!(t.record(1, "b.bin", 100, 0, 100).unwrap(), 1);
        assert_eq!(t.record(0, "Dir/a.pak", 200_000, 0, 200_000).unwrap(), 1);
        assert_eq!(t.record(0, "Dir/a.pak", 200_000, 0, 200_000).unwrap(), 0);
        let text = String::from_utf8(t.get_ref().clone()).unwrap();
        let touch = |path: &str, r: Range<u64>| Touch {
            path: path.into(),
            range: Some(r),
        };
        assert_eq!(
            parse_trace(&text),
            [
                touch("Dir/a.pak", 0..PAGE),
                touch("b.bin", 0..100),
                touch("Dir/a.pak", PAGE..200_000),
            ]
        );
    }
}
