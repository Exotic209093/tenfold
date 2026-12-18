//! Access-order packing: pack files in a recorded read order so a load sequence
//! becomes one sequential read. Includes a parser for Process Monitor CSV exports.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use anyhow::{bail, Result};

use crate::SourceFile;

/// Normalise a listed path: `/` separators, no leading `./` or `/`, no surrounding
/// whitespace or quotes.
fn normalise(line: &str) -> String {
    let s = line.trim().trim_matches('"').replace('\\', "/");
    s.trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

/// One line of a trace: a file, and the byte range of it that was read (`None` = the
/// whole file).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touch {
    /// Normalised relative path (`/` separators).
    pub path: String,
    pub range: Option<Range<u64>>,
}

/// Format one trace line (without the newline): `path` for a whole file, or
/// `path<TAB>offset<TAB>length` (decimal bytes) for a range of it.
pub fn trace_line(path: &str, range: Option<&Range<u64>>) -> String {
    match range {
        Some(r) => format!("{path}\t{}\t{}", r.start, r.end.saturating_sub(r.start)),
        None => path.to_string(),
    }
}

/// Parse a trace: one [`trace_line`] per line, in the order the data was first read.
/// Blank lines are ignored. A line whose range fields are missing, malformed, empty or
/// overflowing means the whole file, so a plain list of paths (an order file) is a
/// trace of whole files. Lines are kept as they are: a path may appear many times, and
/// ranges may overlap or repeat; consumers place data where it is first seen.
pub fn parse_trace(text: &str) -> Vec<Touch> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let path = normalise(fields.next()?);
            if path.is_empty() {
                return None;
            }
            let num = |f: Option<&str>| f.and_then(|s| s.trim().parse::<u64>().ok());
            let range = match (num(fields.next()), num(fields.next())) {
                (Some(off), Some(len)) if len > 0 => off.checked_add(len).map(|end| off..end),
                _ => None,
            };
            Some(Touch { path, range })
        })
        .collect()
}

/// Parse an order file or trace into the files it names, in first-seen order, each
/// path once. Ranges are dropped: see [`parse_trace`] for them.
pub fn parse_order_file(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    parse_trace(text)
        .into_iter()
        .filter(|t| seen.insert(t.path.clone()))
        .map(|t| t.path)
        .collect()
}

/// Finds a listed path among a set of files: exact first, then ASCII case-insensitive
/// (Windows logs differ in case; the first file in the set wins a case-folded tie).
pub struct PathMatcher<'a> {
    exact: HashMap<&'a str, usize>,
    folded: HashMap<String, usize>,
}

impl<'a> PathMatcher<'a> {
    /// Index `paths` (normalised relative paths, `/` separators) by position.
    pub fn new(paths: impl IntoIterator<Item = &'a str>) -> Self {
        let mut exact = HashMap::new();
        let mut folded = HashMap::new();
        for (i, p) in paths.into_iter().enumerate() {
            exact.entry(p).or_insert(i);
            folded.entry(p.to_ascii_lowercase()).or_insert(i);
        }
        Self { exact, folded }
    }

    /// Position of the file `path` names, if any.
    pub fn find(&self, path: &str) -> Option<usize> {
        self.exact
            .get(path)
            .or_else(|| self.folded.get(&path.to_ascii_lowercase()))
            .copied()
    }
}

/// A [`Touch`] resolved against a file list: the file's position and the range read
/// (`None` = the whole file). Ranges are not clamped to the file length here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTouch {
    pub file: usize,
    pub range: Option<Range<u64>>,
}

/// Resolve `touches` against `paths` with [`PathMatcher`], keeping trace order. Returns
/// the resolved touches and the number of distinct trace paths that matched no file.
pub fn resolve_touches<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    touches: &[Touch],
) -> (Vec<ResolvedTouch>, usize) {
    let m = PathMatcher::new(paths);
    let mut missing = HashSet::new();
    let mut out = Vec::with_capacity(touches.len());
    for t in touches {
        match m.find(&t.path) {
            Some(file) => out.push(ResolvedTouch {
                file,
                range: t.range.clone(),
            }),
            None => {
                missing.insert(t.path.as_str());
            }
        }
    }
    (out, missing.len())
}

/// Reorder `files` so the paths in `listed` come first, in listed order. Unlisted files
/// follow in their existing order. Matching is exact first, then ASCII case-insensitive
/// (Windows logs differ in case). A path listed twice counts once. Returns the new order
/// and the number of listed paths that matched no file.
pub fn apply_order(files: Vec<SourceFile>, listed: &[String]) -> (Vec<SourceFile>, usize) {
    let m = PathMatcher::new(files.iter().map(|f| f.rel.as_str()));
    let mut taken = vec![false; files.len()];
    let mut first = Vec::new();
    let mut unmatched = 0;
    for l in listed {
        match m.find(l) {
            Some(i) if !taken[i] => {
                taken[i] = true;
                first.push(i);
            }
            Some(_) => {}
            None => unmatched += 1,
        }
    }
    let rest = (0..files.len()).filter(|&i| !taken[i]);
    let mut slots: Vec<Option<SourceFile>> = files.into_iter().map(Some).collect();
    let ordered = first
        .into_iter()
        .chain(rest)
        .map(|i| slots[i].take().expect("each index used once"))
        .collect();
    (ordered, unmatched)
}

/// Split one CSV line into fields. Handles quoted fields with `""` escapes.
fn csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => fields.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    fields.push(cur);
    fields
}

/// Extract the files a Process Monitor CSV export (columns "Operation" and "Path")
/// read or opened under `root`: `ReadFile` and `CreateFile` rows only, as paths
/// relative to `root` with `/` separators, deduplicated, in first-seen order.
/// `root` is matched ASCII case-insensitively. The log's casing is kept.
pub fn procmon_paths(csv: &str, root: &str) -> Result<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    procmon_rows(csv, root, false, |op, rel, _| {
        if (op == "ReadFile" || op == "CreateFile") && seen.insert(rel.to_ascii_lowercase()) {
            out.push(rel.to_string());
        }
    })?;
    Ok(out)
}

/// Page size [`procmon_ranges`] rounds reads out to.
pub const PROCMON_PAGE: u64 = 64 * 1024;

/// Extract the byte ranges a Process Monitor CSV export read under `root`, as trace
/// touches for [`trace_line`]: `ReadFile` rows only, with the offset and length taken
/// from the `Detail` column (`Offset: 1,234, Length: 4,096, ...`; any thousands
/// separator). Each read is rounded out to [`PROCMON_PAGE`] pages, each (file, page)
/// is emitted once in first-seen order, and a page that directly continues the
/// previous output line's file and range extends that line. Files are compared ASCII
/// case-insensitively; the log's casing of the first read is kept.
///
/// Fails if the CSV has no `Detail` column, or no `ReadFile` row under `root` has a
/// readable offset and length (Process Monitor was set to hide the column, or the
/// export is not a Process Monitor log). Single unreadable rows are skipped.
pub fn procmon_ranges(csv: &str, root: &str) -> Result<Vec<Touch>> {
    let mut pages: HashSet<(String, u64)> = HashSet::new();
    let mut out: Vec<Touch> = Vec::new();
    let mut last_key = String::new();
    let mut reads = 0u64;
    procmon_rows(csv, root, true, |op, rel, detail| {
        if op != "ReadFile" {
            return;
        }
        let Some((off, len)) = parse_read_detail(detail) else {
            return;
        };
        reads += 1;
        // ReadFile lengths are 32-bit; anything larger is a corrupt row, and would
        // otherwise make the page loop below run for a very long time.
        if len == 0 || len > u64::from(u32::MAX) {
            return;
        }
        let first = off / PROCMON_PAGE;
        let last = off.saturating_add(len - 1) / PROCMON_PAGE;
        let key = rel.to_ascii_lowercase();
        for page in first..=last {
            if !pages.insert((key.clone(), page)) {
                continue;
            }
            let start = page * PROCMON_PAGE;
            let end = start.saturating_add(PROCMON_PAGE);
            match out.last_mut() {
                Some(Touch { range: Some(r), .. }) if last_key == key && r.end == start => {
                    r.end = end
                }
                _ => {
                    out.push(Touch {
                        path: rel.to_string(),
                        range: Some(start..end),
                    });
                    last_key.clone_from(&key);
                }
            }
        }
    })?;
    if reads == 0 {
        bail!(
            "no ReadFile row under the root has an \"Offset: ..., Length: ...\" Detail; \
             export the log with the Detail column"
        );
    }
    Ok(out)
}

/// Parse the offset and length out of a `ReadFile` Detail cell such as
/// `Offset: 1,234, Length: 4,096, I/O Flags: Non-cached, Priority: Normal`. Digit
/// grouping may use `,`, `.`, spaces or `'` (locale-dependent), so each number is the
/// digits between its label and the next letter.
pub fn parse_read_detail(detail: &str) -> Option<(u64, u64)> {
    fn number_after(s: &str, label: &str) -> Option<u64> {
        let at = s.find(label)? + label.len();
        let rest = &s[at..];
        let end = rest.find(|c: char| c.is_alphabetic()).unwrap_or(rest.len());
        let digits: String = rest[..end].chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        digits.parse().ok()
    }
    Some((
        number_after(detail, "Offset:")?,
        number_after(detail, "Length:")?,
    ))
}

/// Walk the rows of a Process Monitor CSV export whose path is under `root`, calling
/// `row(operation, relative path, detail)`. `detail` is empty unless `need_detail`, in
/// which case a missing `Detail` column is an error.
fn procmon_rows(
    csv: &str,
    root: &str,
    need_detail: bool,
    mut row: impl FnMut(&str, &str, &str),
) -> Result<()> {
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/').to_ascii_lowercase();

    let mut lines = csv.trim_start_matches('\u{feff}').lines();
    let Some(header) = lines.next() else {
        bail!("empty CSV");
    };
    let header = csv_fields(header);
    let col = |name: &str| {
        header
            .iter()
            .position(|h| h.trim().eq_ignore_ascii_case(name))
    };
    let (Some(op_col), Some(path_col)) = (col("Operation"), col("Path")) else {
        bail!("CSV header needs \"Operation\" and \"Path\" columns");
    };
    let detail_col = col("Detail");
    if need_detail && detail_col.is_none() {
        bail!("CSV header has no \"Detail\" column; byte ranges need it (Process Monitor shows it by default)");
    }

    for line in lines.filter(|l| !l.trim().is_empty()) {
        let f = csv_fields(line);
        let (Some(op), Some(path)) = (f.get(op_col), f.get(path_col)) else {
            continue;
        };
        let path = path.replace('\\', "/");
        let Some(head) = path.get(..root.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(&root) || path.as_bytes().get(root.len()) != Some(&b'/') {
            continue;
        }
        let rel = &path[root.len() + 1..];
        if rel.is_empty() {
            continue;
        }
        let detail = detail_col.and_then(|c| f.get(c)).map_or("", |s| s.as_str());
        row(op, rel, detail);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sf(rel: &str) -> SourceFile {
        SourceFile {
            rel: rel.into(),
            size: 1,
            mtime: 0,
        }
    }

    fn rels(v: &[SourceFile]) -> Vec<&str> {
        v.iter().map(|f| f.rel.as_str()).collect()
    }

    #[test]
    fn listed_first_then_rest_in_order() {
        let files = vec![sf("a"), sf("b"), sf("c"), sf("d")];
        let listed = parse_order_file("\u{feff}c\r\n\n./a\nmissing\nC\n");
        let (out, unmatched) = apply_order(files, &listed);
        assert_eq!(rels(&out), ["c", "a", "b", "d"]);
        assert_eq!(unmatched, 1);
    }

    #[test]
    fn trace_lines_round_trip_and_bad_ranges_mean_whole_file() {
        let text = format!(
            "\u{feff}{}\r\n\n{}\n{}\nb.bin\t7\nc.bin\tx\t9\nd.bin\t5\t0\ne.bin\t{}\t2\n",
            trace_line("Dir\\a.pak", Some(&(65536..131072))),
            trace_line("b.bin", None),
            trace_line("Dir/a.pak", Some(&(0..10))),
            u64::MAX
        );
        let t = |path: &str, range| Touch {
            path: path.into(),
            range,
        };
        assert_eq!(
            parse_trace(&text),
            [
                t("Dir/a.pak", Some(65536..131072)),
                t("b.bin", None),
                t("Dir/a.pak", Some(0..10)),
                t("b.bin", None),
                t("c.bin", None),
                t("d.bin", None),
                t("e.bin", None),
            ]
        );
        assert_eq!(
            parse_order_file(&text),
            ["Dir/a.pak", "b.bin", "c.bin", "d.bin", "e.bin"]
        );
    }

    #[test]
    fn case_insensitive_fallback_and_backslashes() {
        let files = vec![sf("Dir/File.PAK"), sf("x")];
        let (out, unmatched) = apply_order(files, &parse_order_file("dir\\file.pak"));
        assert_eq!(rels(&out), ["Dir/File.PAK", "x"]);
        assert_eq!(unmatched, 0);
    }

    #[test]
    fn procmon_filters_dedupes_and_keeps_order() {
        let csv =
            "\u{feff}\"Time of Day\",\"Process Name\",\"PID\",\"Operation\",\"Path\",\"Result\"\n\
\"1\",\"ShooterGame.exe\",\"1\",\"CreateFile\",\"C:\\Game\\Content\\b.pak\",\"SUCCESS\"\n\
\"2\",\"ShooterGame.exe\",\"1\",\"ReadFile\",\"C:\\Game\\Content\\a.pak\",\"SUCCESS\"\n\
\"3\",\"ShooterGame.exe\",\"1\",\"ReadFile\",\"C:\\GAME\\content\\B.pak\",\"SUCCESS\"\n\
\"4\",\"ShooterGame.exe\",\"1\",\"RegOpenKey\",\"C:\\Game\\Content\\c.pak\",\"SUCCESS\"\n\
\"5\",\"ShooterGame.exe\",\"1\",\"ReadFile\",\"C:\\Other\\d.pak\",\"SUCCESS\"\n\
\"6\",\"ShooterGame.exe\",\"1\",\"ReadFile\",\"C:\\Game2\\e.pak\",\"SUCCESS\"\n\
\"7\",\"ShooterGame.exe\",\"1\",\"ReadFile\",\"C:\\Game\\with,comma \"\"q\"\".bin\",\"SUCCESS\"\n";
        let got = procmon_paths(csv, "c:\\game\\").unwrap();
        assert_eq!(
            got,
            ["Content/b.pak", "Content/a.pak", "with,comma \"q\".bin"]
        );
    }

    #[test]
    fn procmon_needs_columns() {
        assert!(procmon_paths("\"Foo\",\"Bar\"\n", "C:\\").is_err());
    }

    #[test]
    fn read_detail_any_grouping_and_trailing_fields() {
        let d = |s| parse_read_detail(s);
        assert_eq!(
            d("Offset: 1,234, Length: 4,096, Priority: Normal"),
            Some((1234, 4096))
        );
        assert_eq!(
            d("Offset: 10,122,952,704, Length: 65,536, I/O Flags: Non-cached, Paging I/O, Synchronous Paging I/O, Priority: Normal"),
            Some((10_122_952_704, 65536))
        );
        assert_eq!(
            d("Offset: 2.097.152, Length: 2.097.152, I/O Flags: Non-cached"),
            Some((2_097_152, 2_097_152))
        );
        assert_eq!(
            d("Offset: 131,072, Length: 95,532"),
            Some((131_072, 95_532))
        );
        assert_eq!(d("Offset: 0, Length: 1\u{a0}024"), Some((0, 1024)));
        assert_eq!(d("Desired Access: Generic Read"), None);
        assert_eq!(d("Offset: , Length: 5"), None);
        assert_eq!(d("Offset: 99999999999999999999999, Length: 5"), None);
        assert_eq!(d(""), None);
    }

    fn procmon_csv(rows: &[(&str, &str, &str)]) -> String {
        let mut s = String::from(
            "\"Time of Day\",\"Process Name\",\"PID\",\"Operation\",\"Path\",\"Result\",\"Detail\"\n",
        );
        for (op, path, detail) in rows {
            s +=
                &format!("\"1\",\"Game.exe\",\"1\",\"{op}\",\"{path}\",\"SUCCESS\",\"{detail}\"\n");
        }
        s
    }

    #[test]
    fn procmon_ranges_pages_dedupes_and_coalesces() {
        const P: u64 = PROCMON_PAGE;
        let csv = procmon_csv(&[
            ("CreateFile", "C:\\G\\a.pak", "Desired Access: Generic Read"),
            ("ReadFile", "C:\\G\\a.pak", "Offset: 0, Length: 100, Priority: Normal"),
            // Pages 1-2 of a.pak continue the line above.
            ("ReadFile", "C:\\G\\a.pak", "Offset: 65,536, Length: 131,072, I/O Flags: Non-cached, Paging I/O, Priority: Normal"),
            ("ReadFile", "C:\\G\\b.pak", "Offset: 70,000, Length: 1"),
            // Already seen (other case), then a new page that does not continue b.pak.
            ("ReadFile", "C:\\g\\A.PAK", "Offset: 10, Length: 10"),
            ("ReadFile", "C:\\G\\a.pak", "Offset: 196,608, Length: 4,096"),
            ("ReadFile", "C:\\Other\\c.pak", "Offset: 0, Length: 4,096"),
            ("ReadFile", "C:\\G\\b.pak", "garbage"),
            ("ReadFile", "C:\\G\\b.pak", "Offset: 0, Length: 0"),
            ("ReadFile", "C:\\G\\b.pak", "Offset: 0, Length: 99,999,999,999"),
            // Straddles pages 0 and 1 of b.pak: page 1 is known, page 0 is new.
            ("ReadFile", "C:\\G\\b.pak", "Offset: 65,000, Length: 1,000"),
        ]);
        let t = |path: &str, r: Range<u64>| Touch {
            path: path.into(),
            range: Some(r),
        };
        assert_eq!(
            procmon_ranges(&csv, "C:\\G").unwrap(),
            [
                t("a.pak", 0..3 * P),
                t("b.pak", P..2 * P),
                t("a.pak", 3 * P..4 * P),
                t("b.pak", 0..P),
            ]
        );
        let text: String = procmon_ranges(&csv, "C:\\G")
            .unwrap()
            .iter()
            .map(|t| trace_line(&t.path, t.range.as_ref()) + "\n")
            .collect();
        assert_eq!(parse_trace(&text), procmon_ranges(&csv, "C:\\G").unwrap());
    }

    #[test]
    fn procmon_ranges_need_detail() {
        let no_detail = "\"Operation\",\"Path\"\n\"ReadFile\",\"C:\\G\\a\"\n";
        let e = procmon_ranges(no_detail, "C:\\G").unwrap_err().to_string();
        assert!(e.contains("Detail"), "{e}");
        // Column present but no usable ReadFile row.
        let csv = procmon_csv(&[
            ("ReadFile", "C:\\G\\a", ""),
            ("CreateFile", "C:\\G\\a", "x"),
        ]);
        assert!(procmon_ranges(&csv, "C:\\G").is_err());
        // Without --ranges the Detail column is not needed.
        assert_eq!(procmon_paths(no_detail, "C:\\G").unwrap(), ["a"]);
    }

    #[test]
    fn resolve_touches_matches_and_counts_missing_once() {
        let paths = ["Dir/A.pak", "b"];
        let touches = parse_trace("dir/a.pak\t0\t5\nmissing\nb\nmissing\t1\t1\nB\t3\t4\n");
        let (got, missing) = resolve_touches(paths, &touches);
        assert_eq!(missing, 1);
        let r = |file, range| ResolvedTouch { file, range };
        assert_eq!(got, [r(0, Some(0..5)), r(1, None), r(1, Some(3..7))]);
    }
}
