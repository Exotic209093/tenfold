//! The app's small settings file: what to resume and what to suggest next time, and
//! the choices on the Settings screen ([`Preferences`]).
//!
//! Kept at `%APPDATA%\tenfold\app.json` (elsewhere `$XDG_CONFIG_HOME/tenfold/app.json`
//! or `~/.config/tenfold/app.json`). A save writes a temporary file and renames it over
//! the old one, so a crash never leaves half a file.
//!
//! The file is read as untrusted and stays readable across versions:
//!
//! - A missing file means defaults.
//! - Each value is read on its own. A value of the wrong type or out of its range is
//!   replaced by its default and named in [`LoadProblem::Reset`]; the rest are kept.
//!   So a file written by an older app (fewer keys) loads with defaults for the new
//!   keys.
//! - Keys this version does not know (written by a newer app) are kept in
//!   [`Unknown`] and written back on save, at the top level and inside
//!   `"preferences"`.
//! - A file that is not a JSON object at all, or is larger than [`MAX_FILE_BYTES`], is
//!   renamed to `app.json.bad-<seconds since 1970>` (kept, never overwritten) and
//!   defaults are used: [`LoadProblem::Corrupt`] says where it went, so the window can
//!   tell the user.

use std::fmt;
use std::fs;
use std::io::{ErrorKind, Read};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

pub use crate::library::{DownloadRecord, InstallRecord, PreparedRecord};
use crate::presets::Preset;

/// Largest settings file read (anything larger is treated as corrupt).
pub const MAX_FILE_BYTES: u64 = 4 << 20;
/// Most records of each kind kept (the newest; older ones are dropped on load and
/// when a new one is added).
pub const MAX_RECORDS: usize = 100;

/// A download that has not finished: resumed when the app opens again. The link is a
/// secret (it grants access to the owner's copy): `Debug` shows it redacted.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDownload {
    /// The manifest URL.
    pub url: String,
    pub dir: PathBuf,
    /// Paused by the user: shown ready to resume, not resumed on its own.
    #[serde(default)]
    pub paused: bool,
}

impl fmt::Debug for PendingDownload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingDownload")
            .field("url", &tenfold_share::redact_url(&self.url))
            .field("dir", &self.dir)
            .field("paused", &self.paused)
            .finish()
    }
}

/// Keys this version does not know, kept as they were so a newer version's settings
/// survive a load and save by this one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Unknown(pub Map<String, Value>);

// JSON values hold no NaN (serde_json refuses them), so equality is reflexive.
impl Eq for Unknown {}

impl Unknown {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Settings {
    pub download: Option<PendingDownload>,
    /// The last store downloaded (offered on the Install screen).
    pub downloaded_store: Option<PathBuf>,
    /// The last store packed (offered on the Share screen).
    pub packed_store: Option<PathBuf>,
    /// The compression chosen last, which is also the default for the next copy.
    pub preset: Preset,
    /// The Settings screen's choices.
    #[serde(rename = "preferences")]
    pub prefs: Preferences,
    /// Copies prepared on this PC, oldest first (see [`crate::library`]).
    pub prepared: Vec<PreparedRecord>,
    /// Downloads started on this PC, oldest first.
    pub downloads: Vec<DownloadRecord>,
    /// Installs started or finished on this PC, oldest first.
    pub installs: Vec<InstallRecord>,
    /// Keys from a newer version.
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// What went wrong reading the settings file (the app then runs on what it could read,
/// or on defaults).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadProblem {
    /// The file was not a settings file at all (not JSON, not an object, too large). It
    /// was moved to `kept` and defaults are used.
    Corrupt { kept: PathBuf, reason: String },
    /// The file exists but could not be read, or (corrupt) could not be moved aside.
    /// Defaults are used; [`Loaded::may_save`] is false so it is not overwritten.
    Unreadable { reason: String },
    /// These values were invalid and were reset to their defaults; everything else
    /// was read. Saving writes the defaults back.
    Reset { fields: Vec<String> },
}

impl fmt::Display for LoadProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadProblem::Corrupt { kept, reason } => write!(
                f,
                "the settings file could not be read ({reason}); it was kept as {} and \
                 default settings are used",
                kept.display()
            ),
            LoadProblem::Unreadable { reason } => write!(
                f,
                "the settings file could not be read ({reason}); default settings are used \
                 and changes will not be saved"
            ),
            LoadProblem::Reset { fields } => write!(
                f,
                "some settings were not valid and were reset to their defaults: {}",
                fields.join(", ")
            ),
        }
    }
}

/// Settings as loaded, with what went wrong, if anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Loaded {
    pub settings: Settings,
    pub problem: Option<LoadProblem>,
}

impl Loaded {
    /// Whether saving over the file is safe: false only when the file could be neither
    /// read nor moved aside (saving would destroy it unseen).
    pub fn may_save(&self) -> bool {
        !matches!(self.problem, Some(LoadProblem::Unreadable { .. }))
    }
}

impl Settings {
    /// Read `path`; defaults if it is missing or not valid (see [`Settings::load_checked`],
    /// which this is, without the report).
    pub fn load(path: &Path) -> Self {
        Self::load_checked(path).settings
    }

    /// Read `path` (see the module docs): never fails, never panics, reports what it
    /// had to do. A corrupt file is renamed aside before defaults are returned.
    pub fn load_checked(path: &Path) -> Loaded {
        let bytes = match read_capped(path) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return Loaded {
                    settings: Settings::default(),
                    problem: None,
                }
            }
            Err(ReadError::TooLarge) => return set_aside(path, "the file is too large".into()),
            Err(ReadError::Io(e)) => {
                return Loaded {
                    settings: Settings::default(),
                    problem: Some(LoadProblem::Unreadable {
                        reason: e.to_string(),
                    }),
                }
            }
        };
        // Accept a UTF-8 byte order mark (Notepad may add one).
        let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        let value: Value = match serde_json::from_slice(text) {
            Ok(v) => v,
            Err(e) => return set_aside(path, format!("not valid JSON: {e}")),
        };
        match Settings::from_value(value) {
            Some((settings, reset)) => Loaded {
                settings,
                problem: (!reset.is_empty()).then_some(LoadProblem::Reset { fields: reset }),
            },
            None => set_aside(path, "not a settings object".into()),
        }
    }

    /// Settings from a parsed file: `None` unless it is an object. Also returns the
    /// names of values that were invalid and replaced by defaults.
    pub fn from_value(value: Value) -> Option<(Settings, Vec<String>)> {
        let Value::Object(mut map) = value else {
            return None;
        };
        let mut reset = Vec::new();
        let d = Settings::default();
        let mut r = Fields {
            map: &mut map,
            reset: &mut reset,
            prefix: "",
        };
        let download = r.take("download", d.download);
        let downloaded_store = r.take_path("downloaded_store", d.downloaded_store);
        let packed_store = r.take_path("packed_store", d.packed_store);
        let preset = r.take("preset", d.preset);
        let prefs = match r.map.remove("preferences") {
            None => Preferences::default(),
            Some(Value::Object(m)) => Preferences::from_map(m, &mut reset),
            Some(_) => {
                reset.push("preferences".into());
                Preferences::default()
            }
        };
        let mut r = Fields {
            map: &mut map,
            reset: &mut reset,
            prefix: "",
        };
        let prepared = r.take_list("prepared", PreparedRecord::is_valid);
        let mut downloads: Vec<DownloadRecord> = r.take_list("downloads", DownloadRecord::is_valid);
        // Records never keep a share link (an earlier format did): not even as an
        // unknown key carried along.
        for d in &mut downloads {
            d.unknown.0.remove("url");
        }
        let installs = r.take_list("installs", InstallRecord::is_valid);
        let download = download.filter(|p: &PendingDownload| {
            let ok = valid_path(&p.dir).is_ok() && !p.url.is_empty();
            if !ok {
                reset.push("download".into());
            }
            ok
        });
        Some((
            Settings {
                download,
                downloaded_store,
                packed_store,
                preset,
                prefs,
                prepared,
                downloads,
                installs,
                unknown: Unknown(map),
            },
            reset,
        ))
    }

    /// Write to `path`, replacing it atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, json).with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }
}

impl<'de> Deserialize<'de> for Settings {
    /// Lenient, as [`Settings::from_value`]: invalid values become defaults.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        Settings::from_value(v)
            .map(|(s, _)| s)
            .ok_or_else(|| serde::de::Error::custom("settings must be a JSON object"))
    }
}

enum ReadError {
    TooLarge,
    Io(std::io::Error),
}

/// The file's bytes, `None` if it does not exist; never more than the cap.
fn read_capped(path: &Path) -> Result<Option<Vec<u8>>, ReadError> {
    let f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Io(e)),
    };
    let mut bytes = Vec::new();
    f.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(ReadError::Io)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ReadError::TooLarge);
    }
    Ok(Some(bytes))
}

/// Move a corrupt file aside and return defaults with the report.
fn set_aside(path: &Path, reason: String) -> Loaded {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = path
        .file_name()
        .map_or_else(|| "app.json".into(), |n| n.to_string_lossy().into_owned());
    // Never replace an earlier kept file: add a counter if the name is taken.
    let mut kept = path.with_file_name(format!("{name}.bad-{secs}"));
    let mut n = 1;
    while kept.exists() && n < 100 {
        kept = path.with_file_name(format!("{name}.bad-{secs}-{n}"));
        n += 1;
    }
    let problem = if !kept.exists() && fs::rename(path, &kept).is_ok() {
        LoadProblem::Corrupt { kept, reason }
    } else {
        LoadProblem::Unreadable {
            reason: format!("{reason}; it could not be moved aside"),
        }
    };
    Loaded {
        settings: Settings::default(),
        problem: Some(problem),
    }
}

/// Reads known keys out of a JSON object, one at a time, falling back to defaults.
struct Fields<'a> {
    map: &'a mut Map<String, Value>,
    reset: &'a mut Vec<String>,
    prefix: &'static str,
}

impl Fields<'_> {
    fn take<T: DeserializeOwned>(&mut self, key: &str, default: T) -> T {
        match self.map.remove(key) {
            None => default,
            Some(v) => serde_json::from_value(v).unwrap_or_else(|_| {
                self.reset.push(format!("{}{key}", self.prefix));
                default
            }),
        }
    }

    /// A list of records: each element read on its own, invalid ones dropped (and
    /// named), at most the newest [`MAX_RECORDS`] kept.
    fn take_list<T: DeserializeOwned>(&mut self, key: &str, valid: fn(&T) -> bool) -> Vec<T> {
        let items = match self.map.remove(key) {
            None => return Vec::new(),
            Some(Value::Array(items)) => items,
            Some(_) => {
                self.reset.push(format!("{}{key}", self.prefix));
                return Vec::new();
            }
        };
        let skip = items.len().saturating_sub(MAX_RECORDS);
        let mut out = Vec::new();
        for (i, v) in items.into_iter().enumerate().skip(skip) {
            match serde_json::from_value::<T>(v) {
                Ok(t) if valid(&t) => out.push(t),
                _ => self.reset.push(format!("{}{key}[{i}]", self.prefix)),
            }
        }
        out
    }

    /// An optional path, which must pass [`valid_path`].
    fn take_path(&mut self, key: &str, default: Option<PathBuf>) -> Option<PathBuf> {
        let p: Option<PathBuf> = self.take(key, default.clone());
        match p {
            Some(p) if valid_path(&p).is_err() => {
                self.reset.push(format!("{}{key}", self.prefix));
                default
            }
            p => p,
        }
    }
}

// ---------------------------------------------------------------------------- Preferences

/// How the window looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Appearance {
    /// Follow Windows' light or dark mode (what the app always did).
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Appearance::System, Appearance::Light, Appearance::Dark];
}

/// One setting, to say which one an error is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Appearance,
    DownloadFolder,
    Connections,
    DownloadLimit,
    UploadLimit,
    Compression,
    KeepAwakeDownloading,
    KeepAwakeSharing,
    Cloudflared,
    NotifyWhenDone,
}

impl Field {
    /// The key in the settings file.
    pub fn key(self) -> &'static str {
        match self {
            Field::Appearance => "appearance",
            Field::DownloadFolder => "download_folder",
            Field::Connections => "connections",
            Field::DownloadLimit => "download_limit_kib",
            Field::UploadLimit => "upload_limit_kib",
            Field::Compression => "preset",
            Field::KeepAwakeDownloading => "keep_awake_downloading",
            Field::KeepAwakeSharing => "keep_awake_sharing",
            Field::Cloudflared => "cloudflared",
            Field::NotifyWhenDone => "notify_when_done",
        }
    }
}

/// A value a setting cannot take, with a sentence saying why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingError {
    pub field: Field,
    pub message: String,
}

impl fmt::Display for SettingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SettingError {}

fn err(field: Field, message: impl Into<String>) -> SettingError {
    SettingError {
        field,
        message: message.into(),
    }
}

/// Files downloaded at once (`FetchOptions::connections` accepts 1 to 16).
pub const CONNECTIONS: RangeInclusive<u32> = 1..=16;
/// Today's number of connections.
pub const DEFAULT_CONNECTIONS: u32 = 2;
/// A speed limit, in KiB per second: 16 KiB/s up to 1 GiB/s. No limit is `None`.
pub const LIMIT_KIB: RangeInclusive<u32> = 16..=1 << 20;
/// Longest path accepted (Windows' extended path limit).
const MAX_PATH_CHARS: usize = 32_767;

/// The Settings screen's choices. Every default is what the app did before it had
/// settings. Change values through the `set_*` methods, which validate; a value read
/// from the file is validated as it loads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Preferences {
    /// Default [`Appearance::System`].
    pub appearance: Appearance,
    /// Where new downloads go (a folder per game is made inside). `None`: the default,
    /// `Downloads\tenfold` (or `TENFOLD_APP_DOWNLOADS`). Must be an absolute path.
    pub download_folder: Option<PathBuf>,
    /// Files downloaded at once: [`CONNECTIONS`], default 2.
    pub connections: u32,
    /// Download speed limit in KiB/s ([`LIMIT_KIB`]); `None` (default) is unlimited.
    pub download_limit_kib: Option<u32>,
    /// Upload speed limit while sharing, in KiB/s ([`LIMIT_KIB`]); `None` (default)
    /// is unlimited.
    pub upload_limit_kib: Option<u32>,
    /// Keep the PC from sleeping while a download runs. Default false (as before).
    pub keep_awake_downloading: bool,
    /// Keep the PC from sleeping while sharing. Default true (as before).
    pub keep_awake_sharing: bool,
    /// `cloudflared.exe` to use. `None` (default): look for it as before (PATH and
    /// the usual install folders). Must be an absolute path.
    pub cloudflared: Option<PathBuf>,
    /// Draw attention to the window when a long job finishes. Default false.
    pub notify_when_done: bool,
    /// Keys from a newer version.
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            download_folder: None,
            connections: DEFAULT_CONNECTIONS,
            download_limit_kib: None,
            upload_limit_kib: None,
            keep_awake_downloading: false,
            keep_awake_sharing: true,
            cloudflared: None,
            notify_when_done: false,
            unknown: Unknown::default(),
        }
    }
}

impl Preferences {
    fn from_map(mut map: Map<String, Value>, reset: &mut Vec<String>) -> Self {
        let d = Preferences::default();
        let mut r = Fields {
            map: &mut map,
            reset,
            prefix: "preferences.",
        };
        let mut p = Preferences {
            appearance: r.take("appearance", d.appearance),
            download_folder: r.take_path("download_folder", d.download_folder.clone()),
            connections: r.take("connections", d.connections),
            download_limit_kib: r.take("download_limit_kib", d.download_limit_kib),
            upload_limit_kib: r.take("upload_limit_kib", d.upload_limit_kib),
            keep_awake_downloading: r.take("keep_awake_downloading", d.keep_awake_downloading),
            keep_awake_sharing: r.take("keep_awake_sharing", d.keep_awake_sharing),
            cloudflared: r.take_path("cloudflared", d.cloudflared.clone()),
            notify_when_done: r.take("notify_when_done", d.notify_when_done),
            unknown: Unknown::default(),
        };
        // Out-of-range numbers: back to the default, named.
        if check_connections(p.connections).is_err() {
            p.connections = d.connections;
            reset.push("preferences.connections".into());
        }
        if check_limit(Field::DownloadLimit, p.download_limit_kib).is_err() {
            p.download_limit_kib = d.download_limit_kib;
            reset.push("preferences.download_limit_kib".into());
        }
        if check_limit(Field::UploadLimit, p.upload_limit_kib).is_err() {
            p.upload_limit_kib = d.upload_limit_kib;
            reset.push("preferences.upload_limit_kib".into());
        }
        p.unknown = Unknown(map);
        p
    }

    /// Every rule a loaded or edited value must meet (no disk access). The `set_*`
    /// methods check more where it matters (a chosen `cloudflared` must exist).
    pub fn validate(&self) -> Result<(), Vec<SettingError>> {
        let mut errors = Vec::new();
        if let Some(p) = &self.download_folder {
            if let Err(e) = valid_path(p) {
                errors.push(err(Field::DownloadFolder, e));
            }
        }
        if let Err(e) = check_connections(self.connections) {
            errors.push(e);
        }
        if let Err(e) = check_limit(Field::DownloadLimit, self.download_limit_kib) {
            errors.push(e);
        }
        if let Err(e) = check_limit(Field::UploadLimit, self.upload_limit_kib) {
            errors.push(e);
        }
        if let Some(p) = &self.cloudflared {
            if let Err(e) = valid_path(p) {
                errors.push(err(Field::Cloudflared, e));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Set the number of connections ([`CONNECTIONS`]).
    pub fn set_connections(&mut self, n: u32) -> Result<(), SettingError> {
        check_connections(n)?;
        self.connections = n;
        Ok(())
    }

    /// Set the download limit in KiB/s; `None` or `Some(0)` removes it.
    pub fn set_download_limit_kib(&mut self, kib: Option<u32>) -> Result<(), SettingError> {
        let kib = kib.filter(|&k| k > 0);
        check_limit(Field::DownloadLimit, kib)?;
        self.download_limit_kib = kib;
        Ok(())
    }

    /// Set the upload limit in KiB/s; `None` or `Some(0)` removes it.
    pub fn set_upload_limit_kib(&mut self, kib: Option<u32>) -> Result<(), SettingError> {
        let kib = kib.filter(|&k| k > 0);
        check_limit(Field::UploadLimit, kib)?;
        self.upload_limit_kib = kib;
        Ok(())
    }

    /// Set the download folder: an absolute path that is not a file (it need not exist
    /// yet). `None` goes back to the default.
    pub fn set_download_folder(&mut self, dir: Option<PathBuf>) -> Result<(), SettingError> {
        if let Some(d) = &dir {
            valid_path(d).map_err(|e| err(Field::DownloadFolder, e))?;
            if d.is_file() {
                return Err(err(
                    Field::DownloadFolder,
                    "This is a file, not a folder. Choose a folder for downloads.",
                ));
            }
        }
        self.download_folder = dir;
        Ok(())
    }

    /// Set the `cloudflared` program: an absolute path to an existing file. `None`
    /// goes back to looking for it.
    pub fn set_cloudflared(&mut self, exe: Option<PathBuf>) -> Result<(), SettingError> {
        if let Some(p) = &exe {
            valid_path(p).map_err(|e| err(Field::Cloudflared, e))?;
            if !p.is_file() {
                return Err(err(
                    Field::Cloudflared,
                    "No program was found at this path. Choose cloudflared.exe, or clear the \
                     setting to let tenfold look for it.",
                ));
            }
            if !is_cloudflared_name(p) {
                return Err(err(
                    Field::Cloudflared,
                    "Choose cloudflared.exe or use Find automatically.",
                ));
            }
        }
        self.cloudflared = exe;
        Ok(())
    }

    /// The download limit in bytes per second, `None` when unlimited.
    pub fn download_limit(&self) -> Option<u64> {
        self.download_limit_kib.map(|k| u64::from(k) * 1024)
    }

    /// The upload limit in bytes per second, `None` when unlimited.
    pub fn upload_limit(&self) -> Option<u64> {
        self.upload_limit_kib.map(|k| u64::from(k) * 1024)
    }

    /// Where new downloads go: the chosen folder, else `default` (the app's
    /// `Downloads\tenfold` or its test override).
    pub fn download_base(&self, default: PathBuf) -> PathBuf {
        self.download_folder.clone().unwrap_or(default)
    }

    /// The `cloudflared` to use: the chosen one while it exists, else what
    /// [`crate::tunnel::find_cloudflared`] finds (as before there was a setting).
    pub fn cloudflared_path(&self) -> Option<PathBuf> {
        match &self.cloudflared {
            Some(p) if p.is_file() => Some(p.clone()),
            _ => crate::tunnel::find_cloudflared(),
        }
    }

    /// Download options for [`crate::download::Download::set_options`] and
    /// [`crate::ops::download_with`]: connections, a new limit handle and keep-awake.
    pub fn download_options(&self) -> crate::ops::DownloadOptions {
        crate::ops::DownloadOptions {
            connections: self.connections as usize,
            limit: tenfold_share::RateLimit::new(self.download_limit()),
            keep_awake: self.keep_awake_downloading,
        }
    }

    /// Share options for [`crate::ops::Sharing::start_with`].
    pub fn share_options(&self) -> crate::ops::ShareOptions {
        crate::ops::ShareOptions {
            upload_limit: tenfold_share::RateLimit::new(self.upload_limit()),
            keep_awake: self.keep_awake_sharing,
        }
    }
}

fn check_connections(n: u32) -> Result<(), SettingError> {
    if CONNECTIONS.contains(&n) {
        Ok(())
    } else {
        Err(err(
            Field::Connections,
            format!(
                "Choose between {} and {} connections.",
                CONNECTIONS.start(),
                CONNECTIONS.end()
            ),
        ))
    }
}

fn check_limit(field: Field, kib: Option<u32>) -> Result<(), SettingError> {
    match kib {
        Some(k) if !LIMIT_KIB.contains(&k) => Err(err(
            field,
            format!(
                "Choose a limit between {} KB/s and {} MB/s, or no limit.",
                LIMIT_KIB.start(),
                LIMIT_KIB.end() / 1024
            ),
        )),
        _ => Ok(()),
    }
}

/// Whether `p` names the tunnel helper: `cloudflared.exe` (any case) on Windows,
/// `cloudflared` elsewhere.
pub fn is_cloudflared_name(p: &Path) -> bool {
    let want = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(want))
}

/// A plain name for a value named in [`LoadProblem::Reset`] (for "We reset these
/// invalid settings: …"): the Settings screen's label, or for a dropped record what it
/// was ("a remembered install").
pub fn friendly_name(key: &str) -> String {
    let base = key.split('[').next().unwrap_or(key);
    let record = key.contains('[');
    let name = match base {
        "preferences.appearance" => "Appearance",
        "preferences.download_folder" => "Default download folder",
        "preferences.connections" => "Download connections",
        "preferences.download_limit_kib" => "Download speed limit",
        "preferences.upload_limit_kib" => "Upload speed limit",
        "preferences.keep_awake_downloading" => "Keep this PC awake while downloading",
        "preferences.keep_awake_sharing" => "Keep this PC awake while sharing",
        "preferences.cloudflared" => "Internet sharing helper",
        "preferences.notify_when_done" => "Flash the taskbar when a long job finishes",
        "preferences" => "All settings on the Settings screen",
        "preset" => "Compression",
        "download" => "The unfinished download",
        "downloaded_store" => "The last downloaded copy",
        "packed_store" => "The last prepared copy",
        "prepared" if record => "A remembered prepared copy",
        "downloads" if record => "A remembered download",
        "installs" if record => "A remembered install",
        "prepared" => "Remembered prepared copies",
        "downloads" => "Remembered downloads",
        "installs" => "Remembered installs",
        _ => "Another setting",
    };
    name.to_string()
}

/// A path the settings may hold: absolute, not too long, no NUL.
pub fn valid_path(p: &Path) -> Result<(), String> {
    let s = p.as_os_str().to_string_lossy();
    if s.is_empty() {
        return Err("Choose a folder or file; the path is empty.".into());
    }
    if s.contains('\0') || s.chars().count() > MAX_PATH_CHARS {
        return Err("This path is not valid.".into());
    }
    if !p.is_absolute() {
        return Err("Use a full path that starts with a drive, like D:\\Games.".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------- Saving

/// The one writer of the settings file: the app keeps a single `SettingsFile` and saves
/// every change through it (it takes `&mut self`, so saves never overlap). It refuses
/// to write when loading found the file unsafe to overwrite
/// ([`LoadProblem::Unreadable`]), remembers a failed save so the window can keep a
/// warning up and offer **Retry saving**, and writes the whole [`Settings`], so keys
/// from a newer version ([`Unknown`]) are kept.
#[derive(Debug)]
pub struct SettingsFile {
    path: Option<PathBuf>,
    problem: Option<LoadProblem>,
    may_save: bool,
    /// What the file holds now, as far as this writer knows.
    written: Option<Settings>,
    failed: Option<String>,
}

/// What a save did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// Same as what was last written: nothing to do.
    Unchanged,
    /// Not written: the file could not be read at start and must not be overwritten.
    Refused,
    /// No settings file location (no profile folder): nothing is remembered.
    NoFile,
    /// Writing failed; the warning stays until a save succeeds.
    Failed(String),
}

/// A lasting warning for the window to keep visible (also on close).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveWarning {
    /// The file could not be read at start: nothing will be saved this session.
    /// Retrying is not offered.
    WontSave { reason: String },
    /// The last save failed: changes are in use but not saved. Offer **Retry saving**.
    SaveFailed { reason: String },
}

impl SettingsFile {
    /// Load the settings at `path` (see [`Settings::load_checked`]) and keep the writer
    /// for them. Read [`SettingsFile::problem`] to tell the user what loading found.
    pub fn open(path: Option<PathBuf>) -> (Self, Settings) {
        let loaded = match &path {
            Some(p) => Settings::load_checked(p),
            None => Loaded {
                settings: Settings::default(),
                problem: None,
            },
        };
        let may_save = loaded.may_save();
        let known = may_save && path.is_some();
        let file = Self {
            path,
            problem: loaded.problem,
            may_save,
            written: known.then(|| loaded.settings.clone()),
            failed: None,
        };
        (file, loaded.settings)
    }

    /// What loading found (for the status panel), if anything.
    pub fn problem(&self) -> Option<&LoadProblem> {
        self.problem.as_ref()
    }

    /// Whether saves are written at all this session.
    pub fn may_save(&self) -> bool {
        self.may_save && self.path.is_some()
    }

    /// Save `s` if it differs from what was last written (or the last save failed).
    pub fn save(&mut self, s: &Settings) -> SaveOutcome {
        if self.failed.is_none() && self.written.as_ref() == Some(s) {
            return SaveOutcome::Unchanged;
        }
        self.write(s)
    }

    /// Save `s` now, even if it looks unchanged (**Retry saving**).
    pub fn retry(&mut self, s: &Settings) -> SaveOutcome {
        self.write(s)
    }

    fn write(&mut self, s: &Settings) -> SaveOutcome {
        let Some(path) = &self.path else {
            return SaveOutcome::NoFile;
        };
        if !self.may_save {
            return SaveOutcome::Refused;
        }
        match s.save(path) {
            Ok(()) => {
                self.written = Some(s.clone());
                self.failed = None;
                SaveOutcome::Saved
            }
            Err(e) => {
                let reason = format!("{e:#}");
                self.failed = Some(reason.clone());
                SaveOutcome::Failed(reason)
            }
        }
    }

    /// The warning to keep visible, if any. While it is shown, the window should not
    /// promise that work will be picked up after closing.
    pub fn warning(&self) -> Option<SaveWarning> {
        if let Some(LoadProblem::Unreadable { reason }) = &self.problem {
            return Some(SaveWarning::WontSave {
                reason: reason.clone(),
            });
        }
        self.failed
            .as_ref()
            .map(|r| SaveWarning::SaveFailed { reason: r.clone() })
    }
}

/// Where the settings file lives for this user.
pub fn default_path() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
    }?;
    Some(base.join("tenfold").join("app.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_defaults() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("sub").join("app.json");
        assert_eq!(Settings::load(&p), Settings::default());
        let s = Settings {
            download: Some(PendingDownload {
                url: "https://a.example/t/manifest.json".into(),
                dir: t.path().join("dl"),
                paused: true,
            }),
            downloaded_store: Some(t.path().join("dl")),
            packed_store: None,
            preset: Preset::Fast,
            ..Settings::default()
        };
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p), s);
        assert!(!p.with_extension("json.tmp").exists());

        // Garbage or an older file with fewer fields still loads.
        fs::write(&p, b"{ not json").unwrap();
        assert_eq!(Settings::load(&p), Settings::default());
        fs::write(&p, br#"{"preset":"Smallest","future_field":1}"#).unwrap();
        assert_eq!(Settings::load(&p).preset, Preset::Smallest);
    }

    #[test]
    fn has_a_default_location() {
        // Set on every normal Windows or unix session.
        let p = default_path().unwrap();
        assert!(p.ends_with("tenfold/app.json"));
    }

    #[test]
    fn defaults_are_todays_behaviour() {
        let p = Preferences::default();
        assert_eq!(p.appearance, Appearance::System);
        assert_eq!(p.download_folder, None);
        assert_eq!(p.connections as usize, {
            tenfold_share::FetchOptions::default().connections
        });
        assert_eq!((p.download_limit(), p.upload_limit()), (None, None));
        assert!(!p.keep_awake_downloading && p.keep_awake_sharing);
        assert_eq!(p.cloudflared, None);
        assert!(!p.notify_when_done);
        assert!(p.validate().is_ok());
        assert_eq!(Settings::default().preset, Preset::Balanced);
        let o = p.download_options();
        assert_eq!(o.connections, 2);
        assert_eq!(o.limit.limit(), None);
        assert!(!o.keep_awake);
        let s = p.share_options();
        assert_eq!(s.upload_limit.limit(), None);
        assert!(s.keep_awake);
        let base = PathBuf::from("/x/Downloads/tenfold");
        assert_eq!(p.download_base(base.clone()), base);
    }

    /// The file today's app (before settings) writes.
    const OLD_FILE: &str = r#"{
  "download": null,
  "downloaded_store": null,
  "packed_store": null,
  "preset": "Fast"
}"#;

    #[test]
    fn an_old_file_loads_with_defaults_for_new_keys() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("app.json");
        // CRLF line ends, as a Windows editor may leave them, and a BOM.
        let crlf = format!("\u{feff}{}", OLD_FILE.replace('\n', "\r\n"));
        fs::write(&p, crlf).unwrap();
        let l = Settings::load_checked(&p);
        assert_eq!(l.problem, None);
        assert_eq!(l.settings.preset, Preset::Fast);
        assert_eq!(l.settings.prefs, Preferences::default());
    }

    #[test]
    fn unknown_keys_survive_load_and_save() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("app.json");
        fs::write(
            &p,
            r#"{"preset":"Smallest","from_v9":{"a":[1,2]},
               "preferences":{"connections":4,"theme_accent":"teal"}}"#,
        )
        .unwrap();
        let l = Settings::load_checked(&p);
        assert_eq!(l.problem, None);
        let mut s = l.settings;
        assert_eq!(s.prefs.connections, 4);
        s.prefs.set_connections(6).unwrap();
        s.save(&p).unwrap();
        let v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["from_v9"]["a"][1], 2);
        assert_eq!(v["preferences"]["theme_accent"], "teal");
        assert_eq!(v["preferences"]["connections"], 6);
        assert_eq!(v["preset"], "Smallest");
        // And again: still there.
        let again = Settings::load(&p);
        assert_eq!(again, s);
    }

    #[test]
    fn invalid_values_are_reset_one_by_one() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("app.json");
        fs::write(
            &p,
            r#"{"preset":"Huge","packed_store":"relative\\path",
               "download":{"url":"","dir":"/x"},
               "preferences":{"connections":99,"download_limit_kib":3,
                 "upload_limit_kib":"fast","appearance":"Dark","keep_awake_sharing":false,
                 "cloudflared":"cloudflared.exe"}}"#,
        )
        .unwrap();
        let l = Settings::load_checked(&p);
        let Some(LoadProblem::Reset { fields }) = &l.problem else {
            panic!("{:?}", l.problem);
        };
        for f in [
            "preset",
            "packed_store",
            "download",
            "preferences.connections",
            "preferences.download_limit_kib",
            "preferences.upload_limit_kib",
            "preferences.cloudflared",
        ] {
            assert!(fields.iter().any(|x| x == f), "{f} not in {fields:?}");
        }
        let s = &l.settings;
        assert_eq!(s.preset, Preset::Balanced);
        assert_eq!(s.packed_store, None);
        assert_eq!(s.download, None);
        assert_eq!(s.prefs.connections, 2);
        assert_eq!(s.prefs.download_limit_kib, None);
        // Valid values next to invalid ones are kept.
        assert_eq!(s.prefs.appearance, Appearance::Dark);
        assert!(!s.prefs.keep_awake_sharing);
        assert!(l.may_save());
        assert!(l.problem.unwrap().to_string().contains("preset"));
        // The file was not moved: it was readable.
        assert!(p.exists());
    }

    #[test]
    fn a_corrupt_file_is_kept_aside() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("app.json");
        for bad in [&b"{ not json"[..], b"[1,2,3]", b"\"text\"", b"\xff\xfe\x00"] {
            fs::write(&p, bad).unwrap();
            let l = Settings::load_checked(&p);
            assert_eq!(l.settings, Settings::default());
            let Some(LoadProblem::Corrupt { kept, reason }) = &l.problem else {
                panic!("{:?}", l.problem);
            };
            assert!(!reason.is_empty());
            assert_eq!(fs::read(kept).unwrap(), bad);
            assert!(!p.exists(), "moved, not copied");
            assert!(l.may_save());
            assert!(l.problem.as_ref().unwrap().to_string().contains("kept"));
        }
        // Several corrupt files in the same second each keep their own copy.
        let kept: Vec<_> = fs::read_dir(t.path()).unwrap().flatten().collect();
        assert_eq!(kept.len(), 4);
        // Too large.
        fs::write(&p, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        let l = Settings::load_checked(&p);
        assert!(matches!(l.problem, Some(LoadProblem::Corrupt { .. })));
    }

    #[test]
    fn an_unreadable_file_is_not_overwritten() {
        let t = tempfile::tempdir().unwrap();
        // A folder where the file should be: cannot be read as a file.
        let p = t.path().join("app.json");
        fs::create_dir_all(&p).unwrap();
        let l = Settings::load_checked(&p);
        assert_eq!(l.settings, Settings::default());
        assert!(
            matches!(l.problem, Some(LoadProblem::Unreadable { .. })),
            "{:?}",
            l.problem
        );
        assert!(!l.may_save());
    }

    #[test]
    fn reset_values_have_plain_names() {
        assert_eq!(
            friendly_name("preferences.connections"),
            "Download connections"
        );
        assert_eq!(friendly_name("installs[3]"), "A remembered install");
        assert_eq!(friendly_name("preset"), "Compression");
        assert_eq!(friendly_name("preferences.from_v9"), "Another setting");
    }

    #[test]
    fn the_guarded_writer_refuses_reports_and_retries() {
        let t = tempfile::tempdir().unwrap();
        // Unreadable at start: every save refused, a lasting warning, no retry.
        let blocked = t.path().join("blocked.json");
        fs::create_dir_all(&blocked).unwrap();
        let (mut f, s) = SettingsFile::open(Some(blocked.clone()));
        assert!(!f.may_save());
        assert!(matches!(f.problem(), Some(LoadProblem::Unreadable { .. })));
        assert_eq!(f.save(&s), SaveOutcome::Refused);
        assert_eq!(f.retry(&s), SaveOutcome::Refused);
        assert!(matches!(f.warning(), Some(SaveWarning::WontSave { .. })));
        assert!(blocked.is_dir(), "left alone");

        // A normal file with a key from a newer version.
        let p = t.path().join("sub").join("app.json");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, br#"{"from_v9": [1], "preset": "Fast"}"#).unwrap();
        let (mut f, mut s) = SettingsFile::open(Some(p.clone()));
        assert!(f.may_save() && f.problem().is_none() && f.warning().is_none());
        assert_eq!(f.save(&s), SaveOutcome::Unchanged);
        s.prefs.set_connections(5).unwrap();
        assert_eq!(f.save(&s), SaveOutcome::Saved);
        assert_eq!(f.save(&s), SaveOutcome::Unchanged);
        let v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["from_v9"][0], 1);
        assert_eq!(v["preferences"]["connections"], 5);

        // The folder becomes unwritable (a file where it was): the failure is kept as a
        // warning, also when nothing changes, until a retry works.
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p.parent().unwrap(), b"not a folder").unwrap();
        s.prefs.set_connections(6).unwrap();
        assert!(matches!(f.save(&s), SaveOutcome::Failed(_)));
        assert!(matches!(f.warning(), Some(SaveWarning::SaveFailed { .. })));
        assert!(
            matches!(f.save(&s), SaveOutcome::Failed(_)),
            "not Unchanged"
        );
        fs::remove_file(p.parent().unwrap()).unwrap();
        assert_eq!(f.retry(&s), SaveOutcome::Saved);
        assert_eq!(f.warning(), None);
        assert_eq!(Settings::load(&p).prefs.connections, 6);
        assert_eq!(Settings::load(&p).unknown, s.unknown);

        // No location at all.
        let (mut f, s) = SettingsFile::open(None);
        assert_eq!(f.save(&s), SaveOutcome::NoFile);
        assert!(!f.may_save());
    }

    #[test]
    fn setters_validate() {
        let t = tempfile::tempdir().unwrap();
        let mut p = Preferences::default();
        assert_eq!(p.set_connections(0).unwrap_err().field, Field::Connections);
        assert!(p.set_connections(17).is_err());
        p.set_connections(16).unwrap();
        assert_eq!(p.connections, 16);

        assert!(p.set_download_limit_kib(Some(15)).is_err());
        assert!(p.set_download_limit_kib(Some((1 << 20) + 1)).is_err());
        p.set_download_limit_kib(Some(512)).unwrap();
        assert_eq!(p.download_limit(), Some(512 * 1024));
        p.set_download_limit_kib(Some(0)).unwrap();
        assert_eq!(p.download_limit(), None);
        p.set_upload_limit_kib(Some(64)).unwrap();
        assert_eq!(p.share_options().upload_limit.limit(), Some(64 * 1024));
        let e = p.set_upload_limit_kib(Some(1)).unwrap_err();
        assert_eq!(e.field, Field::UploadLimit);
        assert!(e.to_string().contains("KB/s"));

        assert!(p.set_download_folder(Some("relative".into())).is_err());
        let file = t.path().join("f.txt");
        fs::write(&file, b"x").unwrap();
        assert!(p.set_download_folder(Some(file.clone())).is_err());
        p.set_download_folder(Some(t.path().join("not-yet")))
            .unwrap();
        assert_eq!(
            p.download_base(PathBuf::from("/default")),
            t.path().join("not-yet")
        );

        assert!(p
            .set_cloudflared(Some(t.path().join("missing.exe")))
            .is_err());
        // Another program is refused, even when it exists.
        let e = p.set_cloudflared(Some(file.clone())).unwrap_err();
        assert_eq!(
            e.to_string(),
            "Choose cloudflared.exe or use Find automatically."
        );
        let name = if cfg!(windows) {
            "Cloudflared.EXE"
        } else {
            "cloudflared"
        };
        let helper = t.path().join(name);
        fs::write(&helper, b"x").unwrap();
        p.set_cloudflared(Some(helper.clone())).unwrap();
        assert_eq!(p.cloudflared_path(), Some(helper.clone()));
        fs::remove_file(&helper).unwrap();
        // Gone since: falls back to looking for it (whatever this machine has).
        assert_eq!(p.cloudflared_path(), crate::tunnel::find_cloudflared());
        p.set_cloudflared(None).unwrap();
        assert!(p.validate().is_ok());

        let mut bad = Preferences {
            connections: 0,
            download_limit_kib: Some(1),
            cloudflared: Some("x".into()),
            ..Preferences::default()
        };
        assert_eq!(bad.validate().unwrap_err().len(), 3);
        bad.connections = 3;
        assert_eq!(bad.validate().unwrap_err().len(), 2);
        assert_eq!(Field::DownloadLimit.key(), "download_limit_kib");
        assert!(valid_path(Path::new("")).is_err());
    }
}
