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
