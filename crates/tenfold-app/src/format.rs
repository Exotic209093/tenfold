//! Numbers as people read them: sizes, speeds, durations and counts.
//!
//! Sizes use 1024-based units with the labels Windows Explorer and Steam use ("GB"), so
//! a size here matches the one Explorer shows for the same folder or drive.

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
}
