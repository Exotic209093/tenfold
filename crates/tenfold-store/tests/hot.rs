//! Hot pass: the chunks a trace reads come first in the store, in trace order.

use std::collections::HashSet;
use std::fs;
use std::ops::Range;
use std::path::Path;

use tenfold_store::order::{parse_trace, trace_line, Touch};
use tenfold_store::repack::repack_hot;
use tenfold_store::unreal::package::Package;
use tenfold_store::unreal::synth::{texture_package, textures_package, TextureSpec};
use tenfold_store::unreal::texture::Bcn;
use tenfold_store::unreal::transform::{region_table, region_table_head, untouched_prefix};
use tenfold_store::{scan, Codec, IngestReport, Order, Store, WriteOptions, Writer};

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

fn opts(batch_bytes: u64) -> WriteOptions {
    WriteOptions {
        codec: Codec::Zstd(1),
        chunk_avg: 1024,
        block_size: 8192,
        batch_bytes,
        ..WriteOptions::default()
    }
}

fn ingest(src: &Path, dir: &Path, o: WriteOptions, trace: &[Touch], unreal: bool) -> IngestReport {
    let (files, _) = scan(src, Order::Path).unwrap();
    let mut w = Writer::create(dir, o)
        .unwrap()
        .with_unreal_transform(unreal);
    if !trace.is_empty() {
        w.add_hot_files(src, &files, trace).unwrap();
    }
    w.add_files(src, &files).unwrap();
    w.finish().unwrap()
}

/// Every file restores bit-exact and matches the source tree.
fn check_restores(store: &Store, src: &Path) {
    let mut buf = Vec::new();
    for (i, f) in store.index().files.iter().enumerate() {
        assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
        assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
    }
}

/// (file offset range, chunk id) of every chunk of a stored file.
fn file_chunks(store: &Store, file: usize) -> Vec<(Range<u64>, u32)> {
    let idx = store.index();
    let mut at = 0;
    idx.files[file]
        .chunks
        .iter()
        .map(|&c| {
            let len = u64::from(idx.chunks[c as usize].len);
            at += len;
            (at - len..at, c)
        })
        .collect()
}

/// The stored byte range a ranged touch needs (`None` = the whole file).
type Need<'a> = dyn Fn(&str, &Range<u64>) -> Option<Range<u64>> + 'a;

/// Untransformed files: a range needs exactly itself.
fn as_is(_: &str, r: &Range<u64>) -> Option<Range<u64>> {
    Some(r.clone())
}

/// The chunk ids `trace` selects, in first-touch order: every chunk of a whole-file
/// touch, else the chunks overlapping what `need` says the range needs.
fn selected(store: &Store, trace: &[Touch], need: &Need<'_>) -> Vec<u32> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in trace {
        let Some(f) = store
            .index()
            .files
            .iter()
            .position(|e| e.path.eq_ignore_ascii_case(&t.path))
        else {
            continue;
        };
        let want = t
            .range
            .as_ref()
            .and_then(|q| need(&store.index().files[f].path, q));
        for (r, c) in file_chunks(store, f) {
            let hit = match &want {
                Some(q) => r.start < q.end && r.end > q.start,
                None => true,
            };
            if hit && seen.insert(c) {
                out.push(c);
            }
        }
    }
    out
}

/// Selected chunks are the first `hot_blocks` blocks, stored in exactly that order,
/// and every other chunk comes after them.
fn check_layout(store: &Store, report: &IngestReport, sel: &[u32]) {
    let chunks = &store.index().chunks;
    let hot = report.hot_blocks as u32;
    assert!(hot > 0);
    let pos: Vec<(u32, u32)> = sel
        .iter()
        .map(|&c| (chunks[c as usize].block, chunks[c as usize].offset))
        .collect();
    assert!(
        pos.windows(2).all(|w| w[0] < w[1]),
        "hot chunks out of trace order"
    );
    assert_eq!(pos.first().map(|p| p.0), Some(0));
    assert_eq!(
        pos.last().unwrap().0 + 1,
        hot,
        "hot blocks hold only hot chunks"
    );
    let sel: HashSet<u32> = sel.iter().copied().collect();
    for (id, c) in chunks.iter().enumerate() {
        if !sel.contains(&(id as u32)) {
            assert!(c.block >= hot, "cold chunk {id} in hot block {}", c.block);
        }
    }
    let hot_bytes: u64 = sel.iter().map(|&c| u64::from(chunks[c as usize].len)).sum();
    assert_eq!(report.hot_bytes, hot_bytes);
    let hot_pack: u64 = store.index().blocks[..hot as usize]
        .iter()
        .map(|b| u64::from(b.clen))
        .sum();
    assert_eq!(report.hot_pack_bytes, hot_pack);
}

/// Source tree: two traced files, a whole-file touch, a cold file sharing data with a
/// hot range, and an untraced file.
fn make_tree(root: &Path) -> Vec<Touch> {
    fs::create_dir_all(root.join("Data")).unwrap();
    let a = noise(200_000, 1);
    fs::write(root.join("Data/A.bin"), &a).unwrap();
    fs::write(root.join("b.bin"), noise(150_000, 2)).unwrap();
    fs::write(root.join("whole.bin"), noise(30_000, 3)).unwrap();
    fs::write(root.join("cold.bin"), noise(120_000, 4)).unwrap();
    // Shares A's first 40 KB, which the trace reads: those chunks are stored once, hot.
    let mut shared = a[..40_000].to_vec();
    shared.extend(noise(50_000, 5));
    fs::write(root.join("shares_a.bin"), shared).unwrap();
    fs::write(root.join("empty.bin"), b"").unwrap();

    let text = [
        trace_line("data/a.bin", Some(&(0..10_000))),
        trace_line("b.bin", Some(&(0..5_000))),
        trace_line("Data/A.bin", Some(&(5_000..60_000))), // overlaps the first
        trace_line("missing.bin", Some(&(0..10))),
        trace_line("whole.bin", None),
        trace_line("b.bin", Some(&(140_000..1_000_000))), // runs past the end
        trace_line("b.bin", Some(&(2_000_000..2_000_100))), // wholly past the end
        trace_line("Data/A.bin", Some(&(0..10_000))),     // repeat
        trace_line("Data/A.bin", Some(&(150_000..150_001))),
        trace_line("empty.bin", Some(&(0..10))),
        trace_line("missing.bin", None),
    ]
    .join("\n");
    parse_trace(&text)
}

#[test]
fn hot_chunks_come_first_in_trace_order() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let trace = make_tree(&src);

    // A tiny batch forces many plan batches and fetch windows; the layout must not
    // depend on it.
    let mut tables = Vec::new();
    for (name, batch) in [("big", 256 << 20), ("tiny", 16 << 10)] {
        let dir = tmp.path().join(name);
        let r = ingest(&src, &dir, opts(batch), &trace, false);
        assert_eq!(r.hot_unmatched, 1);
        assert_eq!(r.hot_touches, 9);
        assert_eq!(r.files, 6);
        let store = Store::open(&dir).unwrap();
        check_restores(&store, &src);
        let sel = selected(&store, &trace, &as_is);
        check_layout(&store, &r, &sel);

        // The cold file reuses hot chunks of A.
        let a = store.find("Data/A.bin").unwrap();
        let s = store.find("shares_a.bin").unwrap();
        let a_ids: HashSet<u32> = store.index().files[a].chunks.iter().copied().collect();
        let shared = store.index().files[s]
            .chunks
            .iter()
            .filter(|c| a_ids.contains(c))
            .count();
        assert!(shared > 0, "no chunk shared between A and shares_a");
        // Untraced files and A's untraced middle are cold.
        let cold = store.find("cold.bin").unwrap();
        for &c in &store.index().files[cold].chunks {
            assert!(store.index().chunks[c as usize].block >= r.hot_blocks as u32);
        }
        tables.push((store.index().chunks.clone(), store.index().files.clone()));
    }
    assert!(tables[0] == tables[1], "layout depends on batch_bytes");
}

#[test]
fn plain_ingest_has_no_hot_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    make_tree(&src);
    let r = ingest(&src, &tmp.path().join("s"), opts(1 << 20), &[], false);
    assert_eq!(
        (r.hot_touches, r.hot_blocks, r.hot_bytes, r.hot_pack_bytes),
        (0, 0, 0, 0)
    );
}

/// A package whose export table lies past the header size it declares: the whole-file
/// parse (and so the transform) still works, but the region table cannot be built from
/// the header, so readers treat the file as all-or-nothing.
fn tables_past_header(pkg: &[u8]) -> Vec<u8> {
    let s = Package::parse(pkg).unwrap().summary;
    let mut out = pkg.to_vec();
    // `total_header_size` follows the magic, four version fields and the (zero) custom
    // version count.
    let at = 24;
    let declared = i32::from_le_bytes(out[at..at + 4].try_into().unwrap());
    assert_eq!(declared as usize, s.total_header_size);
    out[at..at + 4].copy_from_slice(&(s.export_offset as i32).to_le_bytes());
    out
}

fn spec(kind: Bcn, width: u32, height: u32, eof_mips: usize) -> TextureSpec {
    TextureSpec {
        kind,
        width,
        height,
        eof_mips,
    }
}

fn range(r: &Range<usize>) -> Range<u64> {
    r.start as u64..r.end as u64
}

#[test]
fn transformed_file_ranges_are_hot_with_the_regions_they_overlap() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("Content")).unwrap();
    let t0 = texture_package(Bcn::Bc1, 256, 256, 5, 1);
    let t1 = textures_package(
        &[
            spec(Bcn::Bc1, 256, 128, 3),
            spec(Bcn::Bc3, 128, 128, 2),
            spec(Bcn::Bc5, 128, 64, 2),
            spec(Bcn::Bc1, 256, 256, 2),
        ],
        2,
    );
    let t2 = tables_past_header(&texture_package(Bcn::Bc3, 256, 256, 5, 3));
    let p0 = untouched_prefix(&t0, t0.len()) as u64;
    let p1 = untouched_prefix(&t1, t1.len()) as u64;
    assert!(p0 > 512 && p0 < t0.len() as u64 - 8192, "{p0} {}", t0.len());
    let r1 = region_table(&t1);
    assert!(r1.len() >= 6, "{} regions", r1.len());
    assert_eq!(r1[0].range.start as u64, p1);
    // T2 is transformed, but its region table needs bytes past its declared header.
    assert!(!region_table(&t2).is_empty());
    assert!(region_table_head(&t2, t2.len()).is_err());
    fs::write(src.join("Content/T0.uasset"), &t0).unwrap();
    fs::write(src.join("Content/T1.uasset"), &t1).unwrap();
    fs::write(src.join("Content/T2.uasset"), &t2).unwrap();
    fs::write(src.join("other.bin"), noise(50_000, 7)).unwrap();

    let mid = range(&r1[3].range);
    let straddle = p1 - 100..p1 + 1;
    let inside = mid.start + 10..mid.start + 20;
    let trace = vec![
        // T0: only inside its untouched prefix.
        Touch {
            path: "Content/T0.uasset".into(),
            range: Some(0..256),
        },
        // T1: from the prefix one byte into the first mip, then inside a middle mip.
        Touch {
            path: "Content/T1.uasset".into(),
            range: Some(straddle.clone()),
        },
        Touch {
            path: "Content/T1.uasset".into(),
            range: Some(inside.clone()),
        },
        // T2: inside its prefix, but without a region table the whole file is hot.
        Touch {
            path: "Content/T2.uasset".into(),
            range: Some(0..64),
        },
        Touch {
            path: "Content/T0.uasset".into(),
            range: Some(p0 - 128..p0),
        },
    ];
    let first_end = r1[0].range.end as u64;
    let need = |path: &str, r: &Range<u64>| -> Option<Range<u64>> {
        match path {
            "Content/T0.uasset" => Some(r.clone()),
            "Content/T1.uasset" if *r == straddle => Some(straddle.start..first_end),
            "Content/T1.uasset" if *r == inside => Some(mid.clone()),
            "Content/T2.uasset" => None,
            _ => panic!("unexpected touch {path} {r:?}"),
        }
    };
    let dir = tmp.path().join("s");
    let r = ingest(&src, &dir, opts(1 << 20), &trace, true);
    let store = Store::open(&dir).unwrap();
    check_restores(&store, &src);
    let files = &store.index().files;
    assert!(files
        .iter()
        .filter(|f| f.path.ends_with(".uasset"))
        .all(|f| f.transform != 0));
    let sel = selected(&store, &trace, &need);
    check_layout(&store, &r, &sel);
    let sel: HashSet<u32> = sel.into_iter().collect();

    let hot = r.hot_blocks as u32;
    let chunks = |path: &str| file_chunks(&store, store.find(path).unwrap());
    let block = |c: u32| store.index().chunks[c as usize].block;
    assert!(
        chunks("Content/T2.uasset")
            .iter()
            .all(|&(_, c)| block(c) < hot),
        "T2 not wholly hot"
    );
    let t0_chunks = chunks("Content/T0.uasset");
    assert!(block(t0_chunks.first().unwrap().1) < hot);
    assert!(
        block(t0_chunks.last().unwrap().1) >= hot,
        "T0 tail should be cold"
    );
    // T1: the two mips the reads overlap are hot whole; the chunks lying wholly inside
    // the other mips are cold, unless the same chunk is also part of a hot range
    // (synthetic mips share some plane chunks).
    let t1_chunks = chunks("Content/T1.uasset");
    for g in [p1..first_end, mid.clone()] {
        let overlapping = t1_chunks
            .iter()
            .filter(|(c, _)| c.start < g.end && c.end > g.start);
        assert!(overlapping.clone().count() > 0);
        assert!(
            overlapping.clone().all(|&(_, id)| block(id) < hot),
            "{g:?} not hot"
        );
    }
    let mut cold = 0;
    for (i, g) in r1.iter().enumerate().filter(|&(i, _)| i != 0 && i != 3) {
        let g = range(&g.range);
        for (c, id) in &t1_chunks {
            if c.start >= g.start && c.end <= g.end && !sel.contains(id) {
                assert!(block(*id) >= hot, "region {i} {g:?} should be cold");
                cold += 1;
            }
        }
    }
    assert!(cold > 4, "{cold} chunks inside untouched mips");

    // Repack reads transformed source files whole (their stored bytes differ from the
    // original inside the regions); the new store does not transform, so ranges apply.
    let dst = tmp.path().join("repacked");
    let r = repack_hot(&store, &dst, opts(1 << 20), &trace).unwrap();
    let repacked = Store::open(&dst).unwrap();
    check_restores(&repacked, &src);
    assert!(repacked.index().files.iter().all(|f| f.transform == 0));
    check_layout(&repacked, &r, &selected(&repacked, &trace, &as_is));
}

#[test]
fn repack_with_a_trace_builds_the_hot_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let trace = make_tree(&src);
    let plain = tmp.path().join("plain");
    ingest(&src, &plain, opts(1 << 20), &[], false);
    let plain = Store::open(&plain).unwrap();

    let o = WriteOptions {
        chunk_avg: 2048,
        block_size: 16384,
        batch_bytes: 32 << 10,
        ..opts(0)
    };
    let dst = tmp.path().join("hot");
    // repack_hot verifies every file against the source store.
    let r = repack_hot(&plain, &dst, o, &trace).unwrap();
    assert_eq!(r.hot_unmatched, 1);
    let store = Store::open(&dst).unwrap();
    check_restores(&store, &src);
    let paths: Vec<_> = store.index().files.iter().map(|f| f.path.clone()).collect();
    let src_paths: Vec<_> = plain.index().files.iter().map(|f| f.path.clone()).collect();
    assert_eq!(paths, src_paths, "repack keeps file order");
    check_layout(&store, &r, &selected(&store, &trace, &as_is));

    // Repacking the hot store with the same trace keeps the layout.
    let again = tmp.path().join("again");
    let r2 = repack_hot(&store, &again, o, &trace).unwrap();
    let again = Store::open(&again).unwrap();
    assert!(again.index().chunks == store.index().chunks);
    assert_eq!(r2.hot_blocks, r.hot_blocks);
}
