//! The executable icon, `assets/tenfold.ico`, is generated from `tenfold_app::mark`.
//!
//! Regenerate it after changing the mark:
//! `cargo test --release -p tenfold-app --test icon write_icon -- --ignored`
//! The check below fails while the committed file differs from the mark.
#![cfg(windows)]

use std::path::PathBuf;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, ImageFormat};
use tenfold_app::mark;

/// Frames this size and larger are stored as PNG; smaller ones as 32-bit bitmaps, which
/// every part of Windows reads.
const PNG_FROM: u32 = 64;

fn icon_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/tenfold.ico")
}

/// A 32-bit ICO bitmap: header, bottom-up BGRA rows, then the 1-bit transparency mask.
fn bmp(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mask_row = size.div_ceil(32) * 4;
    let mut out = Vec::new();
    for v in [40u32, size, size * 2] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(size * size * 4 + mask_row * size).to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            out.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
        }
    }
    for y in (0..size).rev() {
        let mut row = vec![0u8; mask_row as usize];
        for x in 0..size {
            if rgba[((y * size + x) * 4 + 3) as usize] == 0 {
                row[(x / 8) as usize] |= 0x80 >> (x % 8);
            }
        }
        out.extend_from_slice(&row);
    }
    out
}

fn png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(rgba, size, size, ExtendedColorType::Rgba8)
        .unwrap();
    out
}

fn ico() -> Vec<u8> {
    let frames: Vec<(u32, Vec<u8>)> = mark::SIZES
        .iter()
        .map(|&s| {
            let rgba = mark::rgba(s);
            (
                s,
                if s >= PNG_FROM {
                    png(s, &rgba)
                } else {
                    bmp(s, &rgba)
                },
            )
        })
        .collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(frames.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * frames.len() as u32;
    for (s, data) in &frames {
        // 256 is written as 0.
        let side = (*s % 256) as u8;
        out.extend_from_slice(&[side, side, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in &frames {
        out.extend_from_slice(data);
    }
    out
}

/// The frames of an icon file as (size, RGBA).
fn read_ico(file: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let u16_at = |i: usize| u16::from_le_bytes([file[i], file[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes(file[i..i + 4].try_into().unwrap());
    assert_eq!(&file[..4], &[0, 0, 1, 0], "not an icon file");
    (0..u16_at(4) as usize)
        .map(|n| {
            let e = 6 + 16 * n;
            let size = if file[e] == 0 { 256 } else { file[e] as u32 };
            assert_eq!(file[e + 1], file[e], "frames are square");
            assert_eq!(u16_at(e + 6), 32, "frames are 32-bit");
            let (len, at) = (u32_at(e + 8) as usize, u32_at(e + 12) as usize);
            let data = &file[at..at + len];
            let rgba = if data.starts_with(b"\x89PNG") {
                let img = image::load_from_memory_with_format(data, ImageFormat::Png).unwrap();
                assert_eq!((img.width(), img.height()), (size, size));
                img.to_rgba8().into_raw()
            } else {
                assert_eq!(u32_at(at + 4), size);
                assert_eq!(u32_at(at + 8), size * 2);
                let px = &data[40..40 + (size * size * 4) as usize];
                let mut rgba = vec![0u8; px.len()];
                for y in 0..size {
                    for x in 0..size {
                        let from = (((size - 1 - y) * size + x) * 4) as usize;
                        let to = ((y * size + x) * 4) as usize;
                        rgba[to..to + 4].copy_from_slice(&[
                            px[from + 2],
                            px[from + 1],
                            px[from],
                            px[from + 3],
                        ]);
                    }
                }
                rgba
            };
            (size, rgba)
        })
        .collect()
}

#[test]
#[ignore = "writes assets/tenfold.ico; run after changing the mark"]
fn write_icon() {
    std::fs::write(icon_path(), ico()).unwrap();
}

#[test]
fn the_committed_icon_is_the_mark() {
    let file = std::fs::read(icon_path()).unwrap();
    let frames = read_ico(&file);
    let sizes: Vec<u32> = frames.iter().map(|(s, _)| *s).collect();
    assert_eq!(sizes, mark::SIZES, "regenerate with write_icon");
    for (s, rgba) in frames {
        assert!(
            rgba == mark::rgba(s),
            "the {s} px frame differs from the mark: regenerate with write_icon"
        );
    }
}

#[test]
fn the_generated_icon_reads_back() {
    let frames = read_ico(&ico());
    assert_eq!(frames.len(), mark::SIZES.len());
    for (s, rgba) in frames {
        assert_eq!(rgba, mark::rgba(s));
    }
}
