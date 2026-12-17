# Research plan

## Hypotheses

- **H1 – Data mix decides the ceiling.** The achievable whole-disk ratio is bounded
  mostly by the share of already-compressed media, not by codec choice.
- **H2 – Dedup is the multiplier.** On developer and office machines, chunk-level
  dedup (node_modules, build outputs, VM images, package caches, duplicate
  downloads) contributes more than a stronger codec.
- **H3 – Format-aware beats generic.** Unpacking container formats (zip, docx, jar,
  PNG deflate streams) and recompressing their contents with a modern codec yields
  large gains on "already compressed" files, losslessly, if the original bytes can be
  reproduced exactly.
- **H4 – Speed can be hidden.** A two-tier store (fast codec on write, strong
  codec + dedup recompression for cold data in the background) can keep foreground
  latency near native.
- **H5 – Trained dictionaries help small files.** Per-type zstd dictionaries
  materially improve ratio on small files (source code, JSON, logs, configs).

## Phases

### Phase 0 – Measure (current)

- Build `tenfold-probe` to measure entropy, codec ratio, throughput and dedup per file
  type on real folders.
- Collect runs from several kinds of machine: developer, office, gaming, media.
- Output: a table of "what fraction of a real disk is compressible, and by how much".

### Phase 1 – Ceiling experiments

- Dedup chunk-size sweep (4 KiB to 128 KiB).
- zstd level sweep and long-range mode.
- Trained dictionaries per file type.
- Container recompression (precomp-style) for zip/deflate content.
- Record ratio against decode speed for every configuration.

### Phase 2 – Prototype store

- Content-addressed chunk store with a block index.
- Read path tuned for decode speed and random access.
- Background cold-data recompressor.
- User-space mount (WinFsp on Windows, FUSE on Linux) to test transparency.

### Phase 3 – Evaluate

- Benchmarks: sequential and random read and write, app launch, build times,
  game load times.
- Crash-consistency and corruption tests.
- Publish the whole-machine ratio with the data mix that produced it.

## Metrics

| Metric | Definition |
| --- | --- |
| Ratio | logical bytes / stored bytes (higher is better; 10x is the target) |
| Space saved | 1 - stored / logical (90% saved = 10x) |
| Decode throughput | MB/s of logical output per core |
| Encode throughput | MB/s of logical input per core |
| p99 read latency | For 4 KiB random reads through the mount |

## Open questions

- How should a format-aware transform guarantee bit-exact reconstruction?
- What block size balances ratio against random-read amplification?
- How much RAM does a dedup index need per TB, and can it live on disk?
- Can GPU or hardware decompression (for example DirectStorage-style paths) help?
