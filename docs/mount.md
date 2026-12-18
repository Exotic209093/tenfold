# `tenfold-mount`: serving a store as a drive

`tenfold-mount <store> <mount point>` serves a store read-only through WinFsp (Windows,
WinFsp installed). Files decode on demand through one shared cache of decoded blocks.
Press Ctrl+C to unmount; the counters below are printed then.

The code is split in two. `crates/tenfold-mount/src/fs.rs` is the WinFsp glue (Windows
only). The library part (`blocks.rs`, `hot.rs`, `trace.rs`) has the block cache,
prewarm, read-ahead and trace logic, and its unit tests run on any platform against
small stores built in temp directories.

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--writable <path>=<folder>` | none | Map a folder inside the mount to a real, writable folder (game saves). Repeatable. Its files are always opened uncached (below). |
| `--extra-file <path>=<text>` | none | Extra in-memory read-only file. Repeatable. |
| `--cache-mib N` | 2048 | Shared decoded-block cache. |
| `--file-cache-mib N` | 1024 | Cache of decoded texture mips of files stored with the Unreal texture transform (and of whole decoded files for packages without a region table). |
| `--trace <file>` | off | Append the byte ranges served, in first-read order (below). |
| `--prewarm <file>` | off | Trace to prewarm from at mount (below). |
| `--prewarm-mib N` | half of `--cache-mib` | Decoded bytes prewarm may put in the cache. Capped at `--cache-mib`. |
| `--prefetch-mib N` | 4096 | Compressed bytes of hot blocks past the prewarm budget to page in (0 = off). |
| `--bg-threads N` | a quarter of the logical cores, 2 to 4 | Background decode threads (prewarm and read-ahead). |
| `--readahead-blocks N` | 32 | Load-order read-ahead window, in hot-list blocks (0 = off). |
| `--kernel-cache true\|false` | true | Let the Windows cache manager cache store files (below). Forced off by `--trace`. |
| `--prewarm-os N` | off | With `--prewarm` and the kernel cache: after prewarm, read up to N MiB of the traced ranges through the volume, into the Windows cache (below). |
| `--open-ahead N` | half the logical cores, 2 to 8 | With `--prewarm`: open every traced file once through the volume on N threads, so the on-access scanner checks it before the program does (0 = off; below). |
| `--verbose` | off | Print each block decode, and the counters once the prewarm thread has finished paging in. |

## `--trace`: recording what a program reads

Every read of a store file is logged at 64 KiB page granularity. The read's pages
(clamped to the file size) that were not logged before for that file are written as
`path<TAB>offset<TAB>length` lines, consecutive new pages of one read coalesced into one
line. Each (file, page) is logged once, so lines are in first-read order. The offsets
are the ones the program asked for, also for files stored with the texture transform.
The line format is `tenfold_store::order::trace_line`, and `parse_trace` reads it back.

The file is opened for append, so several runs can be recorded into one file. Lines
are written with one write per read and flushed at once: a killed game or mount loses
nothing already logged. After warm-up nearly every read hits pages that are already
logged, and then the trace costs one lock and a hash lookup per read.

The trace records what reaches the mount, not what one program asked for:

- **Every process.** Reads by other processes are logged too. With Windows Defender
  real-time protection on, merely opening a file on the mount makes the scanner read
  its first page and its last pages, so a trace holds head and tail pages of every
  file the program opened, even files it never read.
- **Widened reads.** Buffered reads arrive as the Windows cache manager issues them:
  in larger units and with its own read-ahead, so the logged pages are a superset of
  the bytes requested. Unbuffered reads (FILE_FLAG_NO_BUFFERING) arrive sector-aligned
  (4 KiB), which stays inside the same 64 KiB pages.

## `--prewarm`: decoding the load before it is asked for

At mount, a background thread reads the trace (at most 256 MiB; a bad or missing file
is reported and the mount carries on without prewarm) and resolves it to the **hot
list**: the store blocks the traced reads need, in first-use order, each block once.

- Paths match case-insensitively, like the mount's own name lookup. Lines naming no
  file, and ranges that are empty or start past the end of the file, are skipped and
  counted. A line without a range means the whole file.
- A range maps to the chunks it overlaps (through the file's chunk starts) and the
  chunks to their blocks.
- For a file stored with the Unreal texture transform (`FileEntry.transform != 0`),
  the mount undoes the transform one whole texture mip (region) at a time (see below).
  So a range also needs the full extent of every region it overlaps
  (`unreal::transform::read_extent`, the same rule as the ingest hot pass). Building a
  file's region table reads its header and texture exports; this runs on
  `--bg-threads` threads before the hot list is built, and those blocks land in the
  cache (counted as prewarm). A file whose table cannot be built is read whole, so any
  range of it puts every block of the file on the hot list.

The background workers then decode the hot list in order into the shared cache, until
the decoded size of the leading hot blocks would exceed `--prewarm-mib`. The mount does
not wait: the program can start reading at once.

**Budget.** The default is half the block cache. Prewarmed blocks are the oldest
entries in a least-recently-used cache, so if prewarm filled the whole cache, the
program's first own misses would evict warmed blocks it has not reached yet. The other
half holds the program's reads outside the trace and the read-ahead window.

**Past the budget.** `Store::decode_block` reads compressed bytes through the pack
memory maps. So after the hot list is installed, the prewarm thread walks it in order
and touches the compressed bytes (one byte per 4 KiB page) of every hot block not yet
decoded, up to `--prefetch-mib` of compressed data. A later decode of those blocks
finds its input in the OS page cache instead of waiting on the disk. The walk starts
at the front of the list, so it also runs ahead of the prewarm decoders.

**Threads.** One pool of `--bg-threads` workers does prewarm and read-ahead. Queued
read-ahead goes first, because it follows where the program is now. The default leaves
at least three quarters of the cores to the program.

## `--kernel-cache`: letting Windows cache the volume

WinFsp marks a file cacheable (`FO_CACHE_SUPPORTED`, so cached reads and fast I/O are
served in the kernel and never reach this process) only when all three hold (WinFsp
`src/sys/create.c`, `FspFsvolCreateComplete`):

- the volume's `FileInfoTimeout` is `FspTimeoutInfinity32` (`u32::MAX`; the `winfsp`
  crate's `file_info_timeout` documents `u32::MAX` as enabling the cache manager);
- the open is not unbuffered (`FILE_NO_INTERMEDIATE_BUFFERING`);
- the open response does not set `DisableCache`. The user-mode WinFsp API never sets
  it itself, but an Open or Create handler can: `FspFileSystemGetOperationContext()`
  returns the dispatcher thread's request and response, and the response is zeroed per
  request (`src/dll/fs.c`). The mount sets it for every `--writable` open (`uncached_open`
  in `fs.rs`).

`FileInfoTimeout` also covers file, volume, directory and security information
(`fsctl.h`). The separate `VolumeInfoTimeout`, `DirInfoTimeout`, `SecurityTimeout`,
`StreamInfoTimeout` and `EaTimeout` apply only with their `*TimeoutValid` bits set,
which the crate's setters do not set; unset, they follow `FileInfoTimeout`, so one
infinite timeout covers them all. That is correct for the store: it never changes
while mounted.

With `--kernel-cache true` (the default) the timeout is infinite; otherwise it is
1000 ms and every read is a round trip into this process. Kernel caching is forced off
**with `--trace`**: the cache manager reads ahead and serves repeat reads itself, so the
trace would log its fetches instead of the program's reads.

**`--writable` files are opened uncached, the rest of the volume stays cached.**
Passthrough files are real files that change. Cached (WinFsp 2.2), a file written
through the mount was write-behind (right after close the real file held zeros of the
new size until the lazy writer ran), and changes made outside the mount were not seen
through it, even after reopening; `FlushAndPurgeOnCleanup` fixed only the first. With
`DisableCache` on their opens, both are gone: writes reach the real file before the
write call returns, a native rewrite (same size, longer, shorter), create or delete
shows through the mount, and a handle held open through the mount reads data appended
natively. Rename, `os.replace` (temp file then replace), append, mkdir, recursive
listing by `cmd dir` and `Get-ChildItem`, and deletes work as in a native folder, while a
second replay of store files in the same session never reaches this process.

Rejected alternative, a link: presenting each writable folder as a reparse point
(`ReparsePoints` volume flag; a junction or absolute symbolic link to the real folder,
served by `GetReparsePointByName`) kept the kernel cache on and passed create, write,
read and native-change checks, but every rename inside the folder by full path
(`MoveFileEx`, `os.rename`, `os.replace`, `SetFileInformationByHandle` with a full
target) failed with `ERROR_NOT_SAME_DEVICE`. The I/O manager opens the rename target's
directory with a kernel-mode open; WinFsp skips the access check for kernel-mode opens
that ask for no security descriptor (`FspAccessCheckEx`, `src/dll/security.c`), so that
open is never reparsed and lands on the mount while the source file is on the real
volume. An Open handler cannot answer with a reparse instead. A native NTFS junction to
another volume does not have the problem, so it is specific to reparse points served by
WinFsp. Save-file code that writes a temp file and renames it would break, so the link
was not shipped.

Consequences:

- **Memory is held twice**: decoded blocks in this process's block cache, and the same
  bytes in the Windows cache (standby list) for files read through the volume. The block
  cache default is unchanged.
- **Counters see only reads that reach this process.** A read the Windows cache serves
  is not counted as a foreground read, hit or miss; the cache manager's own reads (with
  read-ahead) are.
- Unbuffered opens (`FILE_FLAG_NO_BUFFERING`, `replay --unbuffered`) bypass the Windows
  cache and always reach this process.
- The Windows cache for a file outlives its handles: a file closed and reopened in the
  same mount session is still served from it.

## `--prewarm-os`: prewarming the Windows cache

With `--prewarm <trace>` and the kernel cache on, `--prewarm-os N` reads the traced
ranges through the mounted volume itself once prewarm has decoded the blocks within its
budget: in trace order, each range clamped to its file, bytes already read skipped,
pieces of at most 1 MiB, up to N MiB. The data then sits in the Windows cache, and the
program's reads of it never leave the kernel. It is skipped (with a message) when the
kernel cache is off.

The reads run on their own thread, started after the WinFsp dispatcher, never on a
dispatcher thread, and hold none of the mount's locks while they wait: to the dispatcher
they are reads from another program. Ctrl+C stops the thread between reads and joins
it before the dispatcher stops, so a read in flight completes. Files are opened one at a
time and closed after their reads; the cache outlives the handle. Running
`tenfold replay <trace> --root <mount>` after mounting does the same job from outside.

The reads stay on one thread, in trace order. Measured on a synthetic set, four threads
did not finish them sooner, and when the program started before they finished its opens
took longer: it needs the earliest data first, which trace order gives it.

## `--open-ahead`: paying the scanner's first-open cost at mount

The first open of each file on a fresh mount waits for the on-access scanner (below,
"The cost of first opens"); later opens in the same session do not, even after the handle
was closed. With `--prewarm <trace>`, open-ahead opens each file of the trace once, in
order of first touch, on `--open-ahead N` threads of its own, and closes it again. The
opens mostly wait on the scanner, so threads overlap them: on a synthetic set of a few
thousand traced files the opens took several times longer on one thread than on the
default, and four times the default gained little more. The program's own first opens
afterwards cost about as much as repeat opens.

- It starts once the volume is mounted, **alongside** the block prewarm, not after it.
  The scanner's head and tail reads decode the blocks they touch either way; waiting
  for prewarm first only made the mount settle later.
- It is separate from `--prewarm-os` and needs no memory budget: it works with
  `--prewarm-os 0`, when memory is short, and with the kernel cache off (the scanner's
  verdict does not depend on the kernel cache; measured, the opens still paid off).
- It does not run with `--trace`: the trace must hold the program's opens and reads,
  not the scanner's reads caused by the mount itself.
- Same rules as `--prewarm-os`: own threads, never a dispatcher thread, no mount lock
  held while an open waits; Ctrl+C stops it between files and joins it before the
  dispatcher stops.
- A program image the scanner has never seen before (a freshly built or updated
  executable) was observed to get no benefit for its first minutes: its first opens were
  scanned again, as if open-ahead had not run. Later runs of the same image benefited.

## The settled line

With `--prewarm`, the mount prints one line once the block prewarm, open-ahead and
`--prewarm-os` (those that run) have all finished:

```
settled: <seconds> s after mount; prewarm is done, starting the program now gets its full benefit
```

A launcher can wait for this line before starting the program. A phase that cannot use
its trace finishes at once, so a bad trace still settles. The unmount report repeats the
time, or `settled: no` when unmounted before then.

## Read-ahead

- **Along the load order.** When a foreground read needs the block at hot-list
  position p, the hot blocks at p+1..=p+N (N = `--readahead-blocks`) that are not
  cached, being decoded or already queued are queued for the workers. A hot set larger
  than the prewarm budget then streams ahead of the program instead of being decoded
  on its reads. Repeated reads inside one block scan the window once.
- **Per file.** For blocks outside the hot list, a read queues the next 3 blocks of the
  same file, as before.

## Cache, claims and locking

A block being decoded is *claimed* (`inflight`). A reader that needs a claimed block
waits for that decode instead of decoding it twice. Background jobs are claimed only
when a worker starts them, never when queued: a foreground read of a queued block
claims and decodes it itself, and the worker later skips it. So a foreground read never
waits behind queued work for other blocks. Where two locks are held, the order is
`inflight`, then `cache`; the job queue lock is never held with another.

## Files stored with the Unreal texture transform

With `--unreal`, a package's end-of-file BCn texture mips are stored as byte planes,
each mip (a *region*) in place and invertible on its own. The first read of such a file
builds its region table once (`unreal::transform::region_table_from`, cached per file):
it reads the summary, the header and the payload of each `Texture2D` export through the
block cache, never bulk data. A read is then served piece by piece: bytes outside every
region straight from the blocks, and for each region it overlaps, that region decoded
whole (its stored bytes read through the block cache, then inverted) and the requested
part copied. Decoded regions stay in a least-recently-used cache capped at
`--file-cache-mib`, so sequential reads through a large mip decode it once. A region
decodes in a once-cell: concurrent first reads of it wait for one decode, and a failed
decode is dropped so a later read retries. The region cache and table locks are never
held together with another lock, and no lock is held while a region decodes.

If the table cannot be built (a read error, or a package whose tables are not inside
its declared header), the file falls back to the old rule: reads inside its untouched
prefix come from the blocks, any other read decodes the whole file into a separate
whole-file cache, also capped at `--file-cache-mib`. Whole-file decodes take their
blocks from the shared cache when every block is cached (for example after prewarm),
and otherwise read the packs with the store's parallel reader.

Which regions a read overlaps is decided on the range that reaches the mount, not on
what the program asked for. Buffered reads arrive in cache-manager units (often 64 KiB
or more), unbuffered ones sector-aligned (4 KiB), and an on-access virus scanner reads
the tail of each file it sees opened. So a program's small header read can still decode
the first mips of a package whose header is shorter than those units, and a scanner
decodes the mips at the end of each package it sees opened. For a file without a region
table the same reads decode the whole file.

## The cost of first opens (on-access scanning)

The first open of each file in a mount session is much slower than a native open; later
opens of the same file in that session cost about as much as native ones. The cost is
on-access virus scanning, not the mount's own open path. How this was established, without
changing any security setting:

- **Who reads.** Opening a file without reading it still produces reads on the mount:
  the head of the file and its last pieces, once per file and session. Logging the
  process ID of every open (`FspFileSystemOperationProcessId`) showed only the opening
  program; the extra reads arrive inside its `CreateFile` as paging I/O, which is how a
  minifilter scans in the create path. `fltmc instances -v <drive>` lists the filters
  on a mounted volume: on Windows 11 with Defender these are UCPD, WdFilter (Defender,
  in the anti-virus altitude band), bfs and FileInfo, and only WdFilter reads file
  content.
- **Repeat opens.** Reopening the same files in the same session is cheap and produces
  no reads: Defender caches its verdict per file for the life of the volume.
- **Across a remount.** Every file pays again after a remount: the verdicts go with the
  volume. Native files on NTFS that were opened before stay cheap, even after the
  Windows cache is dropped.
- **Volume identity.** WinFsp leaves the volume serial number at 0 unless it is set,
  and the mount reports mount time as every store file's time. Setting a fixed serial
  number and volume creation time, and fixed file times, made no difference: the
  verdicts still did not survive a remount.
- **Decode share.** Part of the cost is the mount's own: the scanner's head and tail
  reads decode the blocks they touch, which is usually a block nobody else needs yet.
  With those blocks already decoded (a `--prewarm` trace recorded through the mount
  holds the scanner's reads too) the first opens got faster but stayed far slower than
  native: the rest is the scan.

What would remove or hide the cost, and what each option costs in protection (the
choice is the user's; the mount changes nothing):

| Option | Effect on the cost | Protection given up |
| --- | --- | --- |
| Do nothing | Every first open per session pays the scan | None |
| `--prewarm <trace>` recorded through the mount | Removes the decode share of the scanner's reads | None |
| Open the files ahead of the program (`--open-ahead`, on by default with `--prewarm`) | Moves the scans to mount time, overlapped on several threads | None: every file is still scanned once per session |
| Defender exclusion of the mount path | Removes the scan on the mount | Nothing under that path is scanned on open or on execution. The store's files are byte-identical (BLAKE3-verified) to the files ingested, which real-time protection scanned when ingest opened them, but never with signatures newer than that |
| Defender process exclusion for the program | Removes scans of files that program opens | Everything that program opens anywhere is unscanned, so a compromised or tampered program is not caught by on-access scanning |
| Defender performance mode | Not applicable: Microsoft documents it for Dev Drive (ReFS) volumes only | |

`open_s` from `tenfold replay` includes this scan on the mount, but not on native
NTFS files that Defender has already seen, so a cold mount and a cold native folder
differ in open time for this reason alone. See `measuring.md`.

## Counters printed at unmount

```
foreground reads: <reads> (<MiB>)
block cache: <hits> hits (<n> after waiting for a decode in flight), <misses> misses
blocks decoded: foreground <n> (<MiB>), read-ahead <n> (<MiB>), prewarm <n> (<MiB>), errors <n>
prewarm: hot list <n> blocks (<MiB>), <n> within budget, <seconds | not finished>; paged in <n> more (<MiB> compressed)
         (or "prewarm: off (no hot list)" without --prewarm, or before the hot list is ready)
texture regions: <n> decoded (<MiB>), <n> cache hits (<n> after waiting for a decode in flight), errors <n>; region tables for <n> files, <n> files without one
whole-file decodes: <n> (<MiB>), <n> from cached blocks
open-ahead: <n> of <n> files opened on <n> threads, <seconds | not finished>, errors <n>
prewarm-os: <reads> reads, <MiB> of <MiB> planned read through the volume, <seconds | not finished>, errors <n>
settled: <seconds> s after mount   (or "settled: no (unmounted before prewarm finished)")
```

The open-ahead and prewarm-os lines appear only when those run (each is also printed
when it finishes); the settled line only with `--prewarm`. With the kernel cache on, every counter covers only reads that reached this
process (see `--kernel-cache`).

- **foreground reads**: read requests for store files and the bytes returned.
- **hits / misses**: block lookups by foreground reads. A hit was served from the
  cache, possibly after waiting for a background decode that was already running. A
  miss was decoded on the reading thread: this is the latency the program felt.
- **blocks decoded**: decodes by origin. Foreground equals misses. Read-ahead covers
  both per-file and load-order read-ahead. Prewarm includes the blocks decoded to build
  region tables for the hot list.
- **prewarm**: hot-list size, how many leading blocks fit the budget, and the time
  from the hot list being ready to the last budgeted block being done. "Paged in" is
  the compressed-byte touch: every hot block not yet cached when the walk reaches it,
  which can include blocks within the budget that the decoders had not reached yet.
- **texture regions**: mips of transformed files decoded (stored bytes read and the
  transform undone) and their size, lookups served from the region cache (some after
  waiting for another reader's decode), failed decodes, and how many files got a region
  table or fell back to whole-file reads.
- **whole-file decodes**: transformed files without a region table decoded whole, and
  how many of those were assembled from cached blocks.

Nothing is printed per read unless `--verbose` is set.

## Typical use

```sh
# 1. Record: mount with a trace, start the game, reach the menu, quit, Ctrl+C.
tenfold-mount store T: --trace load.trace
#    (--trace turns the kernel cache off, so the trace holds the game's own reads.)
# 2. Play from the store with prewarm along the recorded load, the traced files opened
#    ahead (default) and the traced data already in the Windows cache. Start the game
#    once the mount prints its settled line.
tenfold-mount store T: --prewarm load.trace --prewarm-os 1024
```

The same trace feeds `tenfold ingest`, which can place the traced ranges at the front
of the store in trace order (see `trace.md`), so prewarm and read-ahead read the packs
mostly sequentially.
