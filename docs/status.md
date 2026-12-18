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
- Texture packages decode per region: a read of a package stored with `--unreal`
  decodes only the BCn mips it overlaps, not the whole file. The mount hot list and
  the ingest hot pass use the same rule (`mount.md`).
- Range traces: one `path<TAB>offset<TAB>length` line per run of bytes read
  (`trace.md`). The mount's `--trace <file>` writes them in 64 KiB pages, each page
  once; `tenfold trace <procmon.csv> --ranges` converts a Process Monitor export.
- Hot-set layout: `tenfold ingest --order-file <trace>` and `tenfold repack
  --order-file <trace>` store only the traced byte ranges at the front of the store,
  in first-read order, then everything else. The index format is unchanged.
  `--hot-codec` and `--hot-block-kib` give the hot set its own codec and block size.
- Mount `--prewarm <trace>`: decodes the traced blocks in trace order into the block
  cache before the game asks, pages in the compressed bytes of the rest, and reads
  ahead along the load order. Counters are printed at unmount (`mount.md`).
- Mount `--kernel-cache` (on by default): Windows caches store files, so repeat reads
  never reach the mount process. Files in `--writable` folders are opened uncached, so
  saves stay correct. `--prewarm-os <MiB>` reads the traced ranges through the mount
  at mount time, so they are in the Windows cache before the game starts.
- `tenfold replay <trace> --root <dir>` reads a trace from a native folder or a
  mounted store through the same code, and `tenfold drop-cache` empties the Windows
  file cache for a cold run (`measuring.md`).

### Checked on real hardware, synthetic data only (2026-12-18)

On a second machine with WinFsp 2.2 and a 3.2 GB synthetic set: the mount, range
trace, prewarm, kernel cache, `--prewarm-os`, writable folders with the cache on,
region decode, the hot tier, `replay` and `drop-cache` all ran and returned correct
bytes. With the kernel cache on, a warm replay through the mount matched the native
warm replay, and with `--prewarm-os` a cold replay through the mount was faster than
the native cold replay. On that small set the hot tier made no measurable difference.
None of this has run on a real game or on real Unreal packages.

## Why launch is still slow

Three costs, in the order they were found:

1. Each small, scattered read decoded a whole compressed block read cold from disk.
   The hot-set layout, prewarm and per-region texture decode address this.
2. Every read was a round trip into the mount process. The kernel cache removes it for
   repeat reads, and `--prewarm-os` for first reads of traced data.
3. The first open of each file through the mount costs milliseconds, against tens of
   microseconds natively, because the on-access virus scanner reads the head and tail
   of the file, and pays again after every remount. `mount.md` lists the options and
   what each gives up in protection. A trace recorded through the mount contains these
   scanner reads, so prewarm covers them.

## Next steps, in order

1. **Fix the baseline.** Time the native launch to the main menu cold (`measuring.md`):
   the 9.9 s and 13.1 s figures above were taken with a warm file cache.
2. **Record two range traces** through the mount (`--trace` turns the kernel cache off
   so the trace is exact): launch to main menu, and a real play session (load a save,
   move through the map). Keep them as separate files.
3. **Re-ingest with the launch trace** and measure: hot-set size, launch to menu with
   `--prewarm` and with `--prewarm --prewarm-os`, and `tenfold replay` cold and warm
   on both sides. Decide the hot tier from this run, not from the synthetic one.
4. **Two-tier store.** Keep the traced set on a fast level and recompress the rest
   with the context-mixing levels (tfz:10-12), which are too slow for the load path but
   stronger (hypothesis H4 in `research-plan.md`). The play-session trace decides what
   is cold: map data read during play must not land in the slow tier. On the three
   samples in `architecture.md` tfz:10 stores 10-19% less than tfz:9, which by itself
   would not reach 10x, so the gain on the full install has to be measured and a
   further source of savings found.
5. **Gaps found on the way.** `repack` cannot apply the `--unreal` transform, so
   repacking a transformed store loses it. A store does not record its hot layout, so
   `repack` needs the trace again. Prewarmed blocks are not pinned in the cache.
   Background decode threads run at normal priority. With the kernel cache on, traced
   data is held twice (block cache and Windows cache). Untested: saves written with
   `ReplaceFileW`, heavy concurrent writes to a writable folder, `--prewarm-os` on a
   hot set larger than memory.

## Limits

Most of this install is already-compressed texture and audio data. Lossless 10x on
it is a stretch goal; 100x is not reachable losslessly except on duplicated data.
