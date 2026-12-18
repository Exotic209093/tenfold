# Access-order packing and `tenfold trace`

`tenfold ingest --order-file <list.txt>` packs files in the order listed (one path
relative to the source folder per line, `/` or `\`, blank lines ignored). Files not
listed follow in the normal `--order` order. Matching is exact first, then ASCII
case-insensitive. Paths in the list that match no file are counted and reported.

If the list is a recorded game-load sequence, the files that load needs sit next to each
other in the packs, so loading becomes one mostly sequential read instead of many seeks.
Repacking keeps file order, so the order survives `tenfold repack`.

## Recording a load sequence with Process Monitor

1. Start Process Monitor (Sysinternals). Add a filter: `Process Name is ShooterGame.exe`
   (or the game's exe). Optionally add `Operation is ReadFile` and `Operation is
   CreateFile` includes; the parser ignores other operations anyway.
2. Clear the log, start the game, and do the load you want to speed up (menu to
   in-game, map load). Stop capture.
3. File > Save, format CSV, "All events" or "Events displayed using current filter".
   The export must contain the `Operation` and `Path` columns (they are on by default).
4. Convert the export to an order file:

```sh
tenfold trace procmon.csv --root "D:\Games\ARK" --out load-order.txt
```

`--root` is the game folder. Only `ReadFile` and `CreateFile` rows under it are kept, as
paths relative to it, deduplicated, in first-seen order. Directories and files that
do not exist in the source folder are harmless: they simply do not match.

5. Ingest with the list:

```sh
tenfold ingest "D:\Games\ARK" store --order-file load-order.txt --order path
```

Notes: the first open of a file is its position in the list, so large pak files that are
opened early but read throughout sit early in the store. Dedup is by content, so a chunk
shared by an early and a late file is stored where it is first seen. Byte-range traces
(below) avoid putting whole large files at the front.

## Byte-range traces

A trace line may name a byte range of a file instead of the whole file:

```text
path<TAB>offset<TAB>length
```

Offset and length are decimal bytes. Lines are in the order the data was first read and
are not merged: a path may appear many times, and ranges may overlap or repeat. A line
whose range fields are missing or malformed (or length 0) means the whole file, so a
plain list of paths is a trace of whole files. `order::parse_trace` reads this format and
`order::trace_line` writes it.

### What ingest does with ranges

`tenfold ingest --order-file trace.txt` behaves exactly as with a plain list when no line
has a range. When some line has one, ingest first runs a hot pass
(`Writer::add_hot_files`), then the normal pass:

1. Hot pass. For each trace line, in order, the chunks of that file overlapping the range
   (all chunks for a whole-file line; ranges past the end of the file are clamped) are
   stored, unless already stored. No file entries are created here. Hot data is therefore
   laid out in first-read order across files (header of A, header of B, body of A), and
   the open block is sealed at the end, so the hot data is a contiguous run of blocks at
   the start of the store.
2. Normal pass. All files are added as before: listed files first in first-listed order,
   then the rest in `--order` order. Chunks already stored by the hot pass are only
   referenced, so each file's entry points into the hot blocks for its hot parts and into
   later blocks for the rest. The index format does not change.

The order is exact whatever the batch size (`WriteOptions::batch_bytes`). Memory stays bounded: the hot pass reads
and chunks traced files in parallel batches (like the normal pass) and keeps only their
chunk lists, then fetches the hot chunks in batches of about the batch size, reading only
those byte ranges, and checks each against its planned BLAKE3 hash. A file that changes
during ingest is an error. Traced files are therefore read twice, plus their hot ranges.

With `--unreal`, a transformed texture package differs from the original only inside
its rewritten texture mips (its *regions*, `unreal::transform::region_table`), and the
mount undoes the transform one whole region at a time. So a range of a transformed file
is widened to the full extent of every region it overlaps
(`unreal::transform::read_extent`, the same function the mount's hot list uses), and
its chunks are hot from that line on; offsets outside regions map 1:1. A line without a
range still means the whole file. If a transformed file's region table cannot be built
(`region_table_head` fails, for example a package whose tables lie past its declared
header), the mount reads it whole, so any range makes the whole file hot.

The report prints a `hot:` line: trace lines matched, paths not found, hot bytes before
and after compression, and the number of hot blocks.

### Repack

`tenfold repack src dst --order-file trace.txt` runs the same hot pass against the
source store (`repack::repack_hot`), then rewrites every file in the source order. The
hot layout of a store is not recorded in it, so pass the trace again to keep it when
repacking; without `--order-file` the data is laid out file by file. A plain path list
puts the listed files first, whole.

### Ranges from Process Monitor

```sh
tenfold trace procmon.csv --root "D:\Games\ARK" --ranges --out load-trace.txt
```

With `--ranges`, only `ReadFile` rows are used, and the offset and length come from the
`Detail` column, which reads like `Offset: 1,234, Length: 4,096, I/O Flags: Non-cached,
Paging I/O, Priority: Normal` (the digit grouping follows the system locale, for example
`2.097.152`; any grouping is accepted). Each read is rounded out to 64 KiB pages, each
(file, page) is written once in first-seen order, and pages that directly continue the
previous line's file and range extend that line. Files are compared case-insensitively.
The export must include the `Detail` column (on by default); without it, or if no
`ReadFile` row has a readable offset and length, the command fails. Without `--ranges`
the output is the whole-file list described above.

### Hot tier

The hot pass can use its own codec and block size:

```sh
tenfold ingest "D:\Games\ARK" store --codec tfz:6 --block-kib 4096 \
  --order-file load-trace.txt --hot-codec lz4 --hot-block-kib 256
```

`--hot-codec` and `--hot-block-kib` apply to the blocks the hot pass writes; everything
after it keeps `--codec` and `--block-kib`. `repack` takes the same two options
(`repack::repack_tiered`). Each block records its codec, so the store format does not
change and any reader opens a tiered store. The trade: a fast codec and small blocks
make the hot set quicker to decode and make a small read decode less, at the cost of a
weaker ratio on the hot set only. Whether that is a net gain depends on how large the
hot set is, so measure both ways (`measuring.md`). Without these options the hot pass
uses the store's codec and block size.
