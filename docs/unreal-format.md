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
but 26% of compressed (incompressible, 1.01x).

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

## Next gains (not yet measured)

- **Faster BCn model**: fewer mixer inputs or direct (unmixed) context coding to bring
  undo near tfz:10 speed, so the model could serve mounted stores.
- **2D predictor for `B8G8R8A8` landscape textures** (39% of umap raw bytes).
- **Reflection-capture data**: 26% of compressed umap bytes at 1.01x; likely already
  compressed or float HDR data that needs a float-aware model.
- **Mesh vertex buffers** (quantisation-aware delta coding) and **mip-chain prediction**
  (predict a mip from its parent).
