# Sharing a store

How to hand a compressed game to someone else, over a slow or unreliable connection,
so that they end up with the real files on their own machine. Every step checks
BLAKE3 hashes, and every long step can be interrupted and run again to continue.
The desktop app ([app.md](app.md)) does the same steps in a window.

1. Pack the game, leaving out personal files (`ingest --exclude`), or clean an
   existing store (`repack --exclude`).
2. Write the manifest (`manifest`).
3. Transfer the store folder: upload it to a web host (or `serve` it from your own
   computer) and `fetch` it, or copy it any other way and `manifest --check` it.
4. Restore real files (`restore --resume`).
5. Let the game's launcher verify its files.

## 1. Pack, leaving out personal files

A game folder often holds the owner's saves, settings and logs (for example an
Unreal game's `Saved` folder). Leave them out:

```sh
tenfold ingest "D:/Games/MyGame" "E:/share/mygame" --codec tfz:6 --block-kib 16384 \
    --exclude Saved --exclude "**/*.log"
```

`--exclude` takes a pattern and can be repeated. Patterns match the path relative to
the game folder, with `/` separators, from its start, ignoring ASCII case:

| Pattern | Leaves out |
| --- | --- |
| `Saved` | the top-level `Saved` folder and everything in it |
| `Game/Saved` | `Game/Saved` and everything in it |
| `**/Saved` | every folder named `Saved`, at any depth |
| `*.log` | `.log` files at the top level |
| `**/*.log` | `.log` files anywhere |
| `Movies/intro_??.bk2` | `?` is one character |

`*` and `?` never match `/`; a component that is exactly `**` matches any number of
folders. A pattern that matches a folder leaves out everything under it. `\` is read
as `/`. A malformed pattern (empty, `a//b`, `..`, `x**`) is an error. The command
prints how many files and bytes were left out.

### Cleaning an existing store

If a store already contains files that should not be shared, rewrite it without them;
the original files are not needed:

```sh
tenfold repack "E:/stores/mygame" "E:/share/mygame" --exclude Saved
```

`repack` reads every kept file from the source store, chunks and packs it again and
verifies the result, so data that only the excluded files held is not in the new
store's packs at all (not merely unreferenced). Data that an excluded file shares
byte for byte with a kept file stays, as part of the kept file. Trace lines
(`--order-file`) naming excluded files are ignored. Keep `--codec` and `--block-kib`
as the store was built (the defaults are `tfz:6` and 16 MiB blocks).

If `tenfold stats` on the source store prints an `unreal` line, it was built with the
texture transform: add `--unreal` to the repack, or those files are written plain and
the new store is larger. A store that is only ever restored, never mounted, can use a
slower, stronger level here, for example `--codec tfz:10`: the download gets smaller and
only the restore pays for it.

## 2. Write the manifest

```sh
tenfold manifest "E:/share/mygame"
```

This writes `manifest.json` into the store folder: a format version, totals, and for
each file that makes up the store (`index.bin`, the packs in use, the dictionaries)
its path, size and BLAKE3 hash. It leaves out `index.prev` and temporary files. All
files are hashed in parallel. Write it again after any change to the store
(`update`, `gc`): a stale manifest fails every check.

## 3a. Transfer through a web host, and fetch

Upload the whole store folder (including `manifest.json`) to any static web host or
object store that serves files over HTTP(S) and supports `Range` requests, which most
do. The receiver needs only the URL of `manifest.json`:

```sh
tenfold fetch https://files.example.org/mygame/manifest.json "D:/Downloads/mygame" --verify
```

- Files are fetched relative to the manifest URL (`.../mygame/packs/00000.pack`).
- Each file downloads to `<name>.part` and is renamed only after its size and BLAKE3
  match the manifest. Files already complete are skipped, so running the same
  command again continues an interrupted download, and a finished one downloads
  nothing.
- A dropped connection resumes with `Range: bytes=<n>-`. A connection that delivers
  nothing for `--stall-secs` (default 60) is dropped and resumed. After a failure the
  next attempt waits 1 s, doubling up to 60 s; `--retries` (default 10) failed
  attempts in a row without new data make a file give up. A server that ignores
  ranges, sends the wrong range, too many bytes or corrupt data costs a restart of
  that file, never a corrupt result.
- `--connections` (default 2) downloads several files at once.
- `--limit-kib <n>` caps the download at `n` KiB per second across all connections
  (default 0: no limit), for a line shared with others. Library users pass a
  `RateLimit` in `FetchOptions::limit` and can change it while the fetch runs; a
  change takes effect within about 0.3 s, and cancel stays as prompt as without a
  limit (the throttle sleeps in 50 ms slices).
- Redirects are followed, but never from `https` to `http`. The manifest is
  untrusted: it may only name `index.bin`, `packs/NNNNN.pack` and
  `dicts/NNNNN.dict`, and is limited to 16 MiB.
- At the end the manifest is saved into the folder and the store is opened;
  `--verify` also decodes every file of the store and checks its hash.

## 3a'. Or serve it from your own computer

Instead of a web host, the owner can serve the store folder directly to one friend:

```sh
tenfold serve "E:/share/mygame" --keep-awake --file tenfold.exe=C:/tools/tenfold.exe
```

It prints the command to give the friend, for example
`tenfold fetch http://127.0.0.1:8080/3f9c.../manifest.json <folder>`, and one line per
finished or aborted transfer (file, byte range, bytes sent, seconds, client address),
plus a total every minute. Ctrl+C stops it cleanly (a second Ctrl+C exits at once).

- **What it serves:** a small page with the fetch command, `manifest.json`, the files
  the manifest lists, and any `--file NAME=PATH` extras (for example the tenfold
  executable). Nothing else: requests are looked up in a fixed table built at
  start-up, never mapped onto the disk, and there are no folder listings. It refuses
  to start if `manifest.json` is missing or its sizes do not match the folder: run
  `tenfold manifest` first.
- **Token:** everything is under `/<token>/`, a random 128-bit token made at start-up;
  any other URL is a bare 404. The token changes every start, which breaks a friend's
  resume after a restart, so pass `--token <value>` (8+ letters, digits, `-`, `_`) to
  keep the same URL. `--no-token` turns it off (anyone who finds the address can
  download).
- **Reaching it:** it listens on `127.0.0.1:8080`, so only this computer can connect.
  Put a tunnel in front (a tunnel client on this machine that gives you a public
  `https://` address; pass that address as `--public-url` so the printed command uses
  it), or forward a router port and listen on all interfaces with `--bind
  0.0.0.0:8080`.
- **Security:** plain HTTP protects the files' integrity only through the manifest
  hashes (`fetch` rejects anything that does not match), not their privacy: anyone
  on the path can read the traffic and the token. Prefer a tunnel that adds HTTPS.
  The server is for a short-lived personal transfer, not a public mirror: stop it when
  the download is done. It accepts only GET and HEAD, single byte ranges (with
  `ETag`/`If-Range`, so a resumed download can never mix two versions of a file),
  limits connections (`--max-connections`, default 32), request size and header
  time, and never reads a request body.
- **Lineage:** if the store folder has a `lineage.json` that belongs to its manifest
  (the app writes one when it updates a copy after a game patch), it is served too, so
  the friend's app can prove that an earlier download is a predecessor of this copy and
  reuse its folder. It is not part of the manifest; without it nothing changes.
- **Upload speed:** `--limit-kib <n>` caps what the server sends at `n` KiB per
  second across all connections (default 0: no limit), so a share does not fill the
  owner's line. `ServeOptions::upload_limit` / `Server::upload_limit` change it while
  serving.
- **Sleep:** a computer that goes to sleep drops the transfer. `--keep-awake` asks
  Windows to stay awake while serving (the screen may still turn off). On other
  systems it prints that it is not supported: disable sleep yourself.

## 3b. Transfer any other way, and check

If the folder arrives by a sync client (Google Drive for Desktop, Dropbox, OneDrive),
a USB drive or a copy tool, check it against its manifest before using it:

```sh
tenfold manifest "D:/Synced/mygame" --check
```

It reports, by name, files that are **missing**, **incomplete** (shorter than listed,
locked or unreadable: typically still syncing, so wait and run the check again),
**corrupt** (wrong content or larger than listed), and **extra** files the manifest
does not list (harmless, for example `index.prev`). It exits non-zero unless every
listed file is present and correct, and then also opens the store. The manifest in
the folder is treated as untrusted, exactly as `fetch` treats a downloaded one.

## 4. Restore real files

```sh
tenfold restore "D:/Downloads/mygame" "D:/Games/MyGame" --resume
```

- Each file is written under `D:/Games/MyGame/.tenfold-restore/` and renamed into
  place only after it is complete, fsynced and its BLAKE3 matches, so an interrupted
  restore never leaves a file that looks finished but is not.
- With `--resume` the destination may already hold files: one already present with
  the right size and BLAKE3 is kept (it is hashed to check), anything else at a store
  path is replaced, and files that are not in the store are left alone. The command
  reports how many files were written, kept and replaced. Without `--resume` the
  destination must be empty.
- Large files are read in 32 MiB parts, so memory does not grow with file size
  (files stored with the `--unreal` transform are the exception: they are rebuilt
  whole).
- Nothing is written outside the destination: store paths are validated when the
  store opens, and a path through a symbolic link or junction inside the destination
  is refused.

## 5. Let the launcher verify

After restoring, use the game launcher's own "verify files" or "repair" function.
It checks the game against the publisher's records and fixes anything that differs,
for example files that were excluded or that changed with a game patch after the
store was made.

## Progress, cancel and the library

Every long step prints a progress line on stderr. The same operations are library
functions that take a `tenfold_store::Reporter` (progress snapshots and a
`cancelled()` query) and return an error recognised by `tenfold_store::is_cancelled`
when cancelled: `Writer::with_progress`, `Store::restore_with`,
`repack::verify_store_with`, `repack::repack_with`, and in `tenfold-share`
`write_manifest`, `check_store` and `fetch`; `serve::Server` runs until a stop flag is
set and reports transfers through `serve::ServeEvents`. A cancelled ingest never leaves a folder
that opens as a store; a cancelled restore leaves only complete files at real paths;
a cancelled fetch keeps its `.part` files for the next run.
