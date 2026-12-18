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
struct Totals {
    files: u64,
    bytes: u64,
    bad: BTreeMap<String, u64>,
    cats: BTreeMap<String, (u64, u64)>,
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

fn print_report(t: &Totals, level: u8) {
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
