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
- Run `cargo fmt`, `cargo clippy --all-targets` and `cargo test` before opening a PR.
- New experiments go behind a flag or in a new crate under `crates/`.
