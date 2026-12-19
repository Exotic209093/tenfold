//! Numbers as people read them: sizes, speeds, durations and counts.
//!
//! Sizes use 1024-based units with the labels Windows Explorer and Steam use ("GB"), so
//! a size here matches the one Explorer shows for the same folder or drive.

use std::path::{Component, Path, Prefix};
use std::time::Duration;

const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];

/// `512 bytes`, `1.50 KB`, `12.3 MB`, `456 GB`: three significant digits from 1 KB.
pub fn bytes(n: u64) -> String {
    if n < 1024 {
        return if n == 1 {
            "1 byte".to_string()
        } else {
            format!("{n} bytes")
        };
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    // Round first, so 1023.9 KB becomes "1.00 MB", not "1024 KB".
    while unit + 1 < UNITS.len() && round3(v) >= 1000.0 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{} {}", three_digits(v), UNITS[unit])
}

/// `18.0 of 48.0 GB`, or `800 MB of 48.0 GB` when the units differ.
pub fn bytes_of(done: u64, total: u64) -> String {
    let (d, t) = (bytes(done), bytes(total));
    match (d.split_once(' '), t.split_once(' ')) {
        (Some((dn, du)), Some((_, tu))) if du == tu && du != "bytes" && du != "byte" => {
            format!("{dn} of {t}")
        }
        _ => format!("{d} of {t}"),
    }
}

/// `12.3 MB/s`; `0 bytes/s` for no data.
pub fn rate(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
        return "0 bytes/s".to_string();
    }
    format!("{}/s", bytes(bytes_per_sec.round() as u64))
}

/// A time left or taken, rounded the way people say it: `less than a minute`, `5 min`,
/// `1 h 05 min`, `2 days 3 h`.
pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        return "less than a minute".to_string();
    }
    let min = (s + 30) / 60;
    if min < 60 {
        return format!("{min} min");
    }
    let (h, m) = (min / 60, min % 60);
    if h < 48 {
        return format!("{h} h {m:02} min");
    }
    format!("{} days {} h", h / 24, h % 24)
}

/// `1,234,567`.
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `1 file`, `2,000 files`.
pub fn files(n: u64) -> String {
    if n == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", count(n))
    }
}

/// `About 12 min left`, `Less than a minute left`: a time-left estimate, always said as
/// one.
pub fn time_left(d: Duration) -> String {
    if d.as_secs() < 60 {
        "Less than a minute left".to_string()
    } else {
        format!("About {} left", duration(d))
    }
}

/// Whole percent of `done` out of `total`, rounded down so that 100 means finished
/// (99.6% is 99). None without a total.
pub fn percent(done: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let p = (done.min(total) as u128 * 100 / total as u128) as u64;
    Some(if done < total { p.min(99) } else { 100 })
}

/// The drive a path is on, as Windows writes it (`D:`); None for a path that names no
/// drive (and on other systems).
pub fn drive(path: &Path) -> Option<String> {
    match path.components().next()? {
        Component::Prefix(p) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                Some(format!("{}:", (d as char).to_ascii_uppercase()))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The paragraphs of a text: runs of non-blank lines, each joined with `\n`. Line ends
/// may be `\n` or `\r\n` (a text file embedded in the program has whichever the
/// checkout gave it), and a line of only spaces counts as blank.
pub fn paragraphs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line.trim_end());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn round3(v: f64) -> f64 {
    if v >= 100.0 {
        v.round()
    } else if v >= 10.0 {
        (v * 10.0).round() / 10.0
    } else {
        (v * 100.0).round() / 100.0
    }
}

fn three_digits(v: f64) -> String {
    let r = round3(v);
    if r >= 100.0 {
        format!("{r:.0}")
    } else if r >= 10.0 {
        format!("{r:.1}")
    } else {
        format!("{r:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paragraphs_are_the_same_with_either_line_ending() {
        let unix = "# Title\n\n## Font\n\nline one\nline two\n\n \n## Icons\n\nlast\n";
        let windows = unix.replace('\n', "\r\n");
        let want = [
            "# Title",
            "## Font",
            "line one\nline two",
            "## Icons",
            "last",
        ];
        assert_eq!(paragraphs(unix), want);
        assert_eq!(paragraphs(&windows), want);
        assert!(paragraphs("").is_empty());
        assert!(paragraphs("\r\n\r\n").is_empty());
    }

    #[test]
    fn amounts_of_a_total() {
        assert_eq!(bytes_of(18 << 30, 48 << 30), "18.0 of 48.0 GB");
        assert_eq!(bytes_of(800 << 20, 48 << 30), "800 MB of 48.0 GB");
        assert_eq!(bytes_of(0, 48 << 30), "0 bytes of 48.0 GB");
        assert_eq!(bytes_of(5, 9), "5 bytes of 9 bytes");
        assert_eq!(bytes_of(48 << 30, 48 << 30), "48.0 of 48.0 GB");
    }

    #[test]
    fn sizes() {
        assert_eq!(bytes(0), "0 bytes");
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(1023), "1023 bytes");
        assert_eq!(bytes(1024), "1.00 KB");
        assert_eq!(bytes(1536), "1.50 KB");
        assert_eq!(bytes(12_900_000), "12.3 MB");
        assert_eq!(bytes(1024 * 1024 - 1), "1.00 MB");
        assert_eq!(bytes(50 << 30), "50.0 GB");
        assert_eq!(bytes(456 << 30), "456 GB");
        // Past the last unit the number just grows.
        assert_eq!(bytes(u64::MAX), "16384 PB");
    }

    #[test]
    fn rates() {
        assert_eq!(rate(0.0), "0 bytes/s");
        assert_eq!(rate(f64::NAN), "0 bytes/s");
        assert_eq!(rate(2.5 * 1024.0 * 1024.0), "2.50 MB/s");
    }

    #[test]
    fn durations() {
        let d = Duration::from_secs;
        assert_eq!(duration(d(0)), "less than a minute");
        assert_eq!(duration(d(59)), "less than a minute");
        assert_eq!(duration(d(60)), "1 min");
        assert_eq!(duration(d(89)), "1 min");
        assert_eq!(duration(d(90)), "2 min");
        assert_eq!(duration(d(3599)), "1 h 00 min");
        assert_eq!(duration(d(3900)), "1 h 05 min");
        assert_eq!(duration(d(50 * 3600)), "2 days 2 h");
    }

    #[test]
    fn counts() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(files(1), "1 file");
        assert_eq!(files(2000), "2,000 files");
    }

    #[test]
    fn time_left_and_percent() {
        let d = Duration::from_secs;
        assert_eq!(time_left(d(20)), "Less than a minute left");
        assert_eq!(time_left(d(720)), "About 12 min left");
        assert_eq!(percent(0, 0), None);
        assert_eq!(percent(0, 10), Some(0));
        assert_eq!(percent(996, 1000), Some(99));
        assert_eq!(percent(999_999, 1_000_000), Some(99));
        assert_eq!(percent(1000, 1000), Some(100));
        assert_eq!(percent(2000, 1000), Some(100));
        assert_eq!(percent(u64::MAX - 1, u64::MAX), Some(99));
    }

    #[test]
    fn drives() {
        assert_eq!(drive(Path::new("relative/folder")), None);
        if cfg!(windows) {
            assert_eq!(drive(Path::new(r"d:\Games\x")).as_deref(), Some("D:"));
            assert_eq!(drive(Path::new(r"\\?\C:\x")).as_deref(), Some("C:"));
            assert_eq!(drive(Path::new(r"\\server\share\x")), None);
        }
    }
}
