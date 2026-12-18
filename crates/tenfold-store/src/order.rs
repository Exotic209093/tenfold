//! Access-order packing: pack files in a recorded read order so a load sequence
//! becomes one sequential read. Includes a parser for Process Monitor CSV exports.

use std::collections::{HashMap, HashSet};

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

/// Parse an order file: one relative path per line. Blank lines are ignored.
pub fn parse_order_file(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(normalise)
        .filter(|l| !l.is_empty())
        .collect()
}

/// Reorder `files` so the paths in `listed` come first, in listed order. Unlisted files
/// follow in their existing order. Matching is exact first, then ASCII case-insensitive
/// (Windows logs differ in case). A path listed twice counts once. Returns the new order
/// and the number of listed paths that matched no file.
pub fn apply_order(files: Vec<SourceFile>, listed: &[String]) -> (Vec<SourceFile>, usize) {
    let exact: HashMap<&str, usize> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.rel.as_str(), i))
        .collect();
    let mut folded: HashMap<String, usize> = HashMap::new();
    for (i, f) in files.iter().enumerate() {
        folded.entry(f.rel.to_ascii_lowercase()).or_insert(i);
    }

    let mut taken = vec![false; files.len()];
    let mut first = Vec::new();
    let mut unmatched = 0;
    for l in listed {
        let hit = exact
            .get(l.as_str())
            .or_else(|| folded.get(&l.to_ascii_lowercase()))
            .copied();
        match hit {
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

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let f = csv_fields(line);
        let (Some(op), Some(path)) = (f.get(op_col), f.get(path_col)) else {
            continue;
        };
        if op != "ReadFile" && op != "CreateFile" {
            continue;
        }
        let path = path.replace('\\', "/");
        let Some(head) = path.get(..root.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(&root) || path.as_bytes().get(root.len()) != Some(&b'/') {
            continue;
        }
        let rel = path[root.len() + 1..].to_string();
        if !rel.is_empty() && seen.insert(rel.to_ascii_lowercase()) {
            out.push(rel);
        }
    }
    Ok(out)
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
}
