//! Free space, and how much a download or an install still needs.
//!
//! Both resume: files already in place (same size) need no room, and a download's
//! `.part` files have room already. A margin of 1% (at least 64 MB) stays free so the
//! drive is not filled to the last byte. An install also needs room for one more
//! copy of the largest file it may replace: a replaced file is written next to the old
//! one and only then moved over it.

use std::io;
use std::path::Path;

/// Bytes kept free on top of what is needed: 1% of it, at least 64 MiB.
pub fn margin(to_write: u64) -> u64 {
    (to_write / 100).max(64 << 20)
}

/// What a download or install of a set of files still needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Need {
    /// Size of all the files.
    pub total: u64,
    /// Bytes already in place (whole files of the right size, and partial downloads).
    pub present: u64,
    /// Bytes still to write.
    pub to_write: u64,
    /// Free space required to start: `to_write`, room to replace a file, and the margin.
    pub required: u64,
}

impl Need {
    pub fn fits(&self, free: u64) -> bool {
        free >= self.required
    }
}

/// What an install of `files` (relative path, size) into a folder needs, given the size
/// of whatever is at each path already (`existing`, None for nothing there).
pub fn install_need(files: &[(String, u64)], existing: impl Fn(&str) -> Option<u64>) -> Need {
    let mut n = Need::default();
    let mut largest_replaced = 0u64;
    for (path, size) in files {
        n.total = n.total.saturating_add(*size);
        match existing(path) {
            Some(len) if len == *size => {
                // Probably correct; if not, it is rewritten beside itself.
                n.present = n.present.saturating_add(*size);
                largest_replaced = largest_replaced.max(*size);
            }
            Some(len) => {
                n.to_write = n.to_write.saturating_add(*size);
                largest_replaced = largest_replaced.max(len);
            }
            None => n.to_write = n.to_write.saturating_add(*size),
        }
    }
    n.required = n
        .to_write
        .saturating_add(largest_replaced)
        .saturating_add(margin(n.to_write));
    n
}

/// What a download of `files` needs, given the size of a complete file at each path
/// (`existing`) and of its `.part` download (`partial`).
pub fn download_need(
    files: &[(String, u64)],
    existing: impl Fn(&str) -> Option<u64>,
    partial: impl Fn(&str) -> Option<u64>,
) -> Need {
    let mut n = Need::default();
    for (path, size) in files {
        n.total = n.total.saturating_add(*size);
        let have = if existing(path) == Some(*size) {
            *size
        } else {
            partial(path).unwrap_or(0).min(*size)
        };
        n.present = n.present.saturating_add(have);
        n.to_write = n.to_write.saturating_add(size - have);
    }
    n.required = n.to_write.saturating_add(margin(n.to_write));
    n
}

/// The size of the file at `dir/rel`, if a file is there.
pub fn file_len(dir: &Path, rel: &str) -> Option<u64> {
    std::fs::metadata(dir.join(rel))
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

/// Bytes free for this user on the drive that holds `path`, or that would hold it: the
/// nearest folder above it that exists is asked.
pub fn free_space(path: &Path) -> io::Result<u64> {
    let abs = std::path::absolute(path)?;
    let mut p = abs.as_path();
    loop {
        if p.exists() {
            return free_on(p);
        }
        p = p.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no existing folder above {}", path.display()),
            )
        })?;
    }
}

#[cfg(windows)]
fn free_on(p: &Path) -> io::Result<u64> {
    crate::win::free_space(p)
}

#[cfg(unix)]
fn free_on(p: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path has a NUL byte"))?;
    // SAFETY: statvfs writes into the zeroed struct we pass and reads the NUL-terminated
    // path, which lives until the call returns.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(widen(s.f_bavail).saturating_mul(widen(s.f_frsize)))
    }
}

/// The statvfs field types differ between platforms (u32 or u64).
#[cfg(unix)]
fn widen<T: Into<u64>>(n: T) -> u64 {
    n.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const MB: u64 = 1 << 20;

    fn files(v: &[(&str, u64)]) -> Vec<(String, u64)> {
        v.iter().map(|(p, s)| (p.to_string(), *s)).collect()
    }

    #[test]
    fn install_fresh_and_resumed() {
        let f = files(&[("a", 1000 * MB), ("b", 500 * MB), ("c", 10 * MB)]);
        let n = install_need(&f, |_| None);
        assert_eq!((n.total, n.present, n.to_write), (1510 * MB, 0, 1510 * MB));
        assert_eq!(n.required, 1510 * MB + 64 * MB);
        assert!(n.fits(n.required));
        assert!(!n.fits(n.required - 1));

        // "a" in place, "b" there with another size (replaced), "c" missing.
        let there: HashMap<&str, u64> = [("a", 1000 * MB), ("b", 200 * MB)].into();
        let n = install_need(&f, |p| there.get(p).copied());
        assert_eq!(n.present, 1000 * MB);
        assert_eq!(n.to_write, 510 * MB);
        // Room to rewrite "a" beside itself if its content differs.
        assert_eq!(n.required, 510 * MB + 1000 * MB + 64 * MB);
    }

    #[test]
    fn margin_scales() {
        assert_eq!(margin(0), 64 * MB);
        assert_eq!(margin(100_000 * MB), 1000 * MB);
    }

    #[test]
    fn download_counts_parts() {
        let f = files(&[("index.bin", 10 * MB), ("packs/00000.pack", 1000 * MB)]);
        let done: HashMap<&str, u64> = [("index.bin", 10 * MB)].into();
        let part: HashMap<&str, u64> = [("packs/00000.pack", 400 * MB)].into();
        let n = download_need(&f, |p| done.get(p).copied(), |p| part.get(p).copied());
        assert_eq!(n.present, 410 * MB);
        assert_eq!(n.to_write, 600 * MB);
        assert_eq!(n.required, 664 * MB);
        // A wrong-size complete file counts for nothing; an oversized part is capped.
        let n = download_need(&f, |_| Some(1), |_| Some(u64::MAX));
        assert_eq!(n.to_write, 0);
        let n = download_need(&f, |_| Some(1), |_| None);
        assert_eq!(n.to_write, 1010 * MB);
    }

    #[test]
    fn free_space_of_a_missing_folder() {
        let t = tempfile::tempdir().unwrap();
        let here = free_space(t.path()).unwrap();
        assert!(here > 0);
        let below = free_space(&t.path().join("not/yet/there")).unwrap();
        // Same drive; other programs may write in between, so only roughly equal.
        assert!(below.abs_diff(here) < 1 << 30, "{below} vs {here}");
        assert_eq!(file_len(t.path(), "x"), None);
        std::fs::write(t.path().join("x"), b"abc").unwrap();
        assert_eq!(file_len(t.path(), "x"), Some(3));
        assert_eq!(file_len(t.path(), "."), None);
    }
}
