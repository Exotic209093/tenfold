//! Embeds `assets/tenfold.ico` as the executable's icon when building for Windows with
//! the MSVC linker, which takes a compiled resource (`.res`) file directly. Other
//! targets need no icon: the build script then does nothing. It uses only std.
//!
//! The icon file itself is generated from `src/mark.rs` (see `tests/icon.rs`).

use std::env;
use std::fs;
use std::path::PathBuf;

const ICON: &str = "assets/tenfold.ico";
/// Resource types.
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    let target = |key: &str| env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") != "windows" || target("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let ico = fs::read(ICON).unwrap_or_else(|e| panic!("reading {ICON}: {e}"));
    let res = resources(&ico).unwrap_or_else(|e| panic!("{ICON}: {e}"));
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let path = out.join("tenfold.res");
    fs::write(&path, res).unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
    println!("cargo:rustc-link-arg-bins={}", path.display());
}

/// One icon group (id 1) and its images (ids 1..) as a `.res` file.
fn resources(ico: &[u8]) -> Result<Vec<u8>, String> {
    let u16_at = |i: usize| -> Result<u16, String> {
        let b = ico.get(i..i + 2).ok_or("truncated")?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |i: usize| -> Result<u32, String> {
        let b = ico.get(i..i + 4).ok_or("truncated")?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if u16_at(0)? != 0 || u16_at(2)? != 1 {
        return Err("not an icon file".into());
    }
    let count = u16_at(4)?;
    let mut res = Vec::new();
    // A .res file starts with an empty entry.
    entry(&mut res, 0, 0, 0, &[]);
    let mut group = Vec::new();
    group.extend_from_slice(&[0, 0, 1, 0]);
    group.extend_from_slice(&count.to_le_bytes());
    for n in 0..count {
        let e = 6 + 16 * n as usize;
        let len = u32_at(e + 8)? as usize;
        let at = u32_at(e + 12)? as usize;
        let image = ico.get(at..at + len).ok_or("frame out of bounds")?;
        let id = n + 1;
        entry(&mut res, RT_ICON, id, 0x1010, image);
        // The directory entry, with the file offset replaced by the resource id.
        group.extend_from_slice(ico.get(e..e + 12).ok_or("truncated")?);
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut res, RT_GROUP_ICON, 1, 0x1030, &group);
    Ok(res)
}

/// One resource with a numeric type and name, language neutral, padded to 4 bytes.
fn entry(res: &mut Vec<u8>, kind: u16, name: u16, flags: u16, data: &[u8]) {
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    for v in [0xFFFF, kind, 0xFFFF, name] {
        res.extend_from_slice(&v.to_le_bytes());
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // data version
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes()); // language
    res.extend_from_slice(&0u32.to_le_bytes()); // version
    res.extend_from_slice(&0u32.to_le_bytes()); // characteristics
    res.extend_from_slice(data);
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}
