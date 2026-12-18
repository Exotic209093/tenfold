//! Steam libraries and installed games, read the way Steam records them.
//!
//! - Steam's own folder: the registry, `HKCU\Software\Valve\Steam` value `SteamPath`
//!   (written by the client for the current user), else `InstallPath` under
//!   `HKLM\SOFTWARE\WOW6432Node\Valve\Steam` or `HKLM\SOFTWARE\Valve\Steam` (written by
//!   the installer).
//! - Libraries: `<steam>/steamapps/libraryfolders.vdf`, a Valve KeyValues text file. The
//!   current layout is `"libraryfolders" { "0" { "path" "C:\\..." "apps" {..} } "1" {..} }`;
//!   older clients wrote `"LibraryFolders" { "1" "D:\\SteamLibrary" }` with the Steam
//!   folder itself implied. Both are read, and the Steam folder is always a library.
//! - Games: `<library>/steamapps/appmanifest_<appid>.acf`, KeyValues with an `AppState`
//!   object holding `appid`, `name` and `installdir`. A game's folder is
//!   `<library>/steamapps/common/<installdir>`.
//!
//! Nothing here guesses a path: a library is listed only if its `steamapps` folder
//! exists, a game only from its manifest. The same layout and keys are what other tools
//! that find Steam games read (for example the `steamlocate` crate).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// Largest KeyValues file read (real ones are a few KB).
const MAX_FILE: u64 = 4 << 20;
/// Deepest nesting accepted (real files nest 3 or 4 levels).
const MAX_DEPTH: usize = 32;

/// A KeyValues value: a string or an object (keys may repeat; lookups are
/// case-insensitive like Steam's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Obj(Vec<(String, Value)>),
}

impl Value {
    /// The first value under `key` (any case), if this is an object.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(items) => items
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v),
            Value::Str(_) => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            Value::Obj(_) => None,
        }
    }
}

/// Parse KeyValues text: `"key" "value"` and `"key" { ... }` pairs, quoted (with `\\`,
/// `\"`, `\n`, `\t` escapes) or bare tokens, `//` comments, and `[$CONDITION]` tags
/// (ignored). Returns the top-level pairs. Never panics; errors on malformed input.
pub fn parse(text: &str) -> Result<Vec<(String, Value)>> {
    let mut p = Parser {
        chars: text.char_indices().peekable(),
    };
    let items = p.object(0, false)?;
    Ok(items)
}

struct Parser<'a> {
    chars: std::iter::Peekable<std::str::CharIndices<'a>>,
}

enum Token {
    Str(String),
    Open,
    Close,
}

impl Parser<'_> {
    fn object(&mut self, depth: usize, nested: bool) -> Result<Vec<(String, Value)>> {
        if depth > MAX_DEPTH {
            bail!("nested too deeply");
        }
        let mut items = Vec::new();
        loop {
            let key = match self.token()? {
                None if nested => bail!("missing closing brace"),
                None => return Ok(items),
                Some(Token::Close) if nested => return Ok(items),
                Some(Token::Close) => bail!("unexpected closing brace"),
                Some(Token::Open) => bail!("expected a key, found an opening brace"),
                Some(Token::Str(k)) => k,
            };
            let value = match self.token()? {
                Some(Token::Str(v)) => Value::Str(v),
                Some(Token::Open) => Value::Obj(self.object(depth + 1, true)?),
                Some(Token::Close) | None => bail!("key {key:?} has no value"),
            };
            items.push((key, value));
        }
    }

    /// The next token, skipping space, comments and `[...]` conditions.
    fn token(&mut self) -> Result<Option<Token>> {
        loop {
            let Some(&(_, c)) = self.chars.peek() else {
                return Ok(None);
            };
            match c {
                c if c.is_whitespace() || c == '\u{feff}' => {
                    self.chars.next();
                }
                '/' => {
                    self.chars.next();
                    if !matches!(self.chars.peek(), Some((_, '/'))) {
                        // A lone slash starts a bare token.
                        return Ok(Some(Token::Str(self.bare(String::from("/")))));
                    }
                    for (_, c) in self.chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '[' => {
                    let mut closed = false;
                    for (_, c) in self.chars.by_ref() {
                        if c == ']' {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        bail!("unclosed [condition]");
                    }
                }
                '{' => {
                    self.chars.next();
                    return Ok(Some(Token::Open));
                }
                '}' => {
                    self.chars.next();
                    return Ok(Some(Token::Close));
                }
                '"' => {
                    self.chars.next();
                    return Ok(Some(Token::Str(self.quoted()?)));
                }
                _ => return Ok(Some(Token::Str(self.bare(String::new())))),
            }
        }
    }

    fn quoted(&mut self) -> Result<String> {
        let mut s = String::new();
        while let Some((_, c)) = self.chars.next() {
            match c {
                '"' => return Ok(s),
                '\\' => match self.chars.next() {
                    Some((_, 'n')) => s.push('\n'),
                    Some((_, 't')) => s.push('\t'),
                    Some((_, c)) => s.push(c),
                    None => break,
                },
                c => s.push(c),
            }
        }
        bail!("unclosed quoted string")
    }

    fn bare(&mut self, mut s: String) -> String {
        while let Some(&(_, c)) = self.chars.peek() {
            if c.is_whitespace() || matches!(c, '"' | '{' | '}') {
                break;
            }
            s.push(c);
            self.chars.next();
        }
        s
    }
}

/// The value of the top-level key `name` (any case) in `text`.
fn root(text: &str, name: &str) -> Result<Value> {
    let items = parse(text)?;
    items
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .with_context(|| format!("no {name:?} section"))
}

/// The library folders listed in `libraryfolders.vdf` text, in file order.
pub fn library_paths(text: &str) -> Result<Vec<PathBuf>> {
    let Value::Obj(items) = root(text, "libraryfolders")? else {
        bail!("libraryfolders is not a section");
    };
    Ok(items
        .iter()
        .filter(|(k, _)| k.parse::<u32>().is_ok())
        .filter_map(|(_, v)| match v {
            // Old layout: "1" "D:\\SteamLibrary".
            Value::Str(p) => Some(p.as_str()),
            Value::Obj(_) => v.get("path").and_then(Value::str),
        })
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .collect())
}

/// A game Steam has installed (or is installing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub appid: u32,
    pub name: String,
    pub installdir: String,
}

/// The game in `appmanifest_<appid>.acf` text. `installdir` must be one plain folder
/// name (a manifest naming a path elsewhere is rejected).
pub fn app_manifest(text: &str) -> Result<App> {
    let state = root(text, "AppState")?;
    let field = |k: &str| {
        state
            .get(k)
            .and_then(Value::str)
            .with_context(|| format!("no {k:?}"))
    };
    let appid = field("appid")?.trim().parse().context("bad appid")?;
    let installdir = field("installdir")?.trim().to_string();
    let plain = !installdir.is_empty()
        && installdir != "."
        && installdir != ".."
        && !installdir.contains(['/', '\\', ':']);
    if !plain {
        bail!("installdir {installdir:?} is not a folder name");
    }
    let name = state
        .get("name")
        .and_then(Value::str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(|| installdir.clone(), str::to_string);
    Ok(App {
        appid,
        name,
        installdir,
    })
}

/// A Steam library and the games installed in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Library {
    pub path: PathBuf,
    pub apps: Vec<App>,
}

impl Library {
    /// The folder Steam installs `app` into.
    pub fn game_dir(&self, app: &App) -> PathBuf {
        self.path
            .join("steamapps")
            .join("common")
            .join(&app.installdir)
    }
}

/// The libraries of the Steam installation at `steam` (its own folder first), each
/// with the games its manifests list, sorted by name. Libraries whose `steamapps`
/// folder does not exist (an unplugged drive) are left out; unreadable or malformed
/// manifests are skipped.
pub fn libraries(steam: &Path) -> Result<Vec<Library>> {
    let vdf = steam.join("steamapps").join("libraryfolders.vdf");
    let mut paths = vec![steam.to_path_buf()];
    match read_small(&vdf) {
        Ok(text) => paths.extend(library_paths(&text).with_context(|| vdf.display().to_string())?),
        Err(_) if !vdf.exists() => {}
        Err(e) => return Err(e),
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for path in paths {
        let key = normalise(&path);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let steamapps = path.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };
        let mut apps: Vec<App> = entries
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                n.starts_with("appmanifest_") && n.ends_with(".acf")
            })
            .filter_map(|e| app_manifest(&read_small(&e.path()).ok()?).ok())
            .collect();
        apps.sort_by_key(|a| (a.name.to_lowercase(), a.appid));
        apps.dedup_by_key(|a| a.appid);
        out.push(Library { path, apps });
    }
    Ok(out)
}

/// Compare library paths the way Windows does: any case, either slash, no trailing one.
fn normalise(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

fn read_small(path: &Path) -> Result<String> {
    let len = fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if len > MAX_FILE {
        bail!("{} is too large ({len} bytes)", path.display());
    }
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// How well a store fits a game folder: the share of the store's top-level names
/// (first path components) that `entries` (the names in the game's folder) has, any
/// case. 0 for an empty store.
pub fn match_score(store_tops: &[String], entries: &[String]) -> f64 {
    if store_tops.is_empty() {
        return 0.0;
    }
    let hits = store_tops
        .iter()
        .filter(|t| entries.iter().any(|e| e.eq_ignore_ascii_case(t)))
        .count();
    hits as f64 / store_tops.len() as f64
}

/// The distinct first path components of a store's files.
pub fn top_names<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut tops: Vec<String> = Vec::new();
    for p in paths {
        let top = p.split('/').next().unwrap_or(p);
        if !tops.iter().any(|t| t.eq_ignore_ascii_case(top)) {
            tops.push(top.to_string());
        }
    }
    tops
}

/// The installed game whose folder best matches a store with these top-level names:
/// (library index, app index), if at least half of the names are there.
pub fn best_match(libs: &[Library], store_tops: &[String]) -> Option<(usize, usize)> {
    let mut best: Option<((usize, usize), f64)> = None;
    for (li, lib) in libs.iter().enumerate() {
        for (ai, app) in lib.apps.iter().enumerate() {
            let Ok(rd) = fs::read_dir(lib.game_dir(app)) else {
                continue;
            };
            let names: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            let score = match_score(store_tops, &names);
            if score >= 0.5 && best.is_none_or(|(_, b)| score > b) {
                best = Some(((li, ai), score));
            }
        }
    }
    best.map(|(i, _)| i)
}

/// Steam's folder from the registry (see the module docs), if Steam is installed and
/// the folder exists.
#[cfg(windows)]
pub fn steam_root() -> Option<PathBuf> {
    use crate::win::Hive;
    [
        (Hive::CurrentUser, "Software\\Valve\\Steam", "SteamPath"),
        (
            Hive::LocalMachine,
            "SOFTWARE\\WOW6432Node\\Valve\\Steam",
            "InstallPath",
        ),
        (Hive::LocalMachine, "SOFTWARE\\Valve\\Steam", "InstallPath"),
    ]
    .into_iter()
    .filter_map(|(hive, key, value)| crate::win::registry_string(hive, key, value))
    // SteamPath is written with forward slashes.
    .map(|s| PathBuf::from(s.replace('/', "\\")))
    .find(|p| p.join("steamapps").is_dir())
}

/// Steam's folder: only looked up on Windows (the app is Windows-only).
#[cfg(not(windows))]
pub fn steam_root() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIBRARYFOLDERS: &str = r#""libraryfolders"
{
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
		"label"		""
		"contentid"		"1234567890123456789"
		"totalsize"		"0"
		"update_clean_bytes_tally"		"0"
		"time_last_update_verified"		"0"
		"apps"
		{
			"228980"		"254123456"
			"4000"		"4152333499"
		}
	}
	"1"
	{
		"path"		"D:\\SteamLibrary"
		"label"		"Games \"fast\""
		"apps"
		{
		}
	}
}
"#;

    const OLD_LIBRARYFOLDERS: &str = r#""LibraryFolders"
{
	"TimeNextStatsReport"		"1600000000"
	"ContentStatsID"		"-1234"
	"1"		"E:\\Games\\Steam"
}
"#;

    const APPMANIFEST: &str = r#""AppState"
{
	"appid"		"4000"
	"Universe"		"1"
	"name"		"Garry's Mod"
	"StateFlags"		"4"
	"installdir"		"GarrysMod"
	"SizeOnDisk"		"4152333499"
	"InstalledDepots"
	{
		"4001"
		{
			"manifest"		"8033896166589191357"
			"size"		"3875126726"
		}
	}
	"UserConfig"
	{
		"language"		"english"
	}
}
"#;

    #[test]
    fn current_libraryfolders() {
        assert_eq!(
            library_paths(LIBRARYFOLDERS).unwrap(),
            [
                PathBuf::from("C:\\Program Files (x86)\\Steam"),
                PathBuf::from("D:\\SteamLibrary")
            ]
        );
        let items = parse(LIBRARYFOLDERS).unwrap();
        let lib1 = items[0].1.get("1").unwrap();
        assert_eq!(
            lib1.get("LABEL").and_then(Value::str),
            Some("Games \"fast\"")
        );
    }

    #[test]
    fn old_libraryfolders() {
        assert_eq!(
            library_paths(OLD_LIBRARYFOLDERS).unwrap(),
            [PathBuf::from("E:\\Games\\Steam")]
        );
    }

    #[test]
    fn appmanifest() {
        assert_eq!(
            app_manifest(APPMANIFEST).unwrap(),
            App {
                appid: 4000,
                name: "Garry's Mod".into(),
                installdir: "GarrysMod".into()
            }
        );
        // No name: the folder name stands in.
        let a = app_manifest(r#""AppState" { "appid" "7" "installdir" "Seven" }"#).unwrap();
        assert_eq!(a.name, "Seven");
    }

    #[test]
    fn hostile_appmanifests() {
        for bad in [
            r#""AppState" { "appid" "7" "installdir" "..\\..\\Windows" }"#,
            r#""AppState" { "appid" "7" "installdir" "C:\\x" }"#,
            r#""AppState" { "appid" "7" "installdir" ".." }"#,
            r#""AppState" { "appid" "7" "installdir" "" }"#,
            r#""AppState" { "appid" "x" "installdir" "A" }"#,
            r#""AppState" { "installdir" "A" }"#,
            r#""Other" { "appid" "7" "installdir" "A" }"#,
        ] {
            assert!(app_manifest(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn syntax() {
        // Comments, conditions, bare tokens, escapes, a byte order mark.
        let text = "\u{feff}// c\n\"a\" { b c [$WIN32] \"d\\\\e\" \"x\\ty\" // tail\n }";
        let items = parse(text).unwrap();
        let a = &items[0].1;
        assert_eq!(a.get("b").and_then(Value::str), Some("c"));
        assert_eq!(a.get("d\\e").and_then(Value::str), Some("x\ty"));
        for bad in [
            "\"a\" {",
            "\"a\"",
            "}",
            "{",
            "\"a\" \"b",
            "\"a\" [x",
            "\"a\" { \"b\" }",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let deep = "\"a\" {".repeat(100) + &"}".repeat(100);
        assert!(parse(&deep).is_err());
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn libraries_from_fixture_folders() {
        let t = tempfile::tempdir().unwrap();
        let steam = t.path().join("Steam");
        let other = t.path().join("Lib2");
        let gone = t.path().join("Unplugged");
        for d in [&steam, &other] {
            fs::create_dir_all(d.join("steamapps").join("common")).unwrap();
        }
        let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\");
        // The Steam folder listed again with other case and a trailing slash.
        let vdf = format!(
            "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}/\" }} \"1\" {{ \"path\" \"{}\" }} \"2\" {{ \"path\" \"{}\" }} }}",
            esc(&steam).to_uppercase(),
            esc(&other),
            esc(&gone)
        );
        fs::write(steam.join("steamapps/libraryfolders.vdf"), vdf).unwrap();
        fs::write(other.join("steamapps/appmanifest_4000.acf"), APPMANIFEST).unwrap();
        fs::write(
            other.join("steamapps/appmanifest_9.acf"),
            "\"AppState\" { \"appid\" \"9\" \"name\" \"Another\" \"installdir\" \"Another Game\" }",
        )
        .unwrap();
        fs::write(other.join("steamapps/appmanifest_1.acf"), "garbage {").unwrap();
        let libs = libraries(&steam).unwrap();
        let paths: Vec<&Path> = libs.iter().map(|l| l.path.as_path()).collect();
        // The Steam folder listed again in another case with a trailing slash is not
        // listed twice.
        assert_eq!(paths, [steam.as_path(), other.as_path()]);
        let names: Vec<&str> = libs[1].apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Another", "Garry's Mod"]);
        let gmod = &libs[1].apps[1];
        assert_eq!(
            libs[1].game_dir(gmod),
            other.join("steamapps/common/GarrysMod")
        );

        // Matching a store to the installed game by its top-level names.
        let gdir = libs[1].game_dir(gmod);
        fs::create_dir_all(gdir.join("garrysmod")).unwrap();
        fs::write(gdir.join("hl2.exe"), b"x").unwrap();
        let tops = top_names(["garrysmod/a.vpk", "GarrysMod/b.vpk", "hl2.exe", "bin/x.dll"]);
        assert_eq!(tops, ["garrysmod", "hl2.exe", "bin"]);
        assert_eq!(best_match(&libs, &tops), Some((1, 1)));
        assert_eq!(best_match(&libs, &top_names(["nothing/here"])), None);

        // No libraryfolders.vdf: the Steam folder alone.
        fs::remove_file(steam.join("steamapps/libraryfolders.vdf")).unwrap();
        assert_eq!(libraries(&steam).unwrap().len(), 1);
        // A malformed one is an error, not a guess.
        fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            "\"libraryfolders\" {",
        )
        .unwrap();
        assert!(libraries(&steam).is_err());
    }

    #[test]
    fn scores() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(match_score(&s(&[]), &s(&["a"])), 0.0);
        assert_eq!(match_score(&s(&["A", "b"]), &s(&["a", "c"])), 0.5);
    }
}
