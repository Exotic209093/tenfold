# The tenfold app

`tenfold-app.exe` is a Windows desktop app for sharing a game you own with a friend:
you pack the game and share it from your PC; your friend downloads it and installs it
into their game library. It is a window over the same library calls the command line
uses (see [sharing.md](sharing.md)); it adds no storage logic of its own.

It is one file with nothing to install. It needs Windows 10 or 11 on x86-64 and runs
without the Visual C++ runtime. It is built with egui (eframe, wgpu renderer).

## The screens

The left side lists the screens in the order people use them: **Get a game**
(Download, Install), **Share a game** (Pack, Share) and **Check** (Verify). Each
screen has one main button. A dot next to a screen's name means work is running there.
Errors say in plain words what went wrong and what to do next; **Show details** shows
the raw error and **Copy details** copies it.

### Download (friend)

![Download screen while downloading](app-download.png)

- Paste the link you were sent. Either link works: the page link
  (`https://….trycloudflare.com/<token>/`) or the `manifest.json` link. Stray quotes,
  spaces or a whole sentence around the link are fine.
- **Check link** reads the file list and shows the download size, how much is already
  in the folder and the free space on that drive. It will not start without room.
- The folder defaults to `Downloads\tenfold\game-<id>` in your user folder; the id comes
  from the store, so the same game always goes to the same folder.
- While downloading it shows progress, speed and time left. **Pause** stops it;
  **Resume** continues from the bytes already on disk.
- Lost connection: it retries on its own, waiting 15 s, 30 s, 1 min, 2 min, 4 min, then
  every 5 min, and shows the countdown with a **Try now** button.
- Closing the app keeps the download: next time the app opens, it checks the link again
  and continues (or stays paused if you paused it).
- When all files are in, it checks every file against the list. **Next: Install** goes
  on with that folder.

### Install (friend)

- Choose the downloaded folder and the folder to install into.
- If Steam is installed, the app reads Steam's own records (the registry entry for the
  Steam folder, `steamapps/libraryfolders.vdf` and each library's `appmanifest_*.acf`)
  and, when the game's top-level folder matches an installed game, fills in that game's
  folder (`<library>\steamapps\common\<installdir>`). A list of Steam games lets you
  pick another one. It never guesses paths.
- It shows the game's full size against the free space (with a margin) and refuses to
  start without room. Files already there that match are kept, so a stopped install
  continues where it left off.
- At the end it says what was written and what to do next: let Steam (Properties →
  Installed Files → Verify integrity of game files) or the game's launcher check the
  files. It then offers to delete the downloaded copy; it never does so unless you
  confirm.

### Pack (owner)

![Pack screen while packing](app-pack.png)

- Choose the game folder and a new, empty store folder (it defaults to
  `Documents\tenfold\<game>`). The game folder is only read.
- **Leave out**: one pattern per line, as in [sharing.md](sharing.md#1-pack-leaving-out-personal-files).
  The app suggests folders and files that should not go to someone else (an Unreal
  `Saved` folder, logs, crash dumps, caches) with **Add** buttons and their sizes.
- **Size or speed**:

  | Choice | Codec | Cost |
  | --- | --- | --- |
  | Fast | zstd level 3 | quickest to pack, biggest download |
  | Balanced (recommended) | tfz level 6 | packing takes many times longer than Fast; installing is as quick |
  | Smallest | tfz level 10 | by far the slowest to pack (hours for a large game); installing is many times slower |

  All three use 16 MiB blocks.
- If the game has Unreal Engine packages (`.uasset`, `.umap`), the Unreal texture
  transform is offered and on by default.
- The file list (`manifest.json`) is written at the end, so the store is ready to share.
- **Clean an existing store** repacks a store into a new folder, leaving out patterns,
  without the original game. It keeps the Unreal transform when the store has
  transformed files.

### Share (owner)

![Share screen while sharing](app-share.png)

- Choose a store and press **Start sharing**. The app serves it on `127.0.0.1` with a new
  random token in the link, so only someone with the link can download.
- If `cloudflared` is installed, the app starts a Cloudflare quick tunnel and shows the
  public `https://….trycloudflare.com/<token>/` link with a **Copy** button. Without
  cloudflared it says so; you can still share the local link on your own network or
  through your own tunnel.
- Transfers show live: bytes sent, current speed, open connections, finished files.
- The link works only while the window is open and the PC is on. The app keeps the PC
  from sleeping while it shares (the screen may still turn off). **Stop sharing** or
  closing the app stops the server and the tunnel; the next link is a new one.
- A quick tunnel is Cloudflare's free test service: no account, no uptime guarantee, and
  a new hostname every time. For anything lasting, use a named tunnel or another host
  (see [sharing.md](sharing.md)).
- If the store changed after its file list was written, the app offers **Update file
  list**.

### Verify

Reads every file in a store and checks it against its BLAKE3 hashes.

## Walkthroughs

**Owner**

1. Install cloudflared (`winget install Cloudflare.cloudflared`) if you want a public link.
2. Pack: choose the game folder, add the suggested leave-outs, keep **Balanced**, press
   **Start packing**. Then **Next: Share**.
3. Share: **Start sharing**, **Copy** the link and send it to your friend.
4. Leave the app open and the PC on until your friend's download says it is complete.
   Then **Stop sharing**.

**Friend**

1. Run `tenfold-app.exe`. Windows may show "Windows protected your PC" because the file
   is not signed: choose **More info**, then **Run anyway**.
2. Download: paste the link, **Check link**, **Start download**. You can pause, close the
   app or lose the connection; it continues later.
3. **Next: Install**. Check the game folder. If the game is installed in Steam, the app
   suggests its folder; otherwise choose one. Then **Install now**.
4. Follow the next step shown (in Steam: Verify integrity of game files), then play.
5. Delete the downloaded copy if you do not want to install again.

## Building

```powershell
powershell -ExecutionPolicy Bypass -File tools\dist-app.ps1
```

Builds `dist\tenfold-app.exe` (git-ignored) with the C runtime linked statically and
baseline x86-64 code, then prints its size and SHA-256. The flags apply only to this
build (own target directory, explicit `--target`), so the rest of the workspace builds
as usual. It needs the `x86_64-pc-windows-msvc` target and the MSVC build tools. The exe
is not code-signed: SmartScreen warns on first run, as above.

The app crate builds on Linux too (as a stub that says it runs on Windows only), so the
workspace checks pass there; the window code is Windows-only.

## Settings and test overrides

Settings (a download in progress, the last stores, the chosen preset) live in
`%APPDATA%\tenfold\app.json`. Environment variables override what the app finds:

| Variable | Effect |
| --- | --- |
| `TENFOLD_APP_SETTINGS` | settings file to use |
| `TENFOLD_APP_STEAM` | Steam folder to read, or `none` |
| `TENFOLD_APP_DOWNLOADS` | default folder for downloads |

## Tests

```sh
cargo test --release -p tenfold-app
```

- Unit tests for the plain modules: the operation state machine (`job.rs`), the download
  flow (`download.rs`), presets, leave-out suggestions, link normalisation, Steam
  discovery (fixture files), free-space checks, tunnel URL parsing, time-left estimates,
  error explanations.
- `tests/e2e.rs`: packs a synthetic game, serves it on 127.0.0.1, downloads it through the
  app's download flow (with a pause, and a restart while the server is down), installs it
  into a fake Steam library and compares bytes. No internet.
- `tests/ui.rs` (Windows): drives the real window code headless with egui_kittest: the
  friend's Download → Install path, and reopening the app mid-download.
- Screenshots of every screen and state (also the ones in this folder):
  `TENFOLD_SHOTS=<dir> cargo test --release -p tenfold-app --test ui screenshots -- --ignored`.
  The tunnel there is a stand-in script; no test starts a real tunnel.
