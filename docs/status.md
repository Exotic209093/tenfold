# Status and next steps

Last updated: 2026-12-19.

The test case is a full ARK: Survival Evolved install (128,255 files, 427.91 GB),
stored with `tenfold ingest` and played through the WinFsp mount. The goal is 10x
space saving with reads close to native speed.

## Where we are

| Measure | Now | Target |
| --- | --- | --- |
| Ratio, whole install, store that is played from | 6.99x (61.19 GB, 4 MiB blocks, plane transform) | 10x |
| Ratio, whole install, share-only settings | being measured by two full repacks; projected 7.6-7.8x | 10x |
| Launch to main menu through the mount | 2:01, measured before the hot-set layout, prewarm and kernel cache existed; not re-timed | native, 9.9 s (warm cache) |
| Replay of the game's load order (3,441 files, 20.7 GB, whole files) | 44.8 s, 473 MB/s, same caveat | native, 13.1 s (warm cache) |

The two speed rows are old. Everything built for speed since then has run only on a
second machine with synthetic data (see below). The native figures were taken with a
warm file cache and are not a fair baseline.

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
| Context-mixing levels (`tfz:10`) on the whole store | 10-19% on samples; full-store figure pending | built; share-only |
| BCn texture model (transform 2) | BCn mips 15.4% smaller than planes at `tfz:10`; undo at about 3.4 MB/s per core. Projected 4.8-6.0 GB on the store | built; share-only (`unreal-format.md`) |
| Slim index | `index.bin` 550.7 MB to 22.1 MB; open time unchanged, peak memory 1,091 MB to 331 MB | built; `update` refuses a slim store |
| Smaller chunks, similarity grouping | under 1% of the store | measured, not built (`dedup.md`) |
| Reflection captures in maps (zlib inside the file, reproducible bit-exactly) | 0.36-0.39 GB, about 0.6% | measured, not built (`unreal-format.md`) |
| Landscape textures in maps | 0.2-0.4 GB | measured, not built (`unreal-format.md`) |

Against other tools on one 5.24 GB sample of the install
(`results/dwarfs-ark-sample.md`): tenfold was smaller and restored faster than DwarFS
0.15.10 in both the everyday and the share-only tier (13.5% and 9.2% smaller);
DwarFS packed faster at its strongest setting and found more cross-file redundancy.
Mounted read speed was not compared.

What this means: 10x on this install is not reachable losslessly with any lever
found so far. A share-only copy should land near 7.6-7.8x; a copy that is played
from stays near 7x, because the two strongest levers are too slow to undo on a
load path.

## Speed: built, checked on synthetic data only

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

None of this has run on a real game or on real Unreal packages.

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
  before preparing, the time cost of the compression choice) are merged; round 3 (a
  download told consistently through interruption, pause and reopen) is in progress.
- Expansion, from `design/app-expansion-plan.md`: Settings, live download and upload
  speed limits, taskbar progress, the Library, and remembered installs are merged.
  The patch workflow (update a prepared copy; a friend downloads only what changed)
  and time estimates have their engine side merged and no screens yet.
- One real `cloudflared` quick tunnel run worked end to end with a small synthetic
  store. The app has not been used for a real game transfer.

## Not yet done on a real game

- Native launch timed cold; a launch trace and a play-session trace recorded through
  the mount; re-ingest with the launch trace and launch timed with `--prewarm`,
  `--prewarm-os` and `--open-ahead`.
- A full restore of a share-only copy (context mixing plus the texture model) timed
  on an ordinary PC. Restore of such a copy is slow by design; how slow at full size
  is unmeasured.
- The app's real taskbar progress and flash, folder pickers at other display
  scalings, a screen reader.

## Next steps, in order

1. **Read the two full repacks** when they finish: stored size, ratio and time for
   `tfz:10` with planes, and for `tfz:10` with the texture model and slim index.
2. **Fix the speed baseline** and record the two traces (`measuring.md`). This needs
   the game to be played.
3. **Re-ingest with the launch trace** and time the launch. Decide the hot tier from
   that run.
4. **Screens for the patch workflow and time estimates** (sessions 4 to 6 of the
   expansion plan), then a design review of the new screens.
5. **Gaps.** A store does not record its hot layout, so `repack` needs the trace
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
