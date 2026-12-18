//! The platform-independent parts of `tenfold-mount`: the shared decoded-block cache
//! with background prewarm and read-ahead (`blocks`), hot-list resolution from a
//! range trace (`hot`), and the `--trace` page log (`trace`). The WinFsp file system
//! that uses them lives in the binary (`fs.rs`, Windows only). See `docs/mount.md`.

pub mod blocks;
pub mod hot;
pub mod oscache;
pub mod trace;

#[cfg(test)]
pub(crate) mod testutil {
    use std::fs;
    use std::path::Path;

    use tenfold_store::unreal::transform::Choice;
    use tenfold_store::{scan, Codec, Order, Store, WriteOptions, Writer};

    pub fn noise(len: usize, mut seed: u64) -> Vec<u8> {
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect()
    }

    /// Ingest `src` into `dst` with small chunks and blocks so a few hundred KiB span
    /// many blocks.
    pub fn store_of(src: &Path, dst: &Path, unreal: bool) -> Store {
        store_with(src, dst, if unreal { Choice::Planes } else { Choice::Off })
    }

    /// [`store_of`] with the Unreal transform `unreal`.
    pub fn store_with(src: &Path, dst: &Path, unreal: Choice) -> Store {
        let opts = WriteOptions {
            codec: Codec::Zstd(1),
            chunk_avg: 4096,
            block_size: 32 * 1024,
            pack_size: 1 << 20,
            batch_bytes: 1 << 20,
        };
        let (files, _) = scan(src, Order::Path).unwrap();
        let mut w = Writer::create(dst, opts).unwrap().with_unreal(unreal);
        w.add_files(src, &files).unwrap();
        w.finish().unwrap();
        Store::open(dst).unwrap()
    }

    /// A small tree: `Data/A.bin` (600 KB noise), `Data/b.txt` (text), `empty.txt`.
    pub fn small_store(tmp: &Path) -> Store {
        let src = tmp.join("src");
        fs::create_dir_all(src.join("Data")).unwrap();
        fs::write(src.join("Data/A.bin"), noise(600_000, 7)).unwrap();
        fs::write(
            src.join("Data/b.txt"),
            b"tenfold mount prewarm test line\n".repeat(4000),
        )
        .unwrap();
        fs::write(src.join("empty.txt"), b"").unwrap();
        store_of(&src, &tmp.join("store"), false)
    }

    pub fn file(store: &Store, path: &str) -> usize {
        store.find(path).unwrap()
    }

    /// Distinct blocks of a file's chunks covering `[start, end)`, in order.
    pub fn blocks_of(store: &Store, file: usize, start: u64, end: u64) -> Vec<u32> {
        let idx = store.index();
        let mut out = Vec::new();
        let mut pos = 0u64;
        for &cid in &idx.files[file].chunks {
            let c = &idx.chunks[cid as usize];
            let next = pos + u64::from(c.len);
            if next > start && pos < end && !out.contains(&c.block) {
                out.push(c.block);
            }
            pos = next;
        }
        out
    }
}
