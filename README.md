# tenfold

Open research into **transparent storage compression**: can a filesystem layer store
everyday data in roughly **one tenth of the space** while reads and writes still feel
like an uncompressed disk?

> Status: early research. Nothing here is production-ready. Do not point it at data
> you cannot afford to lose.

## The goal

| Target | Meaning |
| --- | --- |
| Space | Stored bytes at or below ~10% of logical bytes on the data classes we target |
| Speed | Cold reads within ~10% of native throughput on NVMe; no perceptible latency in normal use |
| Transparency | Applications see ordinary files; no special tools, no manual archives |
| Safety | Lossless, crash-consistent, verifiable with checksums |

## The honest constraint

A universal 10x is not possible. Lossless compression cannot shrink data below its
entropy, and much of a typical disk is already compressed (video, images, audio,
zip/jar/docx, game assets). Those files compress by roughly 0-5%.

So the real research questions are:

1. **Which data** reaches 10x, and how much of a real disk is it?
2. **Which techniques** get there: dedup, format-aware transforms, trained
   dictionaries, cross-file context, cold-data recompression?
3. **What does it cost** in CPU, RAM and latency, and can the cost be hidden
   (background recompression, caching, hardware offload)?
4. **What headline ratio** is achievable on a whole, real machine, not a cherry-picked
   corpus?

See [docs/research-plan.md](docs/research-plan.md) and [docs/prior-art.md](docs/prior-art.md).

## Repository layout

```
crates/tenfold-store/   storage engine: FastCDC dedup, compressed blocks, mmap read path
crates/tenfold/         CLI: ingest, restore, stats, bench
crates/tenfold-probe/   CLI that measures compressibility of a real folder
docs/                   research plan, architecture, prior art
results/                published measurement runs (no private data)
```

## Quick start: measure your own data

Requires a recent stable Rust toolchain.

```sh
cargo run --release -p tenfold-probe -- <folder> --json results/my-run.json
```

The probe walks the folder, reads each file and reports, per file type:

- order-0 entropy (a rough lower bound for simple coders)
- LZ4 and zstd ratios with compress and decompress throughput
- content-defined-chunking dedup savings (FastCDC + BLAKE3)
- dedup followed by zstd, which approximates a dedup-then-compress store

It only reads files. It never writes to the scanned folder.

Before sharing a JSON result, check it: it contains file extensions and byte
counts, not file names or contents. Use `--every N` to sample very large folders.

## Benchmark the store

```sh
cargo run --release -p tenfold -- bench <folder> --store <empty-dir> --codec zstd:3
```

`bench` reads the folder natively twice, packs it into a store, reads the store twice,
verifies every file against its BLAKE3 hash and prints the SIZE and SPEED ratios. It
uses every CPU thread and reads the whole folder several times, so expect it to take a
while on large folders. See [docs/architecture.md](docs/architecture.md) for what the
speed numbers do and do not mean.

## Contributing

Measurements from real machines are the most useful contribution right now. See
[CONTRIBUTING.md](CONTRIBUTING.md).

## Licence

[MIT](LICENSE)
