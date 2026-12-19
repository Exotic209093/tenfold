# The tenfold app

`tenfold-app.exe` is a Windows desktop app for sharing a game you own with a friend:
you prepare a copy of the game and share it from your PC; your friend downloads it and
installs it into their game library. It is a window over the same library calls the
command line uses (see [sharing.md](sharing.md)); it adds no storage logic of its own.

It is one file with nothing to install. It needs Windows 10 or 11 on x86-64 and runs
without the Visual C++ runtime. It is built with egui (eframe, wgpu renderer).

Its icon, in Explorer, the title bar, the taskbar and Alt+Tab, is the app's mark: two
folded sheets. It is drawn by code (`src/mark.rs`), not an image from elsewhere: the
16-pixel frame is snapped to whole pixels, larger ones are smoothed only on the fold's
crease. `assets/tenfold.ico` (16 to 256 pixels; 64 and up as PNG) is generated from it
and checked against it by `tests/icon.rs`; regenerate it after changing the mark with
`cargo test --release -p tenfold-app --test icon write_icon -- --ignored`. `build.rs`
embeds it as the executable's icon resource when building for Windows with MSVC (a
`.res` written with std only, passed to the linker); on other targets it does nothing.
The window sets the same mark (64 pixels) as its title-bar and taskbar icon.

## Look and words

The app follows Windows' light or dark mode (Settings can choose one). Text is Source Sans 3 and the icons are
Tabler Icons, both embedded in the executable (nothing is fetched at run time); their
licences are in [THIRD-PARTY-NOTICES.md](../crates/tenfold-app/THIRD-PARTY-NOTICES.md)
and in the app under **About tenfold → Licences**.

The words are for someone who has never heard of tenfold: a *game copy* (the store),
*prepare* (pack), *check* (verify), *install* (restore). Store, manifest, codec and
transform names appear only under technical details.

## The screens

![Home](app-home.png)

**Home** asks what you want to do: *I have a download link* (**Download a game**) or
*I want to share a game* (**Prepare a game**), with shortcuts to install a downloaded
game, share a prepared one or check a copy (three links, one per line). **Current
tasks** at the top lists work under way elsewhere, one row each with its status (the
same words as the sidebar, wrapping onto more lines when narrow) and a **View** button
back to it. A finished download stays there as *Ready to install* until you go on to
Install, and a failed one as *Needs attention*. With room (620 points inside a card)
each choice is one row, icon, words and button; narrower, the button goes under the
words.

### What the app remembers

The first screen comes from `library::opening` and the saved records:

| Saved state | First screen | Home's line |
| --- | --- | --- |
| A download running or paused | Download (it checks the link again; it continues by itself only if it was running) | Under **Current tasks**: **Download · Paused** (or its live status) · **View download**; the history line **Download paused** shows only when the download has no live status |
| An install started and not finished, same copy at the same folder | Install, with both folders, a fresh space check, **Installation unfinished** and **Continue installing**; nothing is written until then | **Installation unfinished · {game}** · **Continue installing** |
| A downloaded copy not installed (or another copy now at a folder installed from before) | Install, the usual review | **Ready to install · {folder}** · **Choose install folder** |
| A finished install whose folder still has files | Home | **Installed · {game}** with its folder · **View in Library** |
| Nothing | Home | none |

It is worked out again after every change. **Install now** asks the window first,
which records the install and saves before the job starts; it is recorded as finished
only after success. A different folder is a new install (**Install now**). A missing
drive says "Reconnect the drive or choose another folder." Downloads are recorded when
they start (with the copy's id) and finish, copies when they are prepared.

The settings file has a status panel at the top of the first screen and of Settings:
**We couldn't read your settings** (it was moved aside to the path shown; defaults are
used), **Some settings were reset** (the settings reset, and remembered items skipped,
named apart), **We can't read your settings** (nothing is saved this session, and no
screen promises to continue after closing). **Changes are in use, but we couldn't save
them** stays on every screen with **Retry saving** until a save works; closing then
asks first and says so. Every save goes through `SettingsFile`.

### Library

![Library](app-library.png)

**Library** lists what tenfold remembers on this PC in one card: **Downloads**
(unfinished first), **Installed games**, **Prepared copies**, each newest first, empty
groups left out. Each entry shows its name (the game folder's, else the folder's own),
size and state, and its folder. **Show details** opens one entry at a time with its
health and one main action: **View download** (the download on the Download screen),
**Resume download** (an unfinished one: its saved link is checked again, or the folder
is kept and the link asked for), **Choose install folder**, **Share this copy** (Share's
setup) or **Open game folder** (Explorer). **More options** has **Check this copy**
(copies), **Review game update** (prepared copies: see Prepare) and **Forget entry**.
Actions that would clash with work under way are off, with the reason. **Review game
update** is always shown on a prepared copy and is off, with the reason, when the
copy's record doesn't know its game folder or every rule it was made with (a copy known
only as the last one prepared, or prepared before tenfold kept that history: "tenfold
doesn't know exactly how this copy was made, so updating it could share files you left
out. Prepare a new copy."), when its folder is gone, or while another copy is being
updated. A copy being updated can't be shared or forgotten until the update ends.

Health, from presence and sizes only: **File sizes match** ("Check files reads the
whole copy."; never called verified), **Folder found** (nothing to compare with, for
example an installed game whose copy changed), **Folder not found** (connect the drive
and choose **Refresh Library**), **{n} missing · {m} different sizes** (for an
installed game: "Your launcher may have changed these files."), **Couldn't read this
folder**. An unfinished download shows its progress instead.

The list is built on a background job on every visit, after the records change and on
**Refresh Library**; an answer to an older request is dropped. **Forget entry** asks
(**Keep entry** is the default, Escape keeps) and only edits the list: files stay. A
download that can still be resumed, or a folder in use, cannot be forgotten. The
Library never shows a share link, not even in accessible names. Repeated rows have
accessible names with their kind and full path ("Show details — Downloaded copy —
D:\…\game-1234").

### Settings

![Settings](app-settings.png)

**Settings** — "These choices apply on this PC." One card:

| Setting | Control and default | Takes effect |
| --- | --- | --- |
| **Appearance** | **Follow Windows** (default), **Light**, **Dark** | At once; Follow Windows tracks the system |
| **Default download folder** | Path field with **Browse for download folder**, **Apply download folder**, **Use standard folder**; default `Downloads\tenfold`, the folder in use shown under it | The next link checked |
| **Download speed limit** | Limit editor (below), no limit | Now and later |
| **Keep this PC awake while downloading** | Checkbox, off | The next start or resume |
| **Upload speed limit** | Limit editor, no limit | Now and later |
| **Keep this PC awake while sharing** | Checkbox, on | The next share |
| **Flash the taskbar when a long job finishes** | Checkbox, off | The next finish |
| **Download connections** (Advanced) | Whole number with **Apply connections**, 2 (1 to 16) | The next start or resume |
| **Internet sharing helper** (Advanced) | The `cloudflared.exe` in use, **Choose cloudflared.exe**, **Find automatically** (default) | The next internet share; a chosen file is checked (an existing `cloudflared.exe`), never run |

Choices save at once. Text fields apply with their button or Enter; Escape puts the
value in use back; a value that is not valid stays in the field beside its error
("Enter a whole number from 1 to 16.", "Choose a folder using its full path, like
D:\Games.") and the value in use is kept.

The limit editor: **Limit download speed** (or upload), **Download limit in KiB/s**,
**Apply download limit**; "Enter a whole number from 16 to 1,048,576 KiB/s, or turn
the limit off."; the line under the field converts ("2,048 KiB/s = 2 MiB/s"). Ticking
the box opens an empty field (or the last limit used); unticking removes the limit at
once. The same editor is in a **Download speed limit** disclosure below **Pause
download** (also while paused or waiting to retry; not during the file check) and an
**Upload speed limit** disclosure below **Stop sharing**, showing the limit in use while
closed. All views show the same value. A change applies to the running transfer through
its shared rate handle: nothing reconnects and no progress is lost; the time left says
**Estimating time left…** until fresh readings arrive.

### Taskbar

The taskbar button shows the jobs' combined state (`taskbar::combine`): red for a
failure, green with the running jobs' amounts added up, yellow for a pause or a retry
wait (at the panel's **Last progress** for the same copy and folder), moving green for
work of unknown size; sharing shows nothing. On Windows 11 (seen in a real window at 200%)
the bar runs under the icon in the system's accent colour while downloading, turns
yellow at the same amount while a retry waits or the download is paused, and goes once
the download is complete. With **Flash the
taskbar when a long job finishes** on, a successful prepare, download, install, update or check
that ran a minute or more flashes the button once if the window is not in front
(`attention::FinishWatch`); the flash stops when the window comes to the front. No
sound, no pop-up, no flash after a cancel, a failure or a retry.

The sidebar keeps every screen one click away: **Home**, **Library**; **Get a game**
(Download, Install); **Share a game** (Prepare, Share); **Tools** (Check files,
Settings). While a screen's
work runs, its entry says how far along it is (`34% · 12 min left`, `Paused`,
`Retrying in 29 s`, `Installing · 60%`, `Link active`, `Checking · 10%`, `Ready to
install`, `Needs attention`). A status too long for the sidebar drops ` left`, then
keeps its first part (`34%`); screen readers get the whole status as the entry's
description. A sidebar shorter than its entries scrolls, and Tab scrolls the focused
entry into view. A window narrower than 800 points replaces the sidebar with a **Menu**
button at the top that names the current screen and its activity; the menu (280 points
wide) opens under the button, aligned to its right edge, and marks the current screen
as the sidebar does (tinted row, blue bar, semibold); a long status wraps there. With
eight entries and About, the menu scrolls in a short window (at 560 by 400 from Check
files down), and Tab scrolls the focused entry into view.

Every sidebar and menu entry is a plain link that screen readers and UI Automation can
activate (Invoke) without a pointer; the current one is marked as the current page.
**Licences** under About opens and closes with a click, Enter or Space, or UI
Automation's expand and collapse.

The friend's screens show where they are in **Link → Download → Install → Done**; the
owner's in **Prepare a copy → Share a link**. Steps done elsewhere (say a folder
downloaded some other way) are not ticked.

Each screen has one working card. Once something runs, its progress replaces the form:
the phase, a large percentage, the time left (`About 12 min left`, or `Estimating time
left…` until there is an estimate), done of total, speed and files. When it finishes,
the next step is the main button. Errors say what happened and what to do, in a panel
with **Show technical details** and **Copy details** for the raw error. A connection
that will be retried by itself is shown calmly, not as an error.

Closing the window while something runs asks first and lists what closing would do to
each job (a download pauses and continues next time; a share's link stops working; an
installation stops; a preparation is removed; a check stops). **Keep tenfold open** is
the default.

### Download (friend)

![Download screen while downloading](app-download.png)

- Paste the link and press **Check link** (or Enter). Either link works: the page link
  (`https://….trycloudflare.com/<token>/`) or the `manifest.json` link. Stray quotes,
  spaces or a whole sentence around the link are fine. The field has the keyboard when
  the screen opens.
- The download goes to `Downloads\tenfold\game-<id>` in your user folder; the id comes
  from the copy, so the same game always goes to the same folder. **Change download
  folder** opens the folder field.
- **Ready to download** shows the download size (and what is already downloaded) and a
  space verdict: **Enough space on D:**, **Not enough space to download** (with how much
  to free, **Change folder** and **Check space again**; the download cannot start), or
  **Couldn't check free space** (a caution; starting stays possible).
- After a patch, when the link's copy is a proven update of a copy you downloaded
  earlier (see *Reusing an earlier download* below), **Earlier download found** shows
  that folder, how much of the new copy is already there (*2.48 MB of the new 3.15 MB is
  already there.*) and an unticked **Use earlier download · About 687 KB left to
  download**, with *This replaces the earlier downloaded copy. Your installed game stays
  as it is until you install again.* and *Missing or damaged files may need downloading
  again.* Ticking it puts the download in that folder and measures the space for what is
  left; unticking goes back to the new folder. Nothing appears while a saved download is
  being resumed, for a folder typed before or after the check, or when two earlier
  downloads qualify. If the folder changed before the start, the download goes into the
  new folder and says why (*The earlier download changed or was removed, so it can't be
  reused. The download goes into a new folder.*). Once started, pausing, retrying and
  resuming carry on in the earlier folder.
- While downloading: the percentage, time left and amount (`18.0 of 48.0 GB`), and
  **Pause download**. The screen, Home and the sidebar tell the same phase and the same
  countdown.
- When nothing arrives for 10 s, the panel says *No data received for 42 s. tenfold
  keeps trying to reach your friend's computer and continues by itself.* and the sidebar
  and Home read `37% · waiting for data`. The download itself first retries each file
  for a few minutes (`FetchOptions::default()`: 10 tries, waits from 1 s doubling to
  60 s); only when those run out does the screen change to the retry below.
- Lost connection: **Connection interrupted**, *Trying again in 29 seconds* and *Last
  progress · 18.0 of 48.0 GB* (only for the same copy in the same folder, never a made-up
  zero), with **Try now** and **Pause download**. It retries by itself after 15 s, 30 s,
  1 min, 2 min, 4 min, then every 5 min; the attempt number is under **Technical
  details**. A link that no longer works asks for a new one: *Choose Use another link
  and keep the same download folder.*
- Paused: **Download paused** with what is downloaded (`18.0 of 48.0 GB downloaded`) and
  what is left, and **Resume download**, which continues from the bytes on disk. With
  every file already in, it says so and offers **Check downloaded files**.
- Closing the app keeps the download. Next time it checks the link again (*Checking your
  saved download…*, with **Cancel check**) and then continues by itself, or, if you had
  paused it, shows **Download paused** with the same figures and **Resume download**.
- When all files are in, it checks them against the list: the amount reads `… checked`,
  and **Pause check** stops it (resuming checks the files again). Then **Download
  complete** with the total (`48.0 GB downloaded.`) and *All downloaded files passed the
  check.* After **Use earlier download** the line says what came over the link and what
  the earlier download already had (`10.6 MB downloaded. 47.6 MB was already there.`:
  the copy less the bytes found by hash at the first start). **Choose install folder** goes on to Install; nothing is written yet.

### Install (friend)

- The downloaded copy is shown by name and size (**Change** to pick another folder).
- If Steam is installed, the app reads Steam's own records (the registry entry for the
  Steam folder, `steamapps/libraryfolders.vdf` and each library's `appmanifest_*.acf`)
  and, when the game's top-level folder matches an installed game, fills in that game's
  folder (`<library>\steamapps\common\<installdir>`) and says **Steam found a matching
  game** with its name, but only while the folder is exactly that one: choosing another
  folder removes the claim, and choosing it again brings it back. **Choose another Steam
  game** lists the others. Without Steam it says so and you choose the game's own folder
  (for example `D:\Games\TheGame`). It never guesses paths.
- Game size, space needed (with a safety margin and room to replace a file) and free
  space, with **Enough space** or **Not enough space to install** (it will not start
  without room). After a finished space check (also when space is low or unknown),
  **Install into this folder** shows the complete folder that will be used, above
  **Install now**; when the folder already has files it adds *Files at the same path will
  be replaced if they differ* and *Matching files stay as they are. Files outside the
  copy are left alone.* So a stopped install continues where it left off (**Continue
  installing**). If the drive fills up during an install, the space is measured again.
  An update downloaded into the earlier download's folder says instead *Matching files
  stay. Different game files will be replaced. Other files stay.*
- Under that folder, **Estimate installation time** (never automatic: *Takes about 10
  seconds and can slow this PC. Writes and removes a small test file beside the game
  folder.*) measures for about 10 seconds (**Measuring on this PC…**, **Stop estimate**)
  and shows a time range only, rounded outward (*About 3–6 min*), with its notes. Another
  copy or folder drops the estimate; the space verdict and **Install now** do not depend
  on it.
- While installing, the destination cannot be changed. **Stop installation** keeps what
  is installed.
- **Game installed** then **Finish in Steam** (Properties → Installed Files → Verify
  integrity of game files) or in the game's launcher. **Done** goes back to Home.
- **Free up space**: **Delete downloaded copy…** asks first (**Keep download** is the
  default, and Escape keeps it; *Keep this download to save time on future updates.*);
  only **Delete download** deletes.

### Prepare (owner)

![Prepare screen while preparing](app-pack.png)

- Choose the game folder and a new, empty folder for the copy (it defaults to
  `Documents\tenfold\<game>`). The game folder is only read.
- **Protect your personal files** lists what the app suggests leaving out (an Unreal
  `Saved` folder, logs, crash dumps, caches) with the reason, file count and size, and a
  **Leave out** button each. Eight are shown; the rest are under **More suggestions
  (N)**. Each pattern left out is listed as an **Exclusion rule** with **Undo**. After
  each scan a summary counts the files **In the copy** and **Left out** (with their
  size), counted from the scanned files, so overlapping or unmatched rules are counted
  correctly; files that couldn't be read are reported apart. Suggestions cannot find
  every personal file.
- **Edit exclusions** opens the patterns, one per line, as in
  [sharing.md](sharing.md#1-pack-leaving-out-personal-files). A pattern that is not valid
  opens it and blocks starting.
- **Compression · Balanced (recommended)**, with the chosen option's cost below it,
  opens the choice (each cost sentence wraps under its option, inside the card, down to
  the 560 by 400 window):

  | Choice | Codec | Cost |
  | --- | --- | --- |
  | Fast | zstd level 3 | Fastest to prepare. Your friend gets the largest download. |
  | Balanced (recommended) | tfz level 6 | Smaller download than Fast. Takes much longer to prepare, but installs about as quickly. |
  | Smallest | tfz level 10 | Smallest download. Large games can take hours to prepare and take much longer to install. |

  All three use 16 MiB blocks. If the game has Unreal Engine packages (`.uasset`,
  `.umap`), **Optimise Unreal Engine textures** (the Unreal texture transform) is
  offered there and on by default.
- **Estimate preparation time** (never automatic: *Takes about 10 seconds and can slow
  this PC.*) reads and compresses a sample of the files the copy will hold, for about
  10 seconds (**Measuring on this PC…**, **Stop estimate**), and shows a range rounded
  outward with the download size (*About 35–55 min · Estimated download 12–16 GB*), each
  caveat (*Only a few files were sampled.* or *Only a few samples were measured.*,
  *Texture processing may add time.*, *Recently used files may read faster.*) and
  *Repeated data can make this faster and smaller.* Changing the folder, the exclusions,
  the compression or the texture choice drops the estimate, also one still being
  measured (a late result is never shown). If measuring fails: **Couldn't estimate the
  time** *You can still continue.* Stop or failure leaves the form as it was.
- **Prepare game**. The file list (`manifest.json`) is written at the end, so the copy
  is ready to share: **Ready to share** shows the game files, the download size (and how
  much smaller, when it is) and what was left out. **Create sharing link** goes on.
- **Prepare from an existing copy** makes a new copy of a prepared one, leaving out
  patterns, without the original game (a store repacked into a new folder). It keeps the
  Unreal transform when the copy has transformed files.

**Update a prepared copy** (after the launcher patched the game) is part of Prepare: it
opens from the Library's **Review game update**, keeps **Prepare** marked in the
navigation and adds no menu entry.

- The review lists the patched game folder again with the copy's own rules and
  compression: **Game folder**, **Prepared copy**, **Protect your personal files · {n}
  rules kept** with each kept rule ("Left out before. They stay left out."), *Check for
  new saves, logs and personal files. tenfold can miss some.*, fresh suggestions with
  **Leave out**, **In the copy** and **Left out** counts, and the room the update may
  need on the copy's drive (or the not-enough-space message, which blocks).
- **I reviewed what my friend will receive** must be ticked before **Update copy**.
- Leaving out anything new can't be done in place (older pack files keep the data):
  **New files to leave out need a new copy** with **Prepare a new copy**, which opens
  Prepare with the game folder, the old and new rules together and a new folder beside
  the copy (`<copy> (new)`). **Undo** takes a new rule back.
- A copy that can't be updated says why, with the refusal's own words, and blocks: a
  changed copy, unknown history, a slim index or dictionaries (**Prepare a new copy**),
  a missing game folder or files that couldn't be listed (**Try again**).
- While the copy is shared (or sharing is starting): **Stop sharing before updating**
  *Your friend's download will be interrupted.* with **Go to Share**. Sharing is never
  stopped from here. Another job reading the copy (a check, an install, a new copy made
  from it) blocks too.
- **Updating the copy** shows **Updating game files**, **Checking game files**, then
  **Finishing the game copy**, with **Stop update** until the file list is being
  written (*Almost done. This step can't be stopped.*). A stop says **Update stopped**
  *Your previous copy is unchanged.* (new pack files may stay behind, unlisted and never
  shared; the next update writes over them).
- **Copy updated**: **Full download** (the whole copy) and **With the previous complete
  copy** (what a friend who kept the earlier download fetches), *Nothing new to
  download.* when that is nothing, and, when game files changed or went, *Data from
  changed or removed game files stays in the copy's older files. To remove anything
  previously shared, prepare a new copy.* Then *Send your friend the new link.* and
  **Create sharing link**.
- If the file list couldn't be written after the copy was updated: **The copy was
  updated, but its file list needs updating** with **Update file list** here (Share
  refuses the copy until then).
- The copy's Library record takes the new copy's identity the moment the update commits
  its new index, before the file list is written, and is saved then: closing the window
  during **Finishing the game copy** doesn't lose it. The record only ever takes an
  identity this app's own update of that record produced (`Committed { from, to }`,
  applied only while the record still holds `from`), never one found on disk, and the
  check before updating compares it with the hash of `index.bin` itself, so a file list
  left out of date doesn't count as a changed copy. Sharing such a copy asks for
  **Update file list**; a copy changed by anything else is still refused. Home shows a running update as its own row (**View
  update**), the navigation's Prepare entry shows its status, closing asks first, and
  the taskbar and the finish flash count it like the other long jobs.

### Share (owner)

![Share screen while sharing](app-share.png)

- Choose the prepared copy and press **Start sharing**. The app serves it on
  `127.0.0.1` with a new random token in the link, so only someone with the link can
  download.
- With **Create an internet link** (when `cloudflared` is installed) the app starts a
  Cloudflare quick tunnel: **Your link is ready**, the public
  `https://….trycloudflare.com/<token>/` link and **Copy link**. Without cloudflared it
  says **Internet sharing needs cloudflared** and shows how to get it, open: **Copy
  command** copies the install command (`winget install Cloudflare.cloudflared`) to paste
  into Windows PowerShell; the app runs nothing itself. Below that, with the internet link
  unavailable or unticked, **Start sharing on this PC only** (an outlined button, under
  *Your friend can't use this link on another PC.*) shares a link that works on this PC
  only (you can still share it on your own network or through your own tunnel). If
  Cloudflare gives no link, it says **Couldn't create an internet link** and shows no
  link.
- Transfers show live: **Waiting for your friend to connect**, **Sending files** or
  **No active transfers**, then bytes sent, speed and connections; **Transfer details**
  has the completed files and the last twelve transfers.
- The link works only while the window is open and the PC is on. The app keeps the PC
  from sleeping while it shares (the screen may still turn off). **Stop sharing** or
  closing the app stops the server and the tunnel; the next link is a new one.
- A quick tunnel is Cloudflare's free test service: no account, no uptime guarantee, and
  a new hostname every time. For anything lasting, use a named tunnel or another host
  (see [sharing.md](sharing.md)).
- If the copy changed after its file list was written, the app says **The file list
  needs updating** and offers **Update file list**.

### Check files

Reads every file in a downloaded or prepared copy and checks it against its BLAKE3
hashes, then the copy's own files against its file list. The result says which checks
ran: **All checks passed**; **Game files passed the check** (no file list to compare);
**The file list doesn't match** (with counts, and ways to Download or Share); **Some
files are damaged** (with **Download again** and **Prepare another copy**, which only
open those screens). It checks the copy, not an installed game.

## Walkthroughs

**Owner**

1. Install cloudflared (`winget install Cloudflare.cloudflared`) if you want an internet
   link.
2. Home → **Prepare a game**: choose the game folder, **Leave out** the suggested
   personal files, keep **Balanced**, press **Prepare game**. Then **Create sharing link**.
3. Share: **Start sharing**, **Copy link** and send it to your friend.
4. Leave the app open and the PC on until your friend's download says it is complete.
   Then **Stop sharing**.

**Friend**

1. Run `tenfold-app.exe`. Windows may show "Windows protected your PC" because the file
   is not signed: choose **More info**, then **Run anyway**.
2. Home → **Download a game**: paste the link, **Check link**, **Start download**. You can
   pause, close the app or lose the connection; it continues later.
3. **Choose install folder**. If the game is installed in Steam, the app suggests its
   folder; otherwise choose one. Then **Install now**.
4. Follow **Finish in Steam** (Verify integrity of game files) or the launcher step, then
   play.
5. **Delete downloaded copy…** if you do not want to install again. Keeping it lets a
   later update download only what changed.

**Owner, after a patch**

1. Let the launcher update the game. If you are sharing the copy, **Stop sharing**.
2. Library → the prepared copy → **Show details** → **More options** → **Review game
   update**.
3. Check the suggestions (a new save or log folder: **Leave out** sends you to prepare a
   new copy instead), tick **I reviewed what my friend will receive**, press **Update
   copy**.
4. **Create sharing link** and send your friend the new link. A friend who kept the
   earlier download fetches only **With the previous complete copy**.

**Friend, after a patch**

1. Paste the new link and **Check link**. If it is an update of the copy you downloaded
   before, **Earlier download found** names that folder: tick **Use earlier download**
   to download only what is left.
2. **Start download**. Your installed game is not touched yet.
3. **Choose install folder**, choose the game's folder and **Install now**: matching files
   stay, different game files are replaced, other files stay.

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
workspace checks pass there; the window code, fonts and theme are Windows-only.

## Settings and test overrides

Settings (a download in progress, the last copies, the chosen compression, the
Settings screen's preferences and the library's records) live in
`%APPDATA%\tenfold\app.json` (see [Interfaces for the screens](#settings-settingsrs)). Environment variables override what the app finds:

| Variable | Effect |
| --- | --- |
| `TENFOLD_APP_SETTINGS` | settings file to use |
| `TENFOLD_APP_STEAM` | Steam folder to read, or `none` |
| `TENFOLD_APP_DOWNLOADS` | default folder for downloads |

## Interfaces for the screens

These plain modules hold what the Settings, Library, Update and estimate screens need.
None of them draws anything; every long call takes a `Reporter` and runs on a `Job`.
Defaults reproduce what the app did before they existed.

### Speed limits (`tenfold-share::limit`)

`RateLimit` is a token bucket shared by every connection of a download or a share.
`RateLimit::new(Option<u64>)` (bytes per second; `None` or `Some(0)` is unlimited),
`set`, `limit`. Clones share the bucket, so the screen keeps one and changes it while
transfers run. Over `T` seconds at most `rate·T + burst + connections·chunk` bytes pass
(burst `max(rate/4, 16 KiB)`, chunk `max(rate/20, 1 KiB)`); a change takes effect
within 0.25 s plus one 50 ms slice. Throttle sleeps are 50 ms slices that check cancel,
so cancel and pause are as prompt as without a limit (a fetch stops within one network
read: at most `stall_timeout` on a dead connection). Progress counts bytes received,
so speed and time left stay true. `FetchOptions::limit`, `ServeOptions::upload_limit`,
`Server::upload_limit()`; CLI `fetch --limit-kib` and `serve --limit-kib`.

In the app: `ops::DownloadOptions { connections, limit, keep_awake }` with
`ops::download_with`; `Download::set_options(&DownloadOptions)`,
`Download::set_download_limit(Option<u64>)` (applies to a running download and restarts
its time-left estimate, `Job::restart_estimate`), `Download::options()`.
`ops::ShareOptions { upload_limit, keep_awake }` with `Sharing::start_with`;
`Sharing::set_upload_limit(Option<u64>)`, `Sharing::upload_limit()`.

### Settings (`settings.rs`)

`Settings::load_checked(&Path) -> Loaded { settings, problem }` never fails.
`LoadProblem::Corrupt { kept, reason }` (not JSON, not an object, over 4 MiB: the file
was renamed to `app.json.bad-<secs>`, defaults used), `Unreadable { reason }` (could not
be read or moved: `Loaded::may_save()` is false, do not save over it),
`Reset { fields }` (these values were invalid and reset; the rest was kept). Values
are read one by one; keys from a newer version are kept (`Unknown`) and written back;
a BOM and CRLF are accepted. `Settings::load` is the same without the report.

`Settings::prefs: Preferences` (file key `preferences`):

| Field | Type | Default (as before) | Allowed |
| --- | --- | --- | --- |
| `appearance` | `Appearance::{System, Light, Dark}` | `System` | any |
| `download_folder` | `Option<PathBuf>` | `None`: `Downloads\tenfold` | absolute, not a file |
| `connections` | `u32` | 2 | `CONNECTIONS` = 1..=16 |
| `download_limit_kib` | `Option<u32>` | `None`: unlimited | `LIMIT_KIB` = 16..=1048576 |
| `upload_limit_kib` | `Option<u32>` | `None`: unlimited | `LIMIT_KIB` |
| `keep_awake_downloading` | `bool` | false | |
| `keep_awake_sharing` | `bool` | true | |
| `cloudflared` | `Option<PathBuf>` | `None`: search as before | absolute; must exist when set |
| `notify_when_done` | `bool` | false | |

The default compression is the existing `Settings::preset`. Setters validate and
return `SettingError { field: Field, message }` with a sentence to show:
`set_connections`, `set_download_limit_kib`, `set_upload_limit_kib` (`Some(0)` means
none), `set_download_folder`, `set_cloudflared`; `validate()` lists every problem.
Helpers: `download_limit()` / `upload_limit()` (bytes per second),
`download_base(default)`, `cloudflared_path()` (the chosen file while it exists, else
`tunnel::find_cloudflared`), `download_options()`, `share_options()`.

### Installs, opening and the library (`library.rs`)

Record work as it happens (the window calls these, then saves through the guarded
writer below):

| Call | When |
| --- | --- |
| `record_prepared(&PackPlan, &Packed)` | a pack succeeded (history complete) |
| `record_cleaned(&CleanPlan, &Cleaned)` | a copy was made from a copy (inherits a known, unchanged parent's history; else unknown) |
| `record_updated(&Committed) -> bool` | an update committed (`ops::update_copy_with`): identity becomes the one it produced, only while the record holds the one it started from |
| `record_download_started(&Path, Option<&str>)` | before starting or resuming; the second argument is the checked copy's id (`tenfold_share::lineage::manifest_copy_id`) |
| `record_download_reused(&Path, u64)` | after it, for a download started from an earlier download's files (bytes already there) |
| `record_download_finished(&Path)` | download done and checked |
| `record_install_started(store, dest)` | before an install writes anything, from any screen; also makes `store` the copy opened on |
| `record_install_finished(store, dest, &RestoreReport)` | only after success |

`copy_id(&Path) -> Option<String>` is a copy's identity: the BLAKE3 of `index.bin`
from the manifest, or hashed from the file when there is none and it is at most
256 MiB (cheap enough for listings; larger gives `None`). `index_id(&Path)` hashes
`index.bin` itself whatever its size and manifest (a large game's index is hundreds of
megabytes): the update path uses it (`from_record`, the checks in `update_copy`, the
committed id) and runs it only on jobs, never on the window thread. `PreparedRecord` has
`copy_id` (as tenfold last made or updated it) and `exclusions_complete`.
`DownloadRecord` holds `dir`, `copy_id` (the copy held, or being downloaded), `started`,
`finished`: no link. `Settings::expected_copy(&Path)` gives the copy a pending
download was started for.

`library::opening(&Settings) -> Opening`: `ResumeDownload(PendingDownload)`,
`ContinueInstall { store, dest }` (unfinished install of the copy now at `store`, both
identities known and equal: show review, write nothing), `Install { store }` (also for
another copy at a folder installed from before), `Installed(InstallRecord)` (finished,
folder still has files: Home), `Home`. Two unknown identities never match.

`library::startup_download(&Settings, default_base) -> Download` is how to build the
Download flow at start: download folder and options from the preferences first, then
the pending download via `Download::resume_expecting`, which stops at Ready with
`Download::link_changed()` when the link now gives another copy than recorded.

`library::library(&Settings) -> Vec<Entry>`: `Entry { kind, path, name, bytes,
present_bytes, health, when, from, resumable, key }` (no link; `resumable` is true for
the pending download only, others need their link again). `Health::{Ok, Present,
Missing, Incomplete { missing, wrong_size }, Unreadable(String)}` from presence and
sizes; an installed game is compared only with the copy it was installed from
(`Present` when that copy is gone, unreadable or replaced). `Settings::forget(&EntryKey)`
never deletes files.

### Saving settings (`settings::SettingsFile`)

`SettingsFile::open(Option<PathBuf>) -> (SettingsFile, Settings)`; `problem() ->
Option<&LoadProblem>` for the status panel; `save(&Settings) -> SaveOutcome` (skips an
unchanged state unless the last save failed), `retry(&Settings) -> SaveOutcome` for
**Retry saving**; `SaveOutcome::{Saved, Unchanged, Refused, NoFile, Failed(String)}`;
`warning() -> Option<SaveWarning>`: `WontSave { reason }` (unreadable at start: every
save refused, no retry) or `SaveFailed { reason }` (keep visible, also on close, until a
save works). `may_save()`. Keep exactly one and save every change through it; it writes
the whole `Settings`, so unknown keys survive.

### Updating a copy after a patch

`ops::UpdatePlan::from_record(&PreparedRecord) -> Result<UpdatePlan, UpdateRefused>`
then `ops::update_copy(&UpdatePlan, progress) -> Result<UpdatedCopy>`. `UpdatePlan {
store, src, exclude, preset, provenance: Option<Provenance { copy_id, exclude }> }`.
`UpdatedCopy { update, store_files, store_bytes, fetch_files, fetch_bytes,
old_data_kept, lineage_written }`.

- Refused before anything is written, as `UpdateRefused(Refusal)`:
  `SlimIndex`, `Dictionaries`, `NoGameFolder`, `GameFolderMissing(PathBuf)`,
  `GameFolderUnreadable`, `HistoryUnknown`, `CopyChanged`, `NewExclusions(Vec<String>)`
  (updating cannot remove data older packs hold: prepare a new copy),
  `ExclusionsDropped(Vec<String>)`. `Refusal::summary()` and `next()` are plain words;
  `errors::explain_update` uses them.
- `old_data_kept`: data of changed or removed game files is still in older pack files
  and goes to anyone downloading the whole copy. Say "To remove anything previously
  shared, prepare a new copy." Never claim removal.
- Cancel during `update` or `verify` leaves the copy unchanged (cancelled during verify,
  after the commit, the old index is restored). The `manifest` phase after a commit
  ignores cancel. If it fails anyway the error carries `ops::FileListStale`
  (`explain_update` gives `Kind::StaleManifest`, "Update file list"); `Sharing::start`
  refuses such a copy (`ops::file_list_current(&Path)`) until `ops::update_manifest`.
- A successful update writes `lineage.json` (see `tenfold-share::lineage`).
- Space: `ops::update_need(&UpdatePlan) -> Result<Need>` (game files whose size or time
  differ, at worst stored uncompressed, plus a second index and the margin; lists the
  folder, reads no file) and `ops::update_space_blocker(&Need, Option<u64>) ->
  Option<String>` with `space::free_space(&store)`.
- The window's side, without egui (`updating.rs`): `updating::prepare(&PreparedRecord)
  -> Result<Result<(UpdatePlan, Review), Refusal>>` (the plan, the format and game
  folder checks, then `review`: kept and left-out counts with the copy's rules, fresh
  `suggest::suggest` over the kept files, `Need` and free space); `record_refusal`
  (record only, for the Library); `combined_rules`; `new_copy_folder`; `can_stop(phase)`
  (not in `manifest`). `ui/update.rs` runs `prepare` and `update_copy` on jobs
  (`Op::tick_with(explain_update)`); `ops::update_copy_with(plan, progress,
  on_commit)` reports `Committed { store, from, to }` as soon as the index is
  committed; the app passes it to `Settings::record_updated(&Committed)` on the next
  frame and on close (`library::index_id` is the identity checked), and sets `ShareScreen::held` to the copy
  while it is updated.

### Reusing an earlier download (`reuse.rs`)

`reuse::check_reuse(url, &Settings, &Manifest, progress) -> Result<ReusePreview>` (run
on a job after the link check; fetches the lineage) or `reuse::reuse_preview(&Settings,
&Manifest, Option<&Lineage>) -> ReusePreview`: `Offer(ReuseOffer { dir, previous_copy,
new_copy, reusable_bytes, remaining_bytes, total_bytes })`, `Ambiguous { candidates }` or
`None`. An offer needs: a lineage that belongs to the manifest and lists the download's
recorded copy as a predecessor; a finished, not pending download still holding that
copy complete; its top-level folders among the new copy's; no symbolic link or junction
(`reuse::redirected`); no overlap with installed game folders, prepared copies, their
game folders or other downloads; exactly one candidate. `Download::set_reuse(Some(offer))`
pins it (the folder shown becomes the offer's; `None` goes back); `Download::start`
revalidates (`ReuseOffer::revalidate -> Result<(), ReuseInvalid>`:
`LinkChanged`, `FolderChanged`, `Redirected`, each with plain words) and falls back to
the copy's own folder with the reason. A typed folder and a resumed download win.
Only the first start from the review revalidates: once the download has run, the folder
holds part of the new copy, and a resume, retry or Try again carries on there.

The window: `DownloadScreen::tick_reuse(&Settings)` (each frame) starts `check_reuse` on
a job once per checked copy at Ready (not while resuming a saved download or after its
link changed) and drops a pinned offer when another folder is typed;
at the first start of a pinned reuse, `Download::reused_bytes()` keeps the bytes found
there, which the app saves with the folder's record
(`Settings::record_download_reused(&Path, u64)`, field `reused_bytes`, written only for
a reuse; `record_download_started` clears it when another copy starts there without
one; a missing or non-number value loads as `None` and keeps the record). The finished
line and `InstallScreen::after_reuse` (set every frame from
`Settings::download_reused(&store)`) read it, so Install says the same after a
restart. `ops::download_need` counts a file of the right size as
there only if the folder's own `manifest.json` (the earlier copy) lists the same hash for
it, so a changed file of the same size is counted as still to download.

### Share links are secrets

A link grants access to the owner's copy. It is kept only in `PendingDownload` while a
download can still be resumed, and dropped from the settings file once that download
finishes (records hold folders and identities only; a `url` key from an earlier
record format is removed on load). `Debug` of `PendingDownload` and `Prepared` shows it
redacted, library entries never hold it, and every fetch error uses
`tenfold_share::redact_url` (scheme, host, last segment). Do not put it in labels,
accessible names or logs; show it only in the link field and the Share screen.

### Time estimates (`estimate.rs`)

`estimate_prepare(src, &files, preset, unreal, budget, progress)` and
`estimate_install(store, dest, budget, progress)` measure on this PC for about `budget`
(`DEFAULT_BUDGET` 10 s) and return `Estimate { time: Span { low, high }, size, bytes,
sample_bytes, samples, measured_for, read_rate, work_rate, write_rate, caveats }`.
Prepare reads windows spread over the folder and compresses them with the preset's
codec on every core (and estimates the download size); install decodes blocks spread
over the copy and writes a flushed test file beside the destination (deleted). The
range is widened by the spread and number of samples (at least -25%/+30%). Show the
`Caveat`s: `FewSamples`, `UnrealNotMeasured` (the transform's work is not measured),
`CacheMayFlatter`, `WriteNotMeasured`. Duplicate data is not measured (a pack with many
duplicates is faster and smaller).

The window keeps each screen's estimate in `estimating::Estimator<K>`: `start(key, work)`
refuses while the same inputs (`PrepareKey`: folder, patterns, kept files and bytes,
preset, transform; `InstallKey`: copy and exact folder) are being measured; `tick(current
key)` drops an estimate, finished or under way, whose key is no longer the current one;
`view()` is Ready, Measuring, Done or Failed (a stopped one is Ready again).
`estimating::shown(estimate, Task)` gives the line and notes in the window's words
(`time_range`, `size_range` round outward).

### Taskbar (`taskbar.rs`, `win_taskbar.rs`)

`taskbar::for_op(&Op<T>, Option<&Progress>)`, `for_download(&Stage, Option<&Progress>)`,
`running(..)` and `combine(&[TaskbarState])` give a `TaskbarState::{None,
Indeterminate, Normal(done, total), Paused(..), Error(..)}`; retry waits are yellow
(paused), failures red. `should_flash(notify_when_done, ran_for, focused)` is true for
jobs of a minute or more when the window is not in front. On Windows,
`win_taskbar::Taskbar::new(hwnd)` then `show(state)` every frame (it only calls the
shell on a change and retries until the button exists), and `flash(hwnd)` /
`stop_flash(hwnd)`; call them on the UI thread with the window's raw `HWND`.

## Tests

```sh
cargo test --release -p tenfold-app
```

- Unit tests for the plain modules: the operation state machine (`job.rs`), the download
  flow (`download.rs`), presets, leave-out suggestions, link normalisation, Steam
  discovery (fixture files), free-space checks, tunnel URL parsing, time-left estimates,
  error explanations, the icon outlines (`icons.rs`) and the colour contrast of both
  palettes (`ui/theme.rs`).
- `tests/e2e.rs`: packs a synthetic game, serves it on 127.0.0.1, downloads it through the
  app's download flow (with a pause, and a restart while the server is down), installs it
  into a fake Steam library and compares bytes. No internet.
- `tests/ui.rs` (Windows): drives the real window code headless with egui_kittest: Home
  and navigation, the friend's Download → Install path (with the delete confirmation),
  reopening mid-download or paused, space verdicts, the retry countdown, the step
  indicator, navigation status lines and the close confirmation, Install's folder block
  and Steam claim (match, another folder, back, low and unknown space, stopped, no
  Steam, typing over Steam's folder without losing the keyboard; the claim needs the exact,
  case-sensitive folder: a case-only edit drops it, typing it back restores it, a
  sibling folder never gets it), Prepare's suggestions, totals and folded options (rules that overlap or match
  nothing, unreadable files, an existing copy, nine suggestions, the compression cost),
  the main actions reached by Tab in the smallest window, the Share setup in each state (no cloudflared, internet link on
  and off), local-only and failed public sharing, a failed file-list update, the check
  results, keyboard access, both colour modes, the narrow layout and its menu, Home at
  four widths, and About. One 48.0 GB, 96-file download is followed through a retry
  (1 s and 300 s), pause, reopening (paused, and automatic online and offline), checking,
  completion and failure, on the screen, Home and the sidebar alike; *Last progress* is
  kept only for the same copy and folder (a changed folder, a replacement link, a lower
  recount, a blocker). The open Compression comparison is measured to wrap inside the
  card at 560 by 400 and just above the sidebar breakpoint, and the narrow menu and a
  short sidebar with two jobs are driven from the keyboard. Navigation and Licences are also driven through AccessKit
  alone, and the tests ask AccessKit (`accesskit_consumer`, egui's version) whether UI
  Automation would offer Invoke for each entry.
- `tests/ui_expansion.rs` (Windows): each opening result's first screen and Home line;
  restarts after a stopped, a finished and a replaced install; corrupt, partly invalid
  and unreadable settings files, a failed save and Retry saving; every setting's
  default, valid changes and invalid drafts; a limit applied and removed during a real
  download (same job, bytes kept) and during a share; the Library's groups, health,
  routing, forgetting one of two same-name copies, protected entries, no saved link,
  a late refresh dropped; Settings, Advanced settings and the limit disclosures through
  AccessKit and the keyboard. `expansion_screenshots` (ignored) renders the new screens
  in both modes at 560 by 400, 800 and wide, and the two docs pictures:
  `TENFOLD_SHOTS=<dir> cargo test --release -p tenfold-app --test ui_expansion
  expansion_screenshots -- --ignored`. Its fixtures go in a temporary folder, removed
  afterwards; for pictures whose paths should read neutrally, add
  `TENFOLD_SHOTS_BASE=<short folder>` and they go in a new folder inside it instead.
- `tests/ui_patch.rs` (Windows): the screens for after a patch. Estimates: never
  automatic, measuring with Stop estimate, the range with size and notes on Prepare and
  without a size on Install, a late result dropped after the compression changes, a
  result dropped after the exclusions, the texture choice or the install folder change,
  a failure that leaves the form, the keyboard at 560 by 400. Reuse, with two versions
  of the game shared on 127.0.0.1: the offer unticked with its folder and amounts,
  ticking and unticking measure folder and space again, only what did not match is
  received, a same-size changed game file replaced only by Install now, the Install
  review and deletion sentences, not enough space for what is left blocks the start, a
  folder changed before the start falls back with its reason, a paused reuse download
  resumes in the earlier folder, no offer for a saved download being resumed, a typed
  folder or two candidates, the choice by keyboard at 560 by 400. Owner update: from
  the Library to both figures and Share, nothing new, a new save in the review routed
  to a new copy, an active share blocking without being stopped, a stop before the
  commit keeping every file of the copy and its record, a running update on Home, in
  the navigation and holding Share, refusals (unknown history, a changed copy, a
  missing game folder with Try again), the keyboard at 560 by 400. `patch_screenshots`
  (ignored) renders these states in both modes at 560 by 400 and large
  (`TENFOLD_SHOTS=<dir>`, fixtures as for `expansion_screenshots`).
- `tests/icon.rs` (Windows): the committed icon file matches `src/mark.rs`.
- Screenshots of every screen and state, in dark and light mode, at the normal size,
  narrow (560 points), large, the smallest window (560 by 400, with the menu open) and
  Home at 560, 800, 980 and 1600 points, and Install and Prepare states at 560 by 400
  (top and bottom), 800 and 980 points (`forms/`, `forms-dark/`), the 48 GB download
  step by step with its Home view (`journey/`, `journey-dark/`) and two jobs in the
  narrow menu and a short sidebar (`small/`, `small-dark/`); the images in this
  folder come from `light/`:
  `TENFOLD_SHOTS=<dir> cargo test --release -p tenfold-app --test ui screenshots -- --ignored`.
  The tunnel there is a stand-in script; no test starts a real tunnel.
