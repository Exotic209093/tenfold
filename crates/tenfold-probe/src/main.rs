//! tenfold-probe: measure how compressible and dedupable a real folder is.
//!
//! Read-only. Walks a folder, reads each regular file and records, per file
//! extension: order-0 entropy, LZ4 and zstd ratios with timings, and
//! content-defined-chunking dedup savings. Output never contains file names.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use serde::Serialize;
use walkdir::WalkDir;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Folder to scan (read-only).
    root: PathBuf,

    /// zstd compression level.
    #[arg(long, default_value_t = 3)]
    zstd_level: i32,

    /// Only read the first N MiB of each file, to bound run time on huge files.
    #[arg(long, default_value_t = 64)]
    max_file_mib: u64,

    /// Only measure files with this extension (case-insensitive, without the dot).
    #[arg(long)]
    ext: Option<String>,

    /// Measure only every Nth file, to sample very large folders cheaply.
    /// Dedup across files is underestimated when sampling.
    #[arg(long, default_value_t = 1)]
    every: u64,

    /// Average content-defined chunk size in KiB (min = avg/4, max = avg*4).
    #[arg(long, default_value_t = 16)]
    chunk_kib: u32,

    /// Write the full result as JSON to this path.
    #[arg(long)]
    json: Option<PathBuf>,

    /// Number of extension rows to print.
    #[arg(long, default_value_t = 25)]
    top: usize,
}

#[derive(Default, Serialize, Clone)]
struct Stats {
    files: u64,
    /// Bytes actually read and measured.
    bytes: u64,
    /// Sum over files of (bytes * order-0 entropy / 8): a rough lower bound for simple coders.
    entropy_bytes: f64,
    lz4_bytes: u64,
    zstd_bytes: u64,
    /// Bytes in chunks not seen earlier in the scan.
    unique_bytes: u64,
    /// zstd size of the unique chunks only: approximates dedup-then-compress.
    dedup_zstd_bytes: u64,
    #[serde(skip)]
    lz4_comp: Duration,
    #[serde(skip)]
    lz4_decomp: Duration,
    #[serde(skip)]
    zstd_comp: Duration,
    #[serde(skip)]
    zstd_decomp: Duration,
}

impl Stats {
    fn add(&mut self, o: &Stats) {
        self.files += o.files;
        self.bytes += o.bytes;
        self.entropy_bytes += o.entropy_bytes;
        self.lz4_bytes += o.lz4_bytes;
        self.zstd_bytes += o.zstd_bytes;
        self.unique_bytes += o.unique_bytes;
        self.dedup_zstd_bytes += o.dedup_zstd_bytes;
        self.lz4_comp += o.lz4_comp;
        self.lz4_decomp += o.lz4_decomp;
        self.zstd_comp += o.zstd_comp;
        self.zstd_decomp += o.zstd_decomp;
    }

    fn report(&self) -> Report {
        let mbps = |d: Duration| {
            let s = d.as_secs_f64();
            if s > 0.0 {
                self.bytes as f64 / 1e6 / s
            } else {
                0.0
            }
        };
        Report {
            files: self.files,
            bytes: self.bytes,
            entropy_ratio: ratio(self.bytes as f64, self.entropy_bytes),
            lz4_ratio: ratio(self.bytes as f64, self.lz4_bytes as f64),
            zstd_ratio: ratio(self.bytes as f64, self.zstd_bytes as f64),
            dedup_ratio: ratio(self.bytes as f64, self.unique_bytes as f64),
            dedup_zstd_ratio: ratio(self.bytes as f64, self.dedup_zstd_bytes as f64),
            lz4_comp_mbps: mbps(self.lz4_comp),
            lz4_decomp_mbps: mbps(self.lz4_decomp),
            zstd_comp_mbps: mbps(self.zstd_comp),
            zstd_decomp_mbps: mbps(self.zstd_decomp),
            raw: self.clone(),
        }
    }
}

#[derive(Serialize)]
struct Report {
    files: u64,
    bytes: u64,
    entropy_ratio: f64,
    lz4_ratio: f64,
    zstd_ratio: f64,
    dedup_ratio: f64,
    dedup_zstd_ratio: f64,
    lz4_comp_mbps: f64,
    lz4_decomp_mbps: f64,
    zstd_comp_mbps: f64,
    zstd_decomp_mbps: f64,
    raw: Stats,
}

#[derive(Serialize)]
struct Output {
    tool: &'static str,
    version: &'static str,
    zstd_level: i32,
    chunk_kib: u32,
    max_file_mib: u64,
    skipped_files: u64,
    total: Report,
    by_extension: BTreeMap<String, Report>,
}

fn ratio(logical: f64, stored: f64) -> f64 {
    if stored > 0.0 {
        logical / stored
    } else {
        0.0
    }
}

/// Order-0 Shannon entropy in bits per byte.
fn entropy_bits(data: &[u8]) -> f64 {
    let mut counts = [0u64; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let n = data.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

fn extension_key(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| e.len() <= 12 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "(none)".to_string())
}

fn read_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::new();
    fs::File::open(path)?.take(cap).read_to_end(&mut buf)?;
    Ok(buf)
}

struct Measurer {
    zstd_level: i32,
    min_chunk: u32,
    avg_chunk: u32,
    max_chunk: u32,
    seen: HashSet<[u8; 32]>,
}

impl Measurer {
    fn measure(&mut self, data: &[u8]) -> Result<Stats> {
        let mut s = Stats {
            files: 1,
            bytes: data.len() as u64,
            entropy_bytes: data.len() as f64 * entropy_bits(data) / 8.0,
            ..Default::default()
        };

        let t = Instant::now();
        let lz4 = lz4_flex::compress_prepend_size(data);
        s.lz4_comp = t.elapsed();
        s.lz4_bytes = lz4.len() as u64;
        let t = Instant::now();
        let back = lz4_flex::decompress_size_prepended(&lz4).context("lz4 round trip")?;
        s.lz4_decomp = t.elapsed();
        anyhow::ensure!(back == data, "lz4 round trip mismatch");

        let t = Instant::now();
        let z = zstd::bulk::compress(data, self.zstd_level)?;
        s.zstd_comp = t.elapsed();
        s.zstd_bytes = z.len() as u64;
        let t = Instant::now();
        let back = zstd::bulk::decompress(&z, data.len())?;
        s.zstd_decomp = t.elapsed();
        anyhow::ensure!(back == data, "zstd round trip mismatch");

        let mut unique = Vec::new();
        for c in fastcdc::v2020::FastCDC::new(data, self.min_chunk, self.avg_chunk, self.max_chunk)
        {
            let chunk = &data[c.offset..c.offset + c.length];
            if self.seen.insert(*blake3::hash(chunk).as_bytes()) {
                unique.extend_from_slice(chunk);
            }
        }
        s.unique_bytes = unique.len() as u64;
        if !unique.is_empty() {
            s.dedup_zstd_bytes = zstd::bulk::compress(&unique, self.zstd_level)?.len() as u64;
        }
        Ok(s)
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let avg = args.chunk_kib.max(1) * 1024;
    let mut m = Measurer {
        zstd_level: args.zstd_level,
        min_chunk: (avg / 4).max(64),
        avg_chunk: avg,
        max_chunk: avg * 4,
        seen: HashSet::new(),
    };
    let cap = args.max_file_mib.max(1) * 1024 * 1024;

    let mut total = Stats::default();
    let mut by_ext: BTreeMap<String, Stats> = BTreeMap::new();
    let mut skipped = 0u64;
    let mut seen_files = 0u64;
    let started = Instant::now();

    for entry in WalkDir::new(&args.root).follow_links(false) {
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(want) = &args.ext {
            if extension_key(entry.path()) != want.to_ascii_lowercase() {
                continue;
            }
        }
        seen_files += 1;
        if !(seen_files - 1).is_multiple_of(args.every.max(1)) {
            continue;
        }
        let Ok(data) = read_capped(entry.path(), cap) else {
            skipped += 1;
            continue;
        };
        if data.is_empty() {
            continue;
        }
        let s = m.measure(&data)?;
        total.add(&s);
        by_ext
            .entry(extension_key(entry.path()))
            .or_default()
            .add(&s);
        if total.files.is_multiple_of(2000) {
            eprintln!(
                "… {} files, {:.1} GB",
                total.files,
                total.bytes as f64 / 1e9
            );
        }
    }

    let out = Output {
        tool: "tenfold-probe",
        version: env!("CARGO_PKG_VERSION"),
        zstd_level: args.zstd_level,
        chunk_kib: args.chunk_kib,
        max_file_mib: args.max_file_mib,
        skipped_files: skipped,
        total: total.report(),
        by_extension: by_ext
            .iter()
            .map(|(k, v)| (k.clone(), v.report()))
            .collect(),
    };

    print_table(&out, args.top);
    eprintln!(
        "scanned in {:.1}s, {} unreadable entries skipped",
        started.elapsed().as_secs_f64(),
        skipped
    );

    if let Some(path) = &args.json {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, serde_json::to_string_pretty(&out)?)?;
        eprintln!("wrote {}", path.display());
    }
    Ok(())
}

fn print_table(out: &Output, top: usize) {
    println!(
        "{:<10} {:>8} {:>10} {:>7} {:>6} {:>6} {:>6} {:>9} {:>10} {:>10}",
        "ext", "files", "MB", "share", "H0x", "lz4x", "zstdx", "dedupx", "dedup+zx", "zstd-d MB/s"
    );
    let mut rows: Vec<_> = out.by_extension.iter().collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1.bytes));
    let total_bytes = out.total.bytes.max(1) as f64;
    let line = |name: &str, r: &Report| {
        println!(
            "{:<10} {:>8} {:>10.1} {:>6.1}% {:>6.2} {:>6.2} {:>6.2} {:>9.2} {:>10.2} {:>10.0}",
            name,
            r.files,
            r.bytes as f64 / 1e6,
            100.0 * r.bytes as f64 / total_bytes,
            r.entropy_ratio,
            r.lz4_ratio,
            r.zstd_ratio,
            r.dedup_ratio,
            r.dedup_zstd_ratio,
            r.zstd_decomp_mbps
        );
    };
    for (k, r) in rows.into_iter().take(top) {
        line(k, r);
    }
    line("TOTAL", &out.total);
    println!(
        "\nRatios are logical/stored (10.00 = the tenfold target). H0x = order-0 entropy bound."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measurer() -> Measurer {
        Measurer {
            zstd_level: 3,
            min_chunk: 1024,
            avg_chunk: 4096,
            max_chunk: 16384,
            seen: HashSet::new(),
        }
    }

    #[test]
    fn entropy_bounds() {
        assert_eq!(entropy_bits(&[7u8; 1000]), 0.0);
        let all: Vec<u8> = (0..=255u8).collect();
        assert!((entropy_bits(&all) - 8.0).abs() < 1e-9);
    }

    #[test]
    fn duplicate_file_fully_dedups() {
        let mut m = measurer();
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 2654435761) as u8).collect();
        let first = m.measure(&data).unwrap();
        let second = m.measure(&data).unwrap();
        assert!(first.unique_bytes > 0);
        assert_eq!(second.unique_bytes, 0);
    }

    #[test]
    fn repetitive_text_compresses() {
        let mut m = measurer();
        let data = b"hello tenfold ".repeat(10_000);
        let s = m.measure(&data).unwrap();
        assert!(s.zstd_bytes * 10 < s.bytes);
    }

    #[test]
    fn extension_key_is_sanitised() {
        assert_eq!(extension_key(Path::new("a/b.RS")), "rs");
        assert_eq!(extension_key(Path::new("Makefile")), "(none)");
    }
}
