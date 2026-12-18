//! Exclude patterns for ingest (`tenfold ingest --exclude`).
//!
//! A pattern matches the `/`-separated path relative to the scanned root, from its
//! start, ASCII case-insensitively. `*` matches any run of characters within one path
//! component, `?` one character, and a component that is exactly `**` any number of
//! components (including none). A pattern that matches a folder excludes everything
//! under it, so `Saved` leaves out `Saved/Config/Game.ini`, and `**/Logs` every `Logs`
//! folder. `\` is read as `/`; one leading and trailing `/` are ignored.

use anyhow::{bail, Result};

/// A set of exclude patterns. Empty excludes nothing.
#[derive(Clone, Debug, Default)]
pub struct Exclude {
    patterns: Vec<Vec<String>>,
}

impl Exclude {
    /// Parse patterns. Errors on an empty pattern, an empty, `.` or `..` component, or
    /// `**` mixed with other characters in one component.
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Result<Self> {
        let mut out = Vec::with_capacity(patterns.len());
        for p in patterns {
            out.push(parse(p.as_ref())?);
        }
        Ok(Self { patterns: out })
    }

    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Whether `rel` (a `/`-separated relative path) or a folder above it matches.
    pub fn is_excluded(&self, rel: &str) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
        self.patterns
            .iter()
            .any(|pat| (1..=parts.len()).any(|k| match_parts(pat, &parts[..k])))
    }
}

fn parse(raw: &str) -> Result<Vec<String>> {
    let norm = raw.replace('\\', "/");
    let trimmed = norm.strip_prefix('/').unwrap_or(&norm);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    if trimmed.is_empty() {
        bail!("empty exclude pattern {raw:?}");
    }
    let mut parts = Vec::new();
    for c in trimmed.split('/') {
        if c.is_empty() || c == "." || c == ".." {
            bail!("bad exclude pattern {raw:?}: empty, '.' or '..' path component");
        }
        if c.contains("**") && c != "**" {
            bail!("bad exclude pattern {raw:?}: '**' must be a whole path component");
        }
        parts.push(c.to_string());
    }
    Ok(parts)
}

/// Whether pattern components `pat` match path components `path` exactly.
fn match_parts(pat: &[String], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=path.len()).any(|k| match_parts(rest, &path[k..]))
        }
        Some((first, rest)) => match path.split_first() {
            Some((p, path_rest)) => match_component(first, p) && match_parts(rest, path_rest),
            None => false,
        },
    }
}

/// Glob match of one component: `*` any run, `?` one character, ASCII case-insensitive.
fn match_component(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = s.chars().collect();
    let (mut i, mut j) = (0, 0);
    // Position after the last `*` and the text position it is retried from.
    let mut star: Option<(usize, usize)> = None;
    while j < s.len() {
        if i < p.len() && (p[i] == '?' || p[i].eq_ignore_ascii_case(&s[j])) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = Some((i + 1, j));
            i += 1;
        } else if let Some((pi, sj)) = star {
            i = pi;
            j = sj + 1;
            star = Some((pi, sj + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ex(p: &[&str]) -> Exclude {
        Exclude::new(p).unwrap()
    }

    #[test]
    fn folder_name_excludes_everything_under_it() {
        let e = ex(&["Saved"]);
        assert!(e.is_excluded("Saved"));
        assert!(e.is_excluded("Saved/Config/Game.ini"));
        assert!(e.is_excluded("saved/x"));
        assert!(!e.is_excluded("Game/Saved/x"));
        assert!(!e.is_excluded("SavedGames/x"));
        assert!(!e.is_excluded("Save"));
    }

    #[test]
    fn wildcards() {
        let e = ex(&["*.log", "Game/Content/Movies/*.bk?"]);
        assert!(e.is_excluded("crash.LOG"));
        assert!(!e.is_excluded("logs/crash.log"));
        assert!(e.is_excluded("game/content/movies/intro.bk2"));
        assert!(!e.is_excluded("Game/Content/Movies/intro.bk22"));
        assert!(!e.is_excluded("Game/Content/Movies/sub/intro.bk2"));

        let e = ex(&["**/*.pdb"]);
        assert!(e.is_excluded("a.pdb"));
        assert!(e.is_excluded("bin/x/y/a.pdb"));
        assert!(!e.is_excluded("bin/a.pdb.txt"));

        let e = ex(&["Engine/**/Logs"]);
        assert!(e.is_excluded("Engine/Logs/a.txt"));
        assert!(e.is_excluded("engine/x/y/logs/a.txt"));
        assert!(!e.is_excluded("Game/Logs/a.txt"));

        let e = ex(&["a*b*c"]);
        assert!(e.is_excluded("abc"));
        assert!(e.is_excluded("aXXbYYc"));
        assert!(e.is_excluded("abcbc"));
        assert!(!e.is_excluded("abcx"));
        assert!(!e.is_excluded("ab"));
    }

    #[test]
    fn slashes_are_normalised() {
        let e = ex(&["\\Saved\\Config\\"]);
        assert!(e.is_excluded("Saved/Config/x.ini"));
        assert!(!e.is_excluded("Saved/Logs/x.log"));
    }

    #[test]
    fn malformed_patterns_are_errors() {
        for bad in ["", "/", "a//b", "../x", "a/./b", "a**", "**b/c", "x/**y"] {
            assert!(Exclude::new(&[bad]).is_err(), "{bad:?}");
        }
        assert!(Exclude::new::<&str>(&[]).unwrap().is_empty());
    }
}
