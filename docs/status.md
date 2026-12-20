# Status and next steps

Last updated: 2026-12-20.

The test case is a full ARK: Survival Evolved install (128,255 files, 427.91 GB),
stored with `tenfold ingest` and played through the WinFsp mount. The goal is 10x
space saving with reads close to native speed.

## Where we are

| Measure | Now | Target |
| --- | --- | --- |
| Ratio, whole install, store that is played from | 6.99x (61.19 GB, 4 MiB blocks, plane transform) | 10x |
| Ratio, whole install, share-only settings | 8.79x (48.64 GB; `tfz:10`, texture model, slim index, saves folder left out), every file verified | 10x |
| Ratio, whole install, share settings that can still be updated | 8.08x (52.91 GB; `tfz:10`, plane transform, full index, saves folder left out), every file verified | 10x |
| Launch to in-world through the mount, after prewarm | 25.3 s, plus 11.6 s from starting the mount to its `settled:` line; one run, store on a SATA SSD | native from NVMe, file cache emptied: 18.8 s |
| Replay of the launch's reads (8.53 GB in 3,351 files, one thread), file cache emptied | 3.6 s through the mount after prewarm (2.5-3.0 s to settle); 27.0 s with no prewarm | native: 3.9 s; 12.3 s in a first run that spent 8.8 s opening files |

Launching the game through the mount is still slower than a native cold launch, but the
reads the launch makes are no longer the reason: after prewarm the mount delivers them
as fast as the native disk. Details below.

## Size: what was measured

Where the 61.19 GB store sits (`tenfold stats --by-ext`):

| Type | After dedup | Stored | Share | Codec ratio |
| --- | --- | --- | --- | --- |
| `.uasset` | 113.34 GB | 46.39 GB | 75.8% | 2.44x |
| `.umap` | 126.37 GB | 12.06 GB | 19.7% | 10.48x |
| `.mp4`, `.wmv` | 2.02 GB | 2.02 GB | 3.3% | 1.00x |
| everything else | 5.5 GB | 0.7 GB | 1.2% | varies |

Chunk dedup removes 180.62 GB (42.2%) before the codec runs. About 85% of the
compressed `.uasset` bytes are BCn texture mips, so textures decide the ratio.

Levers, each measured on real data:

| Lever | Result | State |
| --- | --- | --- |
| Context-mixing levels (`tfz:10`) on the whole store | 61.19 GB to 52.91 GB (13.5%, with 0.29 GB of saves left out); samples had shown 10-19% | built; share-only |
| BCn texture model (transform 2) | pack files 52.36 GB to 48.62 GB (3.74 GB) on the whole store, below the 4.8-6.0 GB projected from samples (BCn mips 15.4% smaller than planes at `tfz:10`); undo at about 3.4 MB/s per core | built; share-only (`unreal-format.md`) |
| Slim index | `index.bin` 550.3 MB to 19.2 MB on the whole store; open time unchanged, peak memory 1,091 MB to 331 MB | built; `update` refuses a slim store |
| Smaller chunks, similarity grouping | under 1% of the store | measured, not built (`dedup.md`) |
| Reflection captures in maps (zlib inside the file, reproducible bit-exactly) | 0.36-0.39 GB, about 0.6% | measured, not built (`unreal-format.md`) |
| Landscape textures in maps | 0.2-0.4 GB | measured, not built (`unreal-format.md`) |

Against other tools on one 5.24 GB sample of the install
(`results/dwarfs-ark-sample.md`): tenfold was smaller and restored faster than DwarFS
0.15.10 in both the everyday and the share-only tier (13.5% and 9.2% smaller);
DwarFS packed faster at its strongest setting and found more cross-file redundancy.
Mounted read speed was not compared.

The two full repacks of the 61.19 GB store, both with 4 MiB blocks and the saves
folder left out (307 files, 0.29 GB), both verified file by file against BLAKE3:

| Settings | Stored | Ratio | Time |
| --- | --- | --- | --- |
| `tfz:10`, plane transform, full index | 52.91 GB | 8.08x | 18.0 h on a laptop, 12 threads at low priority |
| `tfz:10`, texture model, slim index | 48.64 GB | 8.79x | 5.6 h on a desktop, all threads |

The two runs used builds of tenfold a day apart, so the 3.74 GB between their pack
files is the texture model plus any codec change between those builds. In the
smaller store `.uasset` holds 36.25 GB (74.6%, was 46.39 GB) and `.umap` 9.75 GB
(20.1%, was 12.06 GB); video is unchanged at 2.02 GB.

What this means: 10x on this install is not reachable losslessly with any lever
found so far. A share-only copy reaches 8.79x; a copy that is played from stays
near 7x, because the two strongest levers are too slow to undo on a load path. The
smaller share copy cannot be updated after a patch (slim index); the 8.08x copy can.

## Speed on the real game

Measured on 2026-12-20 on the desktop (31 GB RAM): the game on an NVMe SSD, every store
on a SATA SSD, which counts against the mount. Before each run the Windows file cache
was emptied (`tenfold drop-cache`). Method: `measuring.md`.

### Launch, timed by hand

Stopwatch from clicking the game's executable (started directly, single player) to
being in-world on The Island. One run each.

| Run | Time |
| --- | --- |
| Native | 18.8 s |
| Mount, no prewarm, `--trace` on (which turns the kernel cache off) | 36.1 s |
| Mount, `--prewarm` from that trace, `--prewarm-os 4096`, open-ahead | 25.3 s, started after the mount had settled (11.6 s from starting it) |

The store was the 62.29 GB one with 1 MiB blocks and files in an older whole-file load
order. An earlier native run with an uncontrolled cache took 23.4 s, so allow a few
seconds of spread. The old figure of 2:01 was timed to the main menu before any of the
speed work and is superseded.

The trace from the second run has 34,337 ranges in 3,351 files, 8.53 GB. It ran until the
game was quit, so it includes some reads made after the world had loaded.

### Replay of the launch's reads

`tenfold replay` of that trace, one thread, buffered, two runs each. Without prewarm the
store was mounted and then the cache emptied; with prewarm the cache was emptied, the
store mounted, and the replay started at the `settled:` line.

| Setup | Replay | Of which opening files | Mount to settled |
| --- | --- | --- | --- |
| Native | 12.30 s, 3.90 s | 8.76 s, 0.12 s | |
| Old-order store, no prewarm | 31.12 s, 31.03 s | 18.3 s | |
| Old-order store, prewarm | 3.65 s, 3.72 s | 1.5 s | 2.5 s |
| Store laid out from this trace, no prewarm | 27.11 s, 27.01 s | 15.4 s | |
| Store laid out from this trace, prewarm | 3.62 s, 3.63 s | 1.5 s | 3.0 s |
| Same, hot tier `lz4` with 256 KiB blocks, no prewarm | 25.84 s, 25.98 s | 11.0 s | |
| Same, hot tier, prewarm | 8.60 s, 8.36 s | 4.7 s | 2.5 s |

The two new stores were built with `ingest --order-file` from the trace, with the old
store's codec (`tfz:5`, 1 MiB blocks, plane transform) and the saves folder left out.
Without the hot tier: 62.83 GB (6.81x), the 9.89 GB of traced data in the first 2.75 GB
of the store, 29 minutes to ingest. With it: 64.48 GB, the traced data in 4.40 GB. Both
verified file by file.

What this shows:

- After prewarm the mount serves the launch's reads as fast as the native NVMe disk,
  from a SATA disk, because the traced data is 3.6 times smaller in the store.
- The hand-timed launch is still 6.5 s slower through the mount. The traced reads do
  not explain that. Untraced work through the mount (directory listings, attribute
  queries, loading the executable and its libraries, the writable saves folder) is the
  next thing to measure; none of it is measured yet.
- The first native replay spent 8.8 s opening files, the second 0.1 s, most likely the
  on-access virus scanner checking each file once and then remembering it. The same
  cost would explain why open-ahead took 7.56 s before the timed launch, against 1.3 s
  in the replays.
- The layout from the trace helps only without prewarm (27.0 s against 31.1 s).
- The `lz4` hot tier is slower on this disk: the read is disk-bound and `lz4` stores the
  traced data 1.6 times larger. Keep the store's codec for the hot pass on SATA.

## Speed: checked on synthetic data

On a second machine with WinFsp 2.2, on 3.2 GB and 4.9 GB synthetic sets:

- Hot-set layout from range traces (`ingest --order-file`), mount `--prewarm`,
  load-order read-ahead, `--kernel-cache`, `--prewarm-os`, per-region texture decode
  and writable folders with the cache on all returned correct bytes.
- With the kernel cache on, a warm replay through the mount matched the native warm
  replay. With `--prewarm-os`, a cold replay through the mount was faster than the
  native cold replay, after the mount had spent time preparing.
- First opens through the mount cost about 5 ms each, against tens of microseconds
  natively, because the on-access virus scanner reads the head and tail of each file
  inside the open call, and pays again after every remount. `--open-ahead` (on by
  default with `--prewarm`) opens traced files on several threads at mount time: time
  from mount to settled fell from about 11 s to about 3 s on 3,000 traced files. A
  `settled:` line says when to start the program. `mount.md` lists the other options
  and what each gives up in protection.
- The hot tier (`--hot-codec`, `--hot-block-kib`) made no measurable difference on
  that small set.

## Sharing a copy, and the app

Command line (`sharing.md`): `ingest`/`repack --exclude`, `repack --unreal`,
`restore --resume`, `verify`, `manifest [--check]`, `fetch` (resume, retry, stall
timeout, per-file BLAKE3, `--limit-kib`), `serve` (token URL, ranges, `--limit-kib`),
`slim`. A 61.74 GB store was moved between two PCs over a LAN with `serve` and
`fetch` in about 10 minutes with no aborted transfer.

Desktop app (`app.md`, `crates/tenfold-app`): one Windows .exe.

- Screens: Home, Library, Download, Install, Prepare, Share, Check files, Settings.
- Three design review rounds by an external reviewer, each implemented and checked
  in the real window: round 1 (app icon, navigation operable without a pointer,
  local-only sharing no longer looks like success, Home layout) and round 2 (the
  exact install folder shown before installing, what the friend will receive shown
  before preparing, the time cost of the compression choice) and round 3 (a download
  told consistently through interruption, pause and reopen, on the screen, on Home
  and in the taskbar).
- Expansion, from `design/app-expansion-plan.md`, all six sessions: Settings, live
  download and upload speed limits, taskbar progress, the Library, remembered
  installs, time estimates on Prepare and Install, the owner updating a prepared
  copy after a patch, and a friend reusing an earlier download so only what changed
  is fetched. The patch screens were checked in the real window with synthetic
  games; they have had no design review.
- One real `cloudflared` quick tunnel run worked end to end with a small synthetic
  store. The app has not been used for a real game transfer.

## Not yet done on a real game

- The launch timed by hand through the store laid out from the launch trace, and more
  than one run per setup.
- A play-session trace, and where the launch spends time through the mount outside the
  traced reads.
- A full restore of a share-only copy (context mixing plus the texture model) timed
  on an ordinary PC. Restore of such a copy is slow by design; how slow at full size
  is unmeasured.
- The app's taskbar flash and its error state (taskbar progress was seen in the real
  window), folder pickers at other display scalings, a screen reader.

## Next steps, in order

1. **Time the launch through the store laid out from the trace**, with prewarm, two or
   three runs per setup including native. This needs the game to be played.
2. **Find the launch's remaining 6.5 s**: record the launch through the mount and
   natively with all file system operations (Process Monitor), not only reads, and
   compare.
3. **Time a full restore** of each share copy on an ordinary PC, then choose which
   one to send: 4.27 GB smaller, or updatable and quicker to install.
4. **A design review of the patch screens** (owner update, reuse of an earlier
   download, time estimates).
5. **Gaps.** In the app: a process killed within a moment of an update's commit can
   still miss the record; repairing a file list through Share writes no lineage, so
   a friend cannot reuse an earlier download in that case; a stopped update leaves
   unlisted pack files on disk until the next update. A store does not record its hot layout, so `repack` needs the trace
   again. Prewarmed blocks are not pinned in the cache. With the kernel cache on,
   traced data is held twice. A freshly built or updated program gets no benefit
   from open-ahead for its first minutes. A slim copy cannot be updated after a
   patch. Untested: saves written with `ReplaceFileW`, heavy concurrent writes to a
   writable folder, `--prewarm-os` on a hot set larger than memory.

## Limits

Most of this install is texture data the game already compressed. Lossless 10x on it
is a stretch goal that the measurements above do not support; 100x is not reachable
losslessly except on duplicated data. On speed, the floor for a launch is the game's
own work with a warm cache: a mount can approach it, not beat it, except against a
cold native start.
