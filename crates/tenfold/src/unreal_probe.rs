//! `tenfold unreal-probe`: region breakdown and compressibility of UE4 packages.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use rayon::prelude::*;
use tenfold_store::unreal::bcn::{self, Mode, Pred, Second};
use tenfold_store::unreal::probe;
use tenfold_store::unreal::texture::Bcn;
use tenfold_store::{scan, Order};

pub struct Options<'a> {
    pub dir: &'a Path,
    pub exts: Vec<String>,
    pub every: usize,
    pub max_files: usize,
    pub max_mib: u64,
    pub level: u8,
    pub threads: usize,
}

#[derive(Default)]
pub(crate) struct Totals {
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    pub(crate) bad: BTreeMap<String, u64>,
    pub(crate) cats: BTreeMap<String, (u64, u64)>,
}

pub fn run(o: &Options) -> Result<()> {
    let (files, _) = scan(o.dir, Order::Path)?;
    let picked: Vec<_> = files
        .iter()
        .filter(|f| {
            let ext = f.rel.rsplit('.').next().unwrap_or("");
            o.exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) && f.size <= o.max_mib << 20
        })
        .step_by(o.every.max(1))
        .take(o.max_files)
        .collect();
    eprintln!("{} of {} files selected", picked.len(), files.len());
    let totals = Mutex::new(Totals::default());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(o.threads.max(1))
        .build()?;
    pool.install(|| {
        picked.par_iter().for_each(|f| {
            let path = o.dir.join(&f.rel);
            let Ok(data) = fs::read(&path) else {
                return;
            };
            let res = probe::analyze(&data, o.level);
            let Ok(mut t) = totals.lock() else {
                return;
            };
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
    });
    let t = totals.into_inner().unwrap_or_default();
    print_report(&t, o.level);
    Ok(())
}

/// Named transform variants compared by `unreal-bcn`.
fn modes() -> Vec<(&'static str, Mode)> {
    let m = |pred, second, split_rgb, zigzag, index_planes| Mode {
        pred,
        second,
        split_rgb,
        zigzag,
        index_planes,
    };
    vec![
        (
            "planes-only",
            m(Pred::None, Second::Neighbour, false, false, false),
        ),
        (
            "left-u16",
            m(Pred::Left, Second::Neighbour, false, false, false),
        ),
        (
            "left-rgb",
            m(Pred::Left, Second::Neighbour, true, false, false),
        ),
        (
            "left-rgb-zz",
            m(Pred::Left, Second::Neighbour, true, true, false),
        ),
        (
            "left-rgb-zz-first",
            m(Pred::Left, Second::FromFirst, true, true, false),
        ),
        (
            "left-rgb-zz-gap",
            m(Pred::Left, Second::Gap, true, true, false),
        ),
        (
            "left-rgb-zz-c1raw",
            m(Pred::Left, Second::Raw, true, true, false),
        ),
        (
            "left-u16-c1raw",
            m(Pred::Left, Second::Raw, false, false, false),
        ),
        ("up-rgb-zz-gap", m(Pred::Up, Second::Gap, true, true, false)),
        (
            "left-rgb-zz-gap-idxplanes",
            m(Pred::Left, Second::Gap, true, true, true),
        ),
    ]
}

/// Compare transform variants on the BCn texture mips of a sample of packages.
pub fn run_bcn(o: &Options) -> Result<()> {
    let (files, _) = scan(o.dir, Order::Path)?;
    let picked: Vec<_> = files
        .iter()
        .filter(|f| {
            let ext = f.rel.rsplit('.').next().unwrap_or("");
            o.exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) && f.size <= o.max_mib << 20
        })
        .step_by(o.every.max(1))
        .take(o.max_files)
        .collect();
    eprintln!("{} of {} files selected", picked.len(), files.len());
    let modes = modes();
    // kind -> (raw bytes, baseline tfz, per-mode tfz)
    type Row = (u64, u64, Vec<u64>);
    let rows: Mutex<BTreeMap<String, Row>> = Mutex::new(BTreeMap::new());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(o.threads.max(1))
        .build()?;
    pool.install(|| {
        picked.par_iter().for_each(|f| {
            let Ok(data) = fs::read(o.dir.join(&f.rel)) else {
                return;
            };
            let Ok(mips) = probe::bcn_mips(&data) else {
                return;
            };
            for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
                let of_kind: Vec<_> = mips.iter().filter(|m| m.kind == kind).collect();
                if of_kind.is_empty() {
                    continue;
                }
                let base: Vec<u8> = of_kind
                    .iter()
                    .flat_map(|m| data[m.bytes.clone()].iter().copied())
                    .collect();
                let sizes: Vec<u64> = modes
                    .iter()
                    .map(|(_, mode)| {
                        let t: Vec<u8> = of_kind
                            .iter()
                            .flat_map(|m| {
                                bcn::forward(kind, m.blocks_x, *mode, &data[m.bytes.clone()])
                            })
                            .collect();
                        probe::compressed_size(&t, o.level) as u64
                    })
                    .collect();
                let Ok(mut r) = rows.lock() else {
                    return;
                };
                let e = r
                    .entry(format!("{kind:?}"))
                    .or_insert_with(|| (0, 0, vec![0; modes.len()]));
                e.0 += base.len() as u64;
                e.1 += probe::compressed_size(&base, o.level) as u64;
                for (acc, s) in e.2.iter_mut().zip(sizes) {
                    *acc += s;
                }
            }
        });
    });
    let rows = rows.into_inner().unwrap_or_default();
    println!(
        "tfz:{} on BCn mips, per-file streams in 256 KiB blocks",
        o.level
    );
    let (mut tr, mut tb) = (0u64, 0u64);
    let mut tm = vec![0u64; modes.len()];
    for (kind, (raw, base, per)) in &rows {
        println!(
            "{kind}: {:.1} MiB raw, untransformed {:.1} MiB ({:.3}x)",
            *raw as f64 / 1048576.0,
            *base as f64 / 1048576.0,
            *raw as f64 / (*base).max(1) as f64
        );
        for ((name, _), s) in modes.iter().zip(per) {
            println!(
                "  {name:<28} {:>8.1} MiB  {:>6.2}%  ratio {:.3}x",
                *s as f64 / 1048576.0,
                100.0 * (*s as f64 / (*base).max(1) as f64 - 1.0),
                *raw as f64 / (*s).max(1) as f64
            );
        }
        tr += raw;
        tb += base;
        for (a, s) in tm.iter_mut().zip(per) {
            *a += s;
        }
    }
    println!(
        "ALL: {:.1} MiB raw, untransformed {:.1} MiB ({:.3}x)",
        tr as f64 / 1048576.0,
        tb as f64 / 1048576.0,
        tr as f64 / tb.max(1) as f64
    );
    for ((name, _), s) in modes.iter().zip(&tm) {
        println!(
            "  {name:<28} {:>8.1} MiB  {:>6.2}%  ratio {:.3}x",
            *s as f64 / 1048576.0,
            100.0 * (*s as f64 / tb.max(1) as f64 - 1.0),
            tr as f64 / (*s).max(1) as f64
        );
    }
    Ok(())
}

pub struct ModelOptions<'a> {
    pub root: &'a Path,
    pub list: &'a Path,
    pub levels: Vec<u8>,
    pub threads: usize,
    pub max_files: usize,
}

/// Bytes and summed per-thread time of one way of storing a set of mips.
#[derive(Default, Clone)]
struct Cost {
    pub(crate) bytes: u64,
    enc_ns: u64,
    dec_ns: u64,
}

impl Cost {
    fn add(&mut self, o: &Cost) {
        self.bytes += o.bytes;
        self.enc_ns += o.enc_ns;
        self.dec_ns += o.dec_ns;
    }
}

#[derive(Default, Clone)]
struct ModelRow {
    mips: u64,
    raw: u64,
    /// Model stream alone, and its transform time.
    model: Cost,
    planes: Cost,
    /// Per level: planes then tfz; model region then tfz.
    per_level: Vec<(Cost, Cost)>,
}

fn tfz_cost(data: &[u8], level: u8) -> Cost {
    use std::time::Instant;
    let mut c = Cost::default();
    for chunk in data.chunks(probe::BLOCK) {
        let t = Instant::now();
        let z = tenfold_store::tfz::compress(chunk, level);
        c.enc_ns += t.elapsed().as_nanos() as u64;
        let mut out = vec![0u8; chunk.len()];
        let t = Instant::now();
        tenfold_store::tfz::decompress(&z, &mut out).expect("tfz round trip");
        c.dec_ns += t.elapsed().as_nanos() as u64;
        assert_eq!(out, chunk);
        c.bytes += z.len() as u64;
    }
    c
}

/// Compare today's plane transform with the BCn context model on the transformed mips
/// of a fixed list of packages (`path<TAB>size` lines relative to `root`).
pub fn run_model(o: &ModelOptions) -> Result<()> {
    use std::time::Instant;
    use tenfold_store::unreal::{bcnmodel, transform};
    let list = fs::read_to_string(o.list)?;
    let files: Vec<&str> = list
        .lines()
        .filter_map(|l| l.split('\t').next())
        .filter(|l| !l.is_empty())
        .take(o.max_files)
        .collect();
    eprintln!("{} files listed", files.len());
    let rows: Mutex<BTreeMap<String, ModelRow>> = Mutex::new(BTreeMap::new());
    let read_bytes = Mutex::new(0u64);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(o.threads.max(1))
        .build()?;
    pool.install(|| {
        files.par_iter().for_each(|rel| {
            let Ok(data) = fs::read(o.root.join(rel)) else {
                eprintln!("unreadable: {rel}");
                return;
            };
            if let Ok(mut r) = read_bytes.lock() {
                *r += data.len() as u64;
            }
            let regions = transform::region_table(&data);
            for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
                let of: Vec<_> = regions.iter().filter(|r| r.kind == kind).collect();
                if of.is_empty() {
                    continue;
                }
                let mut row = ModelRow {
                    per_level: vec![Default::default(); o.levels.len()],
                    ..Default::default()
                };
                let mut planes = Vec::new();
                let mut model = Vec::new();
                for r in &of {
                    let mip = &data[r.range.clone()];
                    row.mips += 1;
                    row.raw += mip.len() as u64;
                    let t = Instant::now();
                    let p = bcn::forward(kind, r.blocks_x, Mode::PLANES, mip);
                    row.planes.enc_ns += t.elapsed().as_nanos() as u64;
                    let mut back = vec![0u8; mip.len()];
                    let t = Instant::now();
                    bcn::inverse(kind, r.blocks_x, Mode::PLANES, &p, &mut back).expect("planes");
                    row.planes.dec_ns += t.elapsed().as_nanos() as u64;
                    row.planes.bytes += p.len() as u64;
                    planes.extend_from_slice(&p);
                    let t = Instant::now();
                    let s = bcnmodel::encode(kind, r.blocks_x, mip);
                    row.model.enc_ns += t.elapsed().as_nanos() as u64;
                    let t = Instant::now();
                    bcnmodel::decode(kind, r.blocks_x, &s, &mut back).expect("model");
                    row.model.dec_ns += t.elapsed().as_nanos() as u64;
                    assert_eq!(back, mip, "{rel}: model round trip");
                    row.model.bytes += s.len() as u64 + 5;
                    let mut region = vec![0u8; mip.len()];
                    let n = (s.len() + 5).min(mip.len());
                    region[0] = 0xB2;
                    region[5..n].copy_from_slice(&s[..n - 5]);
                    model.extend_from_slice(&region);
                }
                for (i, &level) in o.levels.iter().enumerate() {
                    row.per_level[i] = (tfz_cost(&planes, level), tfz_cost(&model, level));
                }
                let Ok(mut all) = rows.lock() else {
                    return;
                };
                let e = all.entry(format!("{kind:?}")).or_insert_with(|| ModelRow {
                    per_level: vec![Default::default(); o.levels.len()],
                    ..Default::default()
                });
                e.mips += row.mips;
                e.raw += row.raw;
                e.model.add(&row.model);
                e.planes.add(&row.planes);
                for (a, b) in e.per_level.iter_mut().zip(&row.per_level) {
                    a.0.add(&b.0);
                    a.1.add(&b.1);
                }
            }
        });
    });
    let rows = rows.into_inner().unwrap_or_default();
    let read = read_bytes.into_inner().unwrap_or_default();
    println!(
        "{} files, {:.1} MiB read",
        files.len(),
        read as f64 / 1048576.0
    );
    let mibs = |bytes: u64, ns: u64| bytes as f64 / 1048576.0 / (ns.max(1) as f64 / 1e9);
    let mut total = ModelRow {
        per_level: vec![Default::default(); o.levels.len()],
        ..Default::default()
    };
    let print = |kind: &str, r: &ModelRow| {
        println!(
            "{kind}: {} mips, {:.1} MiB raw; model stream {:.1} MiB ({:.3}x), enc {:.1} MB/s dec {:.1} MB/s; planes inv {:.0} MB/s",
            r.mips,
            r.raw as f64 / 1048576.0,
            r.model.bytes as f64 / 1048576.0,
            r.raw as f64 / r.model.bytes.max(1) as f64,
            mibs(r.raw, r.model.enc_ns),
            mibs(r.raw, r.model.dec_ns),
            mibs(r.raw, r.planes.dec_ns),
        );
        for (&level, (p, m)) in o.levels.iter().zip(&r.per_level) {
            println!(
                "  tfz:{level:<2} planes {:>8.2} MiB ({:.3}x, c {:.1} d {:.1} MB/s)  model {:>8.2} MiB ({:.3}x, c {:.1} d {:.1} MB/s)  {:+.2}%",
                p.bytes as f64 / 1048576.0,
                r.raw as f64 / p.bytes.max(1) as f64,
                mibs(r.raw, p.enc_ns + r.planes.enc_ns),
                mibs(r.raw, p.dec_ns + r.planes.dec_ns),
                m.bytes as f64 / 1048576.0,
                r.raw as f64 / m.bytes.max(1) as f64,
                mibs(r.raw, m.enc_ns + r.model.enc_ns),
                mibs(r.raw, m.dec_ns + r.model.dec_ns),
                100.0 * (m.bytes as f64 / p.bytes.max(1) as f64 - 1.0),
            );
        }
    };
    for (kind, r) in &rows {
        print(kind, r);
        total.mips += r.mips;
        total.raw += r.raw;
        total.model.add(&r.model);
        total.planes.add(&r.planes);
        for (a, b) in total.per_level.iter_mut().zip(&r.per_level) {
            a.0.add(&b.0);
            a.1.add(&b.1);
        }
    }
    print("ALL", &total);
    Ok(())
}

pub(crate) fn print_report(t: &Totals, level: u8) {
    let raw: u64 = t.cats.values().map(|c| c.0).sum();
    let comp: u64 = t.cats.values().map(|c| c.1).sum();
    println!(
        "{} files, {:.1} MiB parsed, tfz:{level} {:.1} MiB ({:.2}x)",
        t.files,
        raw as f64 / 1048576.0,
        comp as f64 / 1048576.0,
        raw as f64 / comp.max(1) as f64
    );
    println!(
        "{:<34} {:>10} {:>6} {:>10} {:>6} {:>6}",
        "region", "raw MiB", "raw%", "tfz MiB", "tfz%", "ratio"
    );
    let mut rows: Vec<_> = t.cats.iter().collect();
    rows.sort_by_key(|(_, c)| std::cmp::Reverse(c.0));
    for (k, (r, c)) in rows.into_iter().take(30) {
        println!(
            "{:<34} {:>10.1} {:>5.1}% {:>10.1} {:>5.1}% {:>6.2}",
            k,
            *r as f64 / 1048576.0,
            *r as f64 * 100.0 / raw.max(1) as f64,
            *c as f64 / 1048576.0,
            *c as f64 * 100.0 / comp.max(1) as f64,
            *r as f64 / (*c).max(1) as f64
        );
    }
    for (e, n) in &t.bad {
        println!("failed x{n}: {e}");
    }
}
