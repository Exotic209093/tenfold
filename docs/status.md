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
- Mount `--trace <file>` writes each file's path on its first read, giving a load
  order for `tenfold ingest --order-file` (see `trace.md`).
- Texture packages decode lazily: reads that fall inside a package's untouched
  prefix (before `bulk_data_start`) go straight to the store; the whole file is
  decoded only when a read reaches the transformed texture data.

### Not committed yet

- The mount `--trace` flag, lazy texture decoding and
  `unreal::transform::untouched_prefix` / `package::parse_summary_head`.
  The full `cargo test --release` run is still owed before commit, along with doc
  updates for the mount changes.

## Why launch is still slow

Each small, scattered read decodes a whole compressed block that is read cold from
disk. With 4 MiB blocks a 64 KiB header read paid for a 4 MiB decode. The load-order
store with 1 MiB blocks cut cold header reads by about 2.5x, but they are still about
5x slower than native.

## Next steps, in order

1. **Time the load-order store.** Launch the game through the mount to the main menu
   and compare with 2:01 (old store) and 9.9 s (native).
2. **Read ahead along the load order.** Files the game needs at start-up are now
   contiguous at the front of the store. When the first of them is opened, the mount
   can decode the following blocks in the background so they are cached before the
   game asks for them. This is the largest remaining lever for launch time.
3. **Two-tier store.** The traced start-up set is about 20.7 GB, under 5% of the
   install. Keep that set on a fast level and recompress the rest with the
   context-mixing levels (tfz:10-12), which are too slow for the load path but
   stronger. This is the most likely route from 6.8x towards 10x (hypothesis H4 in
   `research-plan.md`); the gain on the full install still has to be measured.
4. **Housekeeping.** Run the full test suite, commit the mount work, and update
   `trace.md`, `CLAUDE.md` and the test-kit notes.

## Limits

Most of this install is already-compressed texture and audio data. Lossless 10x on
it is a stretch goal; 100x is not reachable losslessly except on duplicated data.
