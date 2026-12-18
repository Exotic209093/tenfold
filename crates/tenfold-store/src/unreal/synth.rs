//! Synthetic cooked `Texture2D` packages for tests and benchmarks (no game data needed).
//!
//! Layout matches the ARK packages the parser targets: header with name/import/export
//! tables, `Texture2D` exports holding the platform data (one per texture), and the
//! large mips as `PayloadAtEndOfFile` bulk data after the exports.

use super::texture::Bcn;

fn put_i32(b: &mut Vec<u8>, v: i32) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put_fstring(b: &mut Vec<u8>, s: &str) {
    put_i32(b, s.len() as i32 + 1);
    b.extend_from_slice(s.as_bytes());
    b.push(0);
}

fn patch_i32(b: &mut [u8], at: usize, v: i32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn rng(seed: &mut u64) -> u8 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 33) as u8
}

/// BCn blocks with smoothly varying endpoints and noisy selectors, like a real image.
pub fn bcn_blocks(kind: Bcn, blocks: usize, seed: u64) -> Vec<u8> {
    let mut s = seed;
    let mut v = Vec::with_capacity(blocks * kind.block_bytes());
    let alpha = |v: &mut Vec<u8>, s: &mut u64, i: usize| {
        v.extend_from_slice(&[(i / 8) as u8, ((i / 8) as u8).wrapping_add(40)]);
        v.extend((0..6).map(|_| rng(s)));
    };
    let colour = |v: &mut Vec<u8>, s: &mut u64, i: usize| {
        let c0 =
            (((i / 9) as u16 & 31) << 11) | (((i / 7) as u16 & 63) << 5) | (i / 11) as u16 & 31;
        let c1 = c0.wrapping_sub(u16::from(rng(s) & 0x21));
        v.extend_from_slice(&c0.to_le_bytes());
        v.extend_from_slice(&c1.to_le_bytes());
        v.extend((0..4).map(|_| rng(s)));
    };
    for i in 0..blocks {
        match kind {
            Bcn::Bc1 => colour(&mut v, &mut s, i),
            Bcn::Bc3 => {
                alpha(&mut v, &mut s, i);
                colour(&mut v, &mut s, i);
            }
            Bcn::Bc4 => alpha(&mut v, &mut s, i),
            Bcn::Bc5 => {
                alpha(&mut v, &mut s, i);
                alpha(&mut v, &mut s, i + 3);
            }
        }
    }
    v
}

fn pixel_format_name(kind: Bcn) -> &'static str {
    match kind {
        Bcn::Bc1 => "PF_DXT1",
        Bcn::Bc3 => "PF_DXT5",
        Bcn::Bc4 => "PF_BC4",
        Bcn::Bc5 => "PF_BC5",
    }
}

/// One `Texture2D` of a synthetic package: `width` x `height` with a full mip chain,
/// the first `eof_mips` levels stored at the end of the file and the rest inline.
#[derive(Clone, Copy, Debug)]
pub struct TextureSpec {
    pub kind: Bcn,
    pub width: u32,
    pub height: u32,
    pub eof_mips: usize,
}

/// Build a package with one `Texture2D` of `width` x `height` and a full mip chain.
/// The first `eof_mips` levels are stored at the end of the file, the rest inline.
pub fn texture_package(kind: Bcn, width: u32, height: u32, eof_mips: usize, seed: u64) -> Vec<u8> {
    textures_package(
        &[TextureSpec {
            kind,
            width,
            height,
            eof_mips,
        }],
        seed,
    )
}

/// Build a package with one `Texture2D` export per spec, in order. The export payloads
/// follow the header back to back; the end-of-file mips of every texture follow them,
/// texture by texture. With one spec this is exactly [`texture_package`].
pub fn textures_package(specs: &[TextureSpec], seed: u64) -> Vec<u8> {
    const NAMES: [&str; 7] = [
        "/Game/Synth",
        "/Script/CoreUObject",
        "/Script/Engine",
        "Class",
        "Package",
        "Texture2D",
        "Synth",
    ];
    // Export payloads (end-of-file mip offsets relative to the shared bulk data).
    let mut payloads = Vec::new();
    let mut bulk = Vec::new();
    for (t, spec) in specs.iter().enumerate() {
        // The first texture uses `seed` as is, so one spec reproduces `texture_package`.
        let seed = seed + 1000 * t as u64;
        let mut mips = Vec::new();
        let (mut w, mut h) = (spec.width.max(1), spec.height.max(1));
        loop {
            let blocks = (w as usize).div_ceil(4) * (h as usize).div_ceil(4);
            mips.push((
                w,
                h,
                bcn_blocks(spec.kind, blocks, seed + mips.len() as u64),
            ));
            if w == 1 && h == 1 {
                break;
            }
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }

        let mut payload = vec![0u8; 4];
        put_i32(&mut payload, 0); // skip offset
        put_i32(&mut payload, spec.width as i32);
        put_i32(&mut payload, spec.height as i32);
        put_i32(&mut payload, 1); // slices
        put_fstring(&mut payload, pixel_format_name(spec.kind));
        put_i32(&mut payload, 0); // first mip
        put_i32(&mut payload, mips.len() as i32);
        for (i, (w, h, data)) in mips.iter().enumerate() {
            put_i32(&mut payload, 1); // cooked
            let at_end = i < spec.eof_mips;
            put_i32(&mut payload, if at_end { 1 } else { 0x40 });
            put_i32(&mut payload, data.len() as i32);
            put_i32(&mut payload, data.len() as i32);
            let offset = if at_end { bulk.len() as i64 } else { 0 };
            payload.extend_from_slice(&offset.to_le_bytes());
            if at_end {
                bulk.extend_from_slice(data);
            } else {
                payload.extend_from_slice(data);
            }
            put_i32(&mut payload, *w as i32);
            put_i32(&mut payload, *h as i32);
        }
        payload.extend_from_slice(&[0; 8]);
        payloads.push(payload);
    }

    // Summary with placeholders for the offsets patched below.
    let mut h = Vec::new();
    h.extend_from_slice(&0x9E2A_83C1u32.to_le_bytes());
    for v in [-3, 864, 404, 10, 0] {
        put_i32(&mut h, v); // legacy, ue3, ue4, licensee, custom version count
    }
    let total_at = h.len();
    put_i32(&mut h, 0);
    put_fstring(&mut h, "None");
    h.extend_from_slice(&0x8000_0000u32.to_le_bytes());
    put_i32(&mut h, NAMES.len() as i32);
    let name_off_at = h.len();
    put_i32(&mut h, 0);
    put_i32(&mut h, specs.len() as i32); // exports
    let export_off_at = h.len();
    put_i32(&mut h, 0);
    put_i32(&mut h, 2); // imports
    let import_off_at = h.len();
    put_i32(&mut h, 0);
    let depends_at = h.len();
    put_i32(&mut h, 0);
    put_i32(&mut h, 0); // string asset references
    put_i32(&mut h, 0);
    put_i32(&mut h, 0); // thumbnail table
    h.extend_from_slice(&[7; 16]); // guid
    put_i32(&mut h, 1); // generations
    put_i32(&mut h, specs.len() as i32);
    put_i32(&mut h, NAMES.len() as i32);
    h.extend_from_slice(&[0; 10]); // engine version
    put_i32(&mut h, 0); // empty branch
    put_i32(&mut h, 0); // compression flags
    put_i32(&mut h, 0); // compressed chunks
    put_i32(&mut h, 0x1234); // package source
    put_i32(&mut h, 0); // additional packages
    put_i32(&mut h, 0); // texture allocations
    let tail_at = h.len();
    h.extend_from_slice(&[0; 20]); // asset registry, bulk start, world tile, chunk ids

    let name_offset = h.len();
    for n in NAMES {
        put_fstring(&mut h, n);
    }
    let import_offset = h.len();
    for (class, object) in [(3, 5), (3, 2)] {
        for (idx, num) in [(1, 0), (class, 0)] {
            put_i32(&mut h, idx);
            put_i32(&mut h, num);
        }
        put_i32(&mut h, 0);
        put_i32(&mut h, object);
        put_i32(&mut h, 0);
    }
    let export_offset = h.len();
    let mut serial_at = Vec::new();
    for (t, payload) in payloads.iter().enumerate() {
        // class, super, outer, name "Synth", name number (Synth, Synth_0, ...), flags
        for v in [-1, 0, 0, 6, t as i32, 0] {
            put_i32(&mut h, v);
        }
        put_i32(&mut h, payload.len() as i32);
        serial_at.push(h.len());
        put_i32(&mut h, 0);
        h.extend_from_slice(&[0; 36]);
    }
    let depends_offset = h.len();
    let header_size = h.len();

    patch_i32(&mut h, total_at, header_size as i32);
    patch_i32(&mut h, name_off_at, name_offset as i32);
    patch_i32(&mut h, export_off_at, export_offset as i32);
    patch_i32(&mut h, import_off_at, import_offset as i32);
    patch_i32(&mut h, depends_at, depends_offset as i32);
    let mut at = header_size;
    for (s, payload) in serial_at.iter().zip(&payloads) {
        patch_i32(&mut h, *s, at as i32);
        at += payload.len();
    }
    patch_i32(&mut h, tail_at, header_size as i32 - 4);
    let bulk_start = at;
    h[tail_at + 4..tail_at + 12].copy_from_slice(&(bulk_start as i64).to_le_bytes());

    for payload in &payloads {
        h.extend_from_slice(payload);
    }
    h.extend_from_slice(&bulk);
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unreal::package::Package;
    use crate::unreal::probe;

    #[test]
    fn builder_output_parses() {
        for kind in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5] {
            let file = texture_package(kind, 100, 36, 3, 1);
            let pkg = Package::parse(&file).unwrap();
            assert_eq!(pkg.exports.len(), 1);
            assert_eq!(pkg.exports[0].class_name, "Texture2D");
            let (tex, errors) = probe::textures(&file, &pkg);
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(tex.len(), 1);
            assert_eq!(tex[0].texture.mips.len(), 7);
            let mips = probe::bcn_mips(&file).unwrap();
            assert_eq!(mips.len(), 7);
            assert_eq!(mips[0].blocks_x, 25);
        }
    }

    #[test]
    fn several_textures_parse_in_order() {
        let specs = [
            TextureSpec {
                kind: Bcn::Bc1,
                width: 64,
                height: 32,
                eof_mips: 2,
            },
            TextureSpec {
                kind: Bcn::Bc5,
                width: 16,
                height: 16,
                eof_mips: 1,
            },
            TextureSpec {
                kind: Bcn::Bc3,
                width: 8,
                height: 8,
                eof_mips: 0,
            },
        ];
        let file = textures_package(&specs, 4);
        let pkg = Package::parse(&file).unwrap();
        assert_eq!(pkg.exports.len(), 3);
        let (tex, errors) = probe::textures(&file, &pkg);
        assert!(errors.is_empty(), "{errors:?}");
        let formats: Vec<&str> = tex
            .iter()
            .map(|t| t.texture.pixel_format.as_str())
            .collect();
        assert_eq!(formats, ["PF_DXT1", "PF_BC5", "PF_DXT5"]);
        // End-of-file mips follow every export, texture by texture, without overlap.
        let mut eof: Vec<_> = tex
            .iter()
            .flat_map(|t| &t.texture.mips)
            .filter(|m| m.location == crate::unreal::texture::Location::EndOfFile)
            .map(|m| m.payload.clone())
            .collect();
        assert_eq!(eof.len(), 3);
        assert_eq!(eof[0].start, pkg.summary.bulk_data_start);
        eof.sort_by_key(|r| r.start);
        assert!(eof.windows(2).all(|w| w[0].end == w[1].start));
        assert_eq!(eof[2].end, file.len());
    }
}
