# Measuring load speed: native folder against the mount

This is the protocol for comparing game loading from a native install with loading
through the tenfold mount. It exists because earlier figures were not comparable: the
native numbers were taken with a warm OS file cache, and the only replay read whole
files although the game reads small parts of most of them.

The tools:

- `tenfold replay <trace> --root <dir>` reads a recorded read sequence from a folder.
  The folder can be the native install or the mounted drive; both go through the same
  code, so the numbers compare.
- `tenfold drop-cache` empties the Windows file cache so the next reads come from disk.
  It needs an elevated terminal.

The rule from `architecture.md` applies throughout: report warm-cache and cold-cache
numbers separately and never mix them in one figure.

## What "cold" means

A cold run is one where no data the run needs is in any memory cache, so every read
goes to the drive.

**Native folder.** The only cache is the Windows file cache (the system cache working
set plus the standby list). Get there with either:

- `tenfold drop-cache` from an elevated terminal, or
- a reboot (then wait a minute or two for start-up activity to settle; SysMain/
  Superfetch may preload files, so drop-cache after a reboot is the safer choice).

**Mount.** There are two caches, and both must be empty:

1. The mount's own decoded-block cache (and its whole-file texture cache) live in the
   mount process. Unmount and mount again to empty them.
2. The store's pack files are memory-mapped by the mount, so their pages sit in the
   Windows file cache like any other file and survive a remount. After the remount,
   or between unmount and mount, run `tenfold drop-cache`.

Order for a cold mount run:

1. Unmount (stop the `tenfold-mount` process).
2. `tenfold drop-cache` (elevated).
3. Mount again: `tenfold-mount <store> T:` (plus the usual `--writable` options).
4. Run the measurement immediately.

Drop-cache does not touch pages that a running process has mapped in its working
set. That is why the mount must be stopped first, and why other programs that have
the game files open (a launcher, an indexer, a previous replay) should be closed.

`replay --unbuffered` opens files with FILE_FLAG_NO_BUFFERING, which keeps the replay's
own reads out of the Windows cache. On the native folder that makes repeated cold
runs possible without dropping the cache each time, but only for data that was not
already cached. On the mount it only bypasses the cache above the file system: the
mount's block cache and the cached pack pages are still used. So `--unbuffered` is
not a substitute for the cold steps above; use it in addition, so a cold replay does
not warm the cache for the next one.

## Recording a trace

A trace is a text file with one line per read, in the order the data was first read:
`path` (whole file) or `path<TAB>offset<TAB>length`, with paths relative to the game
folder. Record two traces, kept as separate files:

1. **launch**: from starting the game to the main menu.
2. **play**: a real session: load a save and move through the map for a few minutes.

When recording through the mount, start from a fresh mount: a read that Windows
serves from its cache above the file system never reaches the mount, so it would be
missing from the trace. Process Monitor sees requests before the cache, so it records
them either way. The mount's trace also holds reads by other processes (an on-access
virus scanner reads the head and tail of each file opened) and the cache manager's
widened reads (`mount.md`, `--trace`).

**Through the mount.** Mount with `--trace <file>`; the mount writes one range line
per 64 KiB page, each page once, in first-read order. Start the game from the mounted
drive, do the session, exit the game, then unmount. Use a fresh trace file for each of
the two sessions.

**Natively, with Process Monitor.** Record as described in `trace.md`, then convert
the CSV export with ranges kept:

```sh
tenfold trace procmon.csv --root "D:\Games\Game" --ranges --out launch.trace
```

The two methods give slightly different traces (page granularity against the game's
own request sizes). Use the same trace file for every replay you want to compare.

## Replaying

Run each case several times (at least three) and write down every run, not only the
best. A run that was disturbed (antivirus scan, update, other disk activity) is
repeated, not dropped silently.

Cold native:

```sh
tenfold drop-cache                       # elevated terminal
tenfold replay launch.trace --root "D:\Games\Game" --unbuffered --json native-cold-1.json
```

Cold mount:

```sh
# unmount, then:
tenfold drop-cache                       # elevated terminal
tenfold-mount <store> T:                 # in its own terminal
tenfold replay launch.trace --root T:\ --unbuffered --json mount-cold-1.json
```

Warm (both sides): run the same replay command twice without any cold step and
without `--unbuffered`, and record the second run.

Default is `--threads 1`, the serial case closest to a game loading on one thread.
`--threads 4` (or the game's observed concurrency) is a separate experiment and is
reported as such.

Write down, for each run, the report fields:

| Field | Meaning |
| --- | --- |
| `files` | distinct files opened |
| `opens` | successful opens (more than `files` if handles were closed under `--max-open`) |
| `reads` | read requests (one per piece of up to 1 MiB) |
| `bytes` | requested bytes, without alignment padding |
| `missing_files`, `skipped_touches` | trace paths that could not be opened, and the lines skipped for them |
| `read_errors` | touches abandoned after a read error; must be 0 for a valid run |
| `wall_s`, `mb_per_s` | elapsed time and requested MB (10^6 bytes) per second |
| `open_s` | time spent opening files, summed over threads; on a fresh mount it includes the on-access scan of each first open (`mount.md`, "The cost of first opens") |
| `read_p50_us` .. `read_max_us` | latency of single read requests |

Also record: cold or warm, buffered or `--unbuffered`, thread count, the trace file,
the store (codec, block size, ingest order), the drive of the store and of the native
folder, and the date. `files`, `reads` and `bytes` must be identical for native and
mount on the same trace; if they differ the store does not match the install and the
comparison is void.

## What replay does not capture

A replay measures the storage path only. It leaves out:

- **The game's CPU work** (decompressing its own formats, building shaders, running
  scripts). Part of launch time is this work, so replay wall time is not a launch
  time.
- **Read concurrency.** The game issues reads from several threads and overlaps them
  with work; replay with `--threads 1` issues one at a time.
- **Think time between reads.** The mount's read-ahead can use the gaps the game
  leaves; replay leaves none, so replay is pessimistic for read-ahead.

So launch to main menu still has to be timed by hand, cold, on both sides:

1. Make the side cold as above (native: drop-cache; mount: unmount, drop-cache,
   mount).
2. Start a stopwatch (or a screen recording with a visible clock) at the moment the
   game executable is launched, not at the launcher.
3. Stop when the main menu accepts input.
4. Repeat at least three times per side and report each time.

Report the hand-timed launch next to the replay numbers for the launch trace; neither
replaces the other.
