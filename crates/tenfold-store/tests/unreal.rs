use std::fs;

use tenfold_store::unreal::synth::texture_package;
use tenfold_store::unreal::texture::Bcn;
use tenfold_store::{scan, Codec, Order, ReadMode, Store, WriteOptions, Writer};

fn ingest(src: &std::path::Path, dir: &std::path::Path, unreal: bool) -> u64 {
    let opts = WriteOptions {
        codec: Codec::Tfz(5),
        ..WriteOptions::default()
    };
    let (files, _) = scan(src, Order::Path).unwrap();
    let mut w = Writer::create(dir, opts)
        .unwrap()
        .with_unreal_transform(unreal);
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

    let plain = ingest(&src, &tmp.path().join("a"), false);
    let planar = ingest(&src, &tmp.path().join("b"), true);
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

/// Write a handful of synthetic texture packages for manual checks, e.g. lazy decode
/// through the mount (`docs/mount.md`):
/// `TENFOLD_SYNTH_DIR=<empty folder> cargo test --release -p tenfold-store --test unreal
/// write_synthetic_packages -- --ignored --nocapture`. Prints each file's untouched prefix.
#[test]
#[ignore = "needs TENFOLD_SYNTH_DIR"]
fn write_synthetic_packages() {
    let Ok(dir) = std::env::var("TENFOLD_SYNTH_DIR") else {
        eprintln!("set TENFOLD_SYNTH_DIR to an empty folder");
        return;
    };
    let dir = std::path::Path::new(&dir).join("Content");
    fs::create_dir_all(&dir).unwrap();
    let kinds = [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5];
    for i in 0..8u64 {
        let kind = kinds[i as usize % kinds.len()];
        let side = 512 << (i % 3);
        let pkg = texture_package(kind, side, side, 4, i);
        let name = format!("T_Synth{i}.uasset");
        let head = &pkg[..pkg.len().min(64 << 10)];
        let prefix = tenfold_store::unreal::transform::untouched_prefix(head, pkg.len());
        println!("{name}\t{}\tuntouched_prefix={prefix}", pkg.len());
        fs::write(dir.join(name), pkg).unwrap();
    }
}
