//! Incremental `update` and `gc`: every file round-trips, nothing is rewritten without a
//! reason, a crash leaves the old store valid, and corrupt inputs fail without panicking.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tenfold_store::gc::{gc, GcOptions};
use tenfold_store::index::Index;
use tenfold_store::unreal::transform::Choice;
use tenfold_store::update::{update, UpdateOptions};
use tenfold_store::{scan, Order, Store, WriteOptions, Writer};

type Snapshot = BTreeMap<String, Vec<u8>>;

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

fn write_opts() -> WriteOptions {
    WriteOptions {
        chunk_avg: 4096,
        block_size: 64 * 1024,
        pack_size: 128 * 1024,
        ..WriteOptions::default()
    }
}

fn update_opts() -> UpdateOptions {
    UpdateOptions {
        write: write_opts(),
        unreal: Choice::Off,
    }
}

/// Write `data` to `path` with a distinct mtime, so size+mtime can tell edits apart even
/// when the clock is coarse.
fn put(path: &Path, data: &[u8]) {
    static TICK: AtomicU64 = AtomicU64::new(1);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
    let t = UNIX_EPOCH + Duration::from_secs(1_000_000_000 + TICK.fetch_add(1, Ordering::Relaxed));
    set_mtime(path, t);
}

fn set_mtime(path: &Path, t: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn make_tree(src: &Path) {
    put(&src.join("a.bin"), &noise(300_000, 1));
    put(
        &src.join("b.txt"),
        &b"hello tenfold update\n".repeat(20_000),
    );
    put(&src.join("c.bin"), &noise(250_000, 3));
    put(&src.join("d.bin"), &noise(200_000, 4));
    put(&src.join("sub/e.bin"), &noise(150_000, 5));
    put(&src.join("empty.txt"), b"");
}

fn ingest(src: &Path, store: &Path) {
    let (files, skipped) = scan(src, Order::Path).unwrap();
    assert_eq!(skipped, 0);
    let mut w = Writer::create(store, write_opts()).unwrap();
    w.add_files(src, &files).unwrap();
    w.finish().unwrap();
}

fn snapshot(src: &Path) -> Snapshot {
    let (files, _) = scan(src, Order::Path).unwrap();
    files
        .into_iter()
        .map(|f| {
            let data = fs::read(src.join(&f.rel)).unwrap();
            (f.rel, data)
        })
        .collect()
}

/// The store holds exactly the files of `expected`, byte for byte.
fn assert_store_matches(store: &Path, expected: &Snapshot) {
    let s = Store::open(store).unwrap();
    let files = &s.index().files;
    assert_eq!(files.len(), expected.len());
    let mut buf = Vec::new();
    for (path, data) in expected {
        let i = s.find(path).unwrap_or_else(|| panic!("{path} missing"));
        s.read_file_into(i, &mut buf).unwrap();
        assert!(buf == *data, "{path} differs");
        assert!(s.verify_file(i, &mut buf).unwrap());
    }
}

fn pack_files(store: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(store.join("packs"))
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn setup() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let store = tmp.path().join("store");
    make_tree(&src);
    ingest(&src, &store);
    (tmp, src, store)
}

/// Edit the tree: append to a, add f, delete c, rename d to d2.
fn patch(src: &Path) -> usize {
    let mut a = fs::read(src.join("a.bin")).unwrap();
    a.extend_from_slice(&noise(1000, 99));
    put(&src.join("a.bin"), &a);
    let f = noise(20_000, 6);
    put(&src.join("f.bin"), &f);
    fs::remove_file(src.join("c.bin")).unwrap();
    let d = fs::read(src.join("d.bin")).unwrap();
    fs::remove_file(src.join("d.bin")).unwrap();
    put(&src.join("d2.bin"), &d);
    f.len()
}

#[test]
fn modify_add_delete_rename_round_trip() {
    let (_tmp, src, store) = setup();
    let logical: u64 = snapshot(&src).values().map(|d| d.len() as u64).sum();
    let f_len = patch(&src);

    let r = update(&store, &src, update_opts()).unwrap();
    assert!(r.committed);
    assert_eq!(
        (r.modified, r.added, r.removed, r.unchanged),
        (1, 2, 2, 3),
        "{r:?}"
    );
    assert_eq!(r.files, 6);
    // Only the appended tail (a few chunks) and f.bin are new; the renamed file dedups.
    assert!(r.new_unique_bytes >= f_len as u64, "{r:?}");
    assert!(r.new_unique_bytes < f_len as u64 + 40_000, "{r:?}");
    assert!(r.new_unique_bytes < logical / 10, "{r:?}");
    // The unchanged files with matching size+mtime were not read.
    assert!(r.bytes_reread < logical, "{r:?}");
    assert!(!store.join("index.prev").exists());

    assert_store_matches(&store, &snapshot(&src));
}

#[test]
fn update_without_changes_writes_nothing() {
    let (_tmp, src, store) = setup();
    let index = fs::read(store.join("index.bin")).unwrap();
    let packs = pack_files(&store);

    let r = update(&store, &src, update_opts()).unwrap();
    assert!(!r.committed, "{r:?}");
    assert_eq!(
        (
            r.modified,
            r.added,
            r.removed,
            r.bytes_reread,
            r.new_pack_bytes
        ),
        (0, 0, 0, 0, 0)
    );
    assert_eq!(fs::read(store.join("index.bin")).unwrap(), index);
    assert_eq!(pack_files(&store), packs);
}

#[test]
fn touched_file_is_confirmed_by_hash_and_adds_no_data() {
    let (_tmp, src, store) = setup();
    let packs = pack_files(&store);
    // Same bytes, new mtime: the hash confirms it is unchanged.
    let data = fs::read(src.join("a.bin")).unwrap();
    put(&src.join("a.bin"), &data);

    let r = update(&store, &src, update_opts()).unwrap();
    assert_eq!((r.modified, r.added, r.removed), (0, 0, 0));
    assert_eq!(r.bytes_reread, data.len() as u64);
    assert_eq!((r.new_pack_bytes, r.new_blocks), (0, 0));
    assert!(r.committed, "mtime refresh is written");
    assert_eq!(pack_files(&store), packs);
    assert_store_matches(&store, &snapshot(&src));

    // And the refreshed mtime means the next run reads nothing.
    let r = update(&store, &src, update_opts()).unwrap();
    assert_eq!((r.bytes_reread, r.committed), (0, false));
}

#[test]
fn index_without_mtimes_is_hashed_then_upgraded() {
    let (_tmp, src, store) = setup();
    let mut index = Index::decode(&fs::read(store.join("index.bin")).unwrap()).unwrap();
    for f in &mut index.files {
        f.mtime = 0;
    }
    let mut buf = Vec::new();
    index.encode(&mut buf).unwrap();
    fs::write(store.join("index.bin"), buf).unwrap();

    let logical: u64 = snapshot(&src).values().map(|d| d.len() as u64).sum();
    let r = update(&store, &src, update_opts()).unwrap();
    assert_eq!(r.bytes_reread, logical);
    assert_eq!((r.new_pack_bytes, r.modified, r.added), (0, 0, 0));
    let r = update(&store, &src, update_opts()).unwrap();
    assert_eq!((r.bytes_reread, r.committed), (0, false));
}

#[test]
fn crash_between_pack_write_and_index_replace() {
    let (_tmp, src, store) = setup();
    let old = snapshot(&src);
    let old_index = fs::read(store.join("index.bin")).unwrap();
    let old_packs = pack_files(&store);
    patch(&src);
    let new = snapshot(&src);

    update(&store, &src, update_opts()).unwrap();
    // State after a crash: new packs are on disk, a half-written index.tmp and a stale
    // index.prev exist, but index.bin is still the old one.
    fs::write(store.join("index.bin"), &old_index).unwrap();
    fs::write(store.join("index.tmp"), &old_index[..old_index.len() / 2]).unwrap();
    fs::write(store.join("index.prev"), b"stale").unwrap();
    assert!(pack_files(&store).len() > old_packs.len());

    // The store still serves the old data, and old packs were never touched.
    assert_store_matches(&store, &old);
    let packs = pack_files(&store);
    for (name, data) in &old_packs {
        assert_eq!(&packs[name], data, "{name} was modified");
    }

    // Re-running the update completes it, overwriting the orphan packs.
    let r = update(&store, &src, update_opts()).unwrap();
    assert!(r.committed);
    assert_store_matches(&store, &new);
    assert!(!store.join("index.prev").exists());
}

#[test]
fn gc_reclaims_space_and_keeps_files() {
    let (_tmp, src, store) = setup();
    fs::remove_file(src.join("a.bin")).unwrap();
    fs::remove_file(src.join("c.bin")).unwrap();
    fs::remove_file(src.join("sub/e.bin")).unwrap();
    update(&store, &src, update_opts()).unwrap();
    let expected = snapshot(&src);
    assert_store_matches(&store, &expected);
    let before = pack_files(&store).values().map(|p| p.len()).sum::<usize>();

    let r = gc(
        &store,
        GcOptions {
            pack_size: 128 * 1024,
            ..GcOptions::default()
        },
    )
    .unwrap();
    assert!(r.packs_rewritten > 0, "{r:?}");
    assert!(r.blocks_dropped > 0, "{r:?}");
    assert_eq!(r.files_verified, expected.len() as u64);
    assert_eq!(r.bytes_before, before as u64);
    assert!(r.bytes_after < r.bytes_before / 2, "{r:?}");
    assert!(!store.join("index.prev").exists());
    assert_store_matches(&store, &expected);

    // Nothing left to collect; and updating a store with pack-number holes works.
    let again = gc(&store, GcOptions::default()).unwrap();
    assert_eq!(again.packs_rewritten, 0);
    put(&src.join("g.bin"), &noise(100_000, 7));
    update(&store, &src, update_opts()).unwrap();
    assert_store_matches(&store, &snapshot(&src));
}

#[test]
fn corrupt_inputs_fail_without_panicking() {
    let (_tmp, src, store) = setup();
    fs::remove_file(src.join("c.bin")).unwrap();
    update(&store, &src, update_opts()).unwrap();

    // A corrupt index.prev is just overwritten by the next commit.
    fs::write(store.join("index.prev"), noise(500, 8)).unwrap();
    put(&src.join("h.bin"), &noise(50_000, 9));
    update(&store, &src, update_opts()).unwrap();
    assert_store_matches(&store, &snapshot(&src));

    // Flipped bytes in the packs: gc must notice, roll back and leave the store as is.
    fs::remove_file(src.join("a.bin")).unwrap();
    update(&store, &src, update_opts()).unwrap();
    let index = fs::read(store.join("index.bin")).unwrap();
    let originals = pack_files(&store);
    for (name, data) in &originals {
        let mut data = data.clone();
        for i in (0..data.len()).step_by(4096) {
            data[i] ^= 0xff;
        }
        fs::write(store.join("packs").join(name), data).unwrap();
    }
    assert!(gc(&store, GcOptions::default()).is_err());
    assert_eq!(fs::read(store.join("index.bin")).unwrap(), index);
    assert!(!store.join("index.prev").exists());
    for (name, data) in &originals {
        fs::write(store.join("packs").join(name), data).unwrap();
    }
    let pack0 = store.join("packs/00000.pack");

    // Truncated pack, truncated and garbage index: errors, never panics.
    let pack = fs::read(&pack0).unwrap();
    fs::write(&pack0, &pack[..pack.len() / 2]).unwrap();
    assert!(update(&store, &src, update_opts()).is_err());
    assert!(gc(&store, GcOptions::default()).is_err());
    fs::write(&pack0, &pack).unwrap();
    for bad in [
        index[..index.len() / 2].to_vec(),
        noise(300, 10),
        Vec::new(),
    ] {
        fs::write(store.join("index.bin"), bad).unwrap();
        assert!(update(&store, &src, update_opts()).is_err());
        assert!(gc(&store, GcOptions::default()).is_err());
    }
    fs::write(store.join("index.bin"), &index).unwrap();
    assert_store_matches(&store, &snapshot(&src));
}

#[test]
fn unlistable_source_is_refused() {
    let (_tmp, src, store) = setup();
    let gone = src.join("nope");
    assert!(update(&store, &gone, update_opts()).is_err());
}

#[test]
fn slim_store_refuses_update_but_reads_and_collects_garbage() {
    let (_tmp, src, store) = setup();
    fs::remove_file(src.join("a.bin")).unwrap();
    fs::remove_file(src.join("c.bin")).unwrap();
    update(&store, &src, update_opts()).unwrap();
    let expected = snapshot(&src);
    let before = fs::metadata(store.join("index.bin")).unwrap().len();

    let r = tenfold_store::slim::make_slim(&store, true).unwrap();
    assert!(!r.already_slim);
    assert_eq!(r.files_verified, expected.len() as u64);
    assert_eq!(r.bytes_before, before);
    assert!(r.bytes_after < before, "{r:?}");
    assert!(!store.join("index.prev").exists());
    assert!(!store.join("index.tmp").exists());
    assert!(Store::open(&store).unwrap().index().slim);
    assert_store_matches(&store, &expected);
    let again = tenfold_store::slim::make_slim(&store, false).unwrap();
    assert!(again.already_slim);

    // Matching new data against stored chunks needs their hashes: refused, untouched.
    let packs = pack_files(&store);
    let index = fs::read(store.join("index.bin")).unwrap();
    put(&src.join("g.bin"), &noise(10_000, 8));
    let err = update(&store, &src, update_opts()).unwrap_err().to_string();
    assert!(err.contains("slim"), "{err}");
    assert_eq!(pack_files(&store), packs);
    assert_eq!(fs::read(store.join("index.bin")).unwrap(), index);

    // gc does not need the hashes, and the store stays slim.
    let r = gc(
        &store,
        GcOptions {
            pack_size: 128 * 1024,
            ..GcOptions::default()
        },
    )
    .unwrap();
    assert!(r.packs_rewritten > 0, "{r:?}");
    assert!(Store::open(&store).unwrap().index().slim);
    assert_store_matches(&store, &expected);
}
