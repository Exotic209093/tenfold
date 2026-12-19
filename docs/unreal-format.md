# Unreal Engine 4 assets in ARK: layout and format-aware compression

Measured on ARK: Survival Evolved (Steam, UE4 fork). All data was read only.

## Package layout as ARK uses it

- `FPackageFileSummary`: magic `0x9E2A83C1`, legacy version **-3**, UE4 file version
  **404**. Custom-version entries carry a friendly-name string. Name entries have no
  hashes. The summary ends exactly where the name table starts, which anchors the tail
  fields.
- Export entries are 68 bytes with 32-bit serial size and offset.
- Texture mips: large mips are stored at the end of the file (`PayloadAtEndOfFile`, at
  `bulk_data_start + offset`); small mips sit inline in the export. The pixel format is
  an FString in the export (`PF_DXT1`, `PF_DXT5`, `PF_BC5`, `PF_B8G8R8A8`).

## Where the bytes are (`tenfold unreal-probe`)

`.uasset`, 1500 files, 1.6 GiB, tfz:5, 2.28x overall:

| Region | Share of raw | Share of compressed | tfz:5 ratio |
| --- | --- | --- | --- |
| DXT5 (BC3) mips | 33.7% | 37.2% | 2.07 |
| BC5 mips | 21.2% | 32.0% | 1.51 |
| DXT1 (BC1) mips | 12.8% | 16.0% | 1.83 |
| MaterialInstanceConstant exports | 13.8% | 1.9% | 16.5 |
| StaticMesh exports | 6.5% | 6.0% | 2.48 |

BCn texture mips are about 68% of raw bytes and about 85% of compressed bytes, so
textures decide the `.uasset` ratio.

`.umap` landscape sample (Aberration, 108 files, 1.1 GiB, 2.55x): `B8G8R8A8` landscape
textures are 39% of raw bytes; `SphereReflectionCaptureComponent` exports are 10% of raw
but 26% of compressed (incompressible, 1.01x). These shares are per file, before
cross-file dedup. Whole-install and store-level numbers are in "`.umap` levers" below.

## BCn transform (`--unreal`)

A same-length, lossless byte permutation of end-of-file mips: BC1/BC3/BC5 blocks are
split into planes (colour endpoints, colour indices, alpha endpoints, alpha indices).
Header and export bytes are untouched, so apply and undo find the same regions without
side data. The index stores a per-file `transform` byte (index magic v2; v1 still reads).

Each mip (region) inverts on its own. The region table needs only the header
(`total_header_size` bytes: summary and name/import/export tables) and the payloads of
the `Texture2D` exports, never bulk data, so in cooked packages (exports before
`bulk_data_start`) the untouched prefix is enough to build it
(`transform::region_table_head`). It is not guaranteed by the parser alone: an export
lying past `bulk_data_start` needs bytes past the prefix (still untouched, so
`region_table_from` reads them from the stored file), and a package whose tables run past
its declared header size gets no table (an error, and readers fall back to the whole
file). A table built this way always equals the whole-file one. The mount uses it to
decode only the mips a read overlaps (`docs/mount.md`).

Gain on 500 `.uasset` files at tfz:5: BC1 -3.1%, BC3 -9.9%, BC5 -4.7%, overall -5.5%
(219.1 → 207.1 MiB). Delta-coding endpoints across neighbouring blocks and per-byte
selector planes added nothing or made it worse, so plain plane separation is used.

End to end, `tenfold bench ShooterGame/Content/PrimalEarth/Structures` (1.6 GB) at
tfz:5: **1.73x → 1.80x** with `--unreal`, every file BLAKE3-verified.

## BCn context model (transform id 2, `--unreal-transform model`)

`unreal/bcnmodel.rs` codes each end-of-file mip on its own with a binary arithmetic
coder and a 7-input logistic mixer (the coder and counters of `tfz::cm`). Blocks are
visited in raster order (`blocks_x` from the region table):

- **Endpoints** as `lo = min`, `hi = max` and one order bit (`e0 > e1`, the block mode,
  skipped when equal). `lo` is predicted per component (R5/G6/B5 or the alpha byte) by the
  median of the left, upper and upper-left blocks; `hi` by `lo` plus the neighbours'
  median gap. Residuals are zigzagged and coded as a unary bit-length bucket plus low
  bits, with contexts from the neighbours' buckets, the previous component's residual
  and the border pixels of the neighbouring blocks.
- **Indices** per pixel (2 or 3 binary decisions). The main context is the pixel
  predicted (median of left, up, upper-left decoded pixels, across block borders)
  projected onto the block's palette: the nearest entry and the position along the
  endpoint line in quarter steps. Others: the left/up neighbours' own nearest entries,
  the indices already coded in the block, the pixel position, the mode, the endpoint
  spread, and how far the previous half of the same block (BC5 X, BC3 alpha) missed its
  prediction at this pixel.

Stored region (same length as the mip, so the store format is unchanged):
`0xB2, stream length:u32 LE, stream, zeros`. A mip whose stream would not fit is stored
as is (it then must not start with `0xB2`; if it does, the whole file uses transform 1).
The writer decodes every coded region again before accepting it. Each region decodes
alone (`Region::undo(id, ..)`), so the mount's per-region reads work unchanged; whole
files decode their regions in parallel (`undo_id`). Transform 1 and tfz versions 4 and 6
are byte-identical to before (golden hashes from the old code in `tests/unreal.rs`).

### Measured (`tenfold unreal-bcn-model`)

Sample: every 25th `.uasset` (path order) of `PrimalEarth/{Dinos,Environment,Structures}`,
`Aberration` and `Extinction`: 1383 files, 1519 MiB; 1259 transformed mips, 1133 MiB
(BC1 429 mips / 233 MiB, BC3 400 / 429 MiB, BC5 430 / 472 MiB, no BC4). Bytes are the
mips of each file concatenated per format and compressed in 256 KiB blocks (as stored);
"model" includes the region padding as tfz compresses it. Two threads, with another
heavy process on the machine, so MB/s (per thread, transform + codec) are noisy.

| Format | | tfz:6 | tfz:10 | tfz:12 |
| --- | --- | --- | --- | --- |
| BC1 | planes | 124.6 MiB (1.87x) | 116.6 MiB (2.00x) | 115.3 MiB (2.02x) |
| | model | 104.5 MiB, **-16.2%** | **-10.5%** | **-9.4%** |
| BC3 | planes | 179.0 MiB (2.40x) | 167.9 MiB (2.56x) | 165.9 MiB (2.59x) |
| | model | 146.5 MiB, **-18.1%** | **-12.7%** | **-11.7%** |
| BC5 | planes | 323.8 MiB (1.46x) | 314.1 MiB (1.50x) | 311.6 MiB (1.51x) |
| | model | 255.5 MiB, **-21.1%** | **-18.6%** | **-18.0%** |
| All | planes | 627.4 MiB (1.81x) | 598.6 MiB (1.89x) | 592.9 MiB (1.91x) |
| | model | 506.5 MiB (2.24x), **-19.3%** | **-15.4%** | **-14.6%** |

Speed, MB/s of original mip bytes per thread (full sample, 2 threads; a single-thread
re-run on 120 files gave the same within 10%):

| | encode | decode |
| --- | --- | --- |
| planes + tfz:6 | 8.7 | 758 |
| planes + tfz:10 | 1.7 | 16.0 |
| planes + tfz:12 | 0.6 | 12.1 |
| model (+ tfz on the padded region, any level) | 2.2-3.4 | 3.4 |

The model costs the same at every store level (its region barely compresses further).
Undoing one mip on the load path: about 0.3 s per MiB (64 KiB mip ~20 ms, 1 MiB ~0.3 s,
a 2048² BC3 mip of 4 MiB ~1.2 s), against well under a millisecond for planes. So the
model is for cold and share-only stores (tfz:10-12, where `--unreal-transform auto`
picks it); for stores that are mounted and played from, planes stay the choice even
though the model would save 19% at tfz:6.

Tried while building it (120-file subset, model stream only): counter limit 127/1023,
mixer rate 8-40 and table sizes x0.25-x4 moved size by under 0.5%; smaller tables bought
30% speed for 0.3%. An APM/SSE stage on the index decisions gained 0.1% and was dropped.
Finer palette-position and cross-half contexts gained 1.6%. Indices are about two
thirds of the coded bits (endpoints one third).

Projection to the ARK store (61.19 GB, 6.99x): BCn mips are about 39 GB of it (85% of
`.uasset` stored bytes, measured with tfz:5 on another sample, including inline mips
the transform does not touch). If the transformed mips are 80-100% of that and the store
is at tfz:10, the model saves 15.4% of them: **about 4.8-6.0 GB**, giving 55-56 GB
(7.6-7.8x). Extrapolated, not measured end to end; `.umap` textures and mip-size mix
outside the five sampled folders were not measured. Reaching 10x needs about 18 GB, so
textures alone do not get there with this model.

## `.umap` levers: reflection captures and landscape textures (measured, not built)

`.umap` files are 19.7% of the ARK store (12.06 GB of 61.19 GB, from 126.37 GB after
dedup). The install has 4406 of them, 224.4 GB: 2619 in `ShooterGame/Content` (51.0 GB)
and 1787 much larger seek-free ones in `ShooterGame/SeekFreeContent` (173.4 GB).

**Sample.** Every 50th `.umap` (lines 1, 51, 101, ...) of all 4406 paths relative to
`ShooterGame`, sorted bytewise: 89 files, 4.06 GB (36 seek-free, 3.29 GB). At tfz:6,
one stream per region and file in 256 KiB blocks (`tenfold unreal-umap <root> <list>
--what regions`): 3871 MiB parsed, 998 MiB (3.88x). `StaticMesh` exports are 44% of
those compressed bytes, `MaterialInstanceConstant` 37% of raw at 21x. The sample has
end-of-file `B8G8R8A8` mips in only one file, so landscape textures were also measured on
a **landscape stratum**: the 69 files of the install that hold such mips (all under
`Content`; `--what texcensus` lists them), every 10th in path order: 7 files with
1.27 GB of those mips. Times are per thread, 4 threads, with another heavy job on the
machine: noisy.

### Reflection captures: zlib streams, reproducible, but under 1% of the store

What they are. A cooked `SphereReflectionCaptureComponent` /
`BoxReflectionCaptureComponent` export ends with
`FReflectionCaptureFullHDRDerivedData::CompressedCapturedData`, a `TArray<uint8>`
holding `UncompressedSize:i32, CompressedSize:i32` and a zlib stream (header `78 9C`).
UE4's `InitializeFromUncompressedData` compresses with
`FCompression::CompressMemory(COMPRESS_ZLIB | COMPRESS_BiasMemory, ...)` and
`GetUncompressedData` inflates it (engine source as quoted in public code-example pages
and an ARK crash log naming `ReflectionCaptureComponent.cpp`; the Epic GitHub source
itself needs an account and was not read). Every stream in ARK inflates to exactly
1,048,560 bytes = 6 faces x (128² + 64² + ... + 1²) x 8: a 128² cubemap of four `f16`
(RGBA) per pixel with all mips, **mip-major** (`for mip { for face }`). This layout is
inferred from the size and from prediction working only under it. It is not from the
source.

Bit-exact re-deflation (`tools/zlib-exact.pl`, Git for Windows' Perl with madler zlib
1.2.13): **all 1314 unique streams in the install (793.2 MB) reproduce exactly with
level 6, memLevel 8, windowBits 15**. 7 of the sample's 87 also match memLevel 9. No
pure-Rust deflate here does it. zlib-rs 0.6.10 (in the tree via flate2) reproduces
0 of 87 at every level 0-9 (output differs from byte 2, the first block header).
zlib-ng (Python 3.14's zlib) reproduces 0 of 12. Building this would mean a pinned,
safe-Rust port of madler's `deflate_slow` and `trees.c`. Alternatives are
`preflate-rs` (Apache-2.0, reconstructs any deflate stream from correction data) or a
vendored C zlib. A system zlib is not an option: undo must give the same bytes on every
machine, forever.

Whole install, from headers and capture exports only (`--what census`, 6 s): 44,602
capture exports, 5685 zlib streams, 3474 MB. Only **1314 are unique, 793 MB**: mod
copies and seek-free maps repeat the same captures. Chunk dedup stores each unique
stream about once, so captures are about **1.3% of the store, not the 26% of compressed
umap bytes** the per-file Aberration sample above suggested. That figure was per file,
before cross-file dedup. On the new sample they are 5.2% of per-file tfz:6 bytes.

Unique capture streams of the sample (65 streams, 43.45 MB of zlib, 68.16 MB inflated;
`--what captures`):

| Stored as | tfz:6 | tfz:10 |
| --- | --- | --- |
| zlib stream (today) | 43.30 MB | 43.29 MB |
| inflated | 29.15 MB (-32.9%) | 25.97 MB (-40.2%) |
| channel planes, mip-major | 26.96 MB (-37.9%) | 23.86 MB (-45.1%) |
| **planes + MED per face, mip-major** | **23.79 MB (-45.2%)** | **22.25 MB (-48.8%)** |
| planes + MED per face, face-major | 26.19 MB (-39.7%) | 24.27 MB (-44.1%) |

"Planes": the four `f16` channels split, each as low then high byte plane. "MED": the
LOCO-I median predictor on sign-folded `f16` bits, zigzag residuals.

Projected: 45-49% of 793 MB is **0.36-0.39 GB, about 0.6% of the store**. That is under
the 1% (0.6 GB) bar. Even storing the inflated data for free would save 1.3%. Reaching
0.6 GB needs a 76% cut, about 190 KB per 1 MiB `f16` HDR cubemap (5.5x lossless). Costs:
encode = inflate + transform + tfz + one verifying re-deflate. Decode = tfz + undo, then
re-deflate on every read: madler level 6 runs at 31 MB/s per thread (34 ms per capture),
inflate at 400 MB/s. That cost is acceptable for share-only stores, and noticeable but
small on a mounted load path. **Not built**: too little gain for a new deflate
implementation that must stay byte-exact forever.

### Landscape `B8G8R8A8` textures: the codec already gets most of it

They are anonymous `Texture2D_N` exports, 512² or 256² with two end-of-file mips each.
Content-classified: **heightmaps** (R:G = 16-bit height, B/A = normal around 128) and
**weightmaps** (one layer weight per channel, mostly 0). Whole install
(`--what texcensus`): 94,142 such mips, 23.17 GB in 69 files. Unique by (export bytes,
mip size, first 4 KiB of the mip), a proxy for chunk dedup: 16.63 GB. Smaller mips are
the rounded 2x2 box filter of their parent for 45-89% of samples.

Landscape stratum, mips concatenated per file and kind, 256 KiB blocks
(`--what landscape`):

| Kind (raw) | Variant | tfz:6 | tfz:10 |
| --- | --- | --- | --- |
| heightmap (479.6 MB) | today | 154.36 MB (3.11x) | 126.67 MB (3.79x) |
| | channel planes | +9.3% | +0.2% |
| | planes + MED / + gradient | -1.6% / -5.0% | +1.5% / +1.5% |
| | 16-bit height (gradient) + B/A MED | -10.3% | -6.9% |
| | same for the top mip, smaller mips as box-filter residuals | **-16.2%** | **-13.5%** |
| weightmap (795.0 MB) | today | 172.26 MB (4.61x) | 153.40 MB (5.18x) |
| | channel planes | +9.4% | +5.0% |
| | planes + MED / + gradient | +2.6% / +4.4% | +7.1% / +10.4% |
| | gradient top mip + box-filter residuals | **-3.0%** | +1.2% |
| all (1274.6 MB) | today | 326.62 MB (3.90x) | 280.07 MB (4.55x) |
| | best per kind | **-9.3%** | **-6.1%** |

The 4 GB sample's one landscape file (395 MB of mips, 6.44x at tfz:10) gives the same
picture: -12.1% at tfz:6 and -9.9% at tfz:10 with the residual variant. Each variant is
one pass per mip. Their undo speed was not timed; tfz decode at the store's level
(about 1 GB/s at tfz:6, 11-30 MB/s at tfz:10 here) would dominate.

Projected: 16.63 GB at the stratum's 4.55x is about 3.65 GB stored at tfz:10 (4.26 GB at
tfz:6). The best per-kind variant saves **about 0.22 GB at tfz:10 and 0.40 GB at tfz:6**.
Even if every texture were a heightmap at -13.5%, it would save 0.49 GB. All of these
are under 1% of the store. These numbers are extrapolated from 7 files and a dedup
proxy. **Not built.** A context model for heightmaps, like the BCn model, might do
better; it was not measured.

## Next gains (not yet measured)

- **Faster BCn model**: fewer mixer inputs or direct (unmixed) context coding to bring
  undo near tfz:10 speed, so the model could serve mounted stores.
- **`StaticMesh` exports in maps**: 44% of the umap sample's per-file tfz:6 bytes at 2.09x
  (seek-free maps embed meshes); quantisation-aware vertex-buffer coding.
- **Mesh vertex buffers** in `.uasset` and **mip-chain prediction** for BCn (predict a
  mip from its parent; for landscape textures it is worth -13.5% on heightmaps, above).
