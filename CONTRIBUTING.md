# Contributing

## Sharing a measurement

1. Run the probe on a folder you are happy to describe (for example your home folder
   or a projects folder):

   ```sh
   cargo run --release -p tenfold-probe -- <folder> --json results/<short-name>.json
   ```

2. Open the JSON and check it. It holds file extensions, counts, byte totals and
   timings. It does not hold file names or contents.
3. Open a pull request that adds the JSON plus one line in `results/README.md`
   describing the machine type (for example "developer laptop, Windows, 400 GB used").

## Code

- Keep changes small and focused.
- Run `cargo fmt --all`, `cargo clippy --release --all-targets -- -D warnings` and `cargo test --release` before opening a PR (CI runs the same on Windows and Linux).
- New experiments go behind a flag or in a new crate under `crates/`.

## Fuzzing and property tests

The decoders (`tfz::decompress`, `Index::decode`, `Store::open` and the read path) must
return an error or wrong bytes on corrupt input: never panic, hang or allocate without
bound. Three layers check this.

- `cargo test --release` runs the property tests (`crates/tenfold-store/tests/properties.rs`)
  and a short deterministic corruption fuzz (`tests/fuzz_corrupt.rs`, test `fuzz_smoke`).
- Long deterministic run (any platform, stable Rust). Saves failing inputs under
  `TFZ_FUZZ_OUT` (default: the temp dir) and replays them with `fuzz_replay`:

  ```sh
  TFZ_FUZZ_SECS=600 TFZ_FUZZ_TARGET=tfz_decompress \
    cargo test --release -p tenfold-store --test fuzz_corrupt fuzz_long -- --ignored --nocapture
  ```

- libFuzzer targets in `fuzz/` (nightly and `cargo install cargo-fuzz`):
  `cd fuzz && cargo +nightly fuzz run tfz_decompress`. On Windows MSVC put the directory
  holding `clang_rt.asan_dynamic-x86_64.dll` (under the MSVC `bin\Hostx64\x64` folder of
  Visual Studio) on `PATH`. `cargo test --release -p tenfold-store --test fuzz_corrupt
  fuzz_write_seed_corpus -- --ignored` with `TFZ_FUZZ_CORPUS=fuzz/corpus` writes valid
  seed inputs that get libFuzzer past the format headers quickly.

A crash found by either fuzzer becomes a regression test next to the fix.
