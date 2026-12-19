//! `tenfold unreal-umap`: measurements on UE4 map packages (read-only).
//!
//! - `regions`: the `unreal-probe` region breakdown over a fixed file list.
//! - `census`: every zlib stream inside reflection-capture exports, read from the
//!   package header and those exports only (no bulk data): counts, bytes, unique bytes.
//! - `captures`: the unique capture streams of the list, inflated, filtered and
//!   compressed with tfz, with encode/decode times.
//! - `landscape`: `PF_B8G8R8A8` texture mips, as stored today against transforms that
//!   know the width, height and channels.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{ensure, Context, Result};
use flate2::{Decompress, FlushDecompress};
use rayon::prelude::*;
use tenfold_store::tfz;
use tenfold_store::unreal::package::{parse_summary_head, Package};
use tenfold_store::unreal::probe;

pub struct Options<'a> {
    pub root: &'a Path,
    pub list: &'a Path,
    pub max_files: usize,
    pub levels: Vec<u8>,
}

pub fn list_files(o: &Options) -> Result<Vec<String>> {
    Ok(fs::read_to_string(o.list)?
        .lines()
        .filter_map(|l| l.split('\t').next())
        .filter(|l| !l.is_empty())
        .take(o.max_files)
        .map(str::to_owned)
        .collect())
}

fn read_at(f: &mut File, at: usize, len: usize) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at as u64))?;
    let mut b = vec![0u8; len];
    f.read_exact(&mut b)?;
    Ok(b)
}

/// The package tables and the bytes of every export whose class matches `want`, read
/// without the rest of the file.
fn exports_of(path: &Path, want: impl Fn(&str) -> bool) -> Result<Vec<(String, Vec<u8>)>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len() as usize;
    let head = read_at(&mut f, 0, len.min(1 << 16))?;
    let s = parse_summary_head(&head, len)?;
    let head = read_at(&mut f, 0, s.total_header_size)?;
    let pkg = Package::parse_head(&head, len)?;
    let mut out = Vec::new();
    for e in pkg.exports.iter().filter(|e| want(&e.class_name)) {
        out.push((
            e.class_name.clone(),
            read_at(&mut f, e.serial_offset, e.serial_size)?,
        ));
    }
    Ok(out)
}

fn u32_at(b: &[u8], i: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?) as usize)
}

/// `[count][uncompressed][compressed][zlib stream]` with count = compressed + 8
/// (`FReflectionCaptureFullHDRDerivedData::CompressedCapturedData` as a `TArray<uint8>`).
/// Returns (stream offset, stream length, inflated length).
pub fn find_streams(p: &[u8]) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 14 <= p.len() {
        if let (Some(a), Some(u), Some(c)) = (u32_at(p, i), u32_at(p, i + 4), u32_at(p, i + 8)) {
            if a == c + 8 && p[i + 12] == 0x78 && u <= 64 << 20 && c > 2 && i + 12 + c <= p.len() {
                out.push((i + 12, c, u));
                i += 12 + c;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Inflate a zlib stream that must produce exactly `len` bytes and consume all of `z`.
pub fn inflate(z: &[u8], len: usize) -> Result<Vec<u8>> {
    let mut d = Decompress::new(true);
    let mut out = vec![0u8; len];
    let st = d.decompress(z, &mut out, FlushDecompress::Finish)?;
    ensure!(
        matches!(st, flate2::Status::StreamEnd)
            && d.total_out() as usize == len
            && d.total_in() as usize == z.len(),
        "stream does not inflate to exactly {len} bytes"
    );
    Ok(out)
}

fn key(b: &[u8]) -> (u64, usize) {
    let mut h = DefaultHasher::new();
    b.hash(&mut h);
    (h.finish(), b.len())
}

#[derive(Default)]
struct Census {
    files: u64,
    failed: u64,
    exports: u64,
    export_bytes: u64,
    streams: u64,
    stream_bytes: u64,
    inflated_bytes: u64,
    bad_inflate: u64,
    unique: HashSet<(u64, usize)>,
    unique_bytes: u64,
    unique_inflated: u64,
    sizes: BTreeMap<usize, u64>,
    /// `TENFOLD_CAPTURE_DUMP=<file>`: each unique stream with its 12-byte record header
    /// is appended there, for `tools/zlib-exact.pl`.
    dump: Option<File>,
}

pub fn census(o: &Options) -> Result<()> {
    let files = list_files(o)?;
    let dump = match std::env::var_os("TENFOLD_CAPTURE_DUMP") {
        Some(p) => Some(File::create_new(p)?),
        None => None,
    };
    let c = Mutex::new(Census {
        dump,
        ..Census::default()
    });
    files.par_iter().for_each(|rel| {
        let caps = exports_of(&o.root.join(rel), |c| c.contains("ReflectionCapture"));
        let Ok(mut t) = c.lock() else { return };
        t.files += 1;
        let Ok(caps) = caps else {
            t.failed += 1;
            return;
        };
        for (_, p) in caps {
            t.exports += 1;
            t.export_bytes += p.len() as u64;
            for (at, len, u) in find_streams(&p) {
                let z = &p[at..at + len];
                t.streams += 1;
                t.stream_bytes += len as u64;
                t.inflated_bytes += u as u64;
                *t.sizes.entry(u).or_default() += 1;
                if t.unique.insert(key(z)) {
                    t.unique_bytes += len as u64;
                    t.unique_inflated += u as u64;
                    if let Some(d) = t.dump.as_mut() {
                        let mut rec = p[at - 12..at + len].to_vec();
                        rec.extend_from_slice(b"\n\n");
                        if let Err(e) = d.write_all(&rec) {
                            eprintln!("capture dump: {e}");
                        }
                    }
                    if inflate(z, u).is_err() {
                        t.bad_inflate += 1;
                    }
                }
            }
        }
    });
    let t = c.into_inner().unwrap_or_default();
    let mb = |b: u64| b as f64 / 1e6;
    println!(
        "{} files ({} unparsed), {} capture exports {:.1} MB",
        t.files,
        t.failed,
        t.exports,
        mb(t.export_bytes)
    );
    println!(
        "{} zlib streams {:.1} MB (inflated {:.1} MB); unique {} streams {:.1} MB (inflated {:.1} MB); {} unique fail to inflate",
        t.streams,
        mb(t.stream_bytes),
        mb(t.inflated_bytes),
        t.unique.len(),
        mb(t.unique_bytes),
        mb(t.unique_inflated),
        t.bad_inflate
    );
    for (u, n) in &t.sizes {
        println!("  inflated size {u}: {n} streams");
    }
    Ok(())
}

/// Faces of a capture cubemap as stored: mip-major (`for mip { for face }`) or
/// face-major, `size` the top mip's width, 8 bytes per pixel (four f16).
fn faces(len: usize, mip_major: bool) -> Option<Vec<(usize, usize)>> {
    // Find the top size: 6 * sum(s^2 / 4^m) * 8 == len.
    let mut size = 1;
    let total = |s: usize| {
        let (mut t, mut w) = (0, s);
        loop {
            t += w * w;
            if w == 1 {
                break;
            }
            w /= 2;
        }
        t * 6 * 8
    };
    while total(size) < len {
        size *= 2;
    }
    if total(size) != len {
        return None;
    }
    let mut mips = vec![];
    let mut w = size;
    loop {
        mips.push(w);
        if w == 1 {
            break;
        }
        w /= 2;
    }
    let mut out = vec![];
    let mut at = 0;
    if mip_major {
        for &w in &mips {
            for _ in 0..6 {
                out.push((at, w));
                at += w * w * 8;
            }
        }
    } else {
        // face-major: for face { for mip }
        for _ in 0..6 {
            for &w in &mips {
                out.push((at, w));
                at += w * w * 8;
            }
        }
    }
    Some(out)
}

fn med(a: i32, b: i32, c: i32) -> i32 {
    // LOCO-I median edge detector: a = left, b = up, c = upper-left.
    if c >= a.max(b) {
        a.min(b)
    } else if c <= a.min(b) {
        a.max(b)
    } else {
        a + b - c
    }
}

/// f16 bits mapped to an integer that is monotonic in the float value.
fn ord16(v: u16) -> i32 {
    if v & 0x8000 != 0 {
        -i32::from(v & 0x7FFF)
    } else {
        i32::from(v)
    }
}

/// Capture transform variants: channel planes, optionally with 2-D prediction per
/// face (MED on order-preserving f16 integers), residuals zigzagged, then each u16
/// plane split into low and high byte planes.
fn variant(raw: &[u8], layout: &[(usize, usize)], pred: bool) -> Vec<u8> {
    let mut planes: Vec<Vec<u16>> = (0..4).map(|_| Vec::with_capacity(raw.len() / 8)).collect();
    for &(at, w) in layout {
        let px = |x: usize, y: usize, ch: usize| -> i32 {
            let i = at + (y * w + x) * 8 + ch * 2;
            ord16(u16::from_le_bytes([raw[i], raw[i + 1]]))
        };
        for (ch, plane) in planes.iter_mut().enumerate() {
            for y in 0..w {
                for x in 0..w {
                    let v = px(x, y, ch);
                    let r = if !pred {
                        v
                    } else {
                        let p = match (x, y) {
                            (0, 0) => 0,
                            (_, 0) => px(x - 1, 0, ch),
                            (0, _) => px(0, y - 1, ch),
                            _ => med(px(x - 1, y, ch), px(x, y - 1, ch), px(x - 1, y - 1, ch)),
                        };
                        let d = v - p;
                        (d << 1) ^ (d >> 31)
                    };
                    plane.push(r as u16);
                }
            }
        }
    }
    let mut out = Vec::with_capacity(raw.len());
    for p in &planes {
        out.extend(p.iter().map(|v| *v as u8));
        out.extend(p.iter().map(|v| (*v >> 8) as u8));
    }
    out
}

#[derive(Default, Clone)]
struct Cost {
    bytes: u64,
    enc_ns: u64,
    dec_ns: u64,
}

fn tfz_cost(data: &[u8], level: u8) -> Cost {
    let mut c = Cost::default();
    for chunk in data.chunks(probe::BLOCK) {
        let t = Instant::now();
        let z = tfz::compress(chunk, level);
        c.enc_ns += t.elapsed().as_nanos() as u64;
        let mut out = vec![0u8; chunk.len()];
        let t = Instant::now();
        tfz::decompress(&z, &mut out).expect("tfz round trip");
        c.dec_ns += t.elapsed().as_nanos() as u64;
        assert_eq!(out, chunk);
        c.bytes += z.len() as u64;
    }
    c
}

const VARIANTS: [&str; 6] = [
    "zlib as stored",
    "inflated",
    "planes (mip-major)",
    "planes+MED (mip-major)",
    "planes (face-major)",
    "planes+MED (face-major)",
];

pub fn captures(o: &Options) -> Result<()> {
    let files = list_files(o)?;
    let seen = Mutex::new(HashSet::new());
    // per variant, per level
    let acc = Mutex::new((
        0u64,
        0u64,
        0u64,
        0u64,
        vec![vec![Cost::default(); o.levels.len()]; VARIANTS.len()],
    ));
    files.par_iter().for_each(|rel| {
        let Ok(caps) = exports_of(&o.root.join(rel), |c| c.contains("ReflectionCapture")) else {
            return;
        };
        for (_, p) in caps {
            for (at, len, u) in find_streams(&p) {
                let z = &p[at..at + len];
                if !seen.lock().is_ok_and(|mut s| s.insert(key(z))) {
                    continue;
                }
                let t = Instant::now();
                let Ok(raw) = inflate(z, u) else { continue };
                let inflate_ns = t.elapsed().as_nanos() as u64;
                let mut inputs = vec![z.to_vec(), raw.clone()];
                for mip_major in [true, false] {
                    let Some(layout) = faces(u, mip_major) else {
                        return;
                    };
                    inputs.push(variant(&raw, &layout, false));
                    inputs.push(variant(&raw, &layout, true));
                }
                let costs: Vec<Vec<Cost>> = inputs
                    .iter()
                    .map(|d| o.levels.iter().map(|&l| tfz_cost(d, l)).collect())
                    .collect();
                let Ok(mut a) = acc.lock() else { return };
                a.0 += 1;
                a.1 += len as u64;
                a.2 += u as u64;
                a.3 += inflate_ns;
                for (av, cv) in a.4.iter_mut().zip(costs) {
                    for (x, y) in av.iter_mut().zip(cv) {
                        x.bytes += y.bytes;
                        x.enc_ns += y.enc_ns;
                        x.dec_ns += y.dec_ns;
                    }
                }
            }
        }
    });
    let (n, zbytes, rbytes, inflate_ns, per) = acc.into_inner().unwrap_or_default();
    let mb = |b: u64| b as f64 / 1e6;
    let rate = |b: u64, ns: u64| b as f64 / 1e6 / (ns.max(1) as f64 / 1e9);
    println!(
        "{n} unique streams, {:.2} MB stored zlib, {:.2} MB inflated; zlib-rs inflate {:.0} MB/s (inflated bytes)",
        mb(zbytes),
        mb(rbytes),
        rate(rbytes, inflate_ns)
    );
    for (name, costs) in VARIANTS.iter().zip(&per) {
        let mut line = format!("  {name:<26}");
        for (&l, c) in o.levels.iter().zip(costs) {
            line += &format!(
                "  tfz:{l} {:>8.2} MB ({:+.1}%, c {:.1} d {:.0} MB/s)",
                mb(c.bytes),
                100.0 * (c.bytes as f64 / zbytes.max(1) as f64 - 1.0),
                rate(rbytes, c.enc_ns),
                rate(rbytes, c.dec_ns)
            );
        }
        println!("{line}");
    }
    Ok(())
}

pub fn regions(o: &Options) -> Result<()> {
    let level = o.levels.first().copied().context("no level")?;
    let files = list_files(o)?;
    let totals = Mutex::new(crate::unreal_probe::Totals::default());
    files.par_iter().for_each(|rel| {
        let Ok(data) = fs::read(o.root.join(rel)) else {
            eprintln!("unreadable: {rel}");
            return;
        };
        let res = probe::analyze(&data, level);
        let Ok(mut t) = totals.lock() else { return };
        t.files += 1;
        t.bytes += data.len() as u64;
        match res {
            Ok((cats, errors)) => {
                for (k, (raw, comp)) in cats {
                    let e = t.cats.entry(k).or_default();
                    e.0 += raw;
                    e.1 += comp;
                }
                for e in errors {
                    *t.bad.entry(format!("texture: {e}")).or_default() += 1;
                }
            }
            Err(e) => *t.bad.entry(format!("package: {e}")).or_default() += 1,
        }
    });
    let t = totals.into_inner().unwrap_or_default();
    crate::unreal_probe::print_report(&t, level);
    Ok(())
}

#[derive(Default)]
struct TexCensus {
    files: u64,
    failed: u64,
    mips: u64,
    bytes: u64,
    unique: HashSet<(u64, usize)>,
    unique_bytes: u64,
    /// Files holding such mips: (path, bytes, mips), printed sorted.
    per_file: Vec<(String, u64, u64)>,
}

/// Every end-of-file `PF_B8G8R8A8` mip of the list, found from the header and the
/// texture exports. Unique = distinct (export bytes, mip size, first 4 KiB of the mip):
/// a proxy for chunk dedup that reads 4 KiB per mip instead of the whole mip. Also
/// prints `file<TAB>path<TAB>bytes<TAB>mips` for every file that has any.
pub fn tex_census(o: &Options) -> Result<()> {
    use tenfold_store::unreal::texture::{self, Location};
    let files = list_files(o)?;
    let c = Mutex::new(TexCensus::default());
    files.par_iter().for_each(|rel| {
        let path = o.root.join(rel);
        let run = || -> Result<Vec<((u64, usize), usize)>> {
            let mut f = File::open(&path)?;
            let len = f.metadata()?.len() as usize;
            let head = read_at(&mut f, 0, len.min(1 << 16))?;
            let s = parse_summary_head(&head, len)?;
            let head = read_at(&mut f, 0, s.total_header_size)?;
            let pkg = Package::parse_head(&head, len)?;
            let mut out = Vec::new();
            for e in pkg.exports.iter().filter(|e| e.class_name == "Texture2D") {
                let p = read_at(&mut f, e.serial_offset, e.serial_size)?;
                let Ok(t) =
                    texture::parse_payload(&p, e.serial_offset, len, pkg.summary.bulk_data_start)
                else {
                    continue;
                };
                if t.pixel_format != "PF_B8G8R8A8" {
                    continue;
                }
                for m in t.mips.iter().filter(|m| m.location == Location::EndOfFile) {
                    let first = read_at(&mut f, m.payload.start, m.payload.len().min(4096))?;
                    let mut h = DefaultHasher::new();
                    p.hash(&mut h);
                    first.hash(&mut h);
                    m.payload.len().hash(&mut h);
                    out.push(((h.finish(), m.payload.len()), m.payload.len()));
                }
            }
            Ok(out)
        };
        let res = run();
        let Ok(mut t) = c.lock() else { return };
        t.files += 1;
        let Ok(mips) = res else {
            t.failed += 1;
            return;
        };
        if !mips.is_empty() {
            let bytes = mips.iter().map(|m| m.1 as u64).sum();
            t.per_file.push((rel.clone(), bytes, mips.len() as u64));
        }
        for (k, len) in mips {
            t.mips += 1;
            t.bytes += len as u64;
            if t.unique.insert(k) {
                t.unique_bytes += len as u64;
            }
        }
    });
    let mut t = c.into_inner().unwrap_or_default();
    let mb = |b: u64| b as f64 / 1e6;
    println!(
        "{} files ({} unparsed): {} B8G8R8A8 end-of-file mips {:.1} MB, unique {} {:.1} MB, in {} files",
        t.files,
        t.failed,
        t.mips,
        mb(t.bytes),
        t.unique.len(),
        mb(t.unique_bytes),
        t.per_file.len()
    );
    t.per_file.sort();
    for (path, bytes, mips) in &t.per_file {
        println!("file\t{path}\t{bytes}\t{mips}");
    }
    Ok(())
}

/// 2-D predictor over a `w`-wide plane: 0 = left, 1 = MED, 2 = gradient (a + b - c).
fn predict(get: impl Fn(usize, usize) -> i32, x: usize, y: usize, mode: u8) -> i32 {
    match (x, y) {
        (0, 0) => 0,
        (_, 0) => get(x - 1, 0),
        (0, _) => get(0, y - 1),
        _ => {
            let (a, b, c) = (get(x - 1, y), get(x, y - 1), get(x - 1, y - 1));
            match mode {
                0 => a,
                1 => med(a, b, c),
                _ => a + b - c,
            }
        }
    }
}

/// Landscape texture variants for one mip of `w` x `h` BGRA pixels.
/// 1: channel planes. 2/3: planes + MED / gradient per byte channel.
/// 4: heightmap: R:G as a 16-bit height with the gradient predictor (zigzag, low and
/// high planes), B and A with MED. Others: as 2.
fn lscape(mip: &[u8], w: usize, h: usize, v: u8, heightmap: bool) -> Vec<u8> {
    let px = |x: usize, y: usize, ch: usize| i32::from(mip[(y * w + x) * 4 + ch]);
    let mut out = Vec::with_capacity(mip.len());
    if v == 4 && heightmap {
        let ht = |x: usize, y: usize| px(x, y, 2) << 8 | px(x, y, 1);
        let mut lo = Vec::with_capacity(w * h);
        let mut hi = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let d = ht(x, y) - predict(ht, x, y, 2);
                let z = ((d << 1) ^ (d >> 31)) as u32;
                lo.push(z as u8);
                hi.push((z >> 8) as u8);
            }
        }
        out.extend(lo);
        out.extend(hi);
        for ch in [0, 3] {
            for y in 0..h {
                for x in 0..w {
                    let p = predict(|x, y| px(x, y, ch), x, y, 1);
                    out.push((px(x, y, ch) - p) as u8);
                }
            }
        }
        return out;
    }
    let mode = match v {
        1 => None,
        3 => Some(2),
        _ => Some(1),
    };
    for ch in 0..4 {
        for y in 0..h {
            for x in 0..w {
                let r = match mode {
                    None => px(x, y, ch),
                    Some(m) => px(x, y, ch) - predict(|x, y| px(x, y, ch), x, y, m),
                };
                out.push(r as u8);
            }
        }
    }
    out
}

const LVARIANTS: [&str; 6] = [
    "today (mips as stored)",
    "channel planes",
    "planes + MED",
    "planes + gradient",
    "height16 + MED",
    "best top + mip residual",
];

pub fn landscape(o: &Options) -> Result<()> {
    use tenfold_store::unreal::texture::Location;
    let files = list_files(o)?;
    type Acc = BTreeMap<String, (u64, u64, Vec<Vec<Cost>>)>;
    let acc: Mutex<Acc> = Mutex::new(BTreeMap::new());
    files.par_iter().for_each(|rel| {
        let Ok(data) = fs::read(o.root.join(rel)) else {
            eprintln!("unreadable: {rel}");
            return;
        };
        let Ok(pkg) = Package::parse(&data) else {
            return;
        };
        let (tex, _) = probe::textures(&data, &pkg);
        // Per kind: the mips of this file concatenated, per variant (as stored: one
        // stream per file and kind in 256 KiB blocks).
        let mut per: BTreeMap<&str, (u64, Vec<Vec<u8>>, u64)> = BTreeMap::new();
        for t in &tex {
            if t.texture.pixel_format != "PF_B8G8R8A8" {
                continue;
            }
            let mut kind = "";
            let mut parent: Option<(&[u8], usize)> = None;
            for m in &t.texture.mips {
                let (w, h) = (m.size_x as usize, m.size_y as usize);
                if m.location != Location::EndOfFile
                    || m.compressed()
                    || m.payload.len() != w * h * 4
                {
                    continue;
                }
                let mip = &data[m.payload.clone()];
                if kind.is_empty() {
                    kind = classify(mip);
                }
                let e = per
                    .entry(kind)
                    .or_insert_with(|| (0, vec![Vec::new(); LVARIANTS.len()], 0));
                e.0 += mip.len() as u64;
                e.2 += 1;
                let hm = kind == "heightmap";
                for (v, buf) in e.1.iter_mut().enumerate() {
                    match v {
                        0 => buf.extend_from_slice(mip),
                        5 => match parent {
                            Some((p, pw)) if pw == 2 * w && h * 2 == p.len() / 4 / pw => {
                                buf.extend(mip_residual(mip, w, h, p, pw))
                            }
                            _ => buf.extend(lscape(mip, w, h, if hm { 4 } else { 3 }, hm)),
                        },
                        _ => buf.extend(lscape(mip, w, h, v as u8, hm)),
                    }
                }
                parent = Some((mip, w));
            }
        }
        for (kind, (raw, bufs, mips)) in per {
            let costs: Vec<Vec<Cost>> = bufs
                .iter()
                .map(|b| o.levels.iter().map(|&l| tfz_cost(b, l)).collect())
                .collect();
            let Ok(mut a) = acc.lock() else { return };
            let e = a.entry(kind.to_owned()).or_insert_with(|| {
                (
                    0,
                    0,
                    vec![vec![Cost::default(); o.levels.len()]; LVARIANTS.len()],
                )
            });
            e.0 += raw;
            e.1 += mips;
            for (av, cv) in e.2.iter_mut().zip(costs) {
                for (x, y) in av.iter_mut().zip(cv) {
                    x.bytes += y.bytes;
                    x.enc_ns += y.enc_ns;
                    x.dec_ns += y.dec_ns;
                }
            }
        }
    });
    let acc = acc.into_inner().unwrap_or_default();
    let mb = |b: u64| b as f64 / 1e6;
    let rate = |b: u64, ns: u64| b as f64 / 1e6 / (ns.max(1) as f64 / 1e9);
    let mut total: Option<(u64, Vec<Vec<Cost>>)> = None;
    for (kind, (raw, mips, per)) in &acc {
        println!("{kind}: {mips} mips, {:.2} MB raw", mb(*raw));
        print_variants(&LVARIANTS, &o.levels, per, *raw, &mb, &rate);
        let t = total.get_or_insert_with(|| {
            (
                0,
                vec![vec![Cost::default(); o.levels.len()]; LVARIANTS.len()],
            )
        });
        t.0 += raw;
        for (av, cv) in t.1.iter_mut().zip(per) {
            for (x, y) in av.iter_mut().zip(cv) {
                x.bytes += y.bytes;
                x.enc_ns += y.enc_ns;
                x.dec_ns += y.dec_ns;
            }
        }
    }
    if let Some((raw, per)) = total {
        println!("ALL: {:.2} MB raw", mb(raw));
        print_variants(&LVARIANTS, &o.levels, &per, raw, &mb, &rate);
    }
    Ok(())
}

fn print_variants(
    names: &[&str],
    levels: &[u8],
    per: &[Vec<Cost>],
    raw: u64,
    mb: &dyn Fn(u64) -> f64,
    rate: &dyn Fn(u64, u64) -> f64,
) {
    let base: Vec<u64> = per[0].iter().map(|c| c.bytes).collect();
    for (name, costs) in names.iter().zip(per) {
        let mut line = format!("  {name:<24}");
        for ((&l, c), b) in levels.iter().zip(costs).zip(&base) {
            line += &format!(
                "  tfz:{l} {:>8.2} MB ({:.2}x, {:+.1}%, c {:.1} d {:.0} MB/s)",
                mb(c.bytes),
                raw as f64 / c.bytes.max(1) as f64,
                100.0 * (c.bytes as f64 / (*b).max(1) as f64 - 1.0),
                rate(raw, c.enc_ns),
                rate(raw, c.dec_ns)
            );
        }
        println!("{line}");
    }
}

/// Heightmap (B and A hold a normal, both near 128 on average) or weightmap.
fn classify(mip: &[u8]) -> &'static str {
    let n = (mip.len() / 4).max(1) as f64;
    let mean = |ch: usize| {
        mip.iter()
            .skip(ch)
            .step_by(4)
            .map(|&b| f64::from(b))
            .sum::<f64>()
            / n
    };
    if (mean(0) - 128.0).abs() < 24.0 && (mean(3) - 128.0).abs() < 24.0 {
        "heightmap"
    } else {
        "weightmap"
    }
}

/// A mip predicted from its parent (`pw` wide) by a rounded 2x2 box filter, per byte
/// channel, residuals as channel planes.
fn mip_residual(mip: &[u8], w: usize, h: usize, parent: &[u8], pw: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(mip.len());
    for ch in 0..4 {
        for y in 0..h {
            for x in 0..w {
                let s: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)]
                    .iter()
                    .map(|(dx, dy)| u32::from(parent[((2 * y + dy) * pw + 2 * x + dx) * 4 + ch]))
                    .sum();
                out.push(mip[(y * w + x) * 4 + ch].wrapping_sub(((s + 2) / 4) as u8));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    fn zlib(raw: &[u8]) -> Vec<u8> {
        let mut c = Compress::new(Compression::new(6), true);
        let mut out = vec![0u8; raw.len() + 1024];
        c.compress(raw, &mut out, FlushCompress::Finish).unwrap();
        out.truncate(c.total_out() as usize);
        out
    }

    #[test]
    fn finds_and_inflates_capture_streams_exactly() {
        let raw: Vec<u8> = (0..100_000u32).map(|i| (i * 7 / 13) as u8).collect();
        let z = zlib(&raw);
        let mut export = vec![0xAAu8; 37];
        export.extend(((z.len() + 8) as u32).to_le_bytes());
        export.extend((raw.len() as u32).to_le_bytes());
        export.extend((z.len() as u32).to_le_bytes());
        export.extend(&z);
        export.extend([0u8; 4]);
        assert_eq!(find_streams(&export), vec![(49, z.len(), raw.len())]);
        assert_eq!(inflate(&z, raw.len()).unwrap(), raw);
        // A stream that inflates to more (or fewer) bytes than declared is refused
        // without growing the output past the declared length.
        assert!(inflate(&z, raw.len() - 1).is_err());
        assert!(inflate(&z, raw.len() + 1).is_err());
        let bomb = zlib(&vec![0u8; 50 << 20]);
        assert!(inflate(&bomb, 1 << 20).is_err());
        // Truncated or damaged streams are errors, never panics.
        assert!(inflate(&z[..z.len() / 2], raw.len()).is_err());
        let mut bad = z.clone();
        bad[10] ^= 0xFF;
        let _ = inflate(&bad, raw.len());
        // A length field running past the export is not a stream.
        let mut short = export.clone();
        short.truncate(60);
        assert!(find_streams(&short).is_empty());
    }

    #[test]
    fn capture_layout_covers_the_cubemap() {
        let layout = faces(1_048_560, true).unwrap();
        assert_eq!(layout.len(), 6 * 8);
        assert_eq!(layout[0], (0, 128));
        assert_eq!(layout[6], (6 * 128 * 128 * 8, 64));
        let (at, w) = layout[layout.len() - 1];
        assert_eq!(at + w * w * 8, 1_048_560);
        assert!(faces(1_048_561, true).is_none());
    }

    #[test]
    fn box_filtered_mips_leave_zero_residuals() {
        let parent: Vec<u8> = (0..8 * 8 * 4).map(|i| (i % 7) as u8 * 4).collect();
        let mut mip = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                for ch in 0..4 {
                    let s: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)]
                        .iter()
                        .map(|(dx, dy)| u32::from(parent[((2 * y + dy) * 8 + 2 * x + dx) * 4 + ch]))
                        .sum();
                    mip[(y * 4 + x) * 4 + ch] = ((s + 2) / 4) as u8;
                }
            }
        }
        assert!(mip_residual(&mip, 4, 4, &parent, 8).iter().all(|&b| b == 0));
    }
}
