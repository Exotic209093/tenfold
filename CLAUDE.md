# tenfold

Research repo: transparent storage compression aiming at ~10x space with near-native speed.
Public, MIT. Never commit private measurement data (file names, contents).

## Map

- `crates/tenfold-probe/` – read-only CLI measuring entropy, lz4/zstd ratio + speed, FastCDC dedup per extension.
- `docs/research-plan.md` – hypotheses H1-H5, phases 0-3, metrics.
- `docs/prior-art.md` – related systems and codecs.
- `results/` – published probe JSON runs, indexed in `results/README.md`.

## Verify

```sh
cargo fmt --check
cargo clippy --release --all-targets
cargo test --release
```
