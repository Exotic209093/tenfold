//! Property tests: every codec path round-trips arbitrary and structured data, the index
//! format round-trips, and a store written then read returns the original bytes with
//! duplicate content stored once.

use std::collections::HashSet;
use std::fs;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;

use tenfold_store::codec::{self, BlockCodec};
use tenfold_store::dict::{Dict, DictSet, MAX_DICT_LEN};
use tenfold_store::index::{BlockEntry, ChunkEntry, DictEntry, FileEntry, Index};
use tenfold_store::tfz::{self, filter};
use tenfold_store::{
    clear_thread_caches, scan, Codec, Order, ReadMode, Store, WriteOptions, Writer,
};

const MAX_BLOCK_LEN: usize = 256 * 1024;

fn words() -> Vec<&'static str> {
    vec![
        "record", "value", "name", "item", "0", "17", "4096", "fn", "let", "mut", "{", "}", "=",
        "\n", "tenfold", "block", "the", "of",
    ]
}

/// One slice of a structured block: runs, repeats, strided numbers, text, noise.
fn segment() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        (any::<u8>(), 1usize..4096).prop_map(|(b, n)| vec![b; n]),
        (vec(any::<u8>(), 1..64), 2usize..200).prop_map(|(p, reps)| p
            .iter()
            .copied()
            .cycle()
            .take(p.len() * reps)
            .collect()),
        (any::<u16>(), 0u16..8, 1usize..4096).prop_map(|(start, step, n)| {
            (0..n)
                .flat_map(|i| {
                    start
                        .wrapping_add(step.wrapping_mul(i as u16))
                        .to_le_bytes()
                })
                .collect()
        }),
        (
            any::<u32>(),
            0u32..100,
            1usize..2048,
            vec(any::<u8>(), 0..8)
        )
            .prop_map(|(start, step, n, extra)| {
                (0..n)
                    .flat_map(|i| {
                        let mut rec = start
                            .wrapping_add(step.wrapping_mul(i as u32))
                            .to_le_bytes()
                            .to_vec();
                        rec.extend_from_slice(&extra);
                        rec
                    })
                    .collect()
            }),
        vec(select(words()), 1..300).prop_map(|w| w.join(" ").into_bytes()),
        vec(any::<u8>(), 1..2048),
        // A far repeat: the same block twice with noise in between.
        (vec(any::<u8>(), 16..512), vec(any::<u8>(), 0..4096)).prop_map(|(a, noise)| {
            let mut v = a.clone();
            v.extend_from_slice(&noise);
            v.extend_from_slice(&a);
            v
        }),
    ]
}

/// A block of up to 256 KiB made of several structured segments.
fn structured() -> impl Strategy<Value = Vec<u8>> {
    vec(segment(), 1..24).prop_map(|segs| {
        let mut v: Vec<u8> = segs.concat();
        v.truncate(MAX_BLOCK_LEN);
        v
    })
}

fn tfz_round_trip(data: &[u8], level: u8) {
    let enc = tfz::compress(data, level);
    let mut out = vec![0u8; data.len()];
    tfz::decompress(&enc, &mut out).unwrap_or_else(|e| panic!("level {level}: {e}"));
    assert_eq!(out, data, "level {level}");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn tfz_round_trips_arbitrary_bytes(
        level in 1u8..=9,
        data in vec(any::<u8>(), 0..MAX_BLOCK_LEN),
    ) {
        tfz_round_trip(&data, level);
    }

    #[test]
    fn tfz_round_trips_structured_blocks(level in 1u8..=9, data in structured()) {
        tfz_round_trip(&data, level);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// A block compressed with a dictionary decodes with it, whether or not the block
    /// ends up using the dictionary, and the result is never larger than without one.
    #[test]
    fn tfz_dict_round_trips(
        level in 1u8..=9,
        mut dict in structured(),
        data in prop_oneof![structured(), vec(any::<u8>(), 0..300)],
        overlap in any::<bool>(),
        cut in any::<prop::sample::Index>(),
    ) {
        dict.truncate(64 * 1024);
        let dict = Dict::new(dict).unwrap();
        let mut data = data;
        if overlap {
            // Make the block resemble the dictionary so matches reach into it.
            let d = dict.as_bytes();
            let a = cut.index(d.len());
            data.splice(0..0, d[a..(a + 2000).min(d.len())].iter().copied());
            data.truncate(MAX_BLOCK_LEN);
        }
        let (enc, used) = tfz::compress_with_dict(&data, level, &dict);
        let mut out = vec![0u8; data.len()];
        tfz::decompress_dict(&enc, &mut out, Some(&dict))
            .unwrap_or_else(|e| panic!("level {level}: {e}"));
        prop_assert_eq!(&out, &data);
        prop_assert!(enc.len() <= tfz::compress(&data, level).len());
        if !used {
            tfz::decompress(&enc, &mut out).unwrap();
            prop_assert_eq!(&out, &data);
        }
    }
}

proptest! {
    // The context-mixing levels (10-12) are slow to encode: fewer cases.
    #![proptest_config(ProptestConfig::with_cases(12))]

    #[test]
    fn tfz_cm_round_trips_arbitrary_bytes(
        level in tfz::CM_LEVEL..=tfz::MAX_LEVEL,
        data in vec(any::<u8>(), 0..MAX_BLOCK_LEN),
    ) {
        tfz_round_trip(&data, level);
    }

    #[test]
    fn tfz_cm_round_trips_structured_blocks(
        level in tfz::CM_LEVEL..=tfz::MAX_LEVEL,
        data in structured(),
    ) {
        tfz_round_trip(&data, level);
    }

    /// Corrupt context-mixed blocks decode to an error or wrong bytes, never a panic.
    #[test]
    fn tfz_cm_decode_survives_corruption(
        data in structured(),
        flips in vec((any::<usize>(), 1u8..=255), 1..8),
        cut in any::<usize>(),
    ) {
        let mut enc = tfz::compress(&data, tfz::CM_LEVEL);
        for (at, x) in flips {
            let n = enc.len();
            enc[at % n] ^= x;
        }
        let mut out = vec![0u8; data.len()];
        let _ = tfz::decompress(&enc, &mut out);
        let _ = tfz::decompress(&enc[..cut % (enc.len() + 1)], &mut out);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Small sizes hit the boundaries: empty, shorter than a match, around the 16/32/48
    /// byte decoder fast-path margins and the 4096 byte filter-trial threshold.
    #[test]
    fn tfz_round_trips_small_inputs(level in 1u8..=tfz::MAX_LEVEL, data in vec(0u8..4, 0..300)) {
        tfz_round_trip(&data, level);
    }

    #[test]
    fn tfz_round_trips_small_noise(level in 1u8..=tfz::MAX_LEVEL, data in vec(any::<u8>(), 0..300)) {
        tfz_round_trip(&data, level);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn every_filter_round_trips(
        sel in 0usize..filter::ALL.len(),
        data in prop_oneof![vec(any::<u8>(), 0..70_000), structured()],
    ) {
        let f = filter::ALL[sel];
        let enc = filter::apply(f, &data);
        prop_assert_eq!(enc.len(), data.len());
        let mut out = vec![0u8; data.len()];
        filter::undo(f, &enc, &mut out).unwrap();
        prop_assert_eq!(out, data);
    }

    #[test]
    fn filter_undo_rejects_wrong_length(sel in 0usize..filter::ALL.len(), data in vec(any::<u8>(), 0..64)) {
        let mut out = vec![0u8; data.len() + 1];
        prop_assert!(filter::undo(filter::ALL[sel], &data, &mut out).is_err());
    }

    #[test]
    fn codecs_round_trip(
        which in 0usize..4,
        data in prop_oneof![vec(any::<u8>(), 0..70_000), structured()],
    ) {
        let codec = [Codec::Lz4, Codec::Zstd(3), Codec::Tfz(1), Codec::Tfz(6)][which];
        let (tag, enc) = codec::compress(codec, &data).unwrap();
        let mut out = vec![0u8; data.len()];
        codec::decompress_into(tag, &enc, &mut out).unwrap();
        prop_assert_eq!(out, data);
    }
}

fn block_codec() -> impl Strategy<Value = BlockCodec> {
    select(vec![
        BlockCodec::Raw,
        BlockCodec::Lz4,
        BlockCodec::Zstd,
        BlockCodec::Tfz,
    ])
}

fn index() -> impl Strategy<Value = Index> {
    (
        any::<u32>(),
        vec(
            (
                any::<u32>(),
                any::<u64>(),
                any::<u32>(),
                any::<u32>(),
                block_codec(),
                // Folded into the dictionary count below.
                any::<u16>(),
            )
                .prop_map(|(pack, offset, clen, ulen, codec, dict)| BlockEntry {
                    pack,
                    offset,
                    clen,
                    ulen,
                    codec,
                    dict,
                }),
            0..6,
        ),
        vec(
            (any::<[u8; 32]>(), any::<u32>(), any::<u32>(), any::<u32>())
                .prop_map(|(hash, block, offset, len)| (ChunkEntry { block, offset, len }, hash)),
            0..6,
        ),
        vec(
            (
                "\\PC{0,40}",
                any::<u64>(),
                any::<[u8; 32]>(),
                vec(any::<u32>(), 0..8),
            )
                .prop_map(|(path, size, hash, chunks)| FileEntry {
                    path,
                    size,
                    hash,
                    chunks,
                    transform: 0,
                    mtime: 0,
                }),
            0..4,
        ),
        any::<u64>(),
        vec(
            ("[a-z]{0,8}", 1..=MAX_DICT_LEN as u32, any::<[u8; 32]>())
                .prop_map(|(ext, len, hash)| DictEntry { ext, len, hash }),
            0..3,
        ),
    )
        .prop_map(|(packs, mut blocks, chunks, mut files, mtime, dicts)| {
            // A block may only name a dictionary the index lists (0 = none).
            for b in &mut blocks {
                b.dict %= dicts.len() as u16 + 1;
            }
            for f in &mut files {
                f.mtime = mtime;
            }
            let (chunks, chunk_hashes) = chunks.into_iter().unzip();
            Index {
                packs,
                blocks,
                chunks,
                chunk_hashes,
                files,
                dicts,
                slim: false,
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn index_round_trips(idx in index(), slim in any::<bool>()) {
        let mut idx = idx;
        if slim {
            idx.make_slim();
        }
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        prop_assert_eq!(&Index::decode(&buf).unwrap(), &idx);
        // Every strict prefix is a truncated index and must be rejected.
        for cut in [0, buf.len() / 2, buf.len().saturating_sub(1)] {
            if cut < buf.len() {
                prop_assert!(Index::decode(&buf[..cut]).is_err());
            }
        }
    }

    #[test]
    fn slim_body_decode_never_panics(bytes in vec(any::<u8>(), 0..2048)) {
        let _ = tenfold_store::index::decode_slim_body(&bytes);
    }

    #[test]
    fn index_decode_never_panics(bytes in vec(any::<u8>(), 0..2048)) {
        let _ = Index::decode(&bytes);
    }
}

/// File contents for a store test: some noise, some structured, some exact duplicates.
fn store_files() -> impl Strategy<Value = Vec<Vec<u8>>> {
    let content = prop_oneof![
        vec(any::<u8>(), 0..20_000),
        structured().prop_map(|mut v| {
            v.truncate(60_000);
            v
        }),
    ];
    (vec(content, 1..8), vec(any::<prop::sample::Index>(), 0..4)).prop_map(|(mut files, dups)| {
        for d in dups {
            let copy = files[d.index(files.len())].clone();
            files.push(copy);
        }
        files
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn store_write_read_round_trips_with_dedup(
        files in store_files(),
        codec in select(vec![Codec::Lz4, Codec::Zstd(1), Codec::Tfz(2), Codec::Tfz(7)]),
        block_size in select(vec![4096usize, 16 * 1024, 64 * 1024]),
        chunk_avg in select(vec![256u32, 1024, 8192]),
        by_extension in any::<bool>(),
        use_dict in any::<bool>(),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("d")).unwrap();
        for (i, data) in files.iter().enumerate() {
            let dir = if i % 2 == 0 { "d/" } else { "" };
            fs::write(src.join(format!("{dir}f{i}.{}", i % 3)), data).unwrap();
        }
        let order = if by_extension { Order::Extension } else { Order::Path };
        let (list, skipped) = scan(&src, order).unwrap();
        prop_assert_eq!(skipped, 0);
        prop_assert_eq!(list.len(), files.len());

        let store_dir = tmp.path().join("store");
        let mut w = Writer::create(
            &store_dir,
            WriteOptions {
                codec,
                chunk_avg,
                block_size,
                pack_size: 32 * 1024,
                batch_bytes: 64 * 1024,
            },
        )
        .unwrap();
        if use_dict {
            // The start of every file as the dictionary: blocks of these files match it.
            let dict_bytes: Vec<u8> = files.iter().flat_map(|f| f.iter().take(3000).copied()).collect();
            if let Ok(dict) = Dict::new(dict_bytes) {
                let mut set = DictSet::new();
                for ext in ["0", "1", "2"] {
                    set.push(ext, dict.clone()).unwrap();
                }
                w = w.with_dicts(set);
            }
        }
        w.add_files(&src, &list).unwrap();
        let report = w.finish().unwrap();

        // Content stored a second time costs nothing: exact duplicate files share every
        // chunk, so the bytes saved cover at least every repeat of a distinct file.
        let mut seen = HashSet::new();
        let duplicated: u64 = files
            .iter()
            .filter(|f| !seen.insert(f.as_slice()))
            .map(|f| f.len() as u64)
            .sum();
        prop_assert!(report.unique_bytes <= report.logical_bytes - duplicated);

        let store = Store::open(&store_dir).unwrap();
        prop_assert_eq!(store.index().files.len(), files.len());
        prop_assert_eq!(store.index().logical_bytes(), report.logical_bytes);
        for b in &store.index().blocks {
            prop_assert!(usize::from(b.dict) <= store.index().dicts.len());
            prop_assert!(b.dict == 0 || b.codec == BlockCodec::Tfz);
        }
        prop_assert!(use_dict || store.index().dicts.is_empty());
        let mut buf = Vec::new();
        for (i, f) in store.index().files.iter().enumerate() {
            let want = fs::read(src.join(&f.path)).unwrap();
            prop_assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
            prop_assert_eq!(&buf, &want);
            clear_thread_caches();
            store.read_file_with(i, &mut buf, ReadMode::Direct).unwrap();
            prop_assert_eq!(&buf, &want);
        }

        let out = tmp.path().join("out");
        store.restore_all(&out).unwrap();
        for f in &list {
            prop_assert_eq!(
                fs::read(out.join(&f.rel)).unwrap(),
                fs::read(src.join(&f.rel)).unwrap()
            );
        }
    }

    /// A store with a full index, the same store converted to slim in place, and one
    /// written slim from the start restore identical files, equal to the source.
    #[test]
    fn slim_and_full_indexes_restore_identical_files(
        files in store_files(),
        codec in select(vec![Codec::Lz4, Codec::Zstd(1), Codec::Tfz(2)]),
        chunk_avg in select(vec![256u32, 1024, 8192]),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("d")).unwrap();
        for (i, data) in files.iter().enumerate() {
            let dir = if i % 2 == 0 { "d/" } else { "" };
            fs::write(src.join(format!("{dir}f{i}.{}", i % 3)), data).unwrap();
        }
        let (list, _) = scan(&src, Order::Extension).unwrap();
        let opts = WriteOptions {
            codec,
            chunk_avg,
            block_size: 16 * 1024,
            pack_size: 32 * 1024,
            batch_bytes: 64 * 1024,
        };
        let write = |dir: &std::path::Path, slim: bool| {
            let mut w = Writer::create(dir, opts).unwrap().with_slim_index(slim);
            w.add_files(&src, &list).unwrap();
            w.finish().unwrap()
        };
        let (full, converted, written) = (
            tmp.path().join("full"),
            tmp.path().join("converted"),
            tmp.path().join("written"),
        );
        let full_report = write(&full, false);
        write(&converted, false);
        let r = tenfold_store::slim::make_slim(&converted, true).unwrap();
        prop_assert_eq!(r.files_verified, list.len() as u64);
        prop_assert!(!converted.join("index.prev").exists());
        let written_report = write(&written, true);
        prop_assert_eq!(written_report.pack_bytes, full_report.pack_bytes);
        prop_assert!(written_report.index_bytes <= full_report.index_bytes + 64);

        let stores: Vec<Store> = [&full, &converted, &written]
            .iter()
            .map(|d| Store::open(d).unwrap())
            .collect();
        prop_assert!(!stores[0].index().slim);
        prop_assert!(stores[1].index().slim && stores[2].index().slim);
        prop_assert_eq!(stores[1].index(), stores[2].index());
        prop_assert_eq!(&stores[1].index().chunks, &stores[0].index().chunks);
        for (k, s) in stores.iter().enumerate() {
            let out = tmp.path().join(format!("out{k}"));
            s.restore_all(&out).unwrap();
            for f in &list {
                prop_assert_eq!(
                    fs::read(out.join(&f.rel)).unwrap(),
                    fs::read(src.join(&f.rel)).unwrap()
                );
            }
        }
    }
}
