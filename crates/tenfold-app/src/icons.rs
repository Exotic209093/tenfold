//! The few icons the app draws, as vector outlines on a 24-unit grid.
//!
//! The path data is copied from Tabler Icons (outline set, <https://tabler.io/icons>),
//! MIT licence, Copyright (c) 2020-2026 Paweł Kuna; the notice is in
//! `THIRD-PARTY-NOTICES.md` and is shown in the app. Each icon is a list of SVG path
//! `d` strings, drawn with round-capped strokes. [`Icon::outline`] turns them into
//! polylines once; the window strokes them at any size, so there is no icon font and no
//! SVG renderer.

use std::sync::OnceLock;

/// An icon from the set the app uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Home,
    Download,
    FolderDown,
    Package,
    Share,
    FileCheck,
    Folder,
    Link,
    Copy,
    CircleCheck,
    AlertTriangle,
    AlertCircle,
    InfoCircle,
    Clock,
    PlayerPause,
    ChevronDown,
    ChevronRight,
    Books,
    Settings,
}

impl Icon {
    pub const ALL: [Icon; 19] = [
        Icon::Home,
        Icon::Download,
        Icon::FolderDown,
        Icon::Package,
        Icon::Share,
        Icon::FileCheck,
        Icon::Folder,
        Icon::Link,
        Icon::Copy,
        Icon::CircleCheck,
        Icon::AlertTriangle,
        Icon::AlertCircle,
        Icon::InfoCircle,
        Icon::Clock,
        Icon::PlayerPause,
        Icon::ChevronDown,
        Icon::ChevronRight,
        Icon::Books,
        Icon::Settings,
    ];

    /// The Tabler path data.
    pub fn paths(self) -> &'static [&'static str] {
        match self {
            Icon::Home => &[
                "M5 12l-2 0l9 -9l9 9l-2 0",
                "M5 12v7a2 2 0 0 0 2 2h10a2 2 0 0 0 2 -2v-7",
                "M9 21v-6a2 2 0 0 1 2 -2h2a2 2 0 0 1 2 2v6",
            ],
            Icon::Download => &[
                "M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2 -2v-2",
                "M7 11l5 5l5 -5",
                "M12 4l0 12",
            ],
            Icon::FolderDown => &[
                "M12 19h-7a2 2 0 0 1 -2 -2v-11a2 2 0 0 1 2 -2h4l3 3h7a2 2 0 0 1 2 2v3.5",
                "M19 16v6",
                "M22 19l-3 3l-3 -3",
            ],
            Icon::Package => &[
                "M12 3l8 4.5l0 9l-8 4.5l-8 -4.5l0 -9l8 -4.5",
                "M12 12l8 -4.5",
                "M12 12l0 9",
                "M12 12l-8 -4.5",
                "M16 5.25l-8 4.5",
            ],
            Icon::Share => &[
                "M3 12a3 3 0 1 0 6 0a3 3 0 1 0 -6 0",
                "M15 6a3 3 0 1 0 6 0a3 3 0 1 0 -6 0",
                "M15 18a3 3 0 1 0 6 0a3 3 0 1 0 -6 0",
                "M8.7 10.7l6.6 -3.4",
                "M8.7 13.3l6.6 3.4",
            ],
            Icon::FileCheck => &[
                "M14 3v4a1 1 0 0 0 1 1h4",
                "M17 21h-10a2 2 0 0 1 -2 -2v-14a2 2 0 0 1 2 -2h7l5 5v11a2 2 0 0 1 -2 2",
                "M9 15l2 2l4 -4",
            ],
            Icon::Folder => &[
                "M5 4h4l3 3h7a2 2 0 0 1 2 2v8a2 2 0 0 1 -2 2h-14a2 2 0 0 1 -2 -2v-11a2 2 0 0 1 2 -2",
            ],
            Icon::Link => &[
                "M9 15l6 -6",
                "M11 6l.463 -.536a5 5 0 0 1 7.071 7.072l-.534 .464",
                "M13 18l-.397 .534a5.068 5.068 0 0 1 -7.127 0a4.972 4.972 0 0 1 0 -7.071l.524 -.463",
            ],
            Icon::Copy => &[
                "M7 9.667a2.667 2.667 0 0 1 2.667 -2.667h8.666a2.667 2.667 0 0 1 2.667 2.667v8.666a2.667 2.667 0 0 1 -2.667 2.667h-8.666a2.667 2.667 0 0 1 -2.667 -2.667l0 -8.666",
                "M4.012 16.737a2.005 2.005 0 0 1 -1.012 -1.737v-10c0 -1.1 .9 -2 2 -2h10c.75 0 1.158 .385 1.5 1",
            ],
            Icon::CircleCheck => &[
                "M3 12a9 9 0 1 0 18 0a9 9 0 1 0 -18 0",
                "M9 12l2 2l4 -4",
            ],
            Icon::AlertTriangle => &[
                "M12 9v4",
                "M10.363 3.591l-8.106 13.534a1.914 1.914 0 0 0 1.636 2.871h16.214a1.914 1.914 0 0 0 1.636 -2.87l-8.106 -13.536a1.914 1.914 0 0 0 -3.274 0",
                "M12 16h.01",
            ],
            Icon::AlertCircle => &[
                "M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0",
                "M12 8v4",
                "M12 16h.01",
            ],
            Icon::InfoCircle => &[
                "M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0",
                "M12 9h.01",
                "M11 12h1v4h1",
            ],
            Icon::Clock => &["M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0", "M12 7v5l3 3"],
            Icon::PlayerPause => &[
                "M6 6a1 1 0 0 1 1 -1h2a1 1 0 0 1 1 1v12a1 1 0 0 1 -1 1h-2a1 1 0 0 1 -1 -1l0 -12",
                "M14 6a1 1 0 0 1 1 -1h2a1 1 0 0 1 1 1v12a1 1 0 0 1 -1 1h-2a1 1 0 0 1 -1 -1l0 -12",
            ],
            Icon::ChevronDown => &["M6 9l6 6l6 -6"],
            Icon::ChevronRight => &["M9 6l6 6l-6 6"],
            Icon::Books => &[
                "M5 5a1 1 0 0 1 1 -1h2a1 1 0 0 1 1 1v14a1 1 0 0 1 -1 1h-2a1 1 0 0 1 -1 -1l0 -14",
                "M9 5a1 1 0 0 1 1 -1h2a1 1 0 0 1 1 1v14a1 1 0 0 1 -1 1h-2a1 1 0 0 1 -1 -1l0 -14",
                "M5 8h4",
                "M9 16h4",
                "M13.803 4.56l2.184 -.53c.562 -.135 1.133 .19 1.282 .732l3.695 13.418a1.02 1.02 0 0 1 -.634 1.219l-.133 .041l-2.184 .53c-.562 .135 -1.133 -.19 -1.282 -.732l-3.695 -13.418a1.02 1.02 0 0 1 .634 -1.219l.133 -.041",
                "M14 9l4 -1",
                "M16 16l3.923 -.98",
            ],
            Icon::Settings => &[
                "M10.325 4.317c.426 -1.756 2.924 -1.756 3.35 0a1.724 1.724 0 0 0 2.573 1.066c1.543 -.94 3.31 .826 2.37 2.37a1.724 1.724 0 0 0 1.065 2.572c1.756 .426 1.756 2.924 0 3.35a1.724 1.724 0 0 0 -1.066 2.573c.94 1.543 -.826 3.31 -2.37 2.37a1.724 1.724 0 0 0 -2.572 1.065c-.426 1.756 -2.924 1.756 -3.35 0a1.724 1.724 0 0 0 -2.573 -1.066c-1.543 .94 -3.31 -.826 -2.37 -2.37a1.724 1.724 0 0 0 -1.065 -2.572c-1.756 -.426 -1.756 -2.924 0 -3.35a1.724 1.724 0 0 0 1.066 -2.573c-.94 -1.543 .826 -3.31 2.37 -2.37c1 .608 2.296 .07 2.572 -1.065",
                "M9 12a3 3 0 1 0 6 0a3 3 0 0 0 -6 0",
            ],
        }
    }

    /// The icon as polylines on the 24-unit grid (flattened once, then shared). A
    /// polyline of one point is a dot (Tabler draws dots as a tiny line with round caps).
    pub fn outline(self) -> &'static [Vec<[f32; 2]>] {
        static CACHE: OnceLock<Vec<Vec<Vec<[f32; 2]>>>> = OnceLock::new();
        let all = CACHE.get_or_init(|| {
            Icon::ALL
                .iter()
                .map(|i| {
                    i.paths()
                        .iter()
                        // The data above is fixed and covered by a test.
                        .flat_map(|d| flatten(d).unwrap_or_default())
                        .collect()
                })
                .collect()
        });
        let i = Icon::ALL.iter().position(|&i| i == self).unwrap_or(0);
        &all[i]
    }
}

/// Points per quarter turn of an arc, and per cubic curve.
const ARC_STEPS_PER_QUARTER: f32 = 6.0;
const CUBIC_STEPS: usize = 10;

/// Flatten an SVG path (the subset Tabler uses: M L H V C A Z, absolute and relative,
/// with implicit repeats) into polylines. A subpath shorter than a tiny length becomes a
/// single point. Err names what could not be read.
pub fn flatten(d: &str) -> Result<Vec<Vec<[f32; 2]>>, String> {
    let tokens = tokenize(d)?;
    let mut out: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut cur: Vec<[f32; 2]> = Vec::new();
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let (mut sx, mut sy) = (0.0f32, 0.0f32);
    let mut i = 0;
    let mut cmd = None::<char>;
    let num = |i: &mut usize| -> Result<f32, String> {
        match tokens.get(*i) {
            Some(Token::Num(v)) => {
                *i += 1;
                Ok(*v)
            }
            _ => Err(format!("a number expected at token {i}")),
        }
    };
    while i < tokens.len() {
        if let Token::Cmd(c) = tokens[i] {
            cmd = Some(c);
            i += 1;
            if c == 'Z' || c == 'z' {
                if let Some(&first) = cur.first() {
                    cur.push(first);
                }
                x = sx;
                y = sy;
                continue;
            }
        }
        let c = cmd.ok_or("the path does not start with a command")?;
        let rel = c.is_ascii_lowercase();
        let (ox, oy) = if rel { (x, y) } else { (0.0, 0.0) };
        match c.to_ascii_uppercase() {
            'M' => {
                finish(&mut out, &mut cur);
                x = ox + num(&mut i)?;
                y = oy + num(&mut i)?;
                sx = x;
                sy = y;
                cur.push([x, y]);
                // Further pairs after a moveto are linetos.
                cmd = Some(if rel { 'l' } else { 'L' });
            }
            'L' => {
                x = ox + num(&mut i)?;
                y = oy + num(&mut i)?;
                cur.push([x, y]);
            }
            'H' => {
                x = ox + num(&mut i)?;
                cur.push([x, y]);
            }
            'V' => {
                y = oy + num(&mut i)?;
                cur.push([x, y]);
            }
            'C' => {
                let p1 = [ox + num(&mut i)?, oy + num(&mut i)?];
                let p2 = [ox + num(&mut i)?, oy + num(&mut i)?];
                let p3 = [ox + num(&mut i)?, oy + num(&mut i)?];
                let p0 = [x, y];
                for s in 1..=CUBIC_STEPS {
                    let t = s as f32 / CUBIC_STEPS as f32;
                    let u = 1.0 - t;
                    let (a, b, c2, d2) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    cur.push([
                        a * p0[0] + b * p1[0] + c2 * p2[0] + d2 * p3[0],
                        a * p0[1] + b * p1[1] + c2 * p2[1] + d2 * p3[1],
                    ]);
                }
                [x, y] = p3;
            }
            'A' => {
                let rx = num(&mut i)?;
                let ry = num(&mut i)?;
                let rot = num(&mut i)?;
                let large = num(&mut i)? != 0.0;
                let sweep = num(&mut i)? != 0.0;
                let ex = ox + num(&mut i)?;
                let ey = oy + num(&mut i)?;
                let end = [ex, ey];
                arc(&mut cur, [x, y], [rx, ry], rot, (large, sweep), end);
                x = ex;
                y = ey;
            }
            other => return Err(format!("unsupported path command {other}")),
        }
    }
    finish(&mut out, &mut cur);
    Ok(out)
}

fn finish(out: &mut Vec<Vec<[f32; 2]>>, cur: &mut Vec<[f32; 2]>) {
    if cur.is_empty() {
        return;
    }
    let len: f32 = cur
        .windows(2)
        .map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]))
        .sum();
    let mut line = std::mem::take(cur);
    if len < 0.05 {
        line.truncate(1);
    }
    out.push(line);
}

/// Append an elliptical arc from `p0` to `p1` (SVG endpoint parameters; `flags` is
/// large-arc, sweep), following the conversion to centre parameters in the SVG
/// specification (appendix F.6.5).
fn arc(
    cur: &mut Vec<[f32; 2]>,
    p0: [f32; 2],
    r: [f32; 2],
    rot_deg: f32,
    flags: (bool, bool),
    p1: [f32; 2],
) {
    let (large, sweep) = flags;
    let (mut rx, mut ry) = (r[0].abs(), r[1].abs());
    if rx == 0.0 || ry == 0.0 || p0 == p1 {
        cur.push(p1);
        return;
    }
    let (sin, cos) = rot_deg.to_radians().sin_cos();
    let dx = (p0[0] - p1[0]) / 2.0;
    let dy = (p0[1] - p1[1]) / 2.0;
    let x1 = cos * dx + sin * dy;
    let y1 = -sin * dx + cos * dy;
    // Radii too small for the endpoints are scaled up.
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
    let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let mut coef = (num / den).max(0.0).sqrt();
    if large == sweep {
        coef = -coef;
    }
    let cx1 = coef * rx * y1 / ry;
    let cy1 = -coef * ry * x1 / rx;
    let cx = cos * cx1 - sin * cy1 + (p0[0] + p1[0]) / 2.0;
    let cy = sin * cx1 + cos * cy1 + (p0[1] + p1[1]) / 2.0;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let ux = (x1 - cx1) / rx;
    let uy = (y1 - cy1) / ry;
    let vx = (-x1 - cx1) / rx;
    let vy = (-y1 - cy1) / ry;
    let theta = angle(1.0, 0.0, ux, uy);
    let mut delta = angle(ux, uy, vx, vy);
    let tau = std::f32::consts::TAU;
    if !sweep && delta > 0.0 {
        delta -= tau;
    } else if sweep && delta < 0.0 {
        delta += tau;
    }
    let steps = ((delta.abs() / (tau / 4.0)) * ARC_STEPS_PER_QUARTER)
        .ceil()
        .max(1.0) as usize;
    for s in 1..=steps {
        let t = theta + delta * s as f32 / steps as f32;
        let (st, ct) = t.sin_cos();
        let px = cos * rx * ct - sin * ry * st + cx;
        let py = sin * rx * ct + cos * ry * st + cy;
        cur.push([px, py]);
    }
    // Land exactly on the endpoint.
    if let Some(last) = cur.last_mut() {
        *last = p1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Token {
    Cmd(char),
    Num(f32),
}

fn tokenize(d: &str) -> Result<Vec<Token>, String> {
    let mut out = Vec::new();
    let b = d.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i] as char;
        if c.is_ascii_whitespace() || c == ',' {
            i += 1;
        } else if "MmLlHhVvCcAaZz".contains(c) {
            out.push(Token::Cmd(c));
            i += 1;
        } else if c == '-' || c == '+' || c == '.' || c.is_ascii_digit() {
            // A number: sign, digits, at most one dot, optional exponent. A second dot
            // or sign starts the next number (".5.5" is two numbers).
            let start = i;
            if c == '-' || c == '+' {
                i += 1;
            }
            let mut dot = false;
            while i < b.len() {
                let ch = b[i] as char;
                if ch.is_ascii_digit() {
                    i += 1;
                } else if ch == '.' && !dot {
                    dot = true;
                    i += 1;
                } else if (ch == 'e' || ch == 'E') && i > start {
                    i += 1;
                    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
                        i += 1;
                    }
                } else {
                    break;
                }
            }
            let s = &d[start..i];
            let v: f32 = s.parse().map_err(|_| format!("not a number: {s:?}"))?;
            out.push(Token::Num(v));
        } else {
            return Err(format!("unexpected character {c:?}"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_reads_and_stays_on_the_grid() {
        for icon in Icon::ALL {
            for d in icon.paths() {
                let lines = flatten(d).unwrap_or_else(|e| panic!("{icon:?}: {e}"));
                assert!(!lines.is_empty(), "{icon:?}");
                for p in lines.iter().flatten() {
                    assert!(
                        (0.0..=24.0).contains(&p[0]) && (0.0..=24.0).contains(&p[1]),
                        "{icon:?} point {p:?} is off the grid"
                    );
                }
            }
            assert!(!icon.outline().is_empty());
        }
    }

    #[test]
    fn numbers_as_svg_writes_them() {
        let t = tokenize("M.9-2 1.5.5l-.534 .464e0").unwrap();
        assert_eq!(
            t,
            [
                Token::Cmd('M'),
                Token::Num(0.9),
                Token::Num(-2.0),
                Token::Num(1.5),
                Token::Num(0.5),
                Token::Cmd('l'),
                Token::Num(-0.534),
                Token::Num(0.464),
            ]
        );
        assert!(tokenize("M1 2 Q3 4").is_err());
        assert!(flatten("1 2").is_err());
        assert!(flatten("M1").is_err());
    }

    #[test]
    fn a_circle_is_round_and_a_dot_is_a_point() {
        // Two half arcs make the 9-unit circle every round Tabler icon uses.
        let lines = flatten("M3 12a9 9 0 1 0 18 0a9 9 0 0 0 -18 0").unwrap();
        assert_eq!(lines.len(), 1);
        let pts = &lines[0];
        assert!(pts.len() > 20);
        for p in pts {
            let r = (p[0] - 12.0).hypot(p[1] - 12.0);
            assert!((r - 9.0).abs() < 0.01, "{p:?} is {r} from the centre");
        }
        // Both halves: points above and below the centre.
        assert!(pts.iter().any(|p| p[1] < 4.0) && pts.iter().any(|p| p[1] > 20.0));
        assert_eq!(flatten("M12 16h.01").unwrap(), vec![vec![[12.0, 16.0]]]);
    }

    #[test]
    fn relative_lines_and_close() {
        let lines = flatten("M1 1l2 0v2h-2z").unwrap();
        assert_eq!(
            lines,
            vec![vec![
                [1.0, 1.0],
                [3.0, 1.0],
                [3.0, 3.0],
                [1.0, 3.0],
                [1.0, 1.0]
            ]]
        );
    }
}
