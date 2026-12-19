use std::fs;

use tenfold_store::unreal::synth::texture_package;
use tenfold_store::unreal::texture::Bcn;
use tenfold_store::unreal::transform::{self, Choice};
use tenfold_store::{scan, Codec, Order, ReadMode, Store, WriteOptions, Writer};

fn ingest(src: &std::path::Path, dir: &std::path::Path, unreal: Choice) -> u64 {
    let opts = WriteOptions {
        codec: Codec::Tfz(5),
        ..WriteOptions::default()
    };
    let (files, _) = scan(src, Order::Path).unwrap();
    let mut w = Writer::create(dir, opts).unwrap().with_unreal(unreal);
    w.add_files(src, &files).unwrap();
    w.finish().unwrap().stored_bytes
}

#[test]
fn unreal_transform_round_trips_through_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("Content")).unwrap();
    for (i, kind) in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5]
        .into_iter()
        .enumerate()
    {
        let pkg = texture_package(kind, 256, 128, 5, i as u64);
        fs::write(src.join(format!("Content/T{i}.uasset")), pkg).unwrap();
    }
    // Same bytes under a name the transform does not apply to, and a damaged package.
    let pkg = texture_package(Bcn::Bc1, 256, 128, 5, 9);
    fs::write(src.join("Content/plain.bin"), &pkg).unwrap();
    fs::write(src.join("Content/bad.uasset"), &pkg[..pkg.len() / 3]).unwrap();
    fs::write(src.join("Content/text.uasset"), b"not a package").unwrap();

    let plain = ingest(&src, &tmp.path().join("a"), Choice::Off);
    let planar = ingest(&src, &tmp.path().join("b"), Choice::Planes);
    assert!(planar < plain, "{planar} !< {plain}");

    let store = Store::open(&tmp.path().join("b")).unwrap();
    let mut transformed = 0;
    let mut buf = Vec::new();
    for (i, f) in store.index().files.iter().enumerate() {
        transformed += usize::from(f.transform != 0);
        assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
        assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
        store.read_file_with(i, &mut buf, ReadMode::Direct).unwrap();
        assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
    }
    assert_eq!(transformed, 4, "only the four textures are transformed");

    // A store written without the option has no transformed files.
    let store = Store::open(&tmp.path().join("a")).unwrap();
    assert!(store.index().files.iter().all(|f| f.transform == 0));
}

#[test]
fn repack_keeps_the_transform_only_when_asked() {
    use tenfold_store::repack::{repack_opts, RepackOptions};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("Content")).unwrap();
    for (i, kind) in [Bcn::Bc1, Bcn::Bc3].into_iter().enumerate() {
        let pkg = texture_package(kind, 256, 128, 5, i as u64);
        fs::write(src.join(format!("Content/T{i}.uasset")), pkg).unwrap();
    }
    fs::write(src.join("Content/notes.txt"), b"plain file").unwrap();
    let first = tmp.path().join("first");
    ingest(&src, &first, Choice::Planes);
    let store = Store::open(&first).unwrap();
    assert_eq!(
        store
            .index()
            .files
            .iter()
            .filter(|f| f.transform != 0)
            .count(),
        2
    );

    let opts = WriteOptions {
        codec: Codec::Tfz(5),
        ..WriteOptions::default()
    };
    let mut sizes = Vec::new();
    for (name, unreal, expect) in [
        ("kept", Choice::Planes, 2),
        ("dropped", Choice::Off, 0),
        ("model", Choice::Model, 2),
    ] {
        let dst = tmp.path().join(name);
        let how = RepackOptions {
            unreal,
            ..RepackOptions::default()
        };
        // repack_opts verifies every file of the new store against the source hashes.
        let r = repack_opts(&store, &dst, opts, &how).unwrap();
        assert_eq!(r.ingest.files, 3);
        let out = Store::open(&dst).unwrap();
        let transformed = out
            .index()
            .files
            .iter()
            .filter(|f| f.transform != 0)
            .count();
        assert_eq!(transformed, expect, "{name}");
        let mut buf = Vec::new();
        for (i, f) in out.index().files.iter().enumerate() {
            assert!(out.verify_file(i, &mut buf).unwrap(), "{name} {}", f.path);
            assert_eq!(
                buf,
                fs::read(src.join(&f.path)).unwrap(),
                "{name} {}",
                f.path
            );
        }
        sizes.push(r.ingest.stored_bytes);
    }
    assert!(
        sizes[0] < sizes[1],
        "transform kept {} !< dropped {}",
        sizes[0],
        sizes[1]
    );
}

/// Write synthetic texture packages (one to four textures each, up to a few tens of MiB)
/// for manual checks, e.g. region decode through the mount (`docs/mount.md`):
/// `TENFOLD_SYNTH_DIR=<empty folder> cargo test --release -p tenfold-store --test unreal
/// write_synthetic_packages -- --ignored --nocapture`. Packages go to `<dir>/Content`;
/// `<dir>.regions.tsv` lists each file's size, untouched prefix and texture regions
/// (`path<TAB>size<TAB>prefix<TAB>start-end,start-end,...`).
#[test]
#[ignore = "needs TENFOLD_SYNTH_DIR"]
fn write_synthetic_packages() {
    use tenfold_store::unreal::synth::{textures_package, TextureSpec};
    use tenfold_store::unreal::transform;
    let Ok(dir) = std::env::var("TENFOLD_SYNTH_DIR") else {
        eprintln!("set TENFOLD_SYNTH_DIR to an empty folder");
        return;
    };
    let root = std::path::PathBuf::from(&dir);
    let content = root.join("Content");
    fs::create_dir_all(&content).unwrap();
    let kinds = [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5];
    let mut manifest = String::new();
    for i in 0..12u64 {
        let count = 1 + (i as usize % 4);
        let specs: Vec<TextureSpec> = (0..count)
            .map(|t| {
                let side = 512u32 << ((i as usize + t) % 4);
                TextureSpec {
                    kind: kinds[(i as usize + t) % kinds.len()],
                    width: side,
                    height: side,
                    eof_mips: 3 + t % 2,
                }
            })
            .collect();
        let pkg = textures_package(&specs, i);
        let name = format!("Content/T_Multi{i:02}.uasset");
        let head = &pkg[..pkg.len().min(64 << 10)];
        let prefix = transform::untouched_prefix(head, pkg.len());
        let regions = transform::region_table(&pkg);
        assert!(!regions.is_empty(), "{name}: no regions");
        let list: Vec<String> = regions
            .iter()
            .map(|r| format!("{}-{}", r.range.start, r.range.end))
            .collect();
        manifest.push_str(&format!(
            "{name}\t{}\t{prefix}\t{}\n",
            pkg.len(),
            list.join(",")
        ));
        println!(
            "{name}\t{} bytes\t{} textures\t{} regions\tprefix {prefix}",
            pkg.len(),
            count,
            regions.len()
        );
        fs::write(root.join(&name), pkg).unwrap();
    }
    fs::write(format!("{dir}.regions.tsv"), manifest).unwrap();
}

/// Deterministic text-like bytes: words from a small vocabulary.
fn words(len: usize) -> Vec<u8> {
    let vocab = [
        "texture", "mip", "block", "the", "of", "Engine", "Content", "uasset", "0", "1",
    ];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    let mut out = Vec::new();
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(vocab[(x % 10) as usize].as_bytes());
        out.push(if x.is_multiple_of(7) { b'\n' } else { b' ' });
    }
    out.truncate(len);
    out
}

/// Stores written before the BCn model hold transform 1 and tfz blocks of format
/// versions 4 (levels 1-9) and 6 (levels 10-12). The hashes below were produced by the
/// code before the model was added (commit 55a25a0): the plane transform and both block
/// formats must stay byte-identical, and blocks in those formats must keep decoding.
#[test]
fn old_transform_and_block_formats_are_unchanged() {
    use tenfold_store::tfz;
    use tenfold_store::unreal::synth::{textures_package, TextureSpec};
    let hex = |b: &[u8]| blake3::hash(b).to_hex().to_string();
    let spec = |kind, width, height, eof_mips| TextureSpec {
        kind,
        width,
        height,
        eof_mips,
    };
    let orig = textures_package(
        &[
            spec(Bcn::Bc1, 256, 128, 3),
            spec(Bcn::Bc3, 128, 128, 2),
            spec(Bcn::Bc5, 64, 64, 1),
            spec(Bcn::Bc4, 512, 64, 4),
            spec(Bcn::Bc3, 200, 72, 20),
        ],
        21,
    );
    assert_eq!(
        hex(&orig),
        "3bc977ab81f657abcd2d6ff89b432587b33f6e399d784fac5278128e7b081c9f"
    );
    let mut pkg = orig.clone();
    assert_eq!(
        transform::apply_choice(&mut pkg, Choice::Planes),
        transform::ID
    );
    assert_eq!(
        hex(&pkg),
        "b38d289fe5a3865f9036e49b27800824ec198b2f903a0e0aa5c871270ca1bc81"
    );
    for (level, want) in [
        (
            6,
            "a12918843f55a126ff5ada22676bba9f41d565a58a07b7a3132019de73241274",
        ),
        (
            10,
            "e042cb2c4221cb4fd9942e9f32c0fe5cc57453aff217f77622b078434de6e086",
        ),
    ] {
        let mut all = Vec::new();
        let mut back = Vec::new();
        for c in pkg.chunks(64 * 1024) {
            let z = tfz::compress(c, level);
            let mut out = vec![0u8; c.len()];
            tfz::decompress(&z, &mut out).unwrap();
            back.extend_from_slice(&out);
            all.extend_from_slice(&z);
        }
        assert_eq!(hex(&all), want, "tfz:{level}");
        transform::undo_id(&mut back, transform::ID).unwrap();
        assert_eq!(back, orig, "tfz:{level}");
    }
    // Text: a version-4 block at tfz:6 and a version-6 (context-mixing) block at tfz:10.
    let text = words(200_000);
    assert_eq!(
        hex(&text),
        "2ff70a70007fb4095527a11abb18ac9f2355be19a98aa44fe0a4684ef0f84497"
    );
    for (level, version, want) in [
        (
            6,
            tfz::VERSION,
            "728aee7f59434cc4c02ecabe22d557bfb2e391e106d38a9b6c342e2f5ac32027",
        ),
        (
            10,
            tfz::VERSION_CM,
            "d962341f70aced16f7541aa3e3d5d5451f8613a7ccabe3767aeb8129f0818151",
        ),
    ] {
        let z = tfz::compress(&text, level);
        assert_eq!(
            (z[0], z[1]),
            (0, version),
            "tfz:{level}: no filter, then the version"
        );
        assert_eq!(hex(&z), want, "tfz:{level}");
        let mut out = vec![0u8; text.len()];
        tfz::decompress(&z, &mut out).unwrap();
        assert_eq!(out, text);
    }
}

#[test]
fn model_transform_round_trips_through_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("Content")).unwrap();
    for (i, kind) in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5]
        .into_iter()
        .enumerate()
    {
        let pkg = texture_package(kind, 256, 128, 5, i as u64);
        fs::write(src.join(format!("Content/T{i}.uasset")), pkg).unwrap();
    }
    let pkg = texture_package(Bcn::Bc1, 256, 128, 5, 9);
    fs::write(src.join("Content/bad.uasset"), &pkg[..pkg.len() / 3]).unwrap();
    for (level, name) in [(6u8, "m6"), (10, "m10")] {
        let opts = WriteOptions {
            codec: Codec::Tfz(level),
            ..WriteOptions::default()
        };
        let (files, _) = scan(&src, Order::Path).unwrap();
        let dir = tmp.path().join(name);
        let mut w = Writer::create(&dir, opts)
            .unwrap()
            .with_unreal(Choice::Model);
        w.add_files(&src, &files).unwrap();
        w.finish().unwrap();
        let store = Store::open(&dir).unwrap();
        let mut buf = Vec::new();
        let mut model = 0;
        for (i, f) in store.index().files.iter().enumerate() {
            model += usize::from(f.transform == transform::ID_MODEL);
            assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
            assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
            store.read_file_with(i, &mut buf, ReadMode::Direct).unwrap();
            assert_eq!(buf, fs::read(src.join(&f.path)).unwrap(), "{}", f.path);
        }
        assert_eq!(model, 4, "{name}: the four textures use the model");
    }
}
