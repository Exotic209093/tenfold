//! `lineage.json`: which earlier copies a store descends from, so a friend's earlier
//! download can be reused for an updated copy only when it is a proven predecessor.
//!
//! ```json
//! {
//!   "format": "tenfold-store-lineage",
//!   "version": 1,
//!   "copy": "<BLAKE3 of this copy's index.bin, 64 hex digits>",
//!   "previous": ["<id of the copy it was updated from>", "<the one before>"],
//!   "roots": ["ExampleGame", "Engine"]
//! }
//! ```
//!
//! A copy's id is the BLAKE3 of its `index.bin`, as its manifest lists it. The file is
//! written by the app when it updates a copy (an update appends new packs and never
//! rewrites an existing one, so every pack of a predecessor is still in the copy),
//! next to `manifest.json`. It is not part of the manifest, so older readers and the
//! store format are unchanged; [`crate::serve`] serves it when present and
//! [`fetch_lineage`] treats a missing one as "no lineage". `roots` are the copy's
//! top-level game folders, to check that a folder holds the same game.
//!
//! Untrusted on the receiving side: [`Lineage::parse`] caps the size and every list,
//! accepts only hex ids, and `copy` must match the manifest it came with
//! ([`Lineage::belongs_to`]).

use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::manifest::{Manifest, MANIFEST_NAME};

/// File name next to `manifest.json`.
pub const LINEAGE_NAME: &str = "lineage.json";
/// Value of the `format` field.
pub const FORMAT: &str = "tenfold-store-lineage";
pub const VERSION: u32 = 1;
/// Largest lineage file accepted.
pub const MAX_LINEAGE_BYTES: u64 = 64 << 10;
/// Most predecessors kept (the newest).
pub const MAX_PREVIOUS: usize = 256;
/// Most top-level folders listed.
pub const MAX_ROOTS: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lineage {
    pub format: String,
    pub version: u32,
    /// This copy's id.
    pub copy: String,
    /// Copies this one was updated from, newest first.
    pub previous: Vec<String>,
    /// Top-level game folders of this copy.
    pub roots: Vec<String>,
}

fn is_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Lineage {
    /// The lineage of a copy `copy` updated from `before` (whose own lineage, if any,
    /// is `before_lineage`), with game folders `roots`.
    pub fn successor(
        copy: &str,
        before: &str,
        before_lineage: Option<&Lineage>,
        roots: Vec<String>,
    ) -> Result<Self> {
        let mut previous = vec![before.to_string()];
        if let Some(l) = before_lineage {
            previous.extend(l.previous.iter().cloned());
        }
        previous.dedup();
        previous.retain(|p| p != copy);
        previous.truncate(MAX_PREVIOUS);
        let mut roots = roots;
        roots.truncate(MAX_ROOTS);
        let l = Self {
            format: FORMAT.into(),
            version: VERSION,
            copy: copy.into(),
            previous,
            roots,
        };
        l.validate()?;
        Ok(l)
    }

    /// Parse and check an untrusted lineage file.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() as u64 <= MAX_LINEAGE_BYTES,
            "lineage file is over {MAX_LINEAGE_BYTES} bytes"
        );
        let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        let l: Lineage = serde_json::from_slice(text).context("lineage file is not valid")?;
        l.validate()?;
        Ok(l)
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.format == FORMAT, "not a tenfold lineage file");
        ensure!(
            self.version == VERSION,
            "lineage version {} is not supported",
            self.version
        );
        ensure!(is_id(&self.copy), "lineage copy id is not valid");
        ensure!(
            self.previous.len() <= MAX_PREVIOUS,
            "lineage lists too many copies"
        );
        ensure!(
            self.previous.iter().all(|p| is_id(p) && *p != self.copy),
            "lineage lists an invalid copy id"
        );
        ensure!(
            self.roots.len() <= MAX_ROOTS,
            "lineage lists too many folders"
        );
        for r in &self.roots {
            if r.is_empty() || r.len() > 255 || r.contains(['/', '\\', '\0']) || r == ".." {
                bail!("lineage lists an invalid folder name");
            }
        }
        Ok(())
    }

    /// Whether this lineage describes the copy whose manifest is `m` (its `copy` is
    /// the manifest's `index.bin` hash).
    pub fn belongs_to(&self, m: &Manifest) -> bool {
        manifest_copy_id(m).is_some_and(|id| id == self.copy)
    }

    /// Whether `id` is a proven predecessor of this copy.
    pub fn descends_from(&self, id: &str) -> bool {
        is_id(id) && self.previous.iter().any(|p| p == id)
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }
}

/// A copy's id from its manifest: the BLAKE3 listed for `index.bin`.
pub fn manifest_copy_id(m: &Manifest) -> Option<String> {
    m.files
        .iter()
        .find(|e| e.path == "index.bin")
        .map(|e| e.blake3.clone())
}

/// Read `dir/lineage.json`; `Ok(None)` when there is none.
pub fn read_lineage(dir: &Path) -> Result<Option<Lineage>> {
    let path = dir.join(LINEAGE_NAME);
    let f = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("open {}", path.display())),
    };
    let mut bytes = Vec::new();
    f.take(MAX_LINEAGE_BYTES + 1).read_to_end(&mut bytes)?;
    Lineage::parse(&bytes).map(Some)
}

/// Write `dir/lineage.json` atomically. It must describe the copy in `dir` (checked
/// against `dir/manifest.json`).
pub fn write_lineage(dir: &Path, l: &Lineage) -> Result<()> {
    let m = crate::manifest::read_manifest(dir)
        .with_context(|| format!("{MANIFEST_NAME} is needed before {LINEAGE_NAME}"))?;
    ensure!(
        l.belongs_to(&m),
        "the lineage does not describe this copy (write the manifest first)"
    );
    let tmp = dir.join(format!("{LINEAGE_NAME}.tmp"));
    fs::write(&tmp, l.to_json()?).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, dir.join(LINEAGE_NAME)).context("replace lineage.json")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    #[test]
    fn successors_chain_and_parse_back() {
        let a = Lineage::successor(&id('b'), &id('a'), None, vec!["Game".into()]).unwrap();
        assert_eq!(a.previous, [id('a')]);
        let b = Lineage::successor(&id('c'), &id('b'), Some(&a), vec!["Game".into()]).unwrap();
        assert_eq!(b.previous, [id('b'), id('a')]);
        assert!(b.descends_from(&id('a')) && !b.descends_from(&id('c')));
        assert!(!b.descends_from("a"));
        assert_eq!(Lineage::parse(&b.to_json().unwrap()).unwrap(), b);
        // A loop back to itself is dropped.
        let c = Lineage::successor(&id('a'), &id('c'), Some(&b), vec![]).unwrap();
        assert_eq!(c.previous, [id('c'), id('b')]);
    }

    #[test]
    fn hostile_files_are_rejected() {
        let ok = Lineage::successor(&id('b'), &id('a'), None, vec!["G".into()]).unwrap();
        let mut bad = Vec::new();
        let mut v = serde_json::to_value(&ok).unwrap();
        v["copy"] = "zz".into();
        bad.push(serde_json::to_vec(&v).unwrap());
        let mut v = serde_json::to_value(&ok).unwrap();
        v["previous"] = serde_json::json!([id('b')]);
        bad.push(serde_json::to_vec(&v).unwrap());
        let mut v = serde_json::to_value(&ok).unwrap();
        v["roots"] = serde_json::json!(["../x"]);
        bad.push(serde_json::to_vec(&v).unwrap());
        let mut v = serde_json::to_value(&ok).unwrap();
        v["extra"] = 1.into();
        bad.push(serde_json::to_vec(&v).unwrap());
        let mut v = serde_json::to_value(&ok).unwrap();
        v["version"] = 2.into();
        bad.push(serde_json::to_vec(&v).unwrap());
        let mut v = serde_json::to_value(&ok).unwrap();
        v["previous"] = serde_json::Value::Array(vec![id('a').into(); MAX_PREVIOUS + 1]);
        bad.push(serde_json::to_vec(&v).unwrap());
        bad.push(vec![b' '; MAX_LINEAGE_BYTES as usize + 1]);
        bad.push(b"[]".to_vec());
        for b in bad {
            assert!(
                Lineage::parse(&b).is_err(),
                "{}",
                String::from_utf8_lossy(&b)
            );
        }
    }
}
