//! tenfold CLI.

mod gauge;

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use rayon::prelude::*;
use serde::Serialize;
use tenfold_store::{scan, Codec, Order, SourceFile, Store, WriteOptions, Writer};

#[derive(Parser)]
#[command(version, about = "Transparent-compression research store")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pack a folder into a new store.
    Ingest {
        src: PathBuf,
        store: PathBuf,
        #[command(flatten)]
        opts: WriteArgs,
    },
    /// Write every file from a store into an empty folder.
    Restore { store: PathBuf, dst: PathBuf },
    /// Print store statistics.
    Stats { store: PathBuf },
    /// Measure size and read speed against reading the original files.
    Bench {
        src: PathBuf,
        /// Where to build the temporary store (default: system temp folder).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Keep the store after the benchmark.
        #[arg(long)]
        keep: bool,
        /// Write the result as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
        #[command(flatten)]
        opts: WriteArgs,
    },
    /// Measure hardware limits (disk, memory, codec speed) using one large file,
    /// and print the best read speed each codec could reach. Read-only.
    Gauge {
        /// A large file on the drive to measure (ideally several GB).
        file: PathBuf,
        /// Read at most this many GiB for the disk test.
        #[arg(long, default_value_t = 4)]
        max_gib: u64,
        /// Threads for disk and memory tests (default: all logical CPUs).
        #[arg(long)]
        threads: Option<usize>,
        /// Write the result as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

#[derive(Args, Clone)]
struct WriteArgs {
    /// lz4, zstd or zstd:<level>.
    #[arg(long, default_value = "zstd:3")]
    codec: Codec,
    /// Average chunk size in KiB.
    #[arg(long, default_value_t = 16)]
    chunk_kib: u32,
    /// Block size in KiB.
    #[arg(long, default_value_t = 256)]
    block_kib: usize,
    /// File packing order.
    #[arg(long, value_enum, default_value_t = OrderArg::Ext)]
    order: OrderArg,
}

#[derive(Clone, Copy, ValueEnum)]
enum OrderArg {
    Ext,
    Path,
}

impl WriteArgs {
    fn options(&self) -> WriteOptions {
        WriteOptions {
            codec: self.codec,
            chunk_avg: self.chunk_kib * 1024,
            block_size: self.block_kib * 1024,
            ..WriteOptions::default()
        }
    }

    fn order(&self) -> Order {
        match self.order {
            OrderArg::Ext => Order::Extension,
            OrderArg::Path => Order::Path,
        }
    }
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Ingest { src, store, opts } => {
            let (files, skipped) = scan(&src, opts.order())?;
            let t = Instant::now();
            let mut w = Writer::create(&store, opts.options())?;
            w.add_files(&src, &files)?;
            let r = w.finish()?;
            println!(
                "{} files ({} skipped), {} -> {} ({:.2}x) in {:.1}s",
                r.files,
                r.skipped + skipped,
                gb(r.logical_bytes),
                gb(r.stored_bytes),
                ratio(r.logical_bytes, r.stored_bytes),
                t.elapsed().as_secs_f64()
            );
        }
        Cmd::Restore { store, dst } => {
            let s = Store::open(&store)?;
            let t = Instant::now();
            let n = s.restore_all(&dst)?;
            println!("restored {} in {:.1}s", gb(n), t.elapsed().as_secs_f64());
        }
        Cmd::Stats { store } => {
            let s = Store::open(&store)?;
            let idx = s.index();
            let raw = idx
                .blocks
                .iter()
                .filter(|b| b.codec == tenfold_store::codec::BlockCodec::Raw)
                .count();
            println!("files   {}", idx.files.len());
            println!("chunks  {}", idx.chunks.len());
            println!("blocks  {} ({raw} raw)", idx.blocks.len());
            println!("packs   {}", idx.packs);
            println!(
                "size    {} -> {} ({:.2}x)",
                gb(idx.logical_bytes()),
                gb(s.stored_bytes()),
                ratio(idx.logical_bytes(), s.stored_bytes())
            );
        }
        Cmd::Bench {
            src,
            store,
            keep,
            json,
            opts,
        } => {
            let dir = store.unwrap_or_else(|| {
                std::env::temp_dir().join(format!("tenfold-bench-{}", std::process::id()))
            });
            let result = bench(&src, &dir, &opts);
            if !keep && dir.exists() {
                fs::remove_dir_all(&dir).ok();
            }
            let result = result?;
            result.print();
            if let Some(path) = json {
                fs::write(&path, serde_json::to_string_pretty(&result)?)?;
                eprintln!("wrote {}", path.display());
            }
            if result.verify_failures > 0 {
                bail!("{} files failed verification", result.verify_failures);
            }
        }
        Cmd::Gauge {
            file,
            max_gib,
            threads,
            json,
        } => {
            let threads = threads.unwrap_or_else(rayon::current_num_threads).max(1);
            let g = gauge::run(&file, max_gib, threads)?;
            g.print();
            if let Some(path) = json {
                fs::write(&path, serde_json::to_string_pretty(&g)?)?;
                eprintln!("wrote {}", path.display());
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct BenchResult {
    codec: String,
    chunk_kib: u32,
    block_kib: usize,
    order: &'static str,
    threads: usize,
    files: u64,
    skipped: u64,
    logical_bytes: u64,
    /// Sum of file sizes rounded up to 4 KiB clusters: what the files roughly occupy.
    on_disk_estimate: u64,
    unique_bytes: u64,
    stored_bytes: u64,
    blocks: u64,
    raw_blocks: u64,
    ingest_secs: f64,
    native_read_secs: [f64; 2],
    store_read_secs: [f64; 2],
    verify_failures: u64,
}

impl BenchResult {
    fn print(&self) {
        let best = |a: [f64; 2]| a[0].min(a[1]);
        let mbps = |s: f64| self.logical_bytes as f64 / 1e6 / s.max(1e-9);
        println!(
            "codec {}  chunk {} KiB  block {} KiB  order {}  threads {}",
            self.codec, self.chunk_kib, self.block_kib, self.order, self.threads
        );
        println!("files          {} ({} skipped)", self.files, self.skipped);
        println!("logical        {}", gb(self.logical_bytes));
        println!(
            "on disk (est.) {}  (4 KiB clusters)",
            gb(self.on_disk_estimate)
        );
        println!("after dedup    {}", gb(self.unique_bytes));
        println!(
            "stored         {}  ({} blocks, {} raw)",
            gb(self.stored_bytes),
            self.blocks,
            self.raw_blocks
        );
        println!(
            "SIZE           {:.2}x vs logical, {:.2}x vs on-disk",
            ratio(self.logical_bytes, self.stored_bytes),
            ratio(self.on_disk_estimate, self.stored_bytes)
        );
        println!(
            "ingest         {:.1}s  ({:.0} MB/s)",
            self.ingest_secs,
            mbps(self.ingest_secs)
        );
        println!(
            "native read    {:.2}s / {:.2}s  ({:.0} MB/s best)",
            self.native_read_secs[0],
            self.native_read_secs[1],
            mbps(best(self.native_read_secs))
        );
        println!(
            "store read     {:.2}s / {:.2}s  ({:.0} MB/s best)",
            self.store_read_secs[0],
            self.store_read_secs[1],
            mbps(best(self.store_read_secs))
        );
        println!(
            "SPEED          {:.2}x  (best native / best store, warm cache)",
            best(self.native_read_secs) / best(self.store_read_secs).max(1e-9)
        );
        println!(
            "verify         {}",
            if self.verify_failures == 0 {
                "all files match BLAKE3".to_string()
            } else {
                format!("{} FAILURES", self.verify_failures)
            }
        );
    }
}

fn bench(src: &Path, dir: &Path, opts: &WriteArgs) -> Result<BenchResult> {
    let (files, scan_skipped) = scan(src, opts.order())?;
    eprintln!("scanned {} files", files.len());

    let native1 = time(|| native_read(src, &files))?;
    let native2 = time(|| native_read(src, &files))?;
    eprintln!("native read done");

    let t = Instant::now();
    let mut w = Writer::create(dir, opts.options()).context("create bench store")?;
    w.add_files(src, &files)?;
    let report = w.finish()?;
    let ingest_secs = t.elapsed().as_secs_f64();
    eprintln!("ingest done");

    let store = Store::open(dir)?;
    let n = store.index().files.len();
    let read_all = || -> Result<u64> {
        (0..n)
            .into_par_iter()
            .map_init(Vec::new, |buf, i| -> Result<u64> {
                store.read_file_into(i, buf)?;
                Ok(std::hint::black_box(buf.len()) as u64)
            })
            .sum()
    };
    let store1 = time(read_all)?;
    let store2 = time(read_all)?;

    let verify_failures: u64 = (0..n)
        .into_par_iter()
        .map_init(Vec::new, |buf, i| match store.verify_file(i, buf) {
            Ok(true) => 0,
            _ => 1,
        })
        .sum();

    let opts_used = opts.options();
    Ok(BenchResult {
        codec: opts_used.codec.to_string(),
        chunk_kib: opts.chunk_kib,
        block_kib: opts.block_kib,
        order: match opts.order {
            OrderArg::Ext => "ext",
            OrderArg::Path => "path",
        },
        threads: rayon::current_num_threads(),
        files: report.files,
        skipped: report.skipped + scan_skipped,
        logical_bytes: report.logical_bytes,
        on_disk_estimate: store
            .index()
            .files
            .iter()
            .map(|f| f.size.div_ceil(4096) * 4096)
            .sum(),
        unique_bytes: report.unique_bytes,
        stored_bytes: report.stored_bytes,
        blocks: report.blocks,
        raw_blocks: report.raw_blocks,
        ingest_secs,
        native_read_secs: [native1, native2],
        store_read_secs: [store1, store2],
        verify_failures,
    })
}

/// Read every source file in parallel into a reused buffer.
fn native_read(src: &Path, files: &[SourceFile]) -> Result<u64> {
    Ok(files
        .par_iter()
        .map_init(Vec::new, |buf, f| {
            buf.clear();
            match File::open(src.join(&f.rel)).and_then(|mut h| h.read_to_end(buf)) {
                Ok(n) => std::hint::black_box(n) as u64,
                Err(_) => 0,
            }
        })
        .sum())
}

fn time(f: impl Fn() -> Result<u64>) -> Result<f64> {
    let t = Instant::now();
    f()?;
    Ok(t.elapsed().as_secs_f64())
}

fn ratio(a: u64, b: u64) -> f64 {
    if b == 0 {
        0.0
    } else {
        a as f64 / b as f64
    }
}

fn gb(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.2} GB", b as f64 / 1e9)
    } else {
        format!("{:.1} MB", b as f64 / 1e6)
    }
}
