# DwarFS vs tenfold on a 5 GB ARK sample (2026-12-19)

Machine: Windows 11, 16 logical cores, 31 GB RAM. Sample, stores and extracts all on E:.
tenfold at commit aa4bec5 (clean main), `cargo build --release -p tenfold`.
DwarFS v0.15.10 (2026-11-14), official `dwarfs-0.15.10-Windows-AMD64.7z`; its SHA-256
matched the checksum in the release notes. 7-Zip 26.00 (x64).

## Sample (5,240,242,736 bytes, 2,545 files)

Rule: candidates are files ending in exactly `.uasset` or `.umap` under the install,
excluding `ShooterGame/Saved/**` and the 6 pair files; sorted by `/`-separated relative path.
Take every 48th `.uasset` and every 116th `.umap`, starting at index 0, plus 3 fixed
near-duplicate map pairs: two base-map vs mod copies (75-80% shared) and one pair of mod
copies (99.8% shared).

| part | files | bytes |
|---|---:|---:|
| .uasset slice | 2,501 | 2,510,228,201 |
| .umap slice | 38 | 1,503,984,098 |
| near-duplicate pairs (.umap) | 6 | 1,226,030,437 |
| total (.uasset 2.51 GB, .umap 2.73 GB) | 2,545 | 5,240,242,736 |

## Results (one run each; every extract hashed with SHA-256, file by file, against the sample)

| run | size (bytes) | ratio | pack s | pack peak WS | extract s | verified |
|---|---:|---:|---:|---:|---:|---|
| DwarFS `-l 7` (default: zstd 22, 16 MiB blocks) | 1,796,009,061 | 2.92x | 98.6 | 4.9 GiB | 47.7 (23.4 with 8 writers) | yes |
| DwarFS `-l 9` (lzma 9, 64 MiB blocks) | 1,579,454,875 | 3.32x | 185.3 | 9.6 GiB | 42.8 (19.2 with 8 writers) | yes |
| DwarFS tuned `-l 9 -B 8 -W 10 --categorize -C lzma:level=9:extreme` | 1,394,791,488 | 3.76x | 137.4 | 8.6 GiB | 151.3 (128.0 with 8 writers) | yes |
| tenfold 1: `--unreal --codec tfz:6 --block-kib 4096` | 1,554,065,063 | 3.37x | 92.5 | 0.8 GiB | 12.5 | yes |
| tenfold 2: `--unreal --codec tfz:10 --block-kib 4096 --unreal-transform planes` | 1,359,645,412 | 3.85x | 251.8 | 1.4 GiB | 69.7 | yes |
| tenfold 3: `--unreal --codec tfz:10 --block-kib 4096 --slim-index` (auto = texture model) | 1,265,949,296 | 4.14x | 288.5 | 1.3 GiB | 78.5 | yes |
| tenfold 4: as 1 plus `--slim-index` | 1,544,576,663 | 3.39x | 71.0 | 0.8 GiB | 12.9 | yes |
| 7z `-t7z -mx=9 -m0=lzma2:d=256m:fb=273 -ms=on -mmt=16` | 1,571,342,223 | 3.34x | 147.9 | 16.4 GiB | 14.2 | yes |

Ratio = 5,240,242,736 / size. Peak WS = peak working set of the process. dwarfsextract
ran with `-n 16 -s 4g`; the second figure adds `--num-disk-writers 8` (documented: by default
one writer creates all files). tenfold extract = `tenfold restore`; 7z extract = `7z x`.

## tenfold per type (`stats --by-ext`, stored bytes)

| run | .uasset stored | .uasset total ratio | .umap stored | .umap total ratio | index |
|---|---:|---:|---:|---:|---:|
| 1 tfz:6 | 1.01 GB | 2.49x | 537.1 MB | 5.08x | 10.0 MB |
| 2 tfz:10 planes | 890.9 MB | 2.82x | 458.8 MB | 5.95x | 10.0 MB |
| 3 tfz:10 model, slim | 806.6 MB | 3.11x | 458.9 MB | 5.95x | 0.5 MB |
| 4 tfz:6 slim | 1.01 GB | 2.49x | 537.1 MB | 5.08x | 0.5 MB |

437 of the 2,501 packages went through the texture transform. The slim index saves
9,488,400 bytes (0.6% of the store) at this size.

## Fair counterparts (by restore speed)

- Everyday tier: tenfold 1/4 (12.5 s restore) vs DwarFS `-l 7` (23-48 s). tenfold is 13.5%
  smaller and restores faster. DwarFS `-l 9` extracted as fast as `-l 7` here (19-43 s), so it
  is also a fair extract-speed counterpart: tenfold 1 is 1.6% smaller than it. Its lzma blocks
  decode more slowly per block on random reads, which this test does not measure.
- Share-only tier: tenfold 2/3 (70-79 s restore) vs DwarFS tuned (128-151 s). tenfold 2 is
  2.5% smaller, tenfold 3 is 9.2% smaller, and both extract faster.
- 7z mx9 (solid, no random access) is a reference point only: about equal to DwarFS `-l 9`,
  1% larger than tenfold 1, 24% larger than tenfold 3.

## Where DwarFS does better

- Pack time at the strongest tier: DwarFS tuned packs in 137 s vs 252 s (tenfold 2) and 289 s
  (tenfold 3).
- Its segment search found more cross-file redundancy: "saved by segmenting" was 795 MiB
  (`-l 7`) and 1.7 GiB (tuned, `-W 10 -B 8`). tenfold's chunk dedup found about 0.71 GB
  (umap 2.73 -> 2.09 GB unique, uasset 2.51 -> 2.44 GB). The compressed results still favour
  tenfold.
- DwarFS at default and `-l 9` packed as fast as or faster than tenfold 2/3. DwarFS `-l 7`
  and tenfold 1 took about the same time to pack.

## What this does and does not show

- Only packing and full extraction. Mounted read speed (the point of both tools) was not
  measured, and no mounts were used.
- The sample is 5 GB. Over the whole 428 GB install, chunk dedup saves 42.2% of the bytes for
  tenfold; in this sample it saves about 13.5% (0.71 of 5.24 GB). Install-wide dedup is
  therefore mostly missing for both tools. Whole-file duplicates: none in the sample (DwarFS:
  "saved by deduplication: 0 B").
- The tuned DwarFS image uses 64 MiB blocks with 8 lookback blocks: a 512 MiB virtual
  block. Its man page warns this makes random access expensive, so it fits only a
  share-only use, like tenfold 2/3.
- One run per setting. Pack input came from the OS file cache (5 GB sample, 31 GB RAM)
  for every run. Extract times include writing 5 GB to the same E: drive. tenfold 4 packed
  faster than tenfold 1 (71 vs 92 s) with identical blocks, so pack times carry roughly
  ±20% noise.
- tenfold's per-type "unique" column changes with the texture model (uasset 1.75 vs 2.44 GB).
  The cause was not investigated (the chunk count also drops, 197,847 -> 167,989). A likely
  explanation, not checked: the model keeps each mip's length by padding its shorter coded
  stream with zeros, and runs of zeros become identical chunks that dedup. Use the stored
  bytes and the total size, not that column, when comparing runs.
