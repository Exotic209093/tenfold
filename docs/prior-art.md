# Prior art

A starting list. Add sources with links as the research finds them, and mark any
claim that has not been checked.

## Transparent filesystem compression

- **ZFS / OpenZFS** – per-dataset compression (lz4, zstd), block-level dedup with a
  large in-memory dedup table.
- **Btrfs** – transparent zlib/lzo/zstd per extent; out-of-band dedup tools
  (for example duperemove, bees).
- **NTFS compression** – LZNT1, per-file, in 64 KiB units.
- **Windows CompactOS / `compact /exe`** – XPRESS4K/8K/16K and LZX for mostly read-only
  files.
- **Windows Server Data Deduplication** – post-process chunk dedup with compression.
- **APFS / HFS+ compression** – transparent per-file compression on macOS.

- **DwarFS** (`github.com/mhx/dwarfs`) – read-only compressed filesystem with file and
  segment dedup, similarity ordering (nilsimsa) and zstd/lzma/brotli blocks; mounts on
  Windows through WinFsp. The closest existing design to tenfold. Measured against it on
  a 5 GB game sample in `results/dwarfs-ark-sample.md`: tenfold was smaller and restored
  faster in both the everyday and the share-only tier; DwarFS packed faster at the
  strongest setting and its segment search found more cross-file redundancy than chunk
  dedup did. Mounted read speed was not compared.
- **CompactGUI / `compact /exe:lzx`** – applies Windows' own per-file compression to game
  folders. Plays at native speed with no mount. User-reported results for the same game
  are around 2x (unchecked: community-submitted figures on smaller installs, not a
  like-for-like run).

## Texture data

- **Reorderings of BC1-5 blocks ahead of an LZ coder** – published gains cluster around
  5-15% (unchecked: forum and vendor statements). tenfold's plane transform is in that
  range (about 5.5% on `.uasset`).
- **Oodle Texture BC7Prep** – a lossless filter for BC7 only, 5-15% claimed by the vendor
  (unchecked). Not applicable to BC1/BC3/BC5.
- **bc_crunch** (`github.com/Geolm/bc_crunch`) – small lossless coder for BC1/BC3/BC4/BC5
  block streams with neighbour context; reports about 1.59:1 on BC1 samples (unchecked,
  different textures). **dxt-lossless-transform** (`github.com/Sewer56/dxt-lossless-transform`)
  – reversible pre-filters for BC1-BC3. Neither was run on tenfold's sample.
- tenfold's own block model (`unreal/bcnmodel.rs`, transform 2) stores BCn mips 15.4%
  smaller than planes at tfz:10 on a 1.1 GiB sample, at a few MB/s per core to undo
  (`docs/unreal-format.md`).

## Codecs

- **LZ4** – very fast decode, modest ratio.
- **zstd** – wide speed/ratio range, trained dictionaries, long-range matching mode.
- **Brotli, xz/LZMA** – higher ratio, slower.
- **Context-mixing compressors (PAQ, cmix)** – near state-of-the-art ratio, far too
  slow for a live filesystem; useful as a ceiling reference.
- **Format-aware compression (for example OpenZL)** – codec graphs specialised to the
  structure of the data.

## Dedup and backup stores

- **restic, borg, kopia** – content-defined chunking plus compression in backup repos.
- **FastCDC** – fast content-defined chunking algorithm (used by `tenfold-probe`).

## Container recompression

- **precomp** – expands deflate streams inside files so a stronger codec can
  recompress them, then rebuilds the original bytes exactly.
- **packJPG / Lepton** – lossless JPEG recompression (roughly 20% savings reported).
