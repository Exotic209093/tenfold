//! The app's mark, two folded sheets, drawn as pixels for the window and executable icon.
//!
//! The drawing is the 24-unit logo of `ui::widgets::logo` on a 16-unit grid: a 1-unit
//! clear edge, the rear sheet as an outline (a dark outer line and a pale inner line) at
//! x 6-15, y 1-12, and the filled front sheet at x 2-10, y 5-15 with its top-right 3 by 3
//! corner folded over (white below the crease, cut away above it). Edges are snapped to
//! whole pixels at every size so the small frames stay sharp. `tests/icon.rs` writes
//! `assets/tenfold.ico` from this and checks the committed file still matches it.

/// The frame sizes of the icon file, in pixels.
pub const SIZES: [u32; 9] = [16, 20, 24, 32, 40, 48, 64, 128, 256];

/// The front sheet and the rear sheet's outer line (`#1053B7`).
pub const DARK: [u8; 3] = [0x10, 0x53, 0xB7];
/// The rear sheet's inner line (`#87BCFF`).
pub const PALE: [u8; 3] = [0x87, 0xBC, 0xFF];
/// The folded corner.
pub const WHITE: [u8; 3] = [0xFF, 0xFF, 0xFF];

/// Samples per pixel along each axis from 32 pixels up; edges are on whole pixels, so
/// only the crease is smoothed. Smaller frames take one sample at each pixel's centre,
/// which turns the crease into a staircase of whole pixels.
const SAMPLES: u32 = 4;
/// Frames smaller than this are drawn without smoothing.
const SMOOTH_FROM: u32 = 32;

/// The mark as `size` by `size` RGBA pixels, rows top to bottom, not premultiplied.
pub fn rgba(size: u32) -> Vec<u8> {
    let shape = Shape::new(size);
    let samples = if size >= SMOOTH_FROM { SAMPLES } else { 1 };
    let n = (samples * samples) as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            // Sum straight colours weighted by coverage, then divide by alpha.
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in 0..samples {
                for sx in 0..samples {
                    let px = x as f32 + (sx as f32 + 0.5) / samples as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / samples as f32;
                    if let Some(c) = shape.at(px, py) {
                        r += c[0] as f32;
                        g += c[1] as f32;
                        b += c[2] as f32;
                        a += 1.0;
                    }
                }
            }
            if a == 0.0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                out.extend_from_slice(&[
                    (r / a).round() as u8,
                    (g / a).round() as u8,
                    (b / a).round() as u8,
                    (a / n * 255.0).round() as u8,
                ]);
            }
        }
    }
    out
}

/// The mark's edges in pixels for one frame size.
struct Shape {
    /// Rear sheet: left, top, right, bottom.
    rear: [f32; 4],
    /// Front sheet: left, top, right, bottom.
    front: [f32; 4],
    /// The fold's left and bottom edge (its top is the front's top, its right the front's
    /// right).
    fold: [f32; 2],
    /// Width of the dark outer line.
    dark: f32,
    /// Width of the crease either side of the diagonal is half this. Small frames: the
    /// pixels the diagonal runs through.
    crease: f32,
    /// Width of the pale inner line.
    pale: f32,
    /// The rear sheet's left and bottom lines are drawn only where there is room for
    /// them to read as a sheet; at 16 to 24 pixels its top and right edges carry it.
    full_rear: bool,
}

impl Shape {
    fn new(size: u32) -> Self {
        let u = size as f32 / 16.0;
        let c = |v: f32| (v * u).round();
        Shape {
            rear: [c(6.0), c(1.0), c(15.0), c(12.0)],
            front: [c(2.0), c(5.0), c(10.0), c(15.0)],
            fold: [c(7.0), c(8.0)],
            dark: (0.35 * u).round().max(1.0),
            crease: if size >= SMOOTH_FROM { 0.35 * u } else { 0.5 },
            pale: (0.75 * u).round().max(1.0),
            full_rear: size >= 32,
        }
    }

    /// The colour at a point, or `None` where the icon is clear.
    fn at(&self, x: f32, y: f32) -> Option<[u8; 3]> {
        let [fl, ft, fr, fb] = self.front;
        let [kx, ky] = self.fold;
        if x >= fl && x < fr && y >= ft && y < fb {
            if x >= kx && y < ky {
                // The folded corner: a right triangle below the crease from the fold's
                // top-left to its bottom-right; above it the corner is cut away.
                let (w, h) = (fr - kx, ky - ft);
                let side = (x - kx) * h - (y - ft) * w;
                let dist = side / (w * w + h * h).sqrt();
                if dist <= 0.0 {
                    return Some(if -dist < self.crease { DARK } else { WHITE });
                }
            } else {
                return Some(DARK);
            }
        }
        self.rear_at(x, y)
    }

    fn rear_at(&self, x: f32, y: f32) -> Option<[u8; 3]> {
        let [rl, rt, rr, rb] = self.rear;
        if x < rl || x >= rr || y < rt || y >= rb {
            return None;
        }
        // Distance in from each drawn edge; the nearest decides the band.
        let mut inset = [y - rt, rr - x].into_iter().fold(f32::MAX, f32::min);
        if self.full_rear {
            inset = inset.min(x - rl).min(rb - y);
        }
        if inset < self.dark {
            Some(DARK)
        } else if inset < self.dark + self.pale {
            Some(PALE)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(img: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    }

    fn solid(c: [u8; 3]) -> [u8; 4] {
        [c[0], c[1], c[2], 255]
    }

    #[test]
    fn every_frame_has_its_size() {
        for s in SIZES {
            assert_eq!(rgba(s).len(), (s * s * 4) as usize);
        }
    }

    #[test]
    fn the_16_pixel_frame_is_drawn_on_whole_pixels() {
        let img = rgba(16);
        let at = |x, y| px(&img, 16, x, y);
        // A clear 1-pixel edge all round.
        for i in 0..16 {
            for (x, y) in [(i, 0), (0, i), (i, 15), (15, i)] {
                assert_eq!(at(x, y)[3], 0, "({x}, {y}) should be clear");
            }
        }
        // The front sheet spans x 2-9 and y 5-14.
        assert_eq!(at(2, 14), solid(DARK));
        assert_eq!(at(9, 14), solid(DARK));
        assert_eq!(at(2, 5), solid(DARK));
        assert_eq!(at(1, 10)[3], 0);
        assert_eq!(at(10, 13)[3], 0);
        // The fold: a staircase crease on the diagonal, white under it, cut away above.
        for (x, y) in [(7, 5), (8, 6), (9, 7)] {
            assert_eq!(at(x, y), solid(DARK), "crease at ({x}, {y})");
        }
        for (x, y) in [(7, 6), (7, 7), (8, 7)] {
            assert_eq!(at(x, y), solid(WHITE), "fold at ({x}, {y})");
        }
        for (x, y) in [(8, 5), (9, 5), (9, 6)] {
            assert_eq!(at(x, y)[3], 0, "cut corner at ({x}, {y})");
        }
        // The rear sheet: a dark outer line and a pale inner line on its top and right.
        assert_eq!(at(10, 1), solid(DARK));
        assert_eq!(at(10, 2), solid(PALE));
        assert_eq!(at(14, 8), solid(DARK));
        assert_eq!(at(13, 8), solid(PALE));
        assert_eq!(at(11, 5)[3], 0, "the rear sheet is an outline");
    }

    #[test]
    fn large_frames_draw_the_whole_rear_outline() {
        let img = rgba(256);
        let at = |x, y| px(&img, 256, x, y);
        // Rear sheet left edge (x 96) above the front sheet, and its bottom edge
        // (y 191) right of it.
        assert_eq!(at(97, 40), solid(DARK));
        assert_eq!(at(200, 190), solid(DARK));
        assert_eq!(at(140, 60)[3], 0);
        // Front sheet and fold.
        assert_eq!(at(40, 200), solid(DARK));
        assert_eq!(at(118, 120), solid(WHITE));
        assert_eq!(at(158, 82)[3], 0, "the cut corner is clear");
    }
}
