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

## Next gains (not yet measured)

- **Texture-specific entropy models**: BC index bits are near-random to an LZ coder;
  context modelling on endpoints/indices (as Oodle Texture / crunch do) is the main lever
  for the 85% of compressed bytes that are textures.
- **2D predictor for `B8G8R8A8` landscape textures** (39% of umap raw bytes).
- **Reflection-capture data**: 26% of compressed umap bytes at 1.01x; likely already
  compressed or float HDR data that needs a float-aware model.
- **Mesh vertex buffers** (quantisation-aware delta coding) and **mip-chain prediction**
  (predict a mip from its parent).
