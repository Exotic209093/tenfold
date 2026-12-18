# Status and next steps

Last updated: 2026-12-18.

The test case is a full ARK: Survival Evolved install (128,255 files, 427.91 GB),
stored with `tenfold ingest` and played through the WinFsp mount. The goal is 10x
space saving with reads close to native speed.

## Where we are

| Measure | Now | Target |
| --- | --- | --- |
| Ratio, whole install | 6.81x (load-order store, 1 MiB blocks); 6.99x with 4 MiB blocks | 10x |
| Launch to main menu through the mount | 2:01 on the 4 MiB store; load-order store not timed yet | native, 9.9 s |
| Random cold header reads (300 `.uasset` files, first 64 KiB each) | 10.9 ms per file (was 27-30 ms with 4 MiB blocks) | native, 2.1 ms |
| Replay of the game's load order (3,441 files, 20.7 GB, whole files) | 44.8 s, 473 MB/s | native, 13.1 s, 1.6 GB/s |

Notes on the numbers:

- The native replay figure is probably flattered by the OS file cache, because the
  game had been run natively earlier the same day.
- The replay reads every traced file in full. The game reads only part of most
  files, which is why it reaches the menu in about 10 s natively, so the replay is a
  worst case, not a launch-time prediction.
- Smaller blocks cost ratio: 1 MiB blocks stored 1.6 GB more than 4 MiB blocks
  (62.84 GB against 61.19 GB).

### Done

- tfz codec with Huffman sections (levels 1-9) and context mixing (levels 10-12).
  CM format v6 decodes 17-42% faster than v5 on the test samples, with ratio within
  about 1% (see `architecture.md`).
- FastCDC + BLAKE3 dedup store with pack files and a block index.
- `--unreal`: lossless byte-plane layout for BCn texture mips in `.uasset`/`.umap`
  files.
- WinFsp mount with a shared block cache, read-ahead workers and writable
  passthrough folders (for game saves).
- Texture packages decode lazily: reads that fall inside a package's untouched
  prefix (before `bulk_data_start`) go straight to the store; the whole file is
  decoded only when a read reaches the transformed texture data.
- Range traces: one `path<TAB>offset<TAB>length` line per run of bytes read
  (`trace.md`). The mount's `--trace <file>` writes them in 64 KiB pages, each page
  once; `tenfold trace <procmon.csv> --ranges` converts a Process Monitor export.
- Hot-set layout: `tenfold ingest --order-file <trace>` and `tenfold repack
  --order-file <trace>` store only the traced byte ranges at the front of the store,
  in first-read order, then everything else. The index format is unchanged.
- Mount `--prewarm <trace>`: decodes the traced blocks in trace order into the block
  cache before the game asks, pages in the compressed bytes of the rest, and reads
  ahead along the load order. Counters are printed at unmount (`mount.md`).
- `tenfold replay <trace> --root <dir>` reads a trace from a native folder or a
  mounted store through the same code, and `tenfold drop-cache` empties the Windows
  file cache for a cold run (`measuring.md`).

### Built but not yet run on real hardware

All of the following pass their unit tests only (2026-12-18):

- The WinFsp code in `crates/tenfold-mount/src/fs.rs` (trace hook, prewarm start-up,
  counters). Run the smoke test in `mount.md` first.
- `tenfold drop-cache`: its system calls have never been executed.
- `tenfold replay` against a mounted store.
- The hot-set layout on the ARK install: its size and its effect on launch time are
  unmeasured.

## Why launch is still slow

Each small, scattered read decodes a whole compressed block that is read cold from
disk. With 4 MiB blocks a 64 KiB header read paid for a 4 MiB decode. The load-order
store with 1 MiB blocks cut cold header reads by about 2.5x, but they are still about
5x slower than native.

## Next steps, in order

1. **Smoke-test the mount** on a tiny synthetic store (`mount.md`), and run
   `tenfold drop-cache` once from an elevated terminal.
2. **Fix the baseline.** Time the native launch to the main menu cold (`measuring.md`):
   the 9.9 s and 13.1 s figures above were taken with a warm file cache.
3. **Record two range traces** through the mount: launch to main menu, and a real play
   session (load a save, move through the map). Keep them as separate files.
4. **Re-ingest with the launch trace** and measure: hot-set size, launch to menu with
   and without `--prewarm`, and `tenfold replay` cold and warm on both sides.
5. **Two-tier store.** Keep the traced set on a fast level and recompress the rest
   with the context-mixing levels (tfz:10-12), which are too slow for the load path but
   stronger (hypothesis H4 in `research-plan.md`). The play-session trace decides what
   is cold: map data read during play must not land in the slow tier. On the three
   samples in `architecture.md` tfz:10 stores 10-19% less than tfz:9, which by itself
   would not reach 10x, so the gain on the full install has to be measured and a
   further source of savings found.
6. **Gaps found on the way.** `repack` cannot apply the `--unreal` transform, so
   repacking a transformed store loses it. A store does not record its hot layout, so
   `repack` needs the trace again. Prewarmed blocks are not pinned in the cache.
   Background decode threads run at normal priority.

## Limits

Most of this install is already-compressed texture and audio data. Lossless 10x on
it is a stretch goal; 100x is not reachable losslessly except on duplicated data.
