//! Hardware gauge: measure the machine's real limits, then compute the best read speed
//! each codec could reach on this data (the "roofline").
//!
//! roofline = min(disk_seq * ratio, decode on all cores, memcpy bandwidth)

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{ensure, Result};
use rayon::prelude::*;
use serde::Serialize;
use tenfold_store::codec::{self, BlockCodec, Codec};
use tenfold_store::io::{open_unbuffered, read_at, AlignedBuf, ALIGN};

const REQUEST: u64 = 1 << 20;
const SAMPLE_BYTES: u64 = 256 << 20;
const BLOCK: usize = 256 * 1024;

#[derive(Serialize)]
pub struct Gauge {
    pub threads: usize,
    pub disk_seq_gbps: f64,
    pub disk_seq_bytes: u64,
    /// Fastest sequential read seen in the sweep (or the fixed run): the disk ceiling.
    pub disk_best_gbps: f64,
    pub disk_sweep: Vec<SweepPoint>,
    pub disk_rand4k_qd1_us: f64,
    pub memcpy_gbps: f64,
    pub sample_bytes: u64,
    pub codecs: Vec<CodecGauge>,
}

/// One point of the queue-depth sweep.
#[derive(Serialize)]
pub struct SweepPoint {
    pub queue_depth: usize,
    pub request_mib: u64,
    pub gbps: f64,
}

#[derive(Serialize)]
pub struct CodecGauge {
    pub codec: String,
    pub ratio: f64,
    pub encode_all_gbps: f64,
    pub decode_1core_gbps: f64,
    pub decode_all_gbps: f64,
    /// Best logical read speed this codec allows on this machine and data.
    pub roofline_gbps: f64,
    pub limited_by: &'static str,
}

pub fn run(file: &Path, max_gib: u64, threads: usize) -> Result<Gauge> {
    let size = fs::metadata(file)?.len();
    let span = size.min(max_gib << 30) / REQUEST * REQUEST;
    ensure!(span >= REQUEST, "gauge file must be at least 1 MiB");

    eprintln!("disk: sequential unbuffered read, {threads} threads...");
    let disk_seq_gbps = disk_seq(file, span, threads, REQUEST)?;
    eprintln!("disk: queue-depth sweep...");
    let disk_sweep = disk_sweep(file, span)?;
    let disk_best_gbps = disk_sweep
        .iter()
        .map(|p| p.gbps)
        .fold(disk_seq_gbps, f64::max);
    eprintln!("disk: 4 KiB random reads at queue depth 1...");
    let disk_rand4k_qd1_us = disk_rand4k(file, span, 4000)?;
    eprintln!("memory: copy bandwidth...");
    let memcpy_gbps = memcpy_bw(threads);

    eprintln!(
        "codecs: encode and decode a {} MiB sample...",
        SAMPLE_BYTES >> 20
    );
    let mut sample = Vec::new();
    fs::File::open(file)?
        .take(SAMPLE_BYTES)
        .read_to_end(&mut sample)?;
    let blocks: Vec<&[u8]> = sample.chunks(BLOCK).collect();

    let mut codecs = Vec::new();
    for c in [
        Codec::Lz4,
        Codec::Zstd(1),
        Codec::Zstd(3),
        Codec::Zstd(9),
        Codec::Tfz(1),
        Codec::Tfz(3),
        Codec::Tfz(5),
    ] {
        let g = codec_gauge(c, &blocks, sample.len())?;
        let disk_side = disk_best_gbps * g.0;
        let (roofline_gbps, limited_by) = [
            (disk_side, "disk"),
            (g.3, "decode"),
            (memcpy_gbps, "memory"),
        ]
        .into_iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .expect("non-empty");
        codecs.push(CodecGauge {
            codec: c.to_string(),
            ratio: g.0,
            encode_all_gbps: g.1,
            decode_1core_gbps: g.2,
            decode_all_gbps: g.3,
            roofline_gbps,
            limited_by,
        });
    }

    Ok(Gauge {
        threads,
        disk_seq_gbps,
        disk_seq_bytes: span,
        disk_best_gbps,
        disk_sweep,
        disk_rand4k_qd1_us,
        memcpy_gbps,
        sample_bytes: sample.len() as u64,
        codecs,
    })
}

impl Gauge {
    pub fn print(&self) {
        println!("threads              {}", self.threads);
        println!(
            "disk sequential      {:.2} GB/s  (unbuffered, {:.1} GB read)",
            self.disk_seq_gbps,
            self.disk_seq_bytes as f64 / 1e9
        );
        println!(
            "disk ceiling         {:.2} GB/s  (best of the sweep below)",
            self.disk_best_gbps
        );
        let mut sizes: Vec<u64> = self.disk_sweep.iter().map(|p| p.request_mib).collect();
        sizes.dedup();
        print!("disk sweep GB/s      QD");
        for s in &sizes {
            print!("  {:>7}", format!("{s} MiB"));
        }
        println!();
        let mut depths: Vec<usize> = self.disk_sweep.iter().map(|p| p.queue_depth).collect();
        depths.sort_unstable();
        depths.dedup();
        for qd in depths {
            print!("                     {qd:>2}");
            for s in &sizes {
                let g = self
                    .disk_sweep
                    .iter()
                    .find(|p| p.queue_depth == qd && p.request_mib == *s)
                    .map_or(0.0, |p| p.gbps);
                print!("  {g:>7.2}");
            }
            println!();
        }
        println!(
            "disk 4 KiB random   {:.0} us per read (QD1)",
            self.disk_rand4k_qd1_us
        );
        println!("memory copy          {:.1} GB/s", self.memcpy_gbps);
        println!();
        println!(
            "{:<8} {:>6} {:>10} {:>10} {:>10} {:>10}  limit",
            "codec", "ratio", "enc all", "dec 1core", "dec all", "ROOFLINE"
        );
        println!(
            "{:<8} {:>6.2} {:>10} {:>10} {:>10} {:>10.2}  disk",
            "native", 1.0, "-", "-", "-", self.disk_seq_gbps
        );
        for c in &self.codecs {
            println!(
                "{:<8} {:>6.2} {:>10.2} {:>10.2} {:>10.2} {:>10.2}  {}",
                c.codec,
                c.ratio,
                c.encode_all_gbps,
                c.decode_1core_gbps,
                c.decode_all_gbps,
                c.roofline_gbps,
                c.limited_by
            );
        }
        println!("\nAll speeds are GB/s of logical (uncompressed) data. ROOFLINE / native = best possible speedup.");
    }
}

/// `threads` threads (queue depth = threads), each with its own unbuffered handle, read
/// `request`-byte requests; `span` is a multiple of `request`.
/// Synchronous Windows handles serialise I/O, so handles must not be shared.
fn disk_seq(file: &Path, span: u64, threads: usize, request: u64) -> Result<f64> {
    let next = AtomicU64::new(0);
    let t = Instant::now();
    std::thread::scope(|s| -> Result<()> {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| -> Result<()> {
                    let f = open_unbuffered(file)?;
                    let mut buf = AlignedBuf::new(request as usize);
                    loop {
                        let off = next.fetch_add(request, Ordering::Relaxed);
                        if off >= span {
                            return Ok(());
                        }
                        read_at(&f, off, buf.as_mut_slice())?;
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().expect("disk worker panicked")?;
        }
        Ok(())
    })?;
    Ok(span as f64 / 1e9 / t.elapsed().as_secs_f64())
}

/// Queue depths and request sizes swept to find the disk ceiling.
const SWEEP_DEPTHS: [usize; 7] = [1, 2, 4, 8, 16, 32, 64];
const SWEEP_REQUEST_MIB: [u64; 3] = [1, 4, 8];
/// Bytes read per sweep point at most.
const SWEEP_BYTES: u64 = 2 << 30;

fn disk_sweep(file: &Path, span: u64) -> Result<Vec<SweepPoint>> {
    let mut points = Vec::new();
    for mib in SWEEP_REQUEST_MIB {
        let request = mib << 20;
        let bytes = span.min(SWEEP_BYTES) / request * request;
        if bytes == 0 {
            continue;
        }
        for qd in SWEEP_DEPTHS {
            points.push(SweepPoint {
                queue_depth: qd,
                request_mib: mib,
                gbps: disk_seq(file, bytes, qd, request)?,
            });
        }
    }
    Ok(points)
}

fn disk_rand4k(file: &Path, span: u64, reads: u32) -> Result<f64> {
    let f = open_unbuffered(file)?;
    let mut buf = AlignedBuf::new(ALIGN);
    let slots = span / ALIGN as u64;
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let t = Instant::now();
    for _ in 0..reads {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        read_at(&f, (x % slots) * ALIGN as u64, buf.as_mut_slice())?;
    }
    Ok(t.elapsed().as_secs_f64() * 1e6 / reads as f64)
}

fn memcpy_bw(threads: usize) -> f64 {
    const PER_THREAD: usize = 64 << 20;
    const PASSES: usize = 8;
    let t = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let src = vec![1u8; PER_THREAD];
                let mut dst = vec![0u8; PER_THREAD];
                for _ in 0..PASSES {
                    dst.copy_from_slice(std::hint::black_box(&src));
                    std::hint::black_box(&mut dst);
                }
            });
        }
    });
    (threads * PER_THREAD * PASSES) as f64 / 1e9 / t.elapsed().as_secs_f64()
}

/// Returns (ratio, encode all-core GB/s, decode 1-core GB/s, decode all-core GB/s).
fn codec_gauge(c: Codec, blocks: &[&[u8]], total: usize) -> Result<(f64, f64, f64, f64)> {
    let t = Instant::now();
    let encoded: Vec<(BlockCodec, Vec<u8>, usize)> = blocks
        .par_iter()
        .map(|b| codec::compress(c, b).map(|(tag, out)| (tag, out, b.len())))
        .collect::<Result<_>>()?;
    let enc = total as f64 / 1e9 / t.elapsed().as_secs_f64();
    let stored: usize = encoded.iter().map(|e| e.1.len()).sum();

    let mut buf = vec![0u8; BLOCK];
    let t = Instant::now();
    for (tag, data, len) in &encoded {
        codec::decompress_into(*tag, data, &mut buf[..*len])?;
    }
    let dec1 = total as f64 / 1e9 / t.elapsed().as_secs_f64();

    // Several passes so the all-core figure is not dominated by thread start-up.
    const PASSES: usize = 4;
    let t = Instant::now();
    for _ in 0..PASSES {
        encoded
            .par_iter()
            .map_init(
                || vec![0u8; BLOCK],
                |buf, (tag, data, len)| codec::decompress_into(*tag, data, &mut buf[..*len]),
            )
            .collect::<Result<Vec<()>>>()?;
    }
    let dec_all = (total * PASSES) as f64 / 1e9 / t.elapsed().as_secs_f64();

    Ok((total as f64 / stored as f64, enc, dec1, dec_all))
}

/// Single-core codec comparison on a slice of one file. Light: one thread only.
pub fn codecs(
    file: &Path,
    offset_mib: u64,
    mib: u64,
    block_kib: usize,
    list: &[Codec],
) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(file)?;
    f.seek(SeekFrom::Start(offset_mib << 20))?;
    let mut sample = Vec::new();
    f.take(mib << 20).read_to_end(&mut sample)?;
    ensure!(
        !sample.is_empty(),
        "sample is empty (offset past end of file?)"
    );
    let block = block_kib * 1024;
    let blocks: Vec<&[u8]> = sample.chunks(block).collect();
    let total = sample.len() as f64;
    println!(
        "{} MiB sample at {} MiB, {} KiB blocks, single core",
        sample.len() >> 20,
        offset_mib,
        block_kib
    );
    println!(
        "{:<8} {:>7} {:>10} {:>10}",
        "codec", "ratio", "enc MB/s", "dec MB/s"
    );
    for &c in list {
        let t = Instant::now();
        let enc: Vec<(BlockCodec, Vec<u8>, usize)> = blocks
            .iter()
            .map(|b| codec::compress(c, b).map(|(tag, out)| (tag, out, b.len())))
            .collect::<Result<_>>()?;
        let enc_s = t.elapsed().as_secs_f64();
        let stored: usize = enc.iter().map(|e| e.1.len()).sum();
        let mut buf = vec![0u8; block];
        // Best of three decode passes.
        let mut dec_s = f64::MAX;
        for _ in 0..3 {
            let t = Instant::now();
            for (tag, data, len) in &enc {
                codec::decompress_into(*tag, data, &mut buf[..*len])?;
            }
            dec_s = dec_s.min(t.elapsed().as_secs_f64());
        }
        for ((tag, data, len), orig) in enc.iter().zip(&blocks) {
            codec::decompress_into(*tag, data, &mut buf[..*len])?;
            ensure!(&buf[..*len] == *orig, "{c} round trip mismatch");
        }
        println!(
            "{:<8} {:>7.3} {:>10.0} {:>10.0}",
            c.to_string(),
            total / stored as f64,
            total / 1e6 / enc_s,
            total / 1e6 / dec_s
        );
    }
    Ok(())
}
