//! Store management: repack, dedup report, access-order packing.

use std::fs;
use std::path::Path;

use tenfold_store::codec::BlockCodec;
use tenfold_store::dedup::dedup_report;
use tenfold_store::order::{apply_order, parse_order_file, procmon_paths};
use tenfold_store::repack::repack;
use tenfold_store::{scan, Codec, Order, Store, WriteOptions, Writer};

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

fn opts(codec: Codec, block_size: usize) -> WriteOptions {
    WriteOptions {
        codec,
        chunk_avg: 1024,
        block_size,
        pack_size: 1 << 20,
        batch_bytes: 256 << 10,
    }
}

fn ingest(src: &Path, store: &Path, o: WriteOptions, order: Order) {
    let (files, skipped) = scan(src, order).unwrap();
    assert_eq!(skipped, 0);
    let mut w = Writer::create(store, o).unwrap();
    w.add_files(src, &files).unwrap();
    w.finish().unwrap();
}

/// Mix of compressible text, incompressible noise, a duplicate and empty files.
fn make_mixed(root: &Path) {
    fs::create_dir_all(root.join("sub")).unwrap();
    let text = b"the quick brown fox jumps over the lazy dog\n".repeat(5000);
    fs::write(root.join("a.txt"), &text).unwrap();
    fs::write(root.join("sub/a_copy.txt"), &text).unwrap();
    fs::write(root.join("sub/noise.bin"), noise(300_000, 5)).unwrap();
    fs::write(root.join("empty"), b"").unwrap();
    fs::write(root.join("one"), b"1").unwrap();
}

#[test]
fn repack_changes_codec_and_block_size_and_preserves_files() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_mixed(&src);
    let hot = tmp.path().join("hot");
    ingest(&src, &hot, opts(Codec::Lz4, 16 * 1024), Order::Path);

    let hot_store = Store::open(&hot).unwrap();
    assert!(hot_store
        .index()
        .blocks
        .iter()
        .any(|b| b.codec == BlockCodec::Lz4));

    let cold = tmp.path().join("cold");
    let report = repack(&hot_store, &cold, opts(Codec::Zstd(9), 128 * 1024)).unwrap();
    assert_eq!(report.files, hot_store.index().files.len() as u64);

    let cold_store = Store::open(&cold).unwrap();
    let ci = cold_store.index();
    assert!(ci.blocks.iter().any(|b| b.codec == BlockCodec::Zstd));
    assert!(ci.blocks.iter().all(|b| b.codec != BlockCodec::Lz4));
    assert!(ci.blocks.len() < hot_store.index().blocks.len());
    // File order is preserved.
    let paths =
        |s: &Store| -> Vec<String> { s.index().files.iter().map(|f| f.path.clone()).collect() };
    assert_eq!(paths(&hot_store), paths(&cold_store));

    // Restore from the cold tier alone (no source folder) and compare bytes.
    let out = tmp.path().join("out");
    cold_store.restore_all(&out).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    assert_eq!(files.len(), 5);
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
fn repack_rejects_corrupt_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    // Stored raw, so a flipped byte decodes fine and only the BLAKE3 check can catch it.
    fs::write(src.join("noise.bin"), noise(100_000, 9)).unwrap();
    let hot = tmp.path().join("hot");
    ingest(&src, &hot, opts(Codec::Lz4, 64 * 1024), Order::Path);

    let pack = hot.join("packs/00000.pack");
    let mut bytes = fs::read(&pack).unwrap();
    bytes[1000] ^= 0xff;
    fs::write(&pack, bytes).unwrap();

    let hot_store = Store::open(&hot).unwrap();
    let err = repack(
        &hot_store,
        &tmp.path().join("cold"),
        opts(Codec::Zstd(3), 64 * 1024),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("hash"), "{err:#}");
}

#[test]
fn order_file_packs_files_in_listed_sequence() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("d")).unwrap();
    // Unique content per file so every file owns its own chunks.
    let names = ["a.bin", "b.bin", "c.bin", "d/e.bin", "d/f.bin", "z.txt"];
    for (i, n) in names.iter().enumerate() {
        fs::write(src.join(n), noise(40_000, i as u64 + 1)).unwrap();
    }
    let listed = parse_order_file("d/f.bin\r\nZ.TXT\nmissing.bin\n./c.bin\nd\\e.bin\n");

    let (files, _) = scan(&src, Order::Path).unwrap();
    let (files, unmatched) = apply_order(files, &listed);
    assert_eq!(unmatched, 1);
    let mut w = Writer::create(&tmp.path().join("store"), opts(Codec::Lz4, 16 * 1024)).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    let store = Store::open(&tmp.path().join("store")).unwrap();
    let idx = store.index();
    let order: Vec<&str> = idx.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        order,
        ["d/f.bin", "z.txt", "c.bin", "d/e.bin", "a.bin", "b.bin"]
    );
    // Physically sequential: each file's blocks never precede the previous file's.
    let span = |i: usize| {
        let blocks = idx.files[i]
            .chunks
            .iter()
            .map(|&c| idx.chunks[c as usize].block);
        (blocks.clone().min().unwrap(), blocks.max().unwrap())
    };
    for i in 1..idx.files.len() {
        assert!(
            span(i - 1).1 <= span(i).0,
            "file {i} starts before {}",
            i - 1
        );
    }
}

#[test]
fn procmon_export_feeds_order_file() {
    let csv = "\"Operation\",\"Path\"\n\
\"ReadFile\",\"C:\\G\\b.pak\"\n\
\"CreateFile\",\"C:\\G\\a.pak\"\n\
\"ReadFile\",\"C:\\G\\b.pak\"\n";
    assert_eq!(procmon_paths(csv, "C:\\G").unwrap(), ["b.pak", "a.pak"]);
}

#[test]
fn dedup_report_counts_on_synthetic_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let big = noise(120_000, 11);
    for n in ["a.bin", "b.bin", "c.bin"] {
        fs::write(src.join(n), &big).unwrap();
    }
    let small = noise(60_000, 22);
    let mut edited = small.clone();
    edited.extend_from_slice(b"tail");
    fs::write(src.join("d.bin"), &small).unwrap();
    fs::write(src.join("e.bin"), &edited).unwrap();
    fs::write(src.join("unique.bin"), noise(30_000, 33)).unwrap();
    fs::write(src.join("empty1"), b"").unwrap();
    fs::write(src.join("empty2"), b"").unwrap();
    let store_dir = tmp.path().join("store");
    ingest(&src, &store_dir, opts(Codec::Lz4, 32 * 1024), Order::Path);

    let store = Store::open(&store_dir).unwrap();
    let r = dedup_report(store.index(), 5, 0.5);

    assert_eq!(r.files, 8);
    assert_eq!(r.duplicate_groups, 1);
    assert_eq!(r.duplicate_files, 2);
    assert_eq!(r.duplicate_file_bytes, 2 * 120_000);
    assert_eq!(r.top_groups.len(), 1);
    assert_eq!(r.top_groups[0].paths, ["a.bin", "b.bin", "c.bin"]);
    assert_eq!(r.top_groups[0].wasted_bytes(), 240_000);

    // Unique chunk bytes: the big file once, d/e share all but the tail chunk, unique once.
    let logical = 3 * 120_000 + 60_000 + 60_004 + 30_000;
    assert_eq!(r.logical_bytes, logical);
    assert_eq!(r.chunk_saved_bytes, logical - r.unique_chunk_bytes);
    assert!(r.unique_chunk_bytes < 120_000 + 60_004 + 30_000 + 8 * 1024);
    assert_eq!(
        r.partial_saved_bytes,
        r.chunk_saved_bytes - r.duplicate_file_bytes
    );
    assert!(r.partial_saved_bytes > 50_000, "{r:?}");

    // d and e are near-duplicates of each other; the exact copies and empties are not.
    assert_eq!(r.near_duplicate_count, 2);
    let e = r
        .near_duplicates
        .iter()
        .find(|n| n.path == "e.bin")
        .unwrap();
    assert_eq!(e.partner, "d.bin");
    assert!(e.share() > 0.8, "{}", e.share());
    assert!(r.near_duplicates.iter().all(|n| n.path != "unique.bin"));
}
