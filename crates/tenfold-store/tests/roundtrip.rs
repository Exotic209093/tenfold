use std::fs;
use std::path::Path;

use tenfold_store::{
    clear_thread_caches, scan, Codec, Order, ReadMode, Store, WriteOptions, Writer,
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
    let text = b"fn main() { println!(\"tenfold\"); }\n".repeat(3000);
    let random = noise(700_000, 42);
    fs::create_dir_all(root.join("src/deep")).unwrap();
    fs::create_dir_all(root.join("copy")).unwrap();
    fs::write(root.join("src/main.rs"), &text).unwrap();
    fs::write(root.join("copy/main.rs"), &text).unwrap();
    fs::write(root.join("src/deep/blob.bin"), &random).unwrap();
    fs::write(root.join("copy/blob.bin"), &random).unwrap();
    fs::write(root.join("empty.txt"), b"").unwrap();
    fs::write(root.join("tiny.txt"), b"x").unwrap();
    // Larger than one 8 MiB read part, half compressible: exercises parallel parts.
    let mut big = Vec::with_capacity(20 << 20);
    for i in 0..20u64 {
        if i % 2 == 0 {
            big.extend_from_slice(&noise(1 << 20, i + 7));
        } else {
            big.extend_from_slice(&format!("section {i} ").repeat(200_000).as_bytes()[..1 << 20]);
        }
    }
    fs::write(root.join("big.dat"), &big).unwrap();
    // Shares a long prefix with blob.bin, so most of its chunks should dedup.
    let mut edited = random.clone();
    edited.extend_from_slice(b"appended tail");
    fs::write(root.join("src/edited.bin"), &edited).unwrap();
}

fn round_trip(codec: Codec, order: Order, block_size: usize) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src-tree");
    let store_dir = tmp.path().join("store");
    make_tree(&src);

    let (files, skipped) = scan(&src, order).unwrap();
    assert_eq!(skipped, 0);
    assert_eq!(files.len(), 8);

    let opts = WriteOptions {
        codec,
        chunk_avg: 4096,
        block_size,
        pack_size: 4 << 20,   // force several packs
        batch_bytes: 1 << 20, // force several batches
    };
    let mut w = Writer::create(&store_dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    let report = w.finish().unwrap();

    assert_eq!(report.files, 8);
    // Two copies of text and blob plus the edited blob: dedup must remove most of it.
    // ~1.5 MB of duplicate content (copies + edited blob) must be deduped.
    assert!(
        report.logical_bytes - report.unique_bytes > 1_200_000,
        "{report:?}"
    );
    assert!(report.stored_bytes < report.logical_bytes);
    assert!(report.raw_blocks > 0, "random data should be stored raw");

    let store = Store::open(&store_dir).unwrap();
    assert!(store.index().packs > 1);
    let mut buf = Vec::new();
    for (i, f) in store.index().files.iter().enumerate() {
        assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
        assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
    }
    assert!(store.find("src/deep/blob.bin").is_some());

    // Direct (unbuffered) reads must return identical bytes, including raw blocks.
    clear_thread_caches();
    for (i, f) in store.index().files.iter().enumerate() {
        store.read_file_with(i, &mut buf, ReadMode::Direct).unwrap();
        assert_eq!(
            buf,
            fs::read(src.join(&f.path)).unwrap(),
            "direct {}",
            f.path
        );
    }

    let out = tmp.path().join("restored");
    store.restore_all(&out).unwrap();
    for f in &files {
        assert_eq!(
            fs::read(out.join(&f.rel)).unwrap(),
            fs::read(src.join(&f.rel)).unwrap(),
            "{}",
            f.rel
        );
    }
}

#[test]
fn round_trip_zstd_by_extension() {
    round_trip(Codec::Zstd(3), Order::Extension, 64 * 1024);
}

#[test]
fn round_trip_lz4_by_path() {
    round_trip(Codec::Lz4, Order::Path, 16 * 1024);
}

#[test]
fn refuses_non_empty_store_dir() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("x"), b"x").unwrap();
    assert!(Writer::create(tmp.path(), WriteOptions::default()).is_err());
}

#[test]
fn rejects_corrupt_index() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("t");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"hello hello hello").unwrap();
    let dir = tmp.path().join("store");
    let mut w = Writer::create(&dir, WriteOptions::default()).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    let idx = dir.join("index.bin");
    let mut bytes = fs::read(&idx).unwrap();
    bytes.truncate(bytes.len() - 3);
    fs::write(&idx, bytes).unwrap();
    assert!(Store::open(&dir).is_err());
}

/// Many files read at once through the async reader pool must match mapped reads
/// byte for byte, with several parts per file and spans shared between threads.
#[test]
fn direct_parallel_matches_mapped() {
    use rayon::prelude::*;

    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src-tree");
    let store_dir = tmp.path().join("store");
    make_tree(&src);
    let (files, _) = scan(&src, Order::Path).unwrap();
    let opts = WriteOptions {
        codec: Codec::Zstd(1),
        chunk_avg: 4096,
        block_size: 32 * 1024,
        pack_size: 4 << 20,
        batch_bytes: 1 << 20,
    };
    let mut w = Writer::create(&store_dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    let store = Store::open(&store_dir).unwrap();
    let n = store.index().files.len();
    for _ in 0..3 {
        clear_thread_caches();
        (0..n)
            .into_par_iter()
            .map_init(
                || (Vec::new(), Vec::new()),
                |(direct, mapped), i| {
                    store.read_file_with(i, direct, ReadMode::Direct).unwrap();
                    store.read_file_with(i, mapped, ReadMode::Mapped).unwrap();
                    assert!(direct == mapped, "{}", store.index().files[i].path);
                },
            )
            .collect::<()>();
    }
}
