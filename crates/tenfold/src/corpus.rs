//! `tenfold corpus-bench` and `tenfold dict-bench`: single-core codec measurements on
//! standard corpora, printed as Markdown tables.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use tenfold_store::codec::{self, BlockCodec, Codec};
use tenfold_store::dict::{train, Dict, TrainParams};
use tenfold_store::tfz;
use tenfold_store::{scan, Order};

/// Blocks that save less than this percentage are stored raw (as in the store).
const MIN_SAVING_PERCENT: usize = 3;

/// Compress one block: the bytes, and whether a dictionary was used.
type EncodeFn<'a> = dyn FnMut(&[u8]) -> Result<(Vec<u8>, bool)> + 'a;
/// Decode one non-raw block into the destination.
type DecodeFn<'a> = dyn FnMut(&[u8], &mut [u8]) -> Result<()> + 'a;

/// Compressed blocks of one series: encoded bytes (or the raw block) per block.
struct Encoded {
    blocks: Vec<(bool, Vec<u8>)>,
    raw_len: usize,
    stored: usize,
    /// Blocks that kept a dictionary.
    used: usize,
    enc_s: f64,
}

/// Compress every block with `enc` (returns the bytes and whether a dictionary was
/// used), single-threaded, timed. A block that saves under 3% is kept raw.
fn encode_series(blocks: &[&[u8]], enc: &mut EncodeFn) -> Result<Encoded> {
    let mut out = Vec::with_capacity(blocks.len());
    let (mut stored, mut raw_len, mut used) = (0, 0, 0);
    let t = Instant::now();
    for b in blocks {
        let (bytes, with_dict) = enc(b)?;
        raw_len += b.len();
        if bytes.len() * 100 >= b.len() * (100 - MIN_SAVING_PERCENT) {
            stored += b.len();
            out.push((true, b.to_vec()));
        } else {
            stored += bytes.len();
            used += usize::from(with_dict);
            out.push((false, bytes));
        }
    }
    Ok(Encoded {
        blocks: out,
        raw_len,
        stored,
        used,
        enc_s: t.elapsed().as_secs_f64(),
    })
}

/// Decode every block `reps` times (best pass is returned, in seconds) and check the
/// result against `blocks` once, outside the timing.
fn decode_series(e: &Encoded, blocks: &[&[u8]], reps: usize, dec: &mut DecodeFn) -> Result<f64> {
    let max = blocks.iter().map(|b| b.len()).max().unwrap_or(0);
    let mut buf = vec![0u8; max];
    let mut best = f64::MAX;
    for _ in 0..reps.max(1) {
        let t = Instant::now();
        for ((raw, bytes), b) in e.blocks.iter().zip(blocks) {
            let dst = &mut buf[..b.len()];
            if *raw {
                dst.copy_from_slice(bytes);
            } else {
                dec(bytes, dst)?;
            }
            std::hint::black_box(&dst);
        }
        best = best.min(t.elapsed().as_secs_f64());
    }
    for ((raw, bytes), b) in e.blocks.iter().zip(blocks) {
        let dst = &mut buf[..b.len()];
        if *raw {
            dst.copy_from_slice(bytes);
        } else {
            dec(bytes, dst)?;
        }
        ensure!(&*dst == *b, "round trip mismatch");
    }
    Ok(best)
}

fn mbps(bytes: usize, secs: f64) -> f64 {
    bytes as f64 / 1e6 / secs.max(1e-9)
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn plain_enc(c: Codec) -> impl FnMut(&[u8]) -> Result<(Vec<u8>, bool)> {
    move |b| {
        let (tag, out) = codec::compress(c, b)?;
        // `compress` already stored an unprofitable block raw: say so by returning it whole.
        Ok((
            if tag == BlockCodec::Raw {
                b.to_vec()
            } else {
                out
            },
            false,
        ))
    }
}

fn plain_dec(c: Codec) -> impl FnMut(&[u8], &mut [u8]) -> Result<()> {
    let tag = match c {
        Codec::Lz4 => BlockCodec::Lz4,
        Codec::Zstd(_) => BlockCodec::Zstd,
        Codec::Tfz(_) => BlockCodec::Tfz,
    };
    move |src, dst| codec::decompress_into(tag, src, dst)
}

// ---------------------------------------------------------------------------------------
// corpus-bench
// ---------------------------------------------------------------------------------------

pub struct CorpusOptions {
    pub dir: PathBuf,
    pub codecs: Vec<Codec>,
    /// Whole-file blocks up to this size.
    pub big_block: usize,
    pub small_block: usize,
    pub reps: usize,
    /// Only files with these names (empty = all).
    pub only: Vec<String>,
}

#[derive(Clone, Copy, Default)]
struct Cell {
    raw: usize,
    stored: usize,
    enc_s: f64,
    dec_s: f64,
}

/// One table cell per (mode, file, codec); printed after the run so each block mode
/// reads as one section.
pub fn corpus_bench(o: &CorpusOptions) -> Result<()> {
    let (files, _) = scan(&o.dir, Order::Path)?;
    let files: Vec<_> = files
        .into_iter()
        .filter(|f| o.only.is_empty() || o.only.iter().any(|n| f.rel.rsplit('/').next() == Some(n)))
        .collect();
    ensure!(!files.is_empty(), "no files in {}", o.dir.display());
    let modes = [
        (
            format!("whole files, blocks up to {} MiB", o.big_block >> 20),
            o.big_block,
        ),
        (format!("{} KiB blocks", o.small_block >> 10), o.small_block),
    ];
    // results[mode][file][codec]
    let mut results = vec![vec![vec![Cell::default(); o.codecs.len()]; files.len()]; modes.len()];
    for (fi, f) in files.iter().enumerate() {
        let data = fs::read(o.dir.join(&f.rel)).with_context(|| format!("read {}", f.rel))?;
        for (mi, (_, block)) in modes.iter().enumerate() {
            let blocks: Vec<&[u8]> = data.chunks(*block).collect();
            for (ci, &c) in o.codecs.iter().enumerate() {
                eprintln!("{} [{}] {c}", f.rel, modes[mi].0);
                let e = encode_series(&blocks, &mut plain_enc(c))?;
                let dec_s = decode_series(&e, &blocks, o.reps, &mut plain_dec(c))?;
                results[mi][fi][ci] = Cell {
                    raw: e.raw_len,
                    stored: e.stored,
                    enc_s: e.enc_s,
                    dec_s,
                };
            }
        }
    }

    println!(
        "Single core, one thread per measurement; ratio = original / stored bytes \
         (a block that saves under {MIN_SAVING_PERCENT}% is stored raw); encode is one pass, \
         decode is the best of {} passes; every block is verified after decoding.\n",
        o.reps.max(1)
    );
    for (mi, (label, _)) in modes.iter().enumerate() {
        println!("## {label}\n");
        for (fi, f) in files.iter().enumerate() {
            let size = results[mi][fi][0].raw as u64;
            println!("### {} ({})\n", f.rel, mb(size));
            println!("| codec | ratio | enc MB/s | dec MB/s |");
            println!("| --- | ---: | ---: | ---: |");
            for (ci, c) in o.codecs.iter().enumerate() {
                let cell = results[mi][fi][ci];
                println!(
                    "| {c} | {:.3} | {:.1} | {:.0} |",
                    cell.raw as f64 / cell.stored.max(1) as f64,
                    mbps(cell.raw, cell.enc_s),
                    mbps(cell.raw, cell.dec_s)
                );
            }
            println!();
        }
        if files.len() == 1 {
            continue;
        }
        let total: u64 = (0..files.len())
            .map(|fi| results[mi][fi][0].raw as u64)
            .sum();
        println!("### all files ({})\n", mb(total));
        println!(
            "Total original bytes / total stored bytes; speeds are total bytes / total time.\n"
        );
        println!("| codec | ratio | enc MB/s | dec MB/s |");
        println!("| --- | ---: | ---: | ---: |");
        for (ci, c) in o.codecs.iter().enumerate() {
            let sum = |f: fn(&Cell) -> f64| {
                (0..files.len())
                    .map(|fi| f(&results[mi][fi][ci]))
                    .sum::<f64>()
            };
            let (raw, stored) = (sum(|c| c.raw as f64), sum(|c| c.stored as f64));
            println!(
                "| {c} | {:.3} | {:.1} | {:.0} |",
                raw / stored.max(1.0),
                raw / 1e6 / sum(|c| c.enc_s).max(1e-9),
                raw / 1e6 / sum(|c| c.dec_s).max(1e-9)
            );
        }
        println!();
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// dict-bench
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Split {
    /// Every other file trains, the rest are tested: the dictionary never saw them.
    Files,
    /// Alternate blocks of the same stream train and test (for a single file).
    Blocks,
}

pub struct DictBenchOptions {
    pub path: PathBuf,
    pub ext: Vec<String>,
    pub block: usize,
    pub dict_kib: Vec<usize>,
    pub segment: usize,
    pub codecs: Vec<Codec>,
    pub split: Option<Split>,
    pub every: usize,
    pub max_total: usize,
    pub max_file: usize,
    pub reps: usize,
}

/// Held-out measurement of trained dictionaries: train on one half of the data, compress
/// the other half in blocks of `block` bytes with and without the dictionary.
pub fn dict_bench(o: &DictBenchOptions) -> Result<()> {
    let (train_stream, test_stream, files, split) = load_streams(o)?;
    let train_blocks: Vec<&[u8]> = train_stream.chunks_exact(o.block).collect();
    let test_blocks: Vec<&[u8]> = test_stream.chunks_exact(o.block).collect();
    ensure!(
        train_blocks.len() >= 4 && !test_blocks.is_empty(),
        "too little data: {} training and {} test blocks of {} KiB",
        train_blocks.len(),
        test_blocks.len(),
        o.block >> 10
    );
    println!(
        "{} file(s), split by {}: {} training blocks, {} held-out test blocks ({}), {} KiB blocks, \
         single core, decode best of {}.\n",
        files,
        if split == Split::Files { "file" } else { "block" },
        train_blocks.len(),
        test_blocks.len(),
        mb(test_stream.len() as u64 / o.block as u64 * o.block as u64),
        o.block >> 10,
        o.reps.max(1)
    );
    println!(
        "saved = size reduction vs no dictionary; net = the same after adding the dictionary's \
         own bytes once (what a store of only this test set would pay; it shrinks with scale).\n"
    );
    println!("| codec | dict | ratio | saved | net | dict blocks | enc MB/s | dec MB/s |");
    println!("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |");

    for &c in &o.codecs {
        let base = encode_series(&test_blocks, &mut plain_enc(c))?;
        let base_dec = decode_series(&base, &test_blocks, o.reps, &mut plain_dec(c))?;
        row(c.to_string(), "none".into(), &base, base_dec, &base, 0);
        for &kib in &o.dict_kib {
            let params = TrainParams {
                dict_len: kib * 1024,
                segment: o.segment,
            };
            match c {
                Codec::Tfz(level) => {
                    let t = Instant::now();
                    let bytes = train(&train_blocks, params);
                    let train_s = t.elapsed().as_secs_f64();
                    if bytes.is_empty() {
                        println!("| {c} | {kib} KiB | no shared content found | | | | | |");
                        continue;
                    }
                    let dict = Dict::new(bytes)?;
                    let e = encode_series(&test_blocks, &mut |b| {
                        Ok(tfz::compress_with_dict(b, level, &dict))
                    })?;
                    let d = decode_series(&e, &test_blocks, o.reps, &mut |src, dst| {
                        tfz::decompress_dict(src, dst, Some(&dict))
                    })?;
                    row(
                        c.to_string(),
                        format!("{} KiB (trained in {train_s:.1}s)", dict.len() >> 10),
                        &e,
                        d,
                        &base,
                        dict.len(),
                    );
                }
                Codec::Zstd(level) => {
                    let Ok(bytes) = zstd::dict::from_samples(&train_blocks, kib * 1024) else {
                        println!("| {c} | {kib} KiB | zstd could not train | | | | | |");
                        continue;
                    };
                    let mut comp = zstd::bulk::Compressor::with_dictionary(level, &bytes)?;
                    let e = encode_series(&test_blocks, &mut |b| Ok((comp.compress(b)?, true)))?;
                    let mut dc = zstd::bulk::Decompressor::with_dictionary(&bytes)?;
                    let d = decode_series(&e, &test_blocks, o.reps, &mut |src, dst| {
                        let n = dc.decompress_to_buffer(src, dst)?;
                        ensure!(n == dst.len(), "short zstd block");
                        Ok(())
                    })?;
                    row(
                        c.to_string(),
                        format!("{} KiB (zstd trainer)", bytes.len() >> 10),
                        &e,
                        d,
                        &base,
                        bytes.len(),
                    );
                }
                Codec::Lz4 => {}
            }
        }
    }
    Ok(())
}

fn row(codec: String, dict: String, e: &Encoded, dec_s: f64, base: &Encoded, dict_len: usize) {
    let saved = 1.0 - e.stored as f64 / base.stored as f64;
    let net = 1.0 - (e.stored + dict_len) as f64 / base.stored as f64;
    let used = if dict_len == 0 {
        String::new()
    } else {
        format!("{}/{}", e.used, e.blocks.len())
    };
    let (saved, net) = if dict_len == 0 {
        (String::new(), String::new())
    } else {
        (
            format!("{:+.1}%", saved * 100.0),
            format!("{:+.1}%", net * 100.0),
        )
    };
    println!(
        "| {codec} | {dict} | {:.3} | {saved} | {net} | {used} | {:.1} | {:.0} |",
        e.raw_len as f64 / e.stored.max(1) as f64,
        mbps(e.raw_len, e.enc_s),
        mbps(e.raw_len, dec_s)
    );
}

/// Build the training and test byte streams. Returns (train, test, file count, split).
fn load_streams(o: &DictBenchOptions) -> Result<(Vec<u8>, Vec<u8>, usize, Split)> {
    let meta = fs::metadata(&o.path).with_context(|| format!("stat {}", o.path.display()))?;
    if meta.is_file() {
        let mut data = fs::read(&o.path)?;
        data.truncate(o.max_total);
        let mut train = Vec::new();
        let mut test = Vec::new();
        for (i, b) in data.chunks_exact(o.block).enumerate() {
            let dst = if i % 2 == 0 { &mut train } else { &mut test };
            dst.extend_from_slice(b);
        }
        return Ok((train, test, 1, Split::Blocks));
    }
    let (files, _) = scan(&o.path, Order::Path)?;
    let wanted: Vec<_> = files
        .iter()
        .filter(|f| {
            let ext = f
                .rel
                .rsplit('/')
                .next()
                .and_then(|n| n.rsplit_once('.'))
                .map_or("", |(_, e)| e);
            (o.ext.is_empty() || o.ext.iter().any(|x| x.eq_ignore_ascii_case(ext)))
                && f.size > 0
                && f.size <= o.max_file as u64
        })
        .step_by(o.every.max(1))
        .collect();
    if wanted.is_empty() {
        bail!("no matching files under {}", o.path.display());
    }
    let split = o.split.unwrap_or(if wanted.len() >= 4 {
        Split::Files
    } else {
        Split::Blocks
    });
    let (mut train, mut test) = (Vec::new(), Vec::new());
    let half = o.max_total / 2;
    match split {
        Split::Files => {
            for (i, f) in wanted.iter().enumerate() {
                let dst = if i % 2 == 0 { &mut train } else { &mut test };
                if dst.len() < half {
                    dst.extend_from_slice(&fs::read(o.path.join(&f.rel))?);
                }
            }
        }
        Split::Blocks => {
            let mut all = Vec::new();
            for f in &wanted {
                all.extend_from_slice(&fs::read(o.path.join(&f.rel))?);
                if all.len() >= o.max_total {
                    break;
                }
            }
            all.truncate(o.max_total);
            for (i, b) in all.chunks_exact(o.block).enumerate() {
                let dst = if i % 2 == 0 { &mut train } else { &mut test };
                dst.extend_from_slice(b);
            }
        }
    }
    Ok((train, test, wanted.len(), split))
}
