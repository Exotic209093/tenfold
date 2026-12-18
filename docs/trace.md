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
shared by an early and a late file is stored where it is first seen.
