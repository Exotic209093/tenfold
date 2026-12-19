# tenfold

Research repo: transparent storage compression aiming at ~10x space and ~10x read speed,
up to hardware limits. All Rust. Public, MIT. Never commit private measurement data
(file names, contents, or stats from private work folders).

## Map

- `crates/tenfold-store/` – engine lib: `write.rs` (FastCDC + BLAKE3 dedup, 256 KiB blocks,
  parallel compress, packs; hot pass `add_hot_files`/`add_hot_from_store` stores the chunks
  a range trace reads first, in trace order, before `add_files`), `read.rs` (mmap packs, per-thread block LRU, validation),
  `index.rs` (binary index format; versions 1-4 plus slim version 5: no chunk hashes or
  mtimes, column deltas + zstd, `decode_slim_body` bounds every count; chunk hashes live
  in `Index::chunk_hashes`, empty when `slim`), `slim.rs` (`make_slim`: in-place
  conversion through `commit_index`, CLI `tenfold slim`; `ingest`/`repack --slim-index`;
  `update` refuses slim, `gc` keeps it), `codec.rs` (lz4/zstd, raw fallback).
- `crates/tenfold-store/src/unreal/` – UE4 packages (`docs/unreal-format.md`): `package.rs`
  (summary/tables, `parse_head` from a file's first bytes), `texture.rs` (mip locations),
  `transform.rs` (`--unreal` BCn plane transform; per-mip `Region` table: `region_table`
  for apply/undo, `region_table_from`/`region_table_head` from header + texture exports
  only, equal when Ok; `read_extent` = what a range of a transformed file needs, shared by
  the ingest hot pass and the mount hot list), `synth.rs` (`textures_package`: test
  packages with several textures). Transform ids: 1 = planes (`bcn.rs`), 2 = BCn context
  model (`bcnmodel.rs`: raster-order blocks, endpoints as lo/hi/order with median
  prediction, indices coded per pixel against the neighbour-predicted pixel projected on
  the palette; 7-input mixer on `tfz::cm`'s coder; region = `0xB2, len:u32, stream,
  zeros`, or the mip as is). `Choice` (Off/Planes/Model) is the writer option
  (`with_unreal`); CLI `--unreal-transform auto|planes|model` (auto = model for tfz:10-12).
  Undo by id: `Region::undo(id, ..)`, `undo_id`. Measure: `tenfold unreal-bcn-model <root>
  <list.tsv> --levels 6,10,12` (list = `path<TAB>size` lines). Maps:
  `tenfold unreal-umap <root> <list.tsv> --what regions|census|captures|texcensus|landscape`
  (`crates/tenfold/src/umap_probe.rs`; census modes read only headers and the exports they
  need; `TENFOLD_CAPTURE_DUMP=<file>` + `tools/zlib-exact.pl` checks which zlib
  parameters reproduce embedded streams). Reflection captures and landscape textures were
  measured and not built (`docs/unreal-format.md`, "`.umap` levers").
- `crates/tenfold-store/src/tfz/` – own codec: `mod.rs` (LZ parse, stream format, decoder),
  `huffman.rs` (11-bit canonical Huffman, 6 interleaved streams, split length/symbol tables), `filter.rs` (reversible pre-filters,
  chosen per block by `choose_filter`; `Spec` = filter id + parameters at the block start),
  `lanes.rs` (`Lanes4`: row-width detection + per-byte-lane 2-D predictors for grids of
  4-byte cells; planned from a sample, undo is one const-generic loop per lane). Explore
  filters with `filter_explore` / `undo_speed` (`--ignored`, `TFZ_PROFILE_FILE`). Profile with
  `TFZ_PROFILE_FILE=<file> cargo test --release -p tenfold-store --lib profile_phases -- --ignored --nocapture`.
  Compare codecs: `tenfold codecs <file> --mib 64` (single core, light).
- `crates/tenfold-store/src/dict.rs` – shared dictionaries: `Dict`, `DictSet`, `train` (basic
  COVER), `train_set` (per extension). Writer: `with_dicts`; store: `dicts/NNNNN.dict` + index v4 (v3 + dictionary table). `update`/`gc` refuse dictionary stores.
  CLI: `corpus-bench <dir>` (corpora via `tools/corpora.ps1|.sh`, results in `results/corpora.md`),
  `dict-bench <path>` (held-out dictionary gain, `results/dictionaries.md`), `ingest --dict-kib`.
  `cm.rs` = cold-archive tier (levels 10-12, format version 6, section mode 2): bitwise
  arithmetic coder + adaptive context mixing (`Cm<N>` counters/mixer, 4 inputs; `LitModel` codes
  literals interleaved with the parse using output-byte contexts; token-aware extras). Levels
  1-9 keep writing version 4; version-5 CM blocks (before 2026-12-18) are not read. Decode cost
  is per coded symbol, so `cm_min_saving(level)` only mixes sections that save enough bytes per
  symbol (level 10 strictest). Tune with `cm_explore` (`--ignored`, `TFZ_PROFILE_FILE`,
  `TFZ_LEVEL=10`, `TFZ_SCALE`); the literal price scale in `lit_scales` is empirical.
  Tried and rejected for speed (measured slower): predicting both child bits ahead, a 32-bit
  mixer dot product.
- `crates/tenfold-store/src/io.rs` – unbuffered (FILE_FLAG_NO_BUFFERING) aligned reads.
- `crates/tenfold-store/src/repack.rs` – `repack(src_store, dst, opts)`: recompress a store
  into another codec/block size without the original files, BLAKE3-verified
  (`Writer::add_from_store` in `write.rs`; `repack_hot` = repack with a trace). `dedup.rs` – `dedup_report(index)`: whole-file
  dups, chunk savings, near-duplicates. `study.rs` – `unique_by_chunk_size`, `pair_bound`
  behind `tenfold dedup-study` (`crates/tenfold/src/study.rs`); result in `docs/dedup.md`:
  smaller chunks and similarity grouping are worth under 1% on ARK, not built. `order.rs` – traces (`Touch`, `parse_trace`,
  `trace_line`: `path` or `path<TAB>offset<TAB>length`), `parse_order_file`/`apply_order`,
  `PathMatcher`/`resolve_touches`, and Process Monitor CSV parsers `procmon_paths` and
  `procmon_ranges` (64 KiB pages from `ReadFile` Detail). Format and use: `docs/trace.md`.
- `crates/tenfold-store/src/update.rs` – `update(store, src, opts)`: incremental re-pack after a game patch
  (size+mtime fast path, BLAKE3 confirm, only unseen chunks appended in new packs; index v3 stores
  per-file mtime, v1/v2 still read; `update_with` adds exclusions, progress phases
  "update"/"verify" and cancel). `gc.rs` – `gc(store, opts)`: rewrites mostly-garbage packs at
  block granularity, verifies every file, rolls back via `index.prev` on failure. Both commit through
  `write::commit_index` (fsync packs, then atomic index replace). CLI: `update <store> <src>`, `gc <store>`.
- `crates/tenfold-store/src/progress.rs` – `Progress`, `Reporter` (update + `cancelled()`),
  `Tracker` (atomics, throttled to 100 ms), `Cancelled` / `is_cancelled`. Wired into
  `Writer::with_progress` (a failed or cancelled add poisons the writer: `finish` writes no
  index), `Store::restore_with`, `repack::verify_store_with`, `repack::repack_with`.
  `exclude.rs` – `Exclude` glob matcher (`*`, `?`, `**`, folder match excludes below);
  `scan_excluding` in `lib.rs`. `read.rs` also has `read_file_parts` (32 MiB parts, whole-file
  BLAKE3 checked) and resumable `restore_with` (temp files in `.tenfold-restore/`, renamed).
- `crates/tenfold-share/` – sharing a store (`docs/sharing.md`): `manifest.rs`
  (`manifest.json`: build/write, hostile `Manifest::parse`, `check_store` for synced folders,
  `refresh_index_entry` re-hashes only `index.bin` after `tenfold slim`),
  `fetch.rs` (ureq + rustls, `.part` + Range resume, stall timeout, backoff, redirect policy),
  `serve.rs` (std-only HTTP/1.1 server for one store: token prefix, exact route table from the
  manifest, single ranges + ETag/If-Range, caps and timeouts; `ServeEvents` for transfer logs).
  `fetch_manifest`; `GaveUp` marks a fetch that gave up on network failures (`gave_up`).
  `keep_awake.rs` (`KeepAwake`, used by `serve` and the app). `limit.rs` (`RateLimit`:
  shared token bucket, changeable live, 50 ms sleep slices that check cancel;
  `FetchOptions::limit`, `ServeOptions::upload_limit`, CLI `--limit-kib`; timing tests in
  `tests/limit.rs` bound rates from above only). `build_manifest_reusing` /
  `write_manifest_reusing`: re-hash only files newer than the previous manifest (after
  `update`, which never rewrites a pack in use). `lineage.rs` (`lineage.json` beside the
  manifest, not in it: copy id = index.bin BLAKE3, predecessors, top-level folders;
  served when it belongs to the manifest; `fetch_lineage`). `redact_url`: every fetch
  error hides the token path and query.
  Tests run std-only HTTP servers on 127.0.0.1 (`tests/fetch.rs`, `tests/serve.rs`).
- `crates/tenfold-app/` – Windows desktop app (`docs/app.md`; eframe/egui 0.38, stub `main` on
  other OSes; window code in `src/ui/` and `src/win.rs` is `cfg(windows)`). Plain tested
  modules: `job.rs` (`Job` worker thread + `Op` state machine, panics caught), `download.rs`
  (download flow: check, pause, auto-retry, resume after restart), `ops.rs` (pack, clean,
  `Sharing` server + tunnel, download, install, delete, verify), `steam.rs` (KeyValues,
  libraries, best match), `tunnel.rs` (cloudflared quick tunnel), `link.rs`, `space.rs`,
  `errors.rs` (`explain`: plain-language errors; `explain_update`), `settings.rs`
  (`Settings::load_checked` lenient per value, keeps unknown keys, corrupt file renamed
  `app.json.bad-<secs>`; `Preferences` with ranges and validating setters), `library.rs`
  (prepared/download/install records in the settings file, `opening` = first screen,
  `library` = cheap presence+size listing, `forget` never deletes, `startup_download`;
  records keep no links), `reuse.rs` (`reuse_preview`: reuse an earlier download only for
  a lineage-proven predecessor in a safe folder; `Download::set_reuse` pins, start
  revalidates), `settings::SettingsFile` (the one guarded writer), `estimate.rs`
  (`estimate_prepare` / `estimate_install`: short on-machine sample, a range with
  caveats; `estimating.rs`: the window's estimate state, stale results dropped, and its
  words), `taskbar.rs` (job state to `TaskbarState`, `should_flash`; Win32 side in
  `win_taskbar.rs`, `windows` 0.62 `ITaskbarList3` + `FlashWindowEx`), `ops.rs` also has
  `download_with`/`DownloadOptions`, `Sharing::start_with`/`ShareOptions`, `update_copy`
  (`UpdateRefused`). Interfaces for the screens: `docs/app.md`. `presets.rs`, `suggest.rs`, `icons.rs`
  (Tabler outline paths flattened to polylines), `mark.rs` (the app mark as RGBA frames:
  window icon; `assets/tenfold.ico` generated by `tests/icon.rs` `write_icon`, embedded by
  `build.rs` as a `.res`, Windows MSVC only, std only). Window look: `ui/theme.rs` (light/dark
  palettes, Source Sans 3 from `assets/fonts/`), `ui/widgets.rs` (card, steps, status,
  progress, nav item); licences in `THIRD-PARTY-NOTICES.md`, shown under About. Newer
  screens, each in its own file: `ui/startup.rs` (opening screen and Home's line from
  `library::opening`, record hooks, settings-file status panel; Install now is recorded
  and saved before `InstallScreen::begin`), `ui/settings.rs` (Settings), `ui/prefs.rs`
  (preferences applied to running work, taskbar), `ui/limit.rs` (`LimitEditor`, shared
  by Settings, Download, Share), `ui/library.rs` (Library, refresh on a job),
  `ui/update.rs` (owner update after a patch, part of Prepare: `Screen::Update`, entered
  from Library's Review game update; plain side in `updating.rs`: `prepare`, `review`,
  `record_refusal`, `combined_rules`, `new_copy_folder`, `can_stop`); plain
  `attention.rs` (`FinishWatch`: when a long job's end flashes) and `drafts.rs` (typed
  limits and connections). Tests:
  `tests/e2e.rs` (127.0.0.1 only), `tests/ui.rs` (egui_kittest; ignored `screenshots`,
  `TENFOLD_SHOTS=<dir>`), `tests/ui_expansion.rs` (the newer screens; ignored
  `expansion_screenshots`, fixtures in a temp dir or `TENFOLD_SHOTS_BASE`),
  `tests/ui_patch.rs` (estimates, reuse, owner update; ignored `patch_screenshots`). Env overrides `TENFOLD_APP_SETTINGS|STEAM|DOWNLOADS`. Release exe:
  `tools/dist-app.ps1` (static CRT, baseline x86-64, `dist/`).
- `crates/tenfold-store/src/reader.rs` – reader-thread pool (`TENFOLD_READERS`, default 16): deep-queue
  unbuffered reads of up to 8 MiB that overlap with decode; used by `ReadMode::Direct`.
- `crates/tenfold/` – CLI: `ingest [--exclude pat --order-file list --hot-codec lz4 --hot-block-kib 256]`,
  `repack --exclude`, `restore --resume`, `verify`, `manifest [--check]`, `fetch <url> <dir>`,
  `serve <store> [--token --bind --public-url --file N=P --keep-awake]` (`src/keep_awake.rs`)
  (progress line on stderr: `src/progress_line.rs`),
  (hot tier: `Writer::with_hot_tier`, `repack::repack_tiered`), `repack <src> <dst> [--codec
  tfz:6 --block-kib 16384]`, `stats [--dedup]`, `trace <procmon.csv> --root <dir>`
  (see `docs/trace.md`), `restore`, `bench`, `gauge` (`src/gauge.rs`:
  disk/memory/codec limits + roofline = min(disk*ratio, decode all-core, memcpy)),
  `replay <trace> --root <dir> [--unbuffered --threads N --json f]` (`src/replay.rs`: same
  code for native folder and mount) and `drop-cache` (`src/replay/drop_cache.rs`, elevated,
  Windows). Cold/warm protocol: `docs/measuring.md`.
- `crates/tenfold-mount/` – WinFsp mount (see `docs/mount.md`). Library, testable without
  the driver: `blocks.rs` (shared decoded-block cache, background workers, prewarm,
  load-order read-ahead, unmount counters; lock order `inflight` then `cache`; transformed
  files read per texture region: cached region tables, byte-capped region LRU of once-cells,
  whole-file fallback without a table), `hot.rs` (trace to ordered hot block list),
  `trace.rs` (`--trace`: 64 KiB pages, each logged once),
  `oscache.rs` (`--kernel-cache` decision: WinFsp caches only with FileInfoTimeout = u32::MAX,
  off with `--trace`; `--writable` opens set WinFsp `DisableCache` via `uncached_open` in
  `fs.rs`; `--prewarm-os` read plan and runner (one thread, trace order); `--open-ahead`:
  `open_list` + `open_ahead` on `run_parallel` threads; `Settle`, the settled line).
  `fs.rs` is the WinFsp glue and has no tests: check it with the smoke test in `docs/mount.md`.
  Building it needs the MSVC toolchain and `LIBCLANG_PATH` (winfsp-sys runs bindgen).
- `crates/tenfold-probe/` – read-only compressibility survey; `--every N` samples.
- Corrupt-input hardening: `fuzz/` (libFuzzer targets; bodies in `fuzz/src/lib.rs`, shared
  with `crates/tenfold-store/tests/fuzz_corrupt.rs`, a deterministic mutator fuzzer with a
  short `fuzz_smoke` test and an `#[ignore]` `fuzz_long`), `tests/properties.rs` (proptest),
  `tests/hostile_store.rs`. Decoders must return Err, never panic, hang or allocate from a
  header unchecked. How to run the long fuzzers: `CONTRIBUTING.md`. CI: `.github/workflows/ci.yml`.
- `docs/architecture.md` – speed model, components, roadmap M1-M7.
- `docs/research-plan.md` – hypotheses H1-H5. `results/` – published runs only.

## Benchmark rules

- Put a bench store on the same drive type as the source, or the SPEED ratio is meaningless.
- Heavy benchmarks (all threads, full disk) only when the user says go.

## Verify

```sh
cargo fmt --all -- --check
cargo clippy --release --all-targets -- -D warnings
cargo test --release
```
