# tenfold

Research repo: transparent storage compression aiming at ~10x space and ~10x read speed,
up to hardware limits. All Rust. Public, MIT. Never commit private measurement data
(file names, contents, or stats from private work folders).

## Map

- `crates/tenfold-store/` – engine lib: `write.rs` (FastCDC + BLAKE3 dedup, 256 KiB blocks,
  parallel compress, packs), `read.rs` (mmap packs, per-thread block LRU, validation),
  `index.rs` (binary index format), `codec.rs` (lz4/zstd, raw fallback).
- `crates/tenfold-store/src/io.rs` – unbuffered (FILE_FLAG_NO_BUFFERING) aligned reads.
- `crates/tenfold/` – CLI: `ingest`, `restore`, `stats`, `bench`, `gauge` (`src/gauge.rs`:
  disk/memory/codec limits + roofline = min(disk*ratio, decode all-core, memcpy)).
- `crates/tenfold-probe/` – read-only compressibility survey; `--every N` samples.
- `docs/architecture.md` – speed model, components, roadmap M1-M7.
- `docs/research-plan.md` – hypotheses H1-H5. `results/` – published runs only.

## Benchmark rules

- Put a bench store on the same drive type as the source, or the SPEED ratio is meaningless.
- Heavy benchmarks (all threads, full disk) only when the user says go.

## Verify

```sh
cargo fmt --check
cargo clippy --release --all-targets
cargo test --release
```
