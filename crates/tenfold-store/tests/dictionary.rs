//! Shared dictionaries at store level: write, read, compatibility with stores written
//! before dictionaries existed, and refusal of damaged dictionary files.

use std::fs;
use std::path::Path;

use tenfold_store::codec::BlockCodec;
use tenfold_store::dict::{train_set, Dict, DictSet, TrainConfig, TrainParams};
use tenfold_store::index::{Index, MAGIC, MAGIC_V4};
use tenfold_store::repack::repack;
use tenfold_store::{
    clear_thread_caches, scan, Codec, Order, ReadMode, SourceFile, Store, WriteOptions, Writer,
};

fn xorshift(x: &mut u64) -> u64 {
    *x ^= *x << 13;
    *x ^= *x >> 7;
    *x ^= *x << 17;
    *x
}

/// Random picks from a fixed word list: a dictionary of the list shortens every block.
fn vocab_text(len: usize, seed: u64) -> Vec<u8> {
    let words: Vec<String> = (0..300)
        .map(|i| format!("w{i:03}x{}", i * 7 % 13))
        .collect();
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v = Vec::new();
    while v.len() < len {
        v.extend_from_slice(words[xorshift(&mut x) as usize % words.len()].as_bytes());
        v.push(b' ');
    }
    v.truncate(len);
    v
}

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len).map(|_| xorshift(&mut x) as u8).collect()
}

/// Many small `.txt` files from one vocabulary, a few noise `.bin` files.
fn make_tree(root: &Path) -> Vec<SourceFile> {
    fs::create_dir_all(root.join("docs")).unwrap();
    for i in 0..24u64 {
        fs::write(
            root.join(format!("docs/f{i}.txt")),
            vocab_text(4_000, i + 1),
        )
        .unwrap();
    }
    for i in 0..3u64 {
        fs::write(root.join(format!("n{i}.bin")), noise(20_000, i + 9)).unwrap();
    }
    scan(root, Order::Extension).unwrap().0
}

fn options() -> WriteOptions {
    WriteOptions {
        codec: Codec::Tfz(3),
        chunk_avg: 1024,
        block_size: 4096,
        pack_size: 64 * 1024,
        batch_bytes: 128 * 1024,
    }
}

fn train(root: &Path, files: &[SourceFile]) -> DictSet {
    let cfg = TrainConfig::new(
        TrainParams {
            dict_len: 4096,
            segment: 128,
        },
        4096,
    );
    train_set(root, files, &cfg).unwrap()
}

fn write_store(root: &Path, files: &[SourceFile], dir: &Path, dicts: Option<DictSet>) -> u64 {
    let mut w = Writer::create(dir, options()).unwrap();
    if let Some(d) = dicts {
        w = w.with_dicts(d);
    }
    w.add_files(root, files).unwrap();
    w.finish().unwrap().stored_bytes
}

fn check_all_reads(store: &Store, root: &Path) {
    let mut buf = Vec::new();
    for (i, f) in store.index().files.iter().enumerate() {
        let want = fs::read(root.join(&f.path)).unwrap();
        assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
        assert_eq!(buf, want, "{}", f.path);
        clear_thread_caches();
        store.read_file_with(i, &mut buf, ReadMode::Direct).unwrap();
        assert_eq!(buf, want, "direct {}", f.path);
    }
    let mut block = Vec::new();
    for (id, b) in store.index().blocks.iter().enumerate() {
        store.decode_block(id as u32, &mut block).unwrap();
        assert_eq!(block.len(), b.ulen as usize);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            fs::copy(e.path(), dest).unwrap();
        }
    }
}

#[test]
fn trained_dictionaries_round_trip_and_shrink_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let files = make_tree(&root);

    let set = train(&root, &files);
    assert!(set.iter().any(|(e, d)| e == "txt" && !d.is_empty()));
    assert!(
        set.iter().all(|(e, _)| e != "bin"),
        "noise files share nothing: no dictionary"
    );

    let plain_dir = tmp.path().join("plain");
    let dict_dir = tmp.path().join("dict");
    let plain = write_store(&root, &files, &plain_dir, None);
    let with = write_store(&root, &files, &dict_dir, Some(set));
    assert!(
        with * 100 < plain * 95,
        "dictionary store {with} vs plain {plain}"
    );

    // The dictionary is part of the store: its bytes count toward the size.
    let store = Store::open(&dict_dir).unwrap();
    let idx = store.index();
    assert_eq!(idx.dicts.len(), 1);
    assert_eq!(idx.dicts[0].ext, "txt");
    assert!(idx.blocks.iter().any(|b| b.dict == 1));
    assert!(idx
        .blocks
        .iter()
        .all(|b| b.dict == 0 || b.codec == BlockCodec::Tfz));
    let on_disk = fs::metadata(dict_dir.join("dicts/00000.dict"))
        .unwrap()
        .len();
    assert_eq!(on_disk, u64::from(idx.dicts[0].len));
    assert!(store.stored_bytes() >= on_disk);
    assert_eq!(
        &fs::read(dict_dir.join("index.bin")).unwrap()[..8],
        MAGIC_V4
    );
    check_all_reads(&store, &root);

    // Restore writes the original bytes.
    let out = tmp.path().join("out");
    store.restore_all(&out).unwrap();
    for f in &files {
        assert_eq!(
            fs::read(out.join(&f.rel)).unwrap(),
            fs::read(root.join(&f.rel)).unwrap()
        );
    }

    // A dictionary store can be repacked to a plain one (and the other way round)
    // without the original files; BLAKE3 checks every file.
    let repacked = tmp.path().join("repacked");
    repack(&store, &repacked, options()).unwrap();
    let r = Store::open(&repacked).unwrap();
    assert!(r.index().dicts.is_empty());
    check_all_reads(&r, &root);
}

#[test]
fn store_without_dictionaries_is_the_old_format() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let files = make_tree(&root);
    let dir = tmp.path().join("old");
    write_store(&root, &files, &dir, None);
    // The plain index format (no dictionary table) and no `dicts/` folder: what builds
    // without dictionary support write, so those builds (and this one) read it.
    assert_eq!(&fs::read(dir.join("index.bin")).unwrap()[..8], MAGIC);
    assert!(!dir.join("dicts").exists());
    let store = Store::open(&dir).unwrap();
    assert!(store.index().dicts.is_empty());
    assert!(store.index().blocks.iter().all(|b| b.dict == 0));
    check_all_reads(&store, &root);

    // An empty dictionary set changes nothing either.
    let dir2 = tmp.path().join("empty-set");
    write_store(&root, &files, &dir2, Some(DictSet::new()));
    assert_eq!(
        fs::read(dir.join("index.bin")).unwrap(),
        fs::read(dir2.join("index.bin")).unwrap()
    );
}

#[test]
fn unused_dictionaries_are_not_written_and_other_codecs_ignore_them() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let files = make_tree(&root);

    // A dictionary for an extension nothing has is never written.
    let mut set = DictSet::new();
    set.push("nothing", Dict::new(vocab_text(2000, 5)).unwrap())
        .unwrap();
    let dir = tmp.path().join("unused");
    write_store(&root, &files, &dir, Some(set));
    assert!(!dir.join("dicts").exists());
    assert_eq!(&fs::read(dir.join("index.bin")).unwrap()[..8], MAGIC);

    // zstd has no dictionary support here: the set is ignored.
    let mut set = DictSet::new();
    set.push("txt", Dict::new(vocab_text(2000, 5)).unwrap())
        .unwrap();
    let dir = tmp.path().join("zstd");
    let mut w = Writer::create(
        &dir,
        WriteOptions {
            codec: Codec::Zstd(3),
            ..options()
        },
    )
    .unwrap()
    .with_dicts(set);
    w.add_files(&root, &files).unwrap();
    w.finish().unwrap();
    assert!(!dir.join("dicts").exists());
    check_all_reads(&Store::open(&dir).unwrap(), &root);
}

/// A finished dictionary store to damage.
fn dict_store(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = tmp.join("src");
    let files = make_tree(&root);
    let set = train(&root, &files);
    let dir = tmp.join("good");
    write_store(&root, &files, &dir, Some(set));
    assert!(dir.join("dicts/00000.dict").exists());
    (root, dir)
}

fn damaged(good: &Path, name: &str, edit: impl FnOnce(&Path)) -> std::path::PathBuf {
    let dir = good.parent().unwrap().join(name);
    copy_dir(good, &dir);
    edit(&dir);
    dir
}

fn edit_index(dir: &Path, edit: impl FnOnce(&mut Index)) {
    let path = dir.join("index.bin");
    let mut index = Index::decode(&fs::read(&path).unwrap()).unwrap();
    edit(&mut index);
    let mut buf = Vec::new();
    index.encode(&mut buf).unwrap();
    fs::write(path, buf).unwrap();
}

#[test]
fn damaged_dictionary_files_are_refused_at_open() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, good) = dict_store(tmp.path());
    let dict_path = |d: &Path| d.join("dicts/00000.dict");

    let missing = damaged(&good, "missing", |d| fs::remove_file(dict_path(d)).unwrap());
    assert!(Store::open(&missing).is_err());

    let truncated = damaged(&good, "truncated", |d| {
        let b = fs::read(dict_path(d)).unwrap();
        fs::write(dict_path(d), &b[..b.len() / 2]).unwrap();
    });
    assert!(Store::open(&truncated).is_err());

    let flipped = damaged(&good, "flipped", |d| {
        let mut b = fs::read(dict_path(d)).unwrap();
        let mid = b.len() / 2;
        b[mid] ^= 0x55;
        fs::write(dict_path(d), b).unwrap();
    });
    let err = Store::open(&flipped)
        .err()
        .expect("hash mismatch")
        .to_string();
    assert!(err.contains("hash"), "{err}");

    let grown = damaged(&good, "grown", |d| {
        let mut b = fs::read(dict_path(d)).unwrap();
        b.extend_from_slice(&[0; 16]);
        fs::write(dict_path(d), b).unwrap();
    });
    assert!(Store::open(&grown).is_err());

    // A directory where the file should be.
    let dir_instead = damaged(&good, "dir-instead", |d| {
        fs::remove_file(dict_path(d)).unwrap();
        fs::create_dir(dict_path(d)).unwrap();
    });
    assert!(Store::open(&dir_instead).is_err());

    // The undamaged copy still opens.
    Store::open(&good).unwrap();
}

#[test]
fn index_that_misuses_dictionaries_is_refused_at_open() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, good) = dict_store(tmp.path());

    // A block names a dictionary that is not listed (encode refuses; patch by hand).
    let mut bytes = fs::read(good.join("index.bin")).unwrap();
    let idx = Index::decode(&bytes).unwrap();
    let first = idx.blocks.iter().position(|b| b.dict == 1).unwrap();
    let at = 8 + 4 + 8 + first * 23 + 21;
    bytes[at] = 9;
    let dir = damaged(&good, "bad-id", |d| {
        fs::write(d.join("index.bin"), &bytes).unwrap()
    });
    assert!(Store::open(&dir).is_err());

    // A dictionary on a block that is not tfz.
    let dir = damaged(&good, "wrong-codec", |d| {
        edit_index(d, |i| {
            let b = i.blocks.iter_mut().find(|b| b.dict == 1).unwrap();
            b.codec = BlockCodec::Lz4;
        });
    });
    assert!(Store::open(&dir).is_err());

    // Claimed lengths that do not match the file, or are absurd.
    let real = idx.dicts[0].len;
    for len in [1, real - 1, real + 1, 1 << 21, u32::MAX] {
        let dir = damaged(&good, &format!("len-{len}"), |d| {
            edit_index(d, |i| i.dicts[0].len = len);
        });
        assert!(Store::open(&dir).is_err(), "len {len}");
    }
}

#[test]
fn wrong_dictionary_content_the_index_vouches_for_never_panics() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, good) = dict_store(tmp.path());
    let mut x = 77u64;
    let mut wrong = 0;
    for round in 0..8 {
        let dir = damaged(&good, &format!("wrong-{round}"), |d| {
            // Replace the dictionary and fix up the index so `open` accepts it.
            let mut b = fs::read(d.join("dicts/00000.dict")).unwrap();
            for _ in 0..1 + round {
                let at = xorshift(&mut x) as usize % b.len();
                b[at] ^= (xorshift(&mut x) >> 8) as u8 | 1;
            }
            fs::write(d.join("dicts/00000.dict"), &b).unwrap();
            edit_index(d, |i| {
                i.dicts[0].hash = *blake3::hash(&b).as_bytes();
            });
        });
        let store = Store::open(&dir).unwrap();
        let mut buf = Vec::new();
        for i in 0..store.index().files.len() {
            // Reads may fail or return wrong bytes; the file hash tells them apart.
            match store.verify_file(i, &mut buf) {
                Ok(true) => {}
                Ok(false) | Err(_) => wrong += 1,
            }
        }
    }
    // The damaged dictionaries really were used by the reads above.
    assert!(wrong > 0, "no file noticed a changed dictionary");
}

#[test]
fn dictionary_decode_survives_a_dictionary_swap_on_one_thread() {
    // Two stores with different dictionaries read alternately by one thread: the
    // history window is re-primed on every change.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("src");
    let files = make_tree(&root);
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    write_store(&root, &files, &a, Some(train(&root, &files)));
    let mut other = DictSet::new();
    other
        .push("txt", Dict::new(vocab_text(3000, 99)).unwrap())
        .unwrap();
    write_store(&root, &files, &b, Some(other));
    let (sa, sb) = (Store::open(&a).unwrap(), Store::open(&b).unwrap());
    let mut buf = Vec::new();
    for _ in 0..3 {
        for store in [&sa, &sb] {
            for (i, f) in store.index().files.iter().enumerate() {
                assert!(store.verify_file(i, &mut buf).unwrap(), "{}", f.path);
            }
        }
    }
}

/// `update` and `gc` do not handle dictionaries yet: they must refuse such a store and
/// leave it readable, instead of writing an index that drops the dictionary table.
#[test]
fn update_and_gc_refuse_dictionary_stores() {
    let tmp = tempfile::tempdir().unwrap();
    let (root, dir) = dict_store(tmp.path());
    let before = fs::read(dir.join("index.bin")).unwrap();
    let err = tenfold_store::update::update(&dir, &root, Default::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("dictionaries"), "{err}");
    let err = tenfold_store::gc::gc(&dir, Default::default())
        .unwrap_err()
        .to_string();
    assert!(err.contains("dictionaries"), "{err}");
    assert_eq!(fs::read(dir.join("index.bin")).unwrap(), before);
    check_all_reads(&Store::open(&dir).unwrap(), &root);
}

/// Context-mixing levels (10-12) never put a dictionary into a context-mixed block: a
/// dictionary block falls back to the Huffman levels, and either result decodes.
#[test]
fn dictionary_with_context_mixing_levels_round_trips() {
    use tenfold_store::tfz;
    let dict = Dict::new(vocab_text(64 * 1024, 7)).unwrap();
    let data = vocab_text(40_000, 8);
    for level in tfz::CM_LEVEL..=tfz::MAX_LEVEL {
        let (enc, _used) = tfz::compress_with_dict(&data, level, &dict);
        let mut out = vec![0u8; data.len()];
        tfz::decompress_dict(&enc, &mut out, Some(&dict)).unwrap();
        assert_eq!(out, data, "level {level}");
    }
}
