//! What the Settings screen accepts in its text fields, as plain functions tested on
//! every system: a speed limit and a number of connections typed by hand, and the
//! sentences shown when they are not valid. The values are then set through the
//! validating setters of [`crate::settings::Preferences`].

use crate::format;
use crate::settings::{CONNECTIONS, LIMIT_KIB};

/// Shown beside a speed limit that is not valid.
pub const LIMIT_ERROR: &str =
    "Enter a whole number from 16 to 1,048,576 KiB/s, or turn the limit off.";
/// Shown beside a number of connections that is not valid.
pub const CONNECTIONS_ERROR: &str = "Enter a whole number from 1 to 16.";
/// Shown beside a download folder that is not valid.
pub const FOLDER_ERROR: &str = r"Choose a folder using its full path, like D:\Games.";

/// A whole number typed by hand: spaces around it and thousands separators (`,`, `.`,
/// spaces, `'` or `_` between digit groups) are fine.
fn whole_number(text: &str) -> Option<u64> {
    let t = text.trim();
    if t.is_empty() || !t.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let mut digits = String::new();
    for c in t.chars() {
        match c {
            '0'..='9' => digits.push(c),
            ',' | '.' | ' ' | '\'' | '_' | '\u{a0}' | '\u{202f}' => {}
            _ => return None,
        }
    }
    if digits.len() > 12 {
        return None;
    }
    digits.parse().ok()
}

/// A speed limit in KiB/s ([`LIMIT_KIB`]); zero is not a limit.
pub fn parse_limit_kib(text: &str) -> Result<u32, &'static str> {
    whole_number(text)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| LIMIT_KIB.contains(n))
        .ok_or(LIMIT_ERROR)
}

/// A number of connections ([`CONNECTIONS`]).
pub fn parse_connections(text: &str) -> Result<u32, &'static str> {
    whole_number(text)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| CONNECTIONS.contains(n))
        .ok_or(CONNECTIONS_ERROR)
}

/// A limit as the screen shows it: `2,048 KiB/s (2 MiB/s)`, or `No limit`.
pub fn limit_text(kib: Option<u32>) -> String {
    match kib {
        None => "No limit".into(),
        Some(k) if k < 1024 => mib(k),
        Some(k) => format!("{} KiB/s ({})", format::count(u64::from(k)), mib(k)),
    }
}

/// `2 MiB/s`, `1.5 MiB/s`, or `512 KiB/s` below one MiB/s.
fn mib(kib: u32) -> String {
    if kib < 1024 {
        return format!("{} KiB/s", format::count(u64::from(kib)));
    }
    let m = f64::from(kib) / 1024.0;
    if (m - m.round()).abs() < 0.05 {
        format!("{} MiB/s", format::count(m.round() as u64))
    } else {
        format!("{m:.1} MiB/s")
    }
}

/// The line under the limit field: the draft converted (`2,048 KiB/s = 2 MiB/s`), or
/// the conversion itself while the draft is not a valid limit of a MiB/s or more.
pub fn limit_preview(text: &str) -> String {
    match parse_limit_kib(text) {
        Ok(k) if k >= 1024 => format!("{} KiB/s = {}", format::count(u64::from(k)), mib(k)),
        _ => "1,024 KiB/s = 1 MiB/s".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits() {
        assert_eq!(parse_limit_kib("2048"), Ok(2048));
        assert_eq!(parse_limit_kib(" 2,048 "), Ok(2048));
        assert_eq!(parse_limit_kib("1 048 576"), Ok(1 << 20));
        assert_eq!(parse_limit_kib("16"), Ok(16));
        for bad in [
            "",
            "0",
            "15",
            "1048577",
            "-5",
            "2k",
            "2.5e3",
            "abc",
            ",16",
            "99999999999999",
        ] {
            assert_eq!(parse_limit_kib(bad), Err(LIMIT_ERROR), "{bad:?}");
        }
    }

    #[test]
    fn connections() {
        assert_eq!(parse_connections("1"), Ok(1));
        assert_eq!(parse_connections(" 16"), Ok(16));
        for bad in ["", "0", "17", "two", "-1", "1.5x"] {
            assert_eq!(parse_connections(bad), Err(CONNECTIONS_ERROR), "{bad:?}");
        }
    }

    #[test]
    fn words() {
        assert_eq!(limit_text(None), "No limit");
        assert_eq!(limit_text(Some(2048)), "2,048 KiB/s (2 MiB/s)");
        assert_eq!(limit_text(Some(1536)), "1,536 KiB/s (1.5 MiB/s)");
        assert_eq!(limit_text(Some(512)), "512 KiB/s");
        assert_eq!(limit_preview("2048"), "2,048 KiB/s = 2 MiB/s");
        assert_eq!(limit_preview("0"), "1,024 KiB/s = 1 MiB/s");
        assert_eq!(limit_preview("16"), "1,024 KiB/s = 1 MiB/s");
    }
}
