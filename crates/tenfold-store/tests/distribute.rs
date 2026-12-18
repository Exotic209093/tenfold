//! Exclude on ingest and repack, progress and cancel, resumable restore.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tenfold_store::order::Touch;
use tenfold_store::repack::{repack_with, verify_store_with};
use tenfold_store::{
    is_cancelled, scan, scan_excluding, Codec, Exclude, Order, Progress, Reporter, RestoreOptions,
    Store, WriteOptions, Writer,
};

fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

fn make_tree(root: &Path) {
    fs::create_dir_all(root.join("Game/Content")).unwrap();
    fs::create_dir_all(root.join("Saved/Config")).unwrap();
    fs::write(root.join("Game/Content/a.pak"), noise(300_000, 1)).unwrap();
    fs::write(root.join("Game/Content/b.txt"), b"text ".repeat(50_000)).unwrap();
    fs::write(root.join("Game/game.exe"), noise(100_000, 2)).unwrap();
    fs::write(root.join("Saved/Config/Game.ini"), b"[x]\nsecret=1\n").unwrap();
    fs::write(root.join("Saved/save1.sav"), noise(50_000, 3)).unwrap();
    fs::write(root.join("crash.LOG"), b"log").unwrap();
    fs::write(root.join("empty"), b"").unwrap();
}

fn opts() -> WriteOptions {
    WriteOptions {
        codec: Codec::Zstd(1),
        chunk_avg: 4096,
        block_size: 64 << 10,
        pack_size: 256 << 10,
        batch_bytes: 128 << 10,
    }
}

fn build(src: &Path, dir: &Path) -> Store {
    let (files, _) = scan(src, Order::Path).unwrap();
    let mut w = Writer::create(dir, opts()).unwrap();
    w.add_files(src, &files).unwrap();
    w.finish().unwrap();
    Store::open(dir).unwrap()
}

/// Records snapshots; cancels once `cancel_after` updates have been seen.
struct Probe {
    updates: AtomicU64,
    cancel_after: u64,
    last: Mutex<Option<Progress>>,
    cancel_now: AtomicBool,
    /// Cancel once `cancelled()` has been asked this many times.
    checks_left: AtomicU64,
}

impl Probe {
    fn new(cancel_after: u64) -> Self {
        Self {
            updates: AtomicU64::new(0),
            cancel_after,
            last: Mutex::new(None),
            cancel_now: AtomicBool::new(false),
            checks_left: AtomicU64::new(u64::MAX),
        }
    }
}

impl Reporter for Probe {
    fn update(&self, p: &Progress) {
        let n = self.updates.fetch_add(1, Ordering::Relaxed) + 1;
        if n >= self.cancel_after {
            self.cancel_now.store(true, Ordering::Relaxed);
        }
        *self.last.lock().unwrap() = Some(p.clone());
    }
    fn cancelled(&self) -> bool {
        let left = self.checks_left.load(Ordering::Relaxed);
        if left != u64::MAX && (left == 0 || self.checks_left.fetch_sub(1, Ordering::Relaxed) <= 1)
        {
            self.checks_left.store(0, Ordering::Relaxed);
            return true;
        }
        self.cancel_now.load(Ordering::Relaxed)
    }
}

#[test]
fn scan_excluding_counts_what_it_leaves_out() {
    let tmp = tempfile::tempdir().unwrap();
    make_tree(tmp.path());
    let ex = Exclude::new(&["saved", "*.log"]).unwrap();
    let s = scan_excluding(tmp.path(), Order::Path, &ex).unwrap();
    let names: Vec<&str> = s.files.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(
        names,
        [
            "Game/Content/a.pak",
            "Game/Content/b.txt",
            "Game/game.exe",
            "empty"
        ]
    );
    assert_eq!(s.excluded_files, 3);
    assert_eq!(s.excluded_bytes, 13 + 50_000 + 3);
    assert!(Exclude::new(&["a//b"]).is_err());
}

#[test]
fn ingest_reports_progress_and_finishes() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let (files, _) = scan(&src, Order::Path).unwrap();
    let probe = Arc::new(Probe::new(u64::MAX));
    let mut w = Writer::create(&tmp.path().join("s"), opts())
        .unwrap()
        .with_progress(probe.clone());
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();
    let last = probe.last.lock().unwrap().clone().unwrap();
    assert_eq!(last.phase, "ingest");
    assert_eq!(last.files_done, files.len() as u64);
    assert_eq!(last.bytes_done, last.bytes_total);
}

#[test]
fn cancelled_ingest_never_leaves_a_valid_store() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = tmp.path().join("s");
    // Cancels on the first snapshot, sent after the first file is prepared.
    let probe = Arc::new(Probe::new(1));
    let mut w = Writer::create(&dir, opts())
        .unwrap()
        .with_progress(probe.clone());
    let err = w.add_files(&src, &files).unwrap_err();
    assert!(is_cancelled(&err), "{err:#}");
    // A caller that ignores the error and finishes anyway gets no index.
    let err = w.finish().unwrap_err();
    assert!(is_cancelled(&err), "{err:#}");
    assert!(!dir.join("index.bin").exists());
    assert!(Store::open(&dir).is_err());
}

#[test]
fn resumed_restore_keeps_good_files_and_replaces_bad_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let store = build(&src, &tmp.path().join("s"));
    let dst = tmp.path().join("out");

    let r = store
        .restore_with(&dst, RestoreOptions::default(), &Probe::new(u64::MAX))
        .unwrap();
    assert_eq!((r.written, r.skipped, r.replaced), (7, 0, 0));
    assert!(!dst.join(".tenfold-restore").exists());
    // Without resume, a non-empty folder is refused.
    assert!(store.restore_all(&dst).is_err());

    // Damage: same size different bytes, truncated, deleted; plus an extra file.
    let mut pak = fs::read(dst.join("Game/Content/a.pak")).unwrap();
    pak[1000] ^= 1;
    fs::write(dst.join("Game/Content/a.pak"), &pak).unwrap();
    fs::write(dst.join("Game/game.exe"), b"partial").unwrap();
    fs::remove_file(dst.join("Saved/save1.sav")).unwrap();
    fs::write(dst.join("mine.txt"), b"keep me").unwrap();
    // A stale temporary from a crash is cleared.
    fs::create_dir_all(dst.join(".tenfold-restore")).unwrap();
    fs::write(dst.join(".tenfold-restore/3.part"), b"junk").unwrap();

    let r = store
        .restore_with(&dst, RestoreOptions { resume: true }, &Probe::new(u64::MAX))
        .unwrap();
    assert_eq!(r.skipped, 4);
    assert_eq!(r.replaced, 2);
    assert_eq!(r.written, 3);
    assert_eq!(fs::read(dst.join("mine.txt")).unwrap(), b"keep me");
    assert!(!dst.join(".tenfold-restore").exists());
    for (path, _) in walk(&src) {
        assert_eq!(
            fs::read(src.join(&path)).unwrap(),
            fs::read(dst.join(&path)).unwrap(),
            "{path}"
        );
    }
}

#[test]
fn cancelled_restore_leaves_only_complete_files_and_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    // Many files so the cancel lands part way.
    for i in 0..40 {
        fs::write(
            src.join(format!("Game/f{i:02}.bin")),
            noise(20_000, 100 + i),
        )
        .unwrap();
    }
    let store = build(&src, &tmp.path().join("s"));
    let dst = tmp.path().join("out");
    let err = store
        .restore_with(&dst, RestoreOptions::default(), &{
            let p = Probe::new(u64::MAX);
            p.checks_left.store(12, Ordering::Relaxed);
            p
        })
        .unwrap_err();
    assert!(is_cancelled(&err), "{err:#}");
    // Whatever is at a real path is complete and correct.
    let mut present = 0;
    for (path, _) in walk(&dst) {
        if path.starts_with(".tenfold-restore") {
            continue;
        }
        present += 1;
        assert_eq!(
            fs::read(src.join(&path)).unwrap(),
            fs::read(dst.join(&path)).unwrap(),
            "{path}"
        );
    }
    assert!(present < store.index().files.len(), "cancel came too late");
    let r = store
        .restore_with(&dst, RestoreOptions { resume: true }, &Probe::new(u64::MAX))
        .unwrap();
    assert_eq!(r.skipped as usize, present);
    assert_eq!(r.replaced, 0);
    assert_eq!((r.skipped + r.written) as usize, store.index().files.len());
}

#[test]
fn large_files_restore_and_verify_in_parts() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    // Over two 32 MiB parts, mostly compressible so the test stays quick.
    let mut big = Vec::with_capacity(70 << 20);
    for i in 0..70u64 {
        if i % 10 == 0 {
            big.extend_from_slice(&noise(1 << 20, i));
        } else {
            big.extend_from_slice(&format!("{i:08} ").repeat(1 << 17).as_bytes()[..1 << 20]);
        }
    }
    fs::write(src.join("big.bin"), &big).unwrap();
    let store = build(&src, &tmp.path().join("s"));
    let probe = Probe::new(u64::MAX);
    assert_eq!(verify_store_with(&store, &probe).unwrap(), 1);
    let last = probe.last.lock().unwrap().clone().unwrap();
    assert_eq!((last.phase, last.bytes_done), ("verify", big.len() as u64));

    let mut parts = 0;
    let mut buf = Vec::new();
    store
        .read_file_parts(0, &mut buf, |p| {
            assert!(p.len() <= (32 << 20) + (16 << 10));
            parts += 1;
            Ok(())
        })
        .unwrap();
    assert!(parts >= 3);

    let dst = tmp.path().join("out");
    store.restore_all(&dst).unwrap();
    assert_eq!(fs::read(dst.join("big.bin")).unwrap(), big);
}

#[test]
fn verify_can_be_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let store = build(&src, &tmp.path().join("s"));
    let probe = Probe::new(0);
    probe.cancel_now.store(true, Ordering::Relaxed);
    assert!(is_cancelled(
        &verify_store_with(&store, &probe).unwrap_err()
    ));
}

#[test]
fn repack_with_exclude_drops_the_data_physically() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    // Incompressible and unique: stored raw, so a byte search in the packs is meaningful.
    let secret = noise(200_000, 0xfeed);
    fs::write(src.join("Saved/secret.sav"), &secret).unwrap();
    let store = build(&src, &tmp.path().join("s"));
    let needle = &secret[100_000..100_064];
    assert!(
        packs_contain(&tmp.path().join("s"), needle),
        "setup: raw in source"
    );

    let ex = Exclude::new(&["Saved"]).unwrap();
    // A trace naming the excluded file must not pull it into the hot pass.
    let trace = vec![
        Touch {
            path: "Saved/secret.sav".into(),
            range: None,
        },
        Touch {
            path: "Game/game.exe".into(),
            range: None,
        },
    ];
    let dst = tmp.path().join("clean");
    let r = repack_with(&store, &dst, opts(), &trace, None, &ex, None).unwrap();
    assert_eq!(r.excluded_files, 3);
    assert_eq!(r.excluded_bytes, 13 + 50_000 + 200_000);
    assert_eq!(r.ingest.files, 5);
    assert!(!packs_contain(&dst, needle));
    let clean = Store::open(&dst).unwrap();
    assert!(clean.find("Saved/secret.sav").is_none());
    assert!(clean.find("Game/game.exe").is_some());
    assert_eq!(verify_store_with(&clean, &Probe::new(u64::MAX)).unwrap(), 5);
}

fn packs_contain(store: &Path, needle: &[u8]) -> bool {
    fs::read_dir(store.join("packs")).unwrap().any(|e| {
        let data = fs::read(e.unwrap().path()).unwrap();
        data.windows(needle.len()).any(|w| w == needle)
    })
}

/// (relative path, size) of every file under `root`.
fn walk(root: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            } else {
                let rel = e
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, e.metadata().unwrap().len()));
            }
        }
    }
    out
}
