//! Exclusion suggestions: folders and files a game writes while it runs (saves, logs,
//! caches, crash dumps) that a copy for someone else should leave out.
//!
//! Suggestions are offered, never applied: the owner adds each with one click. Each one
//! is a pattern for [`tenfold_store::Exclude`] naming the exact folder found (for
//! example `MyGame/Saved`, not `**/Saved`), so it cannot catch a folder of the same name
//! elsewhere.

use std::collections::BTreeMap;

use tenfold_store::Exclude;

/// One suggested pattern and what it would leave out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub pattern: String,
    /// Why, in plain words.
    pub reason: &'static str,
    pub files: u64,
    pub bytes: u64,
}

/// Folder names (any case) and why they are suggested.
const FOLDERS: &[(&str, &str)] = &[
    (
        "Saved",
        "Unreal Engine saves, settings, logs and crash reports",
    ),
    ("SaveGames", "Saved games"),
    ("Logs", "Activity logs"),
    ("Log", "Activity logs"),
    ("Crashes", "Crash information"),
    ("CrashDumps", "Crash information"),
    ("CrashReports", "Crash information"),
    ("DerivedDataCache", "Temporary files the game recreates"),
    ("ShaderCache", "Temporary files the game recreates"),
    ("Cache", "Temporary files the game usually recreates"),
    ("webcache", "Temporary files the game recreates"),
];

/// File extensions (any case) and why they are suggested; matched in any folder.
const EXTENSIONS: &[(&str, &str)] = &[
    ("log", "Activity logs"),
    ("dmp", "Crash information"),
    ("mdmp", "Crash information"),
];

/// Suggestions for a folder holding `files` (relative paths with `/`, and sizes),
/// largest first. A folder inside another suggested folder is not suggested again,
/// and patterns already in `current` are left out.
pub fn suggest(files: &[(String, u64)], current: &[String]) -> Vec<Suggestion> {
    // Suggested folder path (as found) -> (reason, files, bytes).
    let mut folders: BTreeMap<String, (&'static str, u64, u64)> = BTreeMap::new();
    let mut exts: BTreeMap<&'static str, (&'static str, u64, u64)> = BTreeMap::new();
    for (path, size) in files {
        let parts: Vec<&str> = path.split('/').collect();
        // The first (outermost) folder on the path that matches.
        let hit = parts[..parts.len().saturating_sub(1)]
            .iter()
            .enumerate()
            .find_map(|(i, name)| folder_reason(name).map(|r| (i, r)));
        if let Some((i, reason)) = hit {
            let e = folders
                .entry(parts[..=i].join("/"))
                .or_insert((reason, 0, 0));
            e.1 += 1;
            e.2 = e.2.saturating_add(*size);
            continue;
        }
        let name = parts.last().copied().unwrap_or("");
        if let Some((ext, reason)) = name
            .rsplit_once('.')
            .and_then(|(_, ext)| EXTENSIONS.iter().find(|(e, _)| e.eq_ignore_ascii_case(ext)))
        {
            let e = exts.entry(ext).or_insert((reason, 0, 0));
            e.1 += 1;
            e.2 = e.2.saturating_add(*size);
        }
    }
    let mut out: Vec<Suggestion> = folders
        .into_iter()
        .map(|(pattern, (reason, files, bytes))| Suggestion {
            pattern,
            reason,
            files,
            bytes,
        })
        .chain(
            exts.into_iter()
                .map(|(ext, (reason, files, bytes))| Suggestion {
                    pattern: format!("**/*.{ext}"),
                    reason,
                    files,
                    bytes,
                }),
        )
        .filter(|s| {
            !current
                .iter()
                .any(|c| c.trim().eq_ignore_ascii_case(&s.pattern))
        })
        .collect();
    out.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.pattern.cmp(&b.pattern))
    });
    out
}

fn folder_reason(name: &str) -> Option<&'static str> {
    FOLDERS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, r)| *r)
}

/// The patterns in a free-form text: one per line, blank lines and lines starting with
/// `#` ignored.
pub fn patterns(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// What `patterns` would leave out of `files`: (files, bytes). Err for a bad pattern.
pub fn excluded(files: &[(String, u64)], patterns: &[String]) -> anyhow::Result<(u64, u64)> {
    let ex = Exclude::new(patterns)?;
    Ok(files
        .iter()
        .filter(|(p, _)| ex.is_excluded(p))
        .fold((0, 0), |(n, b), (_, s)| (n + 1, b + s)))
}

/// What `patterns` keep of `files` (the files the copy will hold). Err for a bad
/// pattern.
pub fn kept(files: &[(String, u64)], patterns: &[String]) -> anyhow::Result<Vec<(String, u64)>> {
    let ex = Exclude::new(patterns)?;
    Ok(files
        .iter()
        .filter(|(p, _)| !ex.is_excluded(p))
        .cloned()
        .collect())
}

/// Add `pattern` as a new line of `text` (keeping what is there).
pub fn add_pattern(text: &mut String, pattern: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(pattern);
    text.push('\n');
}

/// Remove every line of `text` that is `pattern` (an undo of [`add_pattern`]; other
/// lines, comments and blank lines stay as they are).
pub fn remove_pattern(text: &mut String, pattern: &str) {
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| l.trim() != pattern.trim())
        .collect();
    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    *text = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: &str, s: u64) -> (String, u64) {
        (p.to_string(), s)
    }

    #[test]
    fn unreal_game_folder() {
        let files = vec![
            f("MyGame/Content/Paks/MyGame-WindowsNoEditor.pak", 1000),
            f("MyGame/Binaries/Win64/MyGame.exe", 100),
            f("MyGame/Saved/Config/WindowsNoEditor/Game.ini", 2),
            f("MyGame/Saved/Logs/MyGame.log", 30),
            f("MyGame/Saved/SaveGames/slot1.sav", 50),
            f("Engine/Binaries/ThirdParty/x.dll", 10),
            f("Engine/Logs/old.log", 5),
            f("crash.dmp", 7),
            f("README.TXT", 1),
        ];
        let s = suggest(&files, &[]);
        let pats: Vec<&str> = s.iter().map(|s| s.pattern.as_str()).collect();
        // Saved covers its own Logs and SaveGames; sorted by size.
        assert_eq!(pats, ["MyGame/Saved", "**/*.dmp", "Engine/Logs"]);
        assert_eq!((s[0].files, s[0].bytes), (3, 82));
        assert!(s[0].reason.contains("Unreal"));
        // Each suggestion excludes exactly what it counted.
        for sug in &s {
            assert_eq!(
                excluded(&files, std::slice::from_ref(&sug.pattern)).unwrap(),
                (sug.files, sug.bytes),
                "{}",
                sug.pattern
            );
        }
    }

    #[test]
    fn case_and_existing_patterns() {
        let files = vec![
            f("game/LOGS/a.txt", 1),
            f("game/data/x.LOG", 2),
            f("logs", 3),
        ];
        let s = suggest(&files, &[]);
        let pats: Vec<&str> = s.iter().map(|s| s.pattern.as_str()).collect();
        // A file named like a folder is not a folder.
        assert_eq!(pats, ["**/*.log", "game/LOGS"]);
        let s = suggest(&files, &["  GAME/logs ".to_string()]);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].pattern, "**/*.log");
    }

    #[test]
    fn nothing_to_suggest() {
        assert!(suggest(&[f("a/b.bin", 1)], &[]).is_empty());
        assert!(suggest(&[], &[]).is_empty());
    }

    #[test]
    fn pattern_text() {
        assert_eq!(
            patterns("  a/b \n\n# note\n**/*.log\n"),
            ["a/b", "**/*.log"]
        );
        let mut t = String::from("a");
        add_pattern(&mut t, "b");
        add_pattern(&mut t, "c");
        assert_eq!(t, "a\nb\nc\n");
        let mut t = String::new();
        add_pattern(&mut t, "x");
        assert_eq!(t, "x\n");
        let mut t = String::from("a\n# keep\nb\n  b \nc");
        remove_pattern(&mut t, "b");
        assert_eq!(t, "a\n# keep\nc\n");
        remove_pattern(&mut t, "a");
        remove_pattern(&mut t, "c");
        assert_eq!(patterns(&t), Vec::<String>::new());
        let mut t = String::from("x\n");
        remove_pattern(&mut t, "x");
        assert_eq!(t, "");
    }

    #[test]
    fn excluded_counts_and_errors() {
        let files = vec![f("a/x.log", 10), f("b/y.bin", 20)];
        assert_eq!(excluded(&files, &["**/*.log".into()]).unwrap(), (1, 10));
        assert_eq!(excluded(&files, &[]).unwrap(), (0, 0));
        assert!(excluded(&files, &["a/../b".into()]).is_err());
        assert!(excluded(&files, &["a**/b".into()]).is_err());
    }

    #[test]
    fn kept_is_what_excluded_leaves() {
        let files = vec![f("a/x.log", 10), f("b/y.bin", 20), f("c/z.bin", 5)];
        assert_eq!(
            kept(&files, &["**/*.log".into()]).unwrap(),
            vec![f("b/y.bin", 20), f("c/z.bin", 5)]
        );
        assert_eq!(kept(&files, &[]).unwrap(), files);
        assert!(kept(&files, &["a/../b".into()]).is_err());
    }
}
