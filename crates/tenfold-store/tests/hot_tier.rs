//! Hot tier: the hot pass can use its own codec and block size; the rest of the store
//! keeps the writer's options.

use std::fs;
use std::path::Path;

use tenfold_store::codec::BlockCodec;
use tenfold_store::order::{parse_trace, Touch};
use tenfold_store::repack::repack_tiered;
use tenfold_store::{scan, Codec, IngestReport, Order, Store, WriteOptions, Writer};

const HOT_BLOCK: usize = 4096;
const COLD_BLOCK: usize = 32 * 1024;

/// Numbered text records: repeated phrases, so LZ4 and zstd both compress them, but no
/// two chunks are equal.
fn data(len: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 64);
    let mut i = 0u64;
    while out.len() < len {
        out.extend_from_slice(
            format!("record {i:08} of file {seed}: the quick brown fox jumps over\n").as_bytes(),
        );
        i += 1;
    }
    out.truncate(len);
    out
}

fn opts() -> WriteOptions {
    WriteOptions {
        codec: Codec::Zstd(3),
        chunk_avg: 1024,
        block_size: COLD_BLOCK,
        ..WriteOptions::default()
    }
}

fn source(dir: &Path) {
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("a.bin"), data(200_000, 1)).unwrap();
    fs::write(dir.join("sub/b.bin"), data(150_000, 2)).unwrap();
    fs::write(dir.join("c.bin"), data(90_000, 3)).unwrap();
}

fn trace() -> Vec<Touch> {
    parse_trace("a.bin\t0\t30000\nsub/b.bin\t60000\t20000\na.bin\t100000\t10000\n")
}

fn ingest(src: &Path, dir: &Path, tier: Option<(Codec, usize)>) -> IngestReport {
    let (files, _) = scan(src, Order::Path).unwrap();
    let mut w = Writer::create(dir, opts()).unwrap();
    if let Some((codec, block)) = tier {
        w = w.with_hot_tier(codec, block).unwrap();
    }
    w.add_hot_files(src, &files, &trace()).unwrap();
    w.add_files(src, &files).unwrap();
    w.finish().unwrap()
}

/// Hot blocks are LZ4 (or raw) and small; every later block is zstd (or raw).
fn check_tiers(store: &Store, r: &IngestReport) {
    let hot = r.hot_blocks as usize;
    let blocks = &store.index().blocks;
    assert!(hot > 1 && hot < blocks.len());
    for (i, b) in blocks.iter().enumerate() {
        if i < hot {
            assert!(
                matches!(b.codec, BlockCodec::Lz4 | BlockCodec::Raw),
                "hot block {i}"
            );
            // A block holds whole chunks: at most one chunk (4x the average) over.
            assert!(b.ulen as usize <= HOT_BLOCK + 4 * 1024, "hot block {i}");
        } else {
            assert!(
                matches!(b.codec, BlockCodec::Zstd | BlockCodec::Raw),
                "cold block {i}"
            );
        }
    }
    assert!(blocks[..hot].iter().any(|b| b.codec == BlockCodec::Lz4));
    assert!(blocks[hot..].iter().any(|b| b.codec == BlockCodec::Zstd));
    // The cold tier keeps its larger blocks.
    assert!(blocks[hot..]
        .iter()
        .any(|b| b.ulen as usize > HOT_BLOCK + 4 * 1024));
}

fn check_restores(store: &Store, src: &Path) {
    let mut buf = Vec::new();
    for (i, f) in store.index().files.iter().enumerate() {
        assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
        assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
    }
}

#[test]
fn hot_pass_uses_its_own_codec_and_block_size() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    source(&src);

    let tiered = tmp.path().join("tiered");
    let r = ingest(&src, &tiered, Some((Codec::Lz4, HOT_BLOCK)));
    let store = Store::open(&tiered).unwrap();
    check_tiers(&store, &r);
    check_restores(&store, &src);

    // Without a hot tier the same trace selects the same data, in the store's codec.
    let plain = tmp.path().join("plain");
    let p = ingest(&src, &plain, None);
    assert_eq!(p.hot_bytes, r.hot_bytes);
    let plain_store = Store::open(&plain).unwrap();
    assert!(plain_store
        .index()
        .blocks
        .iter()
        .all(|b| b.codec != BlockCodec::Lz4));
    check_restores(&plain_store, &src);
}

#[test]
fn repack_builds_both_tiers_from_a_store() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    source(&src);
    let first = tmp.path().join("first");
    ingest(&src, &first, None);

    let dst = tmp.path().join("tiered");
    let r = repack_tiered(
        &Store::open(&first).unwrap(),
        &dst,
        opts(),
        &trace(),
        Some((Codec::Lz4, HOT_BLOCK)),
    )
    .unwrap();
    let store = Store::open(&dst).unwrap();
    check_tiers(&store, &r);
    check_restores(&store, &src);
}

#[test]
fn hot_tier_options_are_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let w = Writer::create(&tmp.path().join("s"), opts()).unwrap();
    assert!(w.with_hot_tier(Codec::Lz4, 100).is_err());
    let w = Writer::create(&tmp.path().join("t"), opts()).unwrap();
    assert!(w.with_hot_tier(Codec::Lz4, 64 << 20).is_err());
}
