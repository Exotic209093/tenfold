//! How long preparing or installing will take, estimated before starting, as a range.
//!
//! Both estimates come from a short measurement on this PC, now, with the user's own
//! data, never from a table of typical speeds:
//!
//! - **Prepare** ([`estimate_prepare`]): windows of the chosen game folder, spread
//!   evenly over all its bytes, are read from disk and compressed with the chosen
//!   setting's codec on every core. The time is the folder's bytes at the measured
//!   read speed plus at the measured compression speed (reading and compressing take
//!   turns in a pack). The download size is estimated from the same windows.
//! - **Install** ([`estimate_install`]): blocks spread evenly over the downloaded copy
//!   are read and decoded on every core, and a short test file is written (and
//!   flushed to disk, then deleted) next to the install folder. The time lies between
//!   the slower of decoding and writing (when they overlap fully) and their sum.
//!
//! The range is widened by how much the measured windows differed from each other and
//! by how few there were, and is never narrower than -25%/+30% around the middle. It
//! cannot know about other programs starting later, a disk cache that made the sample
//! read faster than the rest will be, or parts of the data unlike the sample;
//! [`Caveat`] lists what applies, for the window to say. Duplicate data, which a
//! pack stores once, is not measured: preparing a game with many duplicate files is
//! faster and smaller than estimated.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tenfold_store::codec;
use tenfold_store::progress::{check, Tracker};
use tenfold_store::Reporter;

use crate::ops;
use crate::presets::Preset;

/// Size of one sample window when preparing (a quarter of the 16 MiB blocks a pack
/// uses: big enough to compress like a block, small enough to sample widely).
pub const WINDOW: u64 = 4 << 20;
/// Most windows or blocks sampled.
pub const MAX_SAMPLES: usize = 64;
/// Size of the write test before installing.
pub const WRITE_TEST: u64 = 32 << 20;
/// Default time to spend measuring. One window or block is always measured per
/// worker, so the smallest setting cannot end with nothing.
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(10);

/// A time range: the work should take at least `low` and at most `high`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub low: Duration,
    pub high: Duration,
}

/// Something the window should say next to the range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caveat {
    /// Only a few windows could be measured (small folder, slow setting or short
    /// budget): the range is wider for it.
    FewSamples,
    /// The Unreal texture transform is on: its extra work was not measured, so
    /// preparing (or installing transformed files) can take longer than `high`.
    UnrealNotMeasured,
    /// The sample may have been read from Windows' file cache (read faster than the
    /// disk can deliver the rest): the low end may be optimistic.
    CacheMayFlatter,
    /// The write test could not be run (folder not writable yet): the time assumes
    /// writing keeps up with decoding.
    WriteNotMeasured,
}

/// A measured estimate.
#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub time: Span,
    /// Prepare only: the download size range, in bytes.
    pub size: Option<(u64, u64)>,
    /// Bytes the estimate is for (folder to pack, or game bytes to write).
    pub bytes: u64,
    /// Bytes measured, and how long measuring took.
    pub sample_bytes: u64,
    pub samples: usize,
    pub measured_for: Duration,
    /// Measured speeds in bytes per second: reading (prepare) and compressing or
    /// decoding (all cores); writing (install).
    pub read_rate: Option<f64>,
    pub work_rate: f64,
    pub write_rate: Option<f64>,
    pub caveats: Vec<Caveat>,
}

/// Estimate how long preparing `files` (relative path, size; the folder listing after
/// leaving out patterns) from `src` with `preset` takes. Reads and compresses for
/// about `budget`; progress phase "estimate"; cancel checked between windows.
pub fn estimate_prepare(
    src: &Path,
    files: &[(String, u64)],
    preset: Preset,
    unreal: bool,
    budget: Duration,
    progress: &dyn Reporter,
) -> Result<Estimate> {
    let total = files.iter().fold(0u64, |a, (_, s)| a.saturating_add(*s));
    anyhow::ensure!(total > 0, "there are no files to prepare");
    let t0 = Instant::now();
    let plan = windows(files, total, MAX_SAMPLES.min(workers() * 2).max(4));
    let tracker = Tracker::new(progress, "estimate", plan.iter().map(|w| w.2).sum(), 0);

    // Read the windows one after another (as the disk would deliver them).
    let mut data = Vec::new();
    let read_start = Instant::now();
    for (rel, off, len) in &plan {
        check(progress)?;
        if read_start.elapsed() > budget / 2 && !data.is_empty() {
            break;
        }
        let path = src.join(rel);
        let mut f = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        f.seek(SeekFrom::Start(*off))?;
        let mut buf = Vec::new();
        (&mut f)
            .take(*len)
            .read_to_end(&mut buf)
            .with_context(|| format!("read {}", path.display()))?;
        if !buf.is_empty() {
            data.push(buf);
        }
    }
    let read_secs = read_start.elapsed().as_secs_f64();
    let sample: u64 = data.iter().map(|d| d.len() as u64).sum();
    anyhow::ensure!(sample > 0, "the game folder's files could not be read");

    // Compress them on every core, for at most the rest of the budget.
    let codec = preset.codec();
    let left = budget.saturating_sub(t0.elapsed());
    let done = parallel(&data, left, progress, |d| {
        let start = Instant::now();
        let (_, out) = codec::compress(codec, d)?;
        tracker.add(d.len() as u64, 0, None);
        Ok((d.len() as u64, out.len() as u64, start.elapsed()))
    })?;
    let (rate, spread, n) = rates(&done.items, done.wall);
    let read_rate = (read_secs > 0.0).then(|| sample as f64 / read_secs);
    let mid = total as f64 / read_rate.unwrap_or(f64::INFINITY) + total as f64 / rate;
    let u = uncertainty(spread, n);
    let ratios: Vec<f64> = done
        .items
        .iter()
        .map(|&(b, c, _)| c as f64 / b.max(1) as f64)
        .collect();
    let (ratio, ratio_spread) = mean_cv(&ratios);
    let ru = (0.1 + 2.0 * ratio_spread / (n as f64).sqrt()).min(1.0);
    let size_mid = total as f64 * ratio;
    let mut caveats = Vec::new();
    if n < 8 {
        caveats.push(Caveat::FewSamples);
    }
    if unreal {
        caveats.push(Caveat::UnrealNotMeasured);
    }
    if read_rate.is_some_and(|r| r > 4e9) {
        caveats.push(Caveat::CacheMayFlatter);
    }
    Ok(Estimate {
        time: span(mid, mid, u),
        size: Some((
            (size_mid * (1.0 - ru)).max(0.0) as u64,
            ((size_mid * (1.0 + ru)) as u64).min(total.saturating_add(total / 100 + 4096)),
        )),
        bytes: total,
        sample_bytes: sample,
        samples: n,
        measured_for: t0.elapsed(),
        read_rate,
        work_rate: rate,
        write_rate: None,
        caveats,
    })
}

/// Estimate how long installing the downloaded copy at `store` into `dest` takes
/// (only what is still to write: files already installed are kept). Decodes for about
/// `budget`, then writes a test file of up to [`WRITE_TEST`] in `dest` or the nearest
/// existing folder above it (deleted again). Progress phase "estimate".
pub fn estimate_install(
    store: &Path,
    dest: &Path,
    budget: Duration,
    progress: &dyn Reporter,
) -> Result<Estimate> {
    let t0 = Instant::now();
    let info = ops::store_info(store)?;
    let to_write = ops::install_need(&info, dest).to_write;
    let s = ops::open_store(store)?;
    let blocks = s.index().blocks.len();
    anyhow::ensure!(blocks > 0, "the copy holds no data");
    let n = MAX_SAMPLES.min(workers() * 2).max(4).min(blocks);
    let picks: Vec<u32> = (0..n)
        .map(|k| ((k as u64 * 2 + 1) * blocks as u64 / (n as u64 * 2)) as u32)
        .collect();
    let transformed = s.index().files.iter().any(|f| f.transform != 0);
    let tracker = Tracker::new(
        progress,
        "estimate",
        picks
            .iter()
            .map(|&b| u64::from(s.index().blocks[b as usize].ulen))
            .sum(),
        0,
    );
    let done = parallel(&picks, budget, progress, |&b| {
        let start = Instant::now();
        let mut out = Vec::new();
        s.decode_block(b, &mut out)?;
        tracker.add(out.len() as u64, 0, None);
        Ok((out.len() as u64, 0, start.elapsed()))
    })?;
    let (rate, spread, n) = rates(&done.items, done.wall);
    let sample: u64 = done.items.iter().map(|i| i.0).sum();
    drop(s);
    check(progress)?;
    let write_rate = measure_write(dest, WRITE_TEST.min(to_write.max(1 << 20))).ok();
    let w = to_write as f64;
    let (low, high) = match write_rate {
        Some(wr) => (w / rate.min(wr), w / rate + w / wr),
        None => (w / rate, w / rate),
    };
    let mut caveats = Vec::new();
    if n < 8 {
        caveats.push(Caveat::FewSamples);
    }
    if write_rate.is_none() {
        caveats.push(Caveat::WriteNotMeasured);
    }
    if transformed {
        caveats.push(Caveat::UnrealNotMeasured);
    }
    Ok(Estimate {
        time: span(low, high, uncertainty(spread, n)),
        size: None,
        bytes: to_write,
        sample_bytes: sample,
        samples: n,
        measured_for: t0.elapsed(),
        read_rate: None,
        work_rate: rate,
        write_rate,
        caveats,
    })
}

fn workers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// `count` windows of up to [`WINDOW`] bytes at evenly spaced positions over the
/// concatenated files: (path, offset, length).
fn windows(files: &[(String, u64)], total: u64, count: usize) -> Vec<(String, u64, u64)> {
    let mut out: Vec<(String, u64, u64)> = Vec::new();
    let mut ends = Vec::with_capacity(files.len());
    let mut acc = 0u64;
    for (_, s) in files {
        acc = acc.saturating_add(*s);
        ends.push(acc);
    }
    for k in 0..count as u64 {
        let pos = ((k * 2 + 1) as u128 * total as u128 / (count as u128 * 2)) as u64;
        let i = ends.partition_point(|&e| e <= pos).min(files.len() - 1);
        let start = ends[i] - files[i].1;
        let (rel, size) = (&files[i].0, files[i].1);
        // Centre the window on `pos` inside its file.
        let len = WINDOW.min(size);
        let off = (pos - start).saturating_sub(len / 2).min(size - len);
        if out.last().is_some_and(|l| l.0 == *rel && l.1 == off) {
            continue;
        }
        out.push((rel.clone(), off, len));
    }
    out
}

/// Measured items (bytes in, bytes out, time on its thread) and the wall time.
struct Done {
    items: Vec<(u64, u64, Duration)>,
    wall: Duration,
}

/// Run `f` over `items` on every core. After `budget`, no new item starts (each worker
/// does at least one). Cancel is checked before each item.
fn parallel<T: Sync>(
    items: &[T],
    budget: Duration,
    progress: &dyn Reporter,
    f: impl Fn(&T) -> Result<(u64, u64, Duration)> + Sync,
) -> Result<Done> {
    let start = Instant::now();
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    let first_err = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers().min(items.len()) {
            s.spawn(|| {
                let mut mine = 0;
                loop {
                    if (mine > 0 && start.elapsed() > budget) || progress.cancelled() {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { return };
                    match f(item) {
                        Ok(r) => results.lock().unwrap_or_else(|p| p.into_inner()).push(r),
                        Err(e) => {
                            *first_err.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                            return;
                        }
                    }
                    mine += 1;
                }
            });
        }
    });
    check(progress)?;
    if let Some(e) = first_err.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(e);
    }
    let items = results.into_inner().unwrap_or_else(|p| p.into_inner());
    anyhow::ensure!(!items.is_empty(), "nothing could be measured");
    Ok(Done {
        items,
        wall: start.elapsed(),
    })
}

/// (all-core rate in bytes per second, spread of the per-item speeds as a coefficient
/// of variation, number of items).
fn rates(items: &[(u64, u64, Duration)], wall: Duration) -> (f64, f64, usize) {
    let bytes: u64 = items.iter().map(|i| i.0).sum();
    let rate = bytes as f64 / wall.as_secs_f64().max(1e-6);
    let per: Vec<f64> = items
        .iter()
        .map(|&(b, _, d)| d.as_secs_f64().max(1e-9) / b.max(1) as f64)
        .collect();
    (rate, mean_cv(&per).1, items.len())
}

/// Mean and coefficient of variation (0 for fewer than two values).
fn mean_cv(v: &[f64]) -> (f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0);
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    if v.len() < 2 || mean <= 0.0 {
        return (mean, 0.0);
    }
    let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (mean, var.sqrt() / mean)
}

/// Relative uncertainty from the spread of the samples and their number: at least
/// 0.3, more for few or uneven samples, at most 3 (a range of 1/4 to 4 times).
fn uncertainty(spread: f64, n: usize) -> f64 {
    let n = n.max(1) as f64;
    let mut u = 0.3 + 2.0 * spread / n.sqrt();
    if n < 8.0 {
        u += 0.5;
    }
    u.clamp(0.3, 3.0)
}

/// The range: from `low / (1 + u)` to `high * (1 + u)` seconds.
fn span(low_secs: f64, high_secs: f64, u: f64) -> Span {
    let d = |s: f64| Duration::from_secs_f64(s.clamp(0.0, 1e9));
    Span {
        low: d(low_secs / (1.0 + u)),
        high: d(high_secs * (1.0 + u)),
    }
}

/// Write `bytes` to a temporary file in `dir` (or the nearest existing folder above
/// it), flush it to disk, delete it, and return bytes per second.
fn measure_write(dir: &Path, bytes: u64) -> Result<f64> {
    let mut at = std::path::absolute(dir)?;
    while !at.is_dir() {
        at = at
            .parent()
            .map(Path::to_path_buf)
            .context("no folder to test")?;
    }
    let name = format!(".tenfold-estimate-{}.tmp", std::process::id());
    let path: PathBuf = at.join(name);
    let chunk = vec![0x5Au8; 1 << 20];
    let start = Instant::now();
    let result = (|| -> Result<()> {
        let mut f = File::create(&path)?;
        let mut left = bytes;
        while left > 0 {
            let n = left.min(chunk.len() as u64) as usize;
            f.write_all(&chunk[..n])?;
            left -= n as u64;
        }
        f.sync_all()?;
        Ok(())
    })();
    let secs = start.elapsed().as_secs_f64();
    let _ = fs::remove_file(&path);
    result?;
    Ok(bytes as f64 / secs.max(1e-6))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tenfold_store::NoProgress;

    #[test]
    fn windows_cover_the_bytes_evenly() {
        let files = vec![
            ("a".to_string(), 100u64 << 20),
            ("b".to_string(), 10),
            ("c".to_string(), 50 << 20),
        ];
        let total = files.iter().map(|f| f.1).sum();
        let w = windows(&files, total, 6);
        assert_eq!(w.len(), 6);
        // Proportional to size: four of six in "a", two in "c".
        assert_eq!(w.iter().filter(|x| x.0 == "a").count(), 4);
        assert_eq!(w.iter().filter(|x| x.0 == "c").count(), 2);
        for (rel, off, len) in &w {
            let size = files.iter().find(|f| &f.0 == rel).unwrap().1;
            assert!(off + len <= size && *len == WINDOW);
        }
        // Tiny files: whole-file windows, no duplicates.
        let tiny = vec![("x".to_string(), 7u64)];
        assert_eq!(windows(&tiny, 7, 8), [("x".to_string(), 0, 7)]);
    }

    #[test]
    fn ranges_widen_with_spread_and_few_samples() {
        assert_eq!(uncertainty(0.0, 64), 0.3);
        assert!(uncertainty(0.5, 64) > uncertainty(0.1, 64));
        assert!(uncertainty(0.1, 4) > uncertainty(0.1, 16));
        assert_eq!(uncertainty(100.0, 1), 3.0);
        let s = span(100.0, 200.0, 0.3);
        assert!((s.low.as_secs_f64() - 100.0 / 1.3).abs() < 1e-6);
        assert!((s.high.as_secs_f64() - 260.0).abs() < 1e-6);
        let (m, cv) = mean_cv(&[1.0, 1.0, 1.0]);
        assert_eq!((m, cv), (1.0, 0.0));
        assert!(mean_cv(&[1.0, 3.0]).1 > 0.5);
        assert_eq!(mean_cv(&[]), (0.0, 0.0));
    }

    fn folder(dir: &Path) -> Vec<(String, u64)> {
        let mut files = Vec::new();
        for (i, n) in [3usize << 20, 1 << 20, 200_000, 5].iter().enumerate() {
            let rel = format!("d/f{i}.bin");
            let p = dir.join(&rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let mut x = i as u64 + 1;
            let data: Vec<u8> = (0..*n)
                .map(|j| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    if j % 3 == 0 {
                        x as u8
                    } else {
                        b"level mesh "[j % 11]
                    }
                })
                .collect();
            fs::write(p, data).unwrap();
            files.push((rel, *n as u64));
        }
        files
    }

    /// The estimate is a range around a real pack of the same data. Generous bounds:
    /// this machine may be busy, which affects the measurement and the pack alike but
    /// not necessarily at the same moments.
    #[test]
    fn prepare_estimate_brackets_a_real_pack() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        let files = folder(&src);
        let e = estimate_prepare(
            &src,
            &files,
            Preset::Fast,
            false,
            Duration::from_secs(5),
            &NoProgress,
        )
        .unwrap();
        assert!(e.time.low <= e.time.high);
        assert!(e.time.high > Duration::ZERO);
        assert_eq!(e.bytes, files.iter().map(|f| f.1).sum::<u64>());
        assert!(e.samples >= 1 && e.sample_bytes > 0);
        assert!(e.work_rate > 0.0);
        let (lo, hi) = e.size.unwrap();
        assert!(lo <= hi && hi > 0);

        let start = Instant::now();
        let packed = ops::pack(
            &ops::PackPlan {
                src: src.clone(),
                store: t.path().join("store"),
                preset: Preset::Fast,
                exclude: vec![],
                unreal: false,
            },
            Arc::new(NoProgress),
        )
        .unwrap();
        let took = start.elapsed();
        assert!(
            took <= e.time.high * 20 + Duration::from_secs(10),
            "{took:?} vs {:?}",
            e.time
        );
        // The size range brackets the real store, within the same generosity.
        assert!(
            packed.store_bytes <= hi * 3 + (1 << 20) && packed.store_bytes * 3 + (1 << 20) >= lo,
            "{} vs {lo}..{hi}",
            packed.store_bytes
        );
    }

    #[test]
    fn install_estimate_measures_decode_and_write() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        folder(&src);
        let store = t.path().join("store");
        ops::pack(
            &ops::PackPlan {
                src: src.clone(),
                store: store.clone(),
                preset: Preset::Fast,
                exclude: vec![],
                unreal: false,
            },
            Arc::new(NoProgress),
        )
        .unwrap();
        let dest = t.path().join("not/yet/game");
        let e = estimate_install(&store, &dest, Duration::from_secs(5), &NoProgress).unwrap();
        assert!(e.time.low <= e.time.high);
        assert_eq!(e.bytes, (3 << 20) + (1 << 20) + 200_000 + 5);
        assert!(e.write_rate.is_some(), "{:?}", e.caveats);
        // The test file is gone and nothing was created.
        assert!(!t.path().join("not").exists());
        assert!(fs::read_dir(t.path())
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains("estimate")));

        // Already installed: nothing to write, so no time.
        ops::install(&store, &dest, &NoProgress).unwrap();
        let e = estimate_install(&store, &dest, Duration::from_secs(5), &NoProgress).unwrap();
        assert_eq!(e.bytes, 0);
        assert_eq!(e.time.low, Duration::ZERO);
    }

    struct Cancelled;
    impl Reporter for Cancelled {
        fn update(&self, _: &tenfold_store::Progress) {}
        fn cancelled(&self) -> bool {
            true
        }
    }

    #[test]
    fn estimates_cancel_and_refuse_empty_input() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("src");
        let files = folder(&src);
        let e = estimate_prepare(&src, &files, Preset::Fast, true, DEFAULT_BUDGET, &Cancelled)
            .unwrap_err();
        assert!(tenfold_store::is_cancelled(&e));
        assert!(
            estimate_prepare(&src, &[], Preset::Fast, false, DEFAULT_BUDGET, &NoProgress).is_err()
        );
        let e = estimate_prepare(
            &src,
            &files,
            Preset::Fast,
            true,
            Duration::from_secs(5),
            &NoProgress,
        )
        .unwrap();
        assert!(e.caveats.contains(&Caveat::UnrealNotMeasured));
    }
}
