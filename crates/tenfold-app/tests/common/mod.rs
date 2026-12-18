//! Synthetic test data: a small "game" folder and a Steam installation that has it.
//! Every test file that includes this module uses all of it.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Deterministic bytes: runs of text-like data mixed with noise, so they compress
/// somewhat but not to nothing.
pub fn bytes(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let words: [&[u8]; 6] = [
        b"texture ",
        b"mesh ",
        b"sound ",
        b"level ",
        b"actor ",
        b"material ",
    ];
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if x.is_multiple_of(3) {
            out.extend_from_slice(&x.to_le_bytes());
        } else {
            out.extend_from_slice(words[(x % 6) as usize]);
        }
    }
    out.truncate(n);
    out
}

/// Files of the synthetic game (relative path, size).
pub const GAME: &[(&str, usize)] = &[
    ("ExampleGame/Content/Paks/ExampleGame-Windows.pak", 3 << 20),
    ("ExampleGame/Content/Movies/intro.bin", 1 << 20),
    (
        "ExampleGame/Binaries/Win64/ExampleGame-Win64-Shipping.exe",
        600 << 10,
    ),
    ("ExampleGame/Saved/Logs/ExampleGame.log", 20 << 10),
    ("ExampleGame/Saved/SaveGames/slot0.sav", 5 << 10),
    ("Engine/Binaries/ThirdParty/Ogg/libogg.dll", 200 << 10),
    ("ExampleGame.exe", 100 << 10),
    ("Manual.txt", 3000),
];

/// The files packing leaves out with the `ExampleGame/Saved` exclusion.
pub fn excluded(path: &str) -> bool {
    path.starts_with("ExampleGame/Saved/")
}

/// Write the synthetic game into `dir`.
pub fn make_game(dir: &Path) {
    for (i, (p, n)) in GAME.iter().enumerate() {
        let path = dir.join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes(i as u64 + 1, *n)).unwrap();
    }
}

/// Every game file except the excluded ones must be in `dst` with the same bytes, and
/// the excluded ones must not.
pub fn assert_installed(src: &Path, dst: &Path) {
    for (p, _) in GAME {
        let d = dst.join(p);
        if excluded(p) {
            assert!(!d.exists(), "{p} was excluded but is installed");
        } else {
            let a = fs::read(src.join(p)).unwrap();
            let b = fs::read(&d).unwrap_or_else(|e| panic!("{p} not installed: {e}"));
            assert!(a == b, "{p} differs after install");
        }
    }
}

/// A Steam folder with two libraries; the second has "Example Game" installed (an
/// older copy: the same top-level folders) and "Other Game".
pub struct Steam {
    pub root: PathBuf,
    pub game_dir: PathBuf,
}

pub fn make_steam(base: &Path) -> Steam {
    let root = base.join("Steam");
    let lib2 = base.join("Library2");
    fs::create_dir_all(root.join("steamapps").join("common")).unwrap();
    fs::create_dir_all(lib2.join("steamapps").join("common")).unwrap();
    let esc = |p: &Path| p.display().to_string().replace('\\', "\\\\");
    fs::write(
        root.join("steamapps").join("libraryfolders.vdf"),
        format!(
            "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t\t\"apps\"\n\t\t{{\n\t\t\t\"480\"\t\t\"5000000\"\n\t\t}}\n\t}}\n}}\n",
            esc(&root),
            esc(&lib2)
        ),
    )
    .unwrap();
    fs::write(
        lib2.join("steamapps").join("appmanifest_480.acf"),
        "\"AppState\"\n{\n\t\"appid\"\t\t\"480\"\n\t\"name\"\t\t\"Example Game\"\n\t\"installdir\"\t\t\"Example Game\"\n}\n",
    )
    .unwrap();
    fs::write(
        lib2.join("steamapps").join("appmanifest_70.acf"),
        "\"AppState\"\n{\n\t\"appid\"\t\t\"70\"\n\t\"name\"\t\t\"Other Game\"\n\t\"installdir\"\t\t\"Other\"\n}\n",
    )
    .unwrap();
    let game_dir = lib2.join("steamapps").join("common").join("Example Game");
    for d in ["ExampleGame/Content", "Engine"] {
        fs::create_dir_all(game_dir.join(d)).unwrap();
    }
    fs::write(game_dir.join("ExampleGame.exe"), b"old").unwrap();
    fs::create_dir_all(
        lib2.join("steamapps")
            .join("common")
            .join("Other")
            .join("bin"),
    )
    .unwrap();
    Steam { root, game_dir }
}

/// Poll `f` until it returns Some, or panic after `secs`.
pub fn wait<T>(secs: u64, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
