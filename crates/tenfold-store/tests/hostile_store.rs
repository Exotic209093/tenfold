//! A store is untrusted input. These indexes pass `Store::open` validation but describe
//! more data than any machine holds; reading must return an error, not abort.
//! (Kept apart from `fuzz_corrupt.rs`, whose allocation guard would abort first.)

use std::fs;

use tenfold_store::index::Index;
use tenfold_store::{scan, Codec, Order, Store, WriteOptions, Writer};

#[test]
fn reading_a_file_larger_than_memory_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"hello tenfold ".repeat(2000)).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = tmp.path().join("store");
    let opts = WriteOptions {
        codec: Codec::Zstd(3),
        ..WriteOptions::default()
    };
    let mut w = Writer::create(&dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    // One 16 MiB chunk of one block, listed 4 Mi times: a 64 TiB file from a ~16 MiB index.
    const BLOCK: u32 = 16 << 20;
    const REPEATS: usize = 4 << 20;
    let mut index = Index::decode(&fs::read(dir.join("index.bin")).unwrap()).unwrap();
    index.blocks[0].ulen = BLOCK;
    index.chunks[0].offset = 0;
    index.chunks[0].len = BLOCK;
    index.chunks.truncate(1);
    index.chunk_hashes.truncate(1);
    index.files.truncate(1);
    index.files[0].chunks = vec![0; REPEATS];
    index.files[0].size = u64::from(BLOCK) * REPEATS as u64;
    let mut buf = Vec::new();
    index.encode(&mut buf).unwrap();
    fs::write(dir.join("index.bin"), buf).unwrap();

    let store = Store::open(&dir).expect("structurally valid");
    let mut out = Vec::new();
    assert!(store.read_file_into(0, &mut out).is_err());
    assert!(store.read_file_into(1, &mut out).is_err(), "no such file");
}

#[test]
#[should_panic(expected = "overflows usize")]
fn aligned_buffer_size_overflow_panics_instead_of_wrapping() {
    // The size used to wrap to 0 in release builds, and `alloc_zeroed` of a zero-size
    // layout is undefined behaviour.
    let _ = tenfold_store::io::AlignedBuf::new(usize::MAX - 10);
}

/// Build a two-file store, then rewrite its index with `rename` applied to the paths.
fn store_with_paths(dir: &std::path::Path, rename: impl Fn(&mut Vec<String>)) {
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"first file").unwrap();
    fs::write(src.join("b.txt"), b"second file").unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let store = dir.join("store");
    let mut w = Writer::create(&store, WriteOptions::default()).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();
    let mut index = Index::decode(&fs::read(store.join("index.bin")).unwrap()).unwrap();
    let mut paths: Vec<String> = index.files.iter().map(|f| f.path.clone()).collect();
    rename(&mut paths);
    for (f, p) in index.files.iter_mut().zip(paths) {
        f.path = p;
    }
    let mut buf = Vec::new();
    index.encode(&mut buf).unwrap();
    fs::write(store.join("index.bin"), buf).unwrap();
}

#[test]
fn restore_never_writes_outside_the_destination() {
    for bad in [
        "../escape.txt",
        "x/../../escape.txt",
        "/abs.txt",
        "C:/drive.txt",
        "a\\..\\b",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        store_with_paths(tmp.path(), |p| p[0] = bad.to_string());
        // Validation at open refuses the store, so nothing can be restored from it.
        assert!(Store::open(&tmp.path().join("store")).is_err(), "{bad}");
        assert!(!tmp.path().join("escape.txt").exists());
    }
}

#[test]
fn restore_refuses_a_path_inside_its_temporary_folder() {
    let tmp = tempfile::tempdir().unwrap();
    store_with_paths(tmp.path(), |p| p[0] = ".tenfold-restore/0.part".to_string());
    let store = Store::open(&tmp.path().join("store")).unwrap();
    let dst = tmp.path().join("out");
    assert!(store.restore_all(&dst).is_err());
}

#[cfg(unix)]
#[test]
fn resumed_restore_refuses_to_write_through_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    store_with_paths(tmp.path(), |p| p[0] = "dir/a.txt".to_string());
    let store = Store::open(&tmp.path().join("store")).unwrap();
    let dst = tmp.path().join("out");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&dst).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, dst.join("dir")).unwrap();
    let opts = tenfold_store::RestoreOptions { resume: true };
    assert!(store
        .restore_with(&dst, opts, &tenfold_store::NoProgress)
        .is_err());
    assert!(!outside.join("a.txt").exists());
}

#[test]
fn slim_index_describing_more_than_memory_opens_and_reads_as_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"hello tenfold ".repeat(2000)).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = tmp.path().join("store");
    let mut w = Writer::create(&dir, WriteOptions::default())
        .unwrap()
        .with_slim_index(true);
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    // The same 64 TiB file as above, in a slim index: the chunk list of 4 Mi repeats
    // codes to a few bytes, so the index file stays tiny.
    const BLOCK: u32 = 16 << 20;
    const REPEATS: usize = 4 << 20;
    let mut index = Index::decode(&fs::read(dir.join("index.bin")).unwrap()).unwrap();
    assert!(index.slim);
    index.blocks[0].ulen = BLOCK;
    index.chunks.truncate(1);
    index.chunks[0].offset = 0;
    index.chunks[0].len = BLOCK;
    index.files[0].chunks = vec![0; REPEATS];
    index.files[0].size = u64::from(BLOCK) * REPEATS as u64;
    let mut buf = Vec::new();
    index.encode(&mut buf).unwrap();
    assert!(buf.len() < 64 << 10, "{} bytes", buf.len());
    fs::write(dir.join("index.bin"), buf).unwrap();

    let store = Store::open(&dir).expect("structurally valid");
    let mut out = Vec::new();
    assert!(store.read_file_into(0, &mut out).is_err());
}

#[test]
fn slim_index_frame_that_expands_past_its_claim_is_refused() {
    // A frame of 256 MiB of zeros is a few KiB: claiming that length is refused before
    // decoding, and claiming less stops decoding at the claim.
    let zeros = vec![0u8; 256 << 20];
    let frame = zstd::bulk::compress(&zeros, 19).unwrap();
    drop(zeros);
    assert!(frame.len() < 64 << 10);
    for claim in [256u64 << 20, 1 << 20, 0] {
        let mut buf = tenfold_store::index::MAGIC_SLIM.to_vec();
        buf.extend_from_slice(&claim.to_le_bytes());
        buf.extend_from_slice(&frame);
        assert!(Index::decode(&buf).is_err(), "claim {claim}");
    }
    // Not a zstd frame at all.
    let mut buf = tenfold_store::index::MAGIC_SLIM.to_vec();
    buf.extend_from_slice(&100u64.to_le_bytes());
    buf.extend_from_slice(&[0x55; 200]);
    assert!(Index::decode(&buf).is_err());
}

#[test]
fn slim_index_with_escaping_paths_is_refused() {
    for bad in ["../escape.txt", "/abs.txt", "C:/drive.txt"] {
        let tmp = tempfile::tempdir().unwrap();
        store_with_paths(tmp.path(), |p| p[0] = bad.to_string());
        let store = tmp.path().join("store");
        let mut index = Index::decode(&fs::read(store.join("index.bin")).unwrap()).unwrap();
        index.make_slim();
        let mut buf = Vec::new();
        index.encode(&mut buf).unwrap();
        fs::write(store.join("index.bin"), buf).unwrap();
        assert!(Store::open(&store).is_err(), "{bad}");
    }
}
