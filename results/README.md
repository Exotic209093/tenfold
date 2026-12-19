# Results

Published `tenfold-probe` runs. One JSON file per run, plus one line here.

| File | Machine / data | Logical size | Notes |
| --- | --- | --- | --- |
| [ark-ase-sample-every50.json](ark-ase-sample-every50.json) | ARK: Survival Evolved install (428 GB), every 50th file, 8.4 GB measured | 8.4 GB | `tenfold-probe --every 50 --max-file-mib 256`; dedup across files understated by sampling. dedup+zstd 3.65x |

- `dwarfs-ark-sample.md`: tenfold against DwarFS 0.15.10 and 7-Zip on a 5.24 GB sample of
  the same install (pack size, pack time, extract time, every extract verified). One run
  per setting; mounted read speed not measured.
- `corpora.md`: tfz vs lz4/zstd on Silesia and enwik8 (`tenfold corpus-bench`), single core.
- `dictionaries.md`: held-out gain from trained dictionaries on small blocks (`tenfold dict-bench`).
