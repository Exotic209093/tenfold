//! `tenfold dedup-study`: is there dedup or similarity left to take? See docs/dedup.md.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use clap::Args;
use tenfold_store::dedup::dedup_report;
use tenfold_store::study::{pair_bound, unique_by_chunk_size, V3_CHUNK_ENTRY, V3_CHUNK_REF};
use tenfold_store::unreal::transform;
use tenfold_store::{scan, Codec, Order, SourceFile, Store, WriteOptions, Writer};

#[derive(Args, Clone)]
pub struct StudyArgs {
    /// The folder the store was built from (read in place, never written).
    root: PathBuf,
    /// A store built from `root`: its near-duplicate pairs pick the working set.
    #[arg(long)]
    store: Option<PathBuf>,
    /// Bytes of near-duplicate files to take, biggest shared pairs first, in GiB.
    #[arg(long, default_value_t = 20)]
    pair_gib: u64,
    /// Bytes of an ordinary slice (every Nth file of --slice-ext) to add, in GiB.
    #[arg(long, default_value_t = 8)]
    slice_gib: u64,
    #[arg(long, default_value = "uasset")]
    slice_ext: String,
    /// Average chunk sizes to compare, in KiB.
    #[arg(long, value_delimiter = ',', default_value = "4,8,16,32")]
    chunk_kib: Vec<u32>,
    #[arg(long, default_value = "tfz:6")]
    codec: Codec,
    #[arg(long, default_value_t = 4096)]
    block_kib: usize,
    /// Apply the Unreal texture transform, as `ingest --unreal`.
    #[arg(long)]
    unreal: bool,
    /// Folder for the temporary stores (each is deleted after its row).
    #[arg(long)]
    work: Option<PathBuf>,
    /// Near-duplicate pairs to measure the long-window bound on (0 = skip).
    #[arg(long, default_value_t = 8)]
    bound_pairs: usize,
    /// zstd level of the bound (both ways use it).
    #[arg(long, default_value_t = 3)]
    bound_level: i32,
    /// Instead of the working set: chunk every file under `root` at each size, without
    /// compressing, and report unique bytes and chunk counts.
    #[arg(long)]
    whole: bool,
}

pub fn run(a: &StudyArgs) -> Result<()> {
    let avgs: Vec<u32> = a.chunk_kib.iter().map(|k| k * 1024).collect();
    if a.whole {
        return whole(a, &avgs);
    }
    let store = a
        .store
        .as_deref()
        .context("--store is needed to pick the working set")?;
    let (set, pairs) = working_set(a, store)?;
    let logical: u64 = set.iter().map(|f| f.size).sum();
    println!(
        "working set: {} files, {} ({} near-duplicate pairs, slice of .{})",
        set.len(),
        gb(logical),
        pairs.len(),
        a.slice_ext
    );
    println!(
        "| chunk avg | chunks | refs | unique | packs | index v3 | stored | ratio | ingest s |"
    );
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let work = a.work.clone().unwrap_or_else(|| {
        std::env::temp_dir().join(format!("tenfold-study-{}", std::process::id()))
    });
    for &avg in &avgs {
        let dir = work.join(format!("c{}", avg >> 10));
        let t = Instant::now();
        let opts = WriteOptions {
            codec: a.codec,
            chunk_avg: avg,
            block_size: a.block_kib * 1024,
            ..WriteOptions::default()
        };
        let row = (|| -> Result<_> {
            let mut w = Writer::create(&dir, opts)?.with_unreal_transform(a.unreal);
            w.add_files(&a.root, &set)?;
            let r = w.finish()?;
            let s = Store::open(&dir)?;
            let refs: u64 = s.index().files.iter().map(|f| f.chunks.len() as u64).sum();
            Ok((r, s.index().chunks.len() as u64, refs))
        })();
        let secs = t.elapsed().as_secs_f64();
        fs::remove_dir_all(&dir).ok();
        let (r, chunks, refs) = row?;
        ensure!(
            r.skipped == 0,
            "{} files of the working set unreadable",
            r.skipped
        );
        println!(
            "| {} KiB | {chunks} | {refs} | {} | {} | {} | {} | {:.2}x | {secs:.0} |",
            avg >> 10,
            gb(r.unique_bytes),
            gb(r.pack_bytes),
            mb(r.index_bytes),
            gb(r.stored_bytes),
            r.logical_bytes as f64 / r.stored_bytes.max(1) as f64
        );
    }
    fs::remove_dir(&work).ok();

    if a.bound_pairs > 0 {
        println!("\nlong-window bound, zstd:{} (MB)", a.bound_level);
        println!("| pair | a | b | b new chunks | b blocks | b joint | a blocks |");
        println!("| --- | --- | --- | --- | --- | --- | --- |");
        let mut tot = [0u64; 4];
        for (k, (x, y)) in pairs.iter().take(a.bound_pairs).enumerate() {
            let (pa, pb) = (read_stored(a, x)?, read_stored(a, y)?);
            let r = pair_bound(&pa, &pb, 16 << 10, a.block_kib * 1024, a.bound_level)?;
            println!(
                "| {k} | {} | {} | {} | {} | {} | {} |",
                mb(r.a_bytes),
                mb(r.b_bytes),
                mb(r.b_new_bytes),
                mb(r.b_blocks),
                mb(r.b_joint),
                mb(r.a_blocks)
            );
            for (t, v) in tot
                .iter_mut()
                .zip([r.b_bytes, r.b_new_bytes, r.b_blocks, r.b_joint])
            {
                *t += v;
            }
        }
        println!(
            "total b {}: new chunks {}, blocks {}, joint {} ({:.1}% of the blocks way)",
            mb(tot[0]),
            mb(tot[1]),
            mb(tot[2]),
            mb(tot[3]),
            100.0 * tot[3] as f64 / tot[2].max(1) as f64
        );
    }
    Ok(())
}

/// A near-duplicate pair: (partner already stored, file).
type Pair = (SourceFile, SourceFile);

/// Near-duplicate files of `store` (both of each pair, biggest shared bytes first, up
/// to --pair-gib) plus every Nth --slice-ext file (up to --slice-gib), in the store's
/// default (extension, path) order. Also returns the pairs, as (partner, file): the
/// partner is what is already stored.
fn working_set(a: &StudyArgs, store: &Path) -> Result<(Vec<SourceFile>, Vec<Pair>)> {
    let s = Store::open(store)?;
    let idx = s.index();
    let report = dedup_report(idx, usize::MAX, 0.5);
    let size_of = |p: &str| s.find(p).map_or(0, |i| idx.files[i].size);
    let file = |p: &str| SourceFile {
        rel: p.to_string(),
        size: size_of(p),
        mtime: 0,
    };
    let mut chosen = HashSet::new();
    let mut set = Vec::new();
    let mut pairs = Vec::new();
    let mut seen_pairs = HashSet::new();
    let (pair_budget, mut used) = (a.pair_gib << 30, 0u64);
    for n in &report.near_duplicates {
        let key = if n.path < n.partner {
            (n.path.clone(), n.partner.clone())
        } else {
            (n.partner.clone(), n.path.clone())
        };
        if !seen_pairs.insert(key) {
            continue;
        }
        let add: u64 = [&n.path, &n.partner]
            .iter()
            .filter(|p| !chosen.contains(p.as_str()))
            .map(|p| size_of(p))
            .sum();
        if used + add > pair_budget {
            continue;
        }
        used += add;
        for p in [&n.partner, &n.path] {
            if chosen.insert(p.clone()) {
                set.push(file(p));
            }
        }
        pairs.push((file(&n.partner), file(&n.path)));
    }
    let ext = format!(".{}", a.slice_ext.to_ascii_lowercase());
    let mut slice: Vec<&str> = idx
        .files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| p.to_ascii_lowercase().ends_with(&ext) && !chosen.contains(*p))
        .collect();
    slice.sort_unstable();
    let ext_bytes: u64 = slice.iter().map(|p| size_of(p)).sum();
    let budget = a.slice_gib << 30;
    let every = (ext_bytes / budget.max(1)).max(1) as usize;
    let mut taken = 0u64;
    for p in slice.into_iter().step_by(every) {
        if taken + size_of(p) > budget {
            continue;
        }
        taken += size_of(p);
        set.push(file(p));
    }
    set.sort_by(|x, y| {
        ext_of(&x.rel)
            .cmp(ext_of(&y.rel))
            .then_with(|| x.rel.cmp(&y.rel))
    });
    Ok((set, pairs))
}

fn ext_of(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rsplit_once('.').map_or("", |(_, e)| e)
}

/// A file's bytes as the store keeps them (after the transform with --unreal).
fn read_stored(a: &StudyArgs, f: &SourceFile) -> Result<Vec<u8>> {
    let mut data = fs::read(a.root.join(&f.rel)).with_context(|| format!("read {}", f.rel))?;
    if a.unreal && transform::eligible_path(&f.rel) {
        transform::apply(&mut data);
    }
    Ok(data)
}

fn whole(a: &StudyArgs, avgs: &[u32]) -> Result<()> {
    let t = Instant::now();
    let (files, skipped) = scan(&a.root, Order::Path)?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    eprintln!(
        "{} files, {}, {skipped} entries skipped",
        files.len(),
        gb(total)
    );
    let s = unique_by_chunk_size(&a.root, &files, avgs, a.unreal, 2 << 30, &|n, b| {
        eprint!(
            "\r{n} files, {} of {} ({:.0} s)   ",
            gb(b),
            gb(total),
            t.elapsed().as_secs_f64()
        );
    })?;
    eprintln!();
    println!(
        "{} files ({} unreadable), {} chunked in {:.0} s",
        s.files,
        s.unreadable,
        gb(s.logical_bytes),
        t.elapsed().as_secs_f64()
    );
    println!("| chunk avg | refs | unique chunks | unique bytes | saved | index v3 chunks+refs |");
    println!("| --- | --- | --- | --- | --- | --- |");
    for r in &s.rows {
        println!(
            "| {} KiB | {} | {} | {} | {:.1}% | {} |",
            r.chunk_avg >> 10,
            r.refs,
            r.unique_chunks,
            gb(r.unique_bytes),
            100.0 * (1.0 - r.unique_bytes as f64 / s.logical_bytes.max(1) as f64),
            mb(r.v3_index_bytes())
        );
    }
    println!("(index v3: {V3_CHUNK_ENTRY} bytes per chunk, {V3_CHUNK_REF} per reference)");
    Ok(())
}

fn gb(b: u64) -> String {
    format!("{:.2} GB", b as f64 / 1e9)
}

fn mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / 1e6)
}
