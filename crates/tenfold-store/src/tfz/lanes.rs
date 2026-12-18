//! Per-lane 2-D predictors for grids of 4-byte cells.
//!
//! Landscape-style map data is a grid of 4-byte cells in rows of `width` cells, where
//! each byte lane is a smooth field of its own (slowly varying low bytes, constant or
//! zero high bytes). Each lane picks the predictor that suits it from the left, upper
//! and upper-left neighbours in the same lane; the residuals are stored as 4 byte
//! planes followed by the unaligned tail (`len % 4` bytes), so the LZ stage sees long
//! runs of small values.
//!
//! Undo is one tight loop per lane and writes straight into the output: no temporary
//! buffer, no per-byte branching (the predictor is a const generic).

use anyhow::{bail, ensure, Result};

/// Predictors: 0 raw, 1 left, 2 up, 3 gradient (l + u - ul). A median edge detector
/// (LOCO-I) was tried and dropped: ~0.4% smaller but 5x slower to undo (latency-bound).
/// Ids are stored in the block, so only ever append.
pub const MODES: u8 = 4;
/// Serialised size of `Lanes`: width (u16 LE) + one mode byte per lane.
pub const PARAM_LEN: usize = 6;
const MIN_WIDTH: usize = 8;
const MAX_WIDTH: usize = 2048;
/// Cells examined when planning; bounds the cost for whole-block trials.
const PLAN_CELLS: usize = 32 * 1024;

/// Row width and predictor of each byte lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lanes {
    pub width: u16,
    pub modes: [u8; 4],
}

/// Predicted value from the left (`l`), upper (`u`) and upper-left
/// (`ul`) neighbours of the same lane.
#[inline(always)]
fn predict<const M: u8>(l: u8, u: u8, ul: u8) -> u8 {
    match M {
        0 => 0,
        1 => l,
        2 => u,
        _ => l.wrapping_add(u).wrapping_sub(ul),
    }
}

/// Residuals of lane `k`. Row 0 has no upper neighbours (`u` and `ul` follow `l`);
/// later rows start with `l` and `ul` equal to the cell above.
fn encode_lane<const M: u8>(cells: &[[u8; 4]], k: usize, w: usize, out: &mut [u8]) {
    for (row, (src, dst)) in cells.chunks(w).zip(out.chunks_mut(w)).enumerate() {
        if row == 0 {
            let mut l = 0u8;
            for (c, d) in src.iter().zip(dst) {
                let x = c[k];
                *d = x.wrapping_sub(predict::<M>(l, l, l));
                l = x;
            }
        } else {
            let prev = &cells[(row - 1) * w..row * w];
            let mut l = prev[0][k];
            let mut ul = l;
            for ((c, d), p) in src.iter().zip(dst).zip(prev) {
                let (x, u) = (c[k], p[k]);
                *d = x.wrapping_sub(predict::<M>(l, u, ul));
                ul = u;
                l = x;
            }
        }
    }
}

/// Inverse of `encode_lane`: rebuild lane `k` of `cells` from its residuals.
fn decode_lane<const M: u8>(res: &[u8], cells: &mut [[u8; 4]], k: usize, w: usize) {
    let n = cells.len();
    let mut start = 0;
    while start < n {
        let end = (start + w).min(n);
        let (done, rest) = cells.split_at_mut(start);
        let cur = &mut rest[..end - start];
        let r = &res[start..end];
        if start == 0 {
            let mut l = 0u8;
            for (c, &rv) in cur.iter_mut().zip(r) {
                let x = rv.wrapping_add(predict::<M>(l, l, l));
                c[k] = x;
                l = x;
            }
        } else {
            let prev = &done[start - w..start];
            let mut l = prev[0][k];
            let mut ul = l;
            for ((c, &rv), p) in cur.iter_mut().zip(r).zip(prev) {
                let u = p[k];
                let x = rv.wrapping_add(predict::<M>(l, u, ul));
                c[k] = x;
                ul = u;
                l = x;
            }
        }
        start = end;
    }
}

fn encode_dyn(mode: u8, cells: &[[u8; 4]], k: usize, w: usize, out: &mut [u8]) {
    match mode {
        0 => encode_lane::<0>(cells, k, w, out),
        1 => encode_lane::<1>(cells, k, w, out),
        2 => encode_lane::<2>(cells, k, w, out),
        _ => encode_lane::<3>(cells, k, w, out),
    }
}

fn decode_dyn(mode: u8, res: &[u8], cells: &mut [[u8; 4]], k: usize, w: usize) {
    match mode {
        0 => decode_lane::<0>(res, cells, k, w),
        1 => decode_lane::<1>(res, cells, k, w),
        2 => decode_lane::<2>(res, cells, k, w),
        _ => decode_lane::<3>(res, cells, k, w),
    }
}

impl Lanes {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.modes);
    }

    /// Parse the parameters at the start of `src`; returns them and the rest.
    pub fn read(src: &[u8]) -> Result<(Self, &[u8])> {
        let Some((p, rest)) = src.split_first_chunk::<PARAM_LEN>() else {
            bail!("tfz lanes parameters truncated");
        };
        let lanes = Lanes {
            width: u16::from_le_bytes([p[0], p[1]]),
            modes: [p[2], p[3], p[4], p[5]],
        };
        ensure!(lanes.width >= 1, "tfz lanes width is zero");
        ensure!(
            lanes.modes.iter().all(|&m| m < MODES),
            "tfz unknown lane mode"
        );
        Ok((lanes, rest))
    }

    /// Residual planes of `src` (same length).
    pub fn apply(&self, src: &[u8]) -> Vec<u8> {
        let (cells, tail) = src.as_chunks::<4>();
        let n = cells.len();
        let mut out = vec![0u8; src.len()];
        if n > 0 {
            let w = usize::from(self.width).max(1);
            let (planes, rest) = out.split_at_mut(n * 4);
            for (k, plane) in planes.chunks_mut(n).enumerate() {
                encode_dyn(self.modes[k], cells, k, w, plane);
            }
            rest.copy_from_slice(tail);
        } else {
            out.copy_from_slice(tail);
        }
        out
    }

    /// Residuals of lane `k` alone under `mode` (for trial compression), `n` cells.
    pub fn lane_residuals(&self, src: &[u8], k: usize, mode: u8) -> Vec<u8> {
        let cells = src.as_chunks::<4>().0;
        let mut out = vec![0u8; cells.len()];
        if !cells.is_empty() {
            encode_dyn(mode, cells, k & 3, usize::from(self.width).max(1), &mut out);
        }
        out
    }

    /// Rebuild the original bytes into `out`, which has the same length as `data`.
    pub fn undo(&self, data: &[u8], out: &mut [u8]) -> Result<()> {
        ensure!(data.len() == out.len(), "tfz filter length mismatch");
        ensure!(self.width >= 1, "tfz lanes width is zero");
        ensure!(
            self.modes.iter().all(|&m| m < MODES),
            "tfz unknown lane mode"
        );
        let (cells, tail_out) = out.as_chunks_mut::<4>();
        let n = cells.len();
        if n > 0 {
            let w = usize::from(self.width);
            for (k, plane) in data[..n * 4].chunks(n).enumerate() {
                decode_dyn(self.modes[k], plane, cells, k, w);
            }
        }
        tail_out.copy_from_slice(&data[n * 4..]);
        Ok(())
    }
}

/// A planned `Lanes` with the estimated cost (bits) of its residuals and of the plain
/// byte planes (all lanes raw), so callers can skip trials that cannot win.
pub struct Plan {
    pub lanes: Lanes,
    pub bits: f32,
    pub raw_bits: f32,
}

/// Choose the row width and one predictor per lane for `sample`. Returns `None` when
/// the sample is too small to hold a few rows.
pub fn plan(sample: &[u8]) -> Option<Plan> {
    let cells = sample.as_chunks::<4>().0;
    let cells = &cells[..cells.len().min(PLAN_CELLS)];
    let w = detect_width(cells)?;
    let mut modes = [0u8; 4];
    let (mut bits, mut raw_bits) = (0f32, 0f32);
    for (k, mode) in modes.iter_mut().enumerate() {
        let hist = histograms(cells, k, w);
        let costs: [f32; MODES as usize] =
            std::array::from_fn(|m| entropy_bits(&hist[m], cells.len()));
        let best = (1..costs.len()).fold(0, |b, m| if costs[m] < costs[b] { m } else { b });
        *mode = best as u8;
        bits += costs[best];
        raw_bits += costs[0];
    }
    Some(Plan {
        lanes: Lanes {
            width: w as u16,
            modes,
        },
        bits,
        raw_bits,
    })
}

fn entropy_bits(hist: &[u32; 256], n: usize) -> f32 {
    let nf = n as f32;
    hist.iter()
        .filter(|&&c| c > 0)
        .map(|&c| c as f32 * (nf / c as f32).log2())
        .sum()
}

/// Residual histograms of lane `k` for every predictor, in one pass.
fn histograms(cells: &[[u8; 4]], k: usize, w: usize) -> Vec<[u32; 256]> {
    let mut h = vec![[0u32; 256]; MODES as usize];
    let mut bump = |x: u8, l: u8, u: u8, ul: u8| {
        h[0][usize::from(x)] += 1;
        h[1][usize::from(x.wrapping_sub(predict::<1>(l, u, ul)))] += 1;
        h[2][usize::from(x.wrapping_sub(predict::<2>(l, u, ul)))] += 1;
        h[3][usize::from(x.wrapping_sub(predict::<3>(l, u, ul)))] += 1;
    };
    for (row, src) in cells.chunks(w).enumerate() {
        if row == 0 {
            let mut l = 0u8;
            for c in src {
                let x = c[k];
                bump(x, l, l, l);
                l = x;
            }
        } else {
            let prev = &cells[(row - 1) * w..row * w];
            let mut l = prev[0][k];
            let mut ul = l;
            for (c, p) in src.iter().zip(prev) {
                let (x, u) = (c[k], p[k]);
                bump(x, l, u, ul);
                ul = u;
                l = x;
            }
        }
    }
    h
}

/// Bit length of the absolute difference of two 16-bit halves, summed over both halves
/// of the cells `w` apart: a cheap log-cost of predicting a cell from the one above.
fn row_cost(cells: &[[u8; 4]], w: usize, first: usize, step: usize) -> u32 {
    let half = |c: &[u8; 4], i: usize| u16::from_le_bytes([c[i], c[i + 1]]);
    (first..cells.len())
        .step_by(step)
        .map(|i| {
            let (a, b) = (&cells[i], &cells[i - w]);
            let d0 = half(a, 0).abs_diff(half(b, 0));
            let d1 = half(a, 2).abs_diff(half(b, 2));
            (32 - u32::from(d0).leading_zeros()) + (32 - u32::from(d1).leading_zeros())
        })
        .sum()
}

/// Find the row width: the lag (in cells) at which cells best predict the cell below.
/// A coarse pass over all widths shortlists candidates, a fine pass picks among them.
fn detect_width(cells: &[[u8; 4]]) -> Option<usize> {
    let n = cells.len();
    let max_w = MAX_WIDTH.min(n / 4);
    if max_w < MIN_WIDTH {
        return None;
    }
    let span = n - max_w;
    let coarse_step = (span / 128).max(1);
    let mut cand: Vec<(u32, usize)> = (MIN_WIDTH..=max_w)
        .map(|w| (row_cost(cells, w, max_w, coarse_step), w))
        .collect();
    let keep = 8.min(cand.len());
    cand.select_nth_unstable(keep - 1);
    let fine_step = (span / 2048).max(1);
    cand[..keep]
        .iter()
        .map(|&(_, w)| (row_cost(cells, w, max_w, fine_step), w))
        .min()
        .map(|(_, w)| w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(len: usize, w: usize) -> Vec<u8> {
        // Smooth 2-D fields in the low lanes, constant high lane, noise-free.
        let mut v = Vec::with_capacity(len);
        for i in 0..len / 4 {
            let (r, c) = (i / w, i % w);
            v.extend_from_slice(&[
                (c * 3 + r * 5) as u8,
                ((c * c / 7 + r) >> 2) as u8,
                (r * 11 + c) as u8,
                0x40,
            ]);
        }
        v.resize(len, 0xA5);
        v
    }

    fn round_trip(l: Lanes, data: &[u8]) {
        let enc = l.apply(data);
        assert_eq!(enc.len(), data.len());
        let mut out = vec![0xEEu8; data.len()];
        l.undo(&enc, &mut out).unwrap();
        assert_eq!(out, data, "{l:?} len {}", data.len());
    }

    #[test]
    fn every_mode_round_trips() {
        for len in [0usize, 1, 3, 4, 5, 7, 8, 13, 64, 1001, 4099, 65_539] {
            for w in [1u16, 2, 3, 7, 64, 511, 4096] {
                let data = grid(len, usize::from(w).min(300));
                for m in 0..MODES {
                    round_trip(
                        Lanes {
                            width: w,
                            modes: [m, (m + 1) % MODES, (m + 2) % MODES, (m + 3) % MODES],
                        },
                        &data,
                    );
                }
            }
        }
    }

    #[test]
    fn noise_round_trips() {
        let mut x = 0x1234_5678u32;
        let data: Vec<u8> = (0..70_001)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        for m in 0..MODES {
            round_trip(
                Lanes {
                    width: 100,
                    modes: [m; 4],
                },
                &data,
            );
        }
    }

    #[test]
    fn param_round_trip_and_validation() {
        let l = Lanes {
            width: 511,
            modes: [0, 3, 1, 2],
        };
        let mut b = Vec::new();
        l.write(&mut b);
        b.push(99);
        let (back, rest) = Lanes::read(&b).unwrap();
        assert_eq!(back, l);
        assert_eq!(rest, &[99]);
        assert!(Lanes::read(&b[..5]).is_err());
        assert!(Lanes::read(&[0, 0, 0, 0, 0, 0]).is_err());
        assert!(Lanes::read(&[4, 0, 0, MODES, 0, 0]).is_err());
    }

    #[test]
    fn undo_rejects_bad_input_without_panicking() {
        let mut out = [0u8; 8];
        let ok = Lanes {
            width: 2,
            modes: [1; 4],
        };
        assert!(ok.undo(&[0; 7], &mut out).is_err());
        let zero_w = Lanes {
            width: 0,
            modes: [1; 4],
        };
        assert!(zero_w.undo(&[0; 8], &mut out).is_err());
        let bad_mode = Lanes {
            width: 2,
            modes: [MODES; 4],
        };
        assert!(bad_mode.undo(&[0; 8], &mut out).is_err());
        // Arbitrary residuals always decode to something.
        ok.undo(&[0xFF; 8], &mut out).unwrap();
    }

    #[test]
    fn plan_finds_width_and_beats_planes() {
        let data = grid(4 * 16_384, 511);
        let plan = plan(&data).expect("plan");
        assert_eq!(plan.lanes.width, 511);
        assert!(plan.bits < plan.raw_bits * 0.5);
        round_trip(plan.lanes, &data);
        assert!(super::plan(&data[..100]).is_none());
    }
}
