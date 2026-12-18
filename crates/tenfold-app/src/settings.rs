//! The app's small settings file: what to resume and what to suggest next time.
//!
//! Kept at `%APPDATA%\tenfold\app.json` (elsewhere `$XDG_CONFIG_HOME/tenfold/app.json`
//! or `~/.config/tenfold/app.json`). A missing or unreadable file means defaults; a
//! save writes a temporary file and renames it over the old one, so a crash never
//! leaves half a file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::presets::Preset;

/// A download that has not finished: resumed when the app opens again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDownload {
    /// The manifest URL.
    pub url: String,
    pub dir: PathBuf,
    /// Paused by the user: shown ready to resume, not resumed on its own.
    #[serde(default)]
    pub paused: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub download: Option<PendingDownload>,
    /// The last store downloaded (offered on the Install screen).
    pub downloaded_store: Option<PathBuf>,
    /// The last store packed (offered on the Share screen).
    pub packed_store: Option<PathBuf>,
    pub preset: Preset,
}

impl Settings {
    /// Read `path`; defaults if it is missing or not valid.
    pub fn load(path: &Path) -> Self {
        fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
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
}
