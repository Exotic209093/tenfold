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
    ingest(&src, &first, true);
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
    for (name, unreal, expect) in [("kept", true, 2), ("dropped", false, 0)] {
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
