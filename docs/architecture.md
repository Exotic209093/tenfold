# Architecture

All components are Rust. The goal is two numbers on real data:

- **SIZE**: logical bytes / stored bytes ≥ 10x.
- **SPEED**: time to read the files natively / time to read them from tenfold ≥ 10x.

## What "10x speed" can and cannot mean

Speed comes from three effects:

1. **Fewer bytes from disk.** At 10x size reduction the disk moves a tenth of the data.
   This helps whenever the disk, not the CPU, is the bottleneck: SATA SSDs, HDDs,
   network storage, cold reads.
2. **No per-file overhead.** On Windows, opening a small file costs far more than
   reading it: NTFS metadata, the file-system filter stack, antivirus scanning. The
   store keeps data in a few large memory-mapped packs, so reading 500k small files is
   a sequence of in-memory lookups.
3. **Decode faster than the disk.** LZ4 decodes at several GB/s per core and zstd at
   about 1 GB/s per core. Across 16 threads that is beyond NVMe throughput.

It cannot make a single cold 4 KiB random read 10x faster than the device latency.
Once tenfold is mounted as a filesystem, the per-file overhead in (2) partly comes
back. That is why the speed target is measured both raw (library reads) and through
the mount.

## Components

```
crates/tenfold-store   storage engine (library)
crates/tenfold         CLI: ingest, restore, stats, bench
crates/tenfold-probe   compressibility survey of a folder
```

### tenfold-store (M1, built)

- **Chunking**: FastCDC v2020, average 16 KiB (min 4, max 64).
- **Identity**: BLAKE3-256 per chunk; each chunk is stored once.
- **Blocks**: new chunks are packed into ~256 KiB blocks, so neighbouring data
  compresses together. Files are packed grouped by extension by default.
- **Codecs**: zstd (any level) or LZ4 per block. A block that saves under 3% is stored
  raw and read straight out of the memory map (zero decode cost for media).
- **Packs**: append-only `packs/NNNNN.pack` files, rolled at 1 GiB, memory-mapped on read.
- **Index**: one binary `index.bin` (blocks, chunks, files with whole-file BLAKE3),
  written to a temp file, synced, then renamed, so a crash never leaves a half-index.
- **Read path**: per-thread LRU of 16 decoded blocks; every cross-reference validated
  at open, so a corrupt or hostile store errors instead of panicking or escaping the
  restore folder.

## Roadmap

| Milestone | Work | Targets which number |
| --- | --- | --- |
| M1 | Store engine, CLI, bench (done) | baseline for both |
| M2 | Format-aware transforms: inflate deflate streams inside zip/jar/docx/xlsx/png/pdf and git packs, store the raw content, rebuild bit-exact on read | SIZE (65% of stored bytes on the dev sample) |
| M3 | Trained zstd dictionaries per file type; similarity grouping of chunks; long-range matching for cold blocks | SIZE |
| M4 | Two-tier storage: LZ4 on write, background recompression of cold blocks to zstd high levels | SIZE without write latency |
| M5 | Mount: WinFsp (Windows) and FUSE (Linux) with read-ahead and a shared decoded-block cache | SPEED as users feel it |
| M6 | Writes, deletes, garbage collection of unreferenced chunks, crash consistency tests | Safety |
| M7 | JPEG (Lepton-style) and other lossless media recompression | SIZE on media |

## Measurement rules

- Every benchmark verifies every restored file against its BLAKE3 hash.
- Report the data mix with every ratio. A ratio without the mix is not a result.
- Report warm-cache and cold-cache numbers separately; never mix them.
