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
