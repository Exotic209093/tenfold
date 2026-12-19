//! `manifest.json`: the list of files that make up a store, with sizes and BLAKE3
//! hashes, so a copy can be downloaded ([`crate::fetch`]) or checked ([`check_store`])
//! without trusting the transfer.
//!
//! ```json
//! {
//!   "format": "tenfold-store-manifest",
//!   "version": 1,
//!   "total_files": 2,
//!   "total_bytes": 1048800,
//!   "files": [
//!     { "path": "index.bin", "size": 224, "blake3": "<64 hex digits>" },
//!     { "path": "packs/00000.pack", "size": 1048576, "blake3": "<64 hex digits>" }
//!   ]
//! }
//! ```
//!
//! A manifest read from a download or a synced folder is untrusted: [`Manifest::parse`]
//! caps its size, accepts only the store layout (`index.bin`, `packs/NNNNN.pack`,
//! `dicts/NNNNN.dict`), rejects duplicates and totals that do not add up, and nothing
//! allocates from a size it states.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tenfold_store::progress::Tracker;
use tenfold_store::{Reporter, Store};

/// File name of the manifest inside a store folder.
pub const MANIFEST_NAME: &str = "manifest.json";
/// Value of the `format` field.
pub const FORMAT: &str = "tenfold-store-manifest";
/// Manifest format version this code writes and reads.
pub const VERSION: u32 = 1;
/// Largest manifest accepted (about 100,000 files).
pub const MAX_MANIFEST_BYTES: u64 = 16 << 20;

/// The files of a store. Only [`Manifest::parse`] output (or [`build_manifest`]) is
/// known to be valid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: String,
    pub version: u32,
    pub total_files: u64,
    pub total_bytes: u64,
    pub files: Vec<ManifestEntry>,
}

/// One file of the store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestEntry {
    /// Relative path with `/` separators.
    pub path: String,
    pub size: u64,
    /// BLAKE3 of the file, 64 lowercase hex digits.
    pub blake3: String,
}

impl ManifestEntry {
    /// The hash as bytes (valid after [`Manifest::parse`]).
    pub fn hash(&self) -> Result<[u8; 32]> {
        parse_hex(&self.blake3).with_context(|| format!("bad hash for {}", self.path))
    }
}

impl Manifest {
    /// Parse and validate untrusted manifest bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() as u64 <= MAX_MANIFEST_BYTES,
            "manifest is {} bytes, over the {MAX_MANIFEST_BYTES} limit",
            bytes.len()
        );
        let m: Manifest = serde_json::from_slice(bytes).context("manifest is not valid JSON")?;
        m.validate()?;
        Ok(m)
    }

    /// Check format, version, paths, hashes, duplicates and totals.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.format == FORMAT, "not a tenfold store manifest");
        ensure!(
            self.version == VERSION,
            "manifest version {} is not supported (expected {VERSION})",
            self.version
        );
        let mut seen = HashSet::new();
        let mut bytes = 0u64;
        let mut has_index = false;
        for e in &self.files {
            check_store_path(&e.path)?;
            e.hash()?;
            ensure!(
                seen.insert(e.path.to_ascii_lowercase()),
                "manifest lists {} twice",
                e.path
            );
            has_index |= e.path == "index.bin";
            bytes = bytes
                .checked_add(e.size)
                .context("manifest sizes overflow")?;
        }
        ensure!(has_index, "manifest does not list index.bin");
        ensure!(
            self.total_files == self.files.len() as u64 && self.total_bytes == bytes,
            "manifest totals do not match its files"
        );
        Ok(())
    }

    pub fn to_json(&self) -> Result<Vec<u8>> {
        let mut out = serde_json::to_vec_pretty(self)?;
        out.push(b'\n');
        Ok(out)
    }
}

/// Accept only the store layout: `index.bin`, `packs/<digits>.pack`,
/// `dicts/<digits>.dict` (5 to 10 digits). This also rules out absolute paths, drive
/// prefixes, `..`, backslashes and anything else that could leave the folder.
pub fn check_store_path(p: &str) -> Result<()> {
    if p == "index.bin" {
        return Ok(());
    }
    let ok = match p.split_once('/') {
        Some(("packs", name)) => numbered(name, ".pack"),
        Some(("dicts", name)) => numbered(name, ".dict"),
        _ => false,
    };
    if !ok {
        bail!("unexpected path in manifest: {p:?}");
    }
    Ok(())
}

fn numbered(name: &str, ext: &str) -> bool {
    name.strip_suffix(ext).is_some_and(|digits| {
        (5..=10).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn parse_hex(s: &str) -> Result<[u8; 32]> {
    ensure!(s.len() == 64, "hash must be 64 hex digits");
    let mut out = [0u8; 32];
    for (i, pair) in s.as_bytes().chunks(2).enumerate() {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out[i] = hi << 4 | lo;
    }
    Ok(out)
}

fn hex_val(c: u8) -> Result<u8> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        _ => bail!("hash must be lowercase hex"),
    }
}

/// Lowercase hex of a hash.
pub fn to_hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// List and hash the files of the store in `dir`: `index.bin`, every pack a block uses
/// and every dictionary the index lists (not `index.prev`, temporaries or other
/// files). The store is opened first, so a damaged store fails here. Files are hashed
/// in parallel (one per worker thread, 1 MiB reads); progress phase "manifest", cancel
/// checked per read.
pub fn build_manifest(dir: &Path, progress: &dyn Reporter) -> Result<Manifest> {
    build(dir, progress, |_, _| None)
}

/// [`build_manifest`] for a store that only grew since `previous` was written, at
/// `written_at` (after `update`, which writes new packs and a new index and never
/// rewrites a pack in use): a pack or dictionary that `previous` lists with the same
/// size, and that was last modified no later than `written_at`, keeps its listed hash
/// instead of being read again. Everything else (always `index.bin`) is hashed. So
/// refreshing the manifest of a large store after a small patch reads only the new
/// data. `previous` must be a manifest of this same folder.
pub fn build_manifest_reusing(
    dir: &Path,
    previous: &Manifest,
    written_at: SystemTime,
    progress: &dyn Reporter,
) -> Result<Manifest> {
    build(dir, progress, |p, size| {
        if p == "index.bin" {
            return None;
        }
        let e = previous
            .files
            .iter()
            .find(|e| e.path == p && e.size == size)?;
        let modified = fs::metadata(dir.join(p)).and_then(|m| m.modified()).ok()?;
        (modified <= written_at).then(|| e.blake3.clone())
    })
}

/// [`build_manifest_reusing`], then write it (see [`write_manifest`]).
pub fn write_manifest_reusing(
    dir: &Path,
    previous: &Manifest,
    written_at: SystemTime,
    progress: &dyn Reporter,
) -> Result<Manifest> {
    let m = build_manifest_reusing(dir, previous, written_at, progress)?;
    save_manifest(dir, &m)?;
    Ok(m)
}

/// List the store's files; `known(path, size)` may supply a hash to skip reading one.
fn build(
    dir: &Path,
    progress: &dyn Reporter,
    known: impl Fn(&str, u64) -> Option<String> + Sync,
) -> Result<Manifest> {
    let store = Store::open(dir)?;
    let index = store.index();
    let mut packs: Vec<u32> = index.blocks.iter().map(|b| b.pack).collect();
    packs.sort_unstable();
    packs.dedup();
    let mut paths = vec!["index.bin".to_string()];
    paths.extend(packs.iter().map(|p| format!("packs/{p:05}.pack")));
    paths.extend((0..index.dicts.len()).map(|d| format!("dicts/{d:05}.dict")));
    drop(store);

    let sizes: Vec<u64> = paths
        .iter()
        .map(|p| {
            let path = dir.join(p);
            fs::metadata(&path)
                .map(|m| m.len())
                .with_context(|| format!("stat {}", path.display()))
        })
        .collect::<Result<_>>()?;
    let total = sizes.iter().fold(0u64, |a, &b| a.saturating_add(b));
    let reused: Vec<Option<String>> = paths
        .iter()
        .zip(&sizes)
        .map(|(p, &size)| known(p, size))
        .collect();
    let to_read: u64 = sizes
        .iter()
        .zip(&reused)
        .filter(|(_, r)| r.is_none())
        .fold(0u64, |a, (&b, _)| a.saturating_add(b));
    let tracker = Tracker::new(progress, "manifest", to_read, paths.len() as u64);
    let files = paths
        .par_iter()
        .zip(&sizes)
        .zip(&reused)
        .map(|((p, &size), reused)| -> Result<ManifestEntry> {
            if let Some(blake3) = reused {
                tracker.add(0, 1, Some(p));
                return Ok(ManifestEntry {
                    path: p.clone(),
                    size,
                    blake3: blake3.clone(),
                });
            }
            let path = dir.join(p);
            let (hash, read) = hash_file(&path, &tracker, p)?;
            ensure!(read == size, "{} changed while hashing", path.display());
            tracker.add(0, 1, Some(p));
            Ok(ManifestEntry {
                path: p.clone(),
                size,
                blake3: to_hex(&hash),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    tracker.report(None);
    let m = Manifest {
        format: FORMAT.to_string(),
        version: VERSION,
        total_files: files.len() as u64,
        total_bytes: total,
        files,
    };
    m.validate()?;
    Ok(m)
}

/// [`build_manifest`], then write it to `dir/manifest.json` (through a temporary file
/// and a rename).
pub fn write_manifest(dir: &Path, progress: &dyn Reporter) -> Result<Manifest> {
    let m = build_manifest(dir, progress)?;
    save_manifest(dir, &m)?;
    Ok(m)
}

/// After `index.bin` was rewritten in place (`tenfold slim`), bring the `index.bin`
/// entry of `dir/manifest.json` up to date. Only the index is hashed again: the packs
/// and dictionaries were not touched, and [`check_store`] still checks them. Without
/// this the old entry stays, and `manifest --check`, `serve` and `fetch` see an
/// `index.bin` that does not match. Returns false when the folder has no manifest.
pub fn refresh_index_entry(dir: &Path, progress: &dyn Reporter) -> Result<bool> {
    if !dir.join(MANIFEST_NAME).exists() {
        return Ok(false);
    }
    let mut m = read_manifest(dir)?;
    let path = dir.join("index.bin");
    let size = fs::metadata(&path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    let tracker = Tracker::new(progress, "manifest", size, 1);
    let (hash, read) = hash_file(&path, &tracker, "index.bin")?;
    ensure!(read == size, "{} changed while hashing", path.display());
    tracker.report(None);
    let entry = m
        .files
        .iter_mut()
        .find(|e| e.path == "index.bin")
        .context("manifest does not list index.bin")?;
    entry.size = size;
    entry.blake3 = to_hex(&hash);
    m.total_bytes = m
        .files
        .iter()
        .try_fold(0u64, |a, e| a.checked_add(e.size))
        .context("manifest sizes overflow")?;
    m.validate()?;
    save_manifest(dir, &m)?;
    Ok(true)
}

/// Write `m` to `dir/manifest.json` atomically.
pub fn save_manifest(dir: &Path, m: &Manifest) -> Result<()> {
    let tmp = dir.join(format!("{MANIFEST_NAME}.tmp"));
    let mut f = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    f.write_all(&m.to_json()?)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, dir.join(MANIFEST_NAME)).context("replace manifest.json")?;
    Ok(())
}

/// Read and validate `dir/manifest.json` (size-capped before reading).
pub fn read_manifest(dir: &Path) -> Result<Manifest> {
    let path = dir.join(MANIFEST_NAME);
    let f = File::open(&path).with_context(|| format!("open {}", path.display()))?;
    let mut bytes = Vec::new();
    f.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    Manifest::parse(&bytes).with_context(|| format!("in {}", path.display()))
}

/// One file that is not as the manifest says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub path: String,
    pub detail: String,
}

/// What [`check_store`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Files the manifest lists, and their bytes.
    pub files: u64,
    pub bytes: u64,
    /// Listed files that are present and match.
    pub ok: u64,
    /// Listed files that do not exist.
    pub missing: Vec<String>,
    /// Listed files that are shorter than listed, locked or unreadable: typically still
    /// being synced or downloaded. Run the check again later.
    pub incomplete: Vec<Problem>,
    /// Listed files with the wrong content or a size larger than listed.
    pub corrupt: Vec<Problem>,
    /// Files in the folder the manifest does not list (harmless: for example
    /// `index.prev` or a `.part` download).
    pub extra: Vec<String>,
}

impl CheckReport {
    /// Every listed file is present and correct.
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty() && self.incomplete.is_empty() && self.corrupt.is_empty()
    }
}

/// Check the store folder `dir` against its own `manifest.json`: every listed file
/// must exist with the listed size and BLAKE3. For a folder that arrived by some other
/// means than [`crate::fetch`] (a sync client, a copy). The manifest is treated as
/// untrusted ([`Manifest::parse`]). A file that cannot be opened or read (locked by a
/// sync client, for example) or is shorter than listed is reported as incomplete, not
/// as an error. Files are hashed in parallel; progress phase "check", cancel checked
/// per 1 MiB read. Returns `Err` only for a missing or invalid manifest, a cancel, or
/// a failure to list `dir`.
pub fn check_store(dir: &Path, progress: &dyn Reporter) -> Result<CheckReport> {
    let m = read_manifest(dir)?;
    let tracker = Tracker::new(progress, "check", m.total_bytes, m.total_files);
    let report = Mutex::new(CheckReport {
        files: m.total_files,
        bytes: m.total_bytes,
        ..CheckReport::default()
    });
    m.files.par_iter().try_for_each(|e| -> Result<()> {
        tracker.check()?;
        let verdict = check_one(dir, e, &tracker)?;
        tracker.add(0, 1, Some(&e.path));
        let mut r = report.lock().unwrap_or_else(|p| p.into_inner());
        match verdict {
            Verdict::Ok => r.ok += 1,
            Verdict::Missing => r.missing.push(e.path.clone()),
            Verdict::Incomplete(detail) => r.incomplete.push(Problem {
                path: e.path.clone(),
                detail,
            }),
            Verdict::Corrupt(detail) => r.corrupt.push(Problem {
                path: e.path.clone(),
                detail,
            }),
        }
        Ok(())
    })?;
    tracker.report(None);
    let mut r = report.into_inner().unwrap_or_else(|p| p.into_inner());
    let listed: HashSet<&str> = m.files.iter().map(|e| e.path.as_str()).collect();
    let mut all = Vec::new();
    list_files(dir, "", &mut all)?;
    r.extra = all
        .into_iter()
        .filter(|p| p != MANIFEST_NAME && !listed.contains(p.as_str()))
        .collect();
    r.missing.sort();
    r.incomplete.sort_by(|a, b| a.path.cmp(&b.path));
    r.corrupt.sort_by(|a, b| a.path.cmp(&b.path));
    r.extra.sort();
    Ok(r)
}

enum Verdict {
    Ok,
    Missing,
    Incomplete(String),
    Corrupt(String),
}

fn check_one(dir: &Path, e: &ManifestEntry, tracker: &Tracker) -> Result<Verdict> {
    let path = dir.join(&e.path);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Verdict::Missing),
        Err(err) => return Ok(Verdict::Incomplete(format!("cannot read: {err}"))),
    };
    if !meta.is_file() {
        return Ok(Verdict::Corrupt("not a regular file".into()));
    }
    if meta.len() < e.size {
        return Ok(Verdict::Incomplete(format!(
            "{} of {} bytes",
            meta.len(),
            e.size
        )));
    }
    if meta.len() > e.size {
        return Ok(Verdict::Corrupt(format!(
            "{} bytes, expected {}",
            meta.len(),
            e.size
        )));
    }
    match hash_file(&path, tracker, &e.path) {
        Ok((hash, read)) => {
            if read != e.size {
                tracker.sub_bytes(read);
                tracker.add(e.size, 0, None);
                return Ok(Verdict::Incomplete("changed while reading".into()));
            }
            if to_hex(&hash) == e.blake3 {
                Ok(Verdict::Ok)
            } else {
                Ok(Verdict::Corrupt("BLAKE3 does not match".into()))
            }
        }
        Err(err) if tenfold_store::is_cancelled(&err) => Err(err),
        Err(err) => Ok(Verdict::Incomplete(format!("cannot read: {err:#}"))),
    }
}

/// Every regular file under `dir/rel`, as `/`-separated paths. Links are not followed.
fn list_files(dir: &Path, rel: &str, out: &mut Vec<String>) -> Result<()> {
    let here: PathBuf = if rel.is_empty() {
        dir.to_path_buf()
    } else {
        dir.join(rel)
    };
    for entry in fs::read_dir(&here).with_context(|| format!("list {}", here.display()))? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            out.push(format!("{rel}/<non-UTF-8 name>"));
            continue;
        };
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let ft = entry.file_type()?;
        if ft.is_dir() {
            list_files(dir, &child, out)?;
        } else {
            out.push(child);
        }
    }
    Ok(())
}

/// BLAKE3 of the file at `path`, read 1 MiB at a time with a cancel check per read,
/// counting bytes in `tracker`. Returns the hash and the bytes read.
pub(crate) fn hash_file(path: &Path, tracker: &Tracker, name: &str) -> Result<([u8; 32], u64)> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        tracker.check()?;
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        hasher.update(&buf[..n]);
        total += n as u64;
        tracker.add(n as u64, 0, Some(name));
    }
    Ok((*hasher.finalize().as_bytes(), total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_paths() {
        for ok in [
            "index.bin",
            "packs/00000.pack",
            "packs/1234567890.pack",
            "dicts/00001.dict",
        ] {
            assert!(check_store_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/index.bin",
            "../index.bin",
            "packs/../index.bin",
            "packs/../../x.pack",
            "C:/packs/00000.pack",
            "C:packs/00000.pack",
            "packs\\00000.pack",
            "packs/0000.pack",
            "packs/00000.dict",
            "packs/00000.pack.part",
            "packs/sub/00000.pack",
            "index.prev",
            "manifest.json",
            "PACKS/00000.pack",
            "packs/-0000.pack",
            "packs/00000.pack/",
        ] {
            assert!(check_store_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parse_rejects_hostile_manifests() {
        let h = "0".repeat(64);
        let good = format!(
            r#"{{"format":"{FORMAT}","version":1,"total_files":1,"total_bytes":5,
            "files":[{{"path":"index.bin","size":5,"blake3":"{h}"}}]}}"#
        );
        assert!(Manifest::parse(good.as_bytes()).is_ok());
        let cases = [
            good.replace("index.bin", "../index.bin"),
            good.replace("\"version\":1", "\"version\":2"),
            good.replace(&h, &"G".repeat(64)),
            good.replace(&h, &"0".repeat(63)),
            good.replace("\"total_bytes\":5", "\"total_bytes\":6"),
            good.replace("\"size\":5", "\"size\":18446744073709551615")
                .replace("\"total_bytes\":5", "\"total_bytes\":18446744073709551615")
                .replace(
                    "}]}",
                    &format!(r#"}},{{"path":"packs/00000.pack","size":1,"blake3":"{h}"}}]}}"#),
                )
                .replace("\"total_files\":1", "\"total_files\":2"),
            good.replace(
                "}]}",
                &format!(r#"}},{{"path":"INDEX.BIN","size":0,"blake3":"{h}"}}]}}"#),
            ),
            good.replace("index.bin", "packs/00000.pack"),
            good.replace("\"format\"", "\"extra\":1,\"format\""),
            "[]".to_string(),
        ];
        for c in &cases {
            assert!(Manifest::parse(c.as_bytes()).is_err(), "{c}");
        }
        let huge = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
        assert!(Manifest::parse(&huge).is_err());
    }
}
