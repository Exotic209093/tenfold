<!-- Design plan written by an external design review (gpt-6.3-astra) on 2026-12-19 from the code and screenshots, without building or running anything. It is a plan, not a description of what exists: see docs/app.md for the app as built. -->

# tenfold expansion plan

## 1. What to add and why

| Rank | Addition | Who benefits and why | Size |
|---|---|---|---|
| 1 | Remember installs | Friends can finish interrupted work and stop seeing Install after success. | Small |
| 2 | Settings and live limits | Either person can leave bandwidth for calls without restarting. Owners can set reliable defaults once. | Medium |
| 3 | Taskbar feedback | Either person can work elsewhere during a long job. | Small |
| 4 | Library | Both can find the right folder and distinguish a download from the installed game. | Medium |
| 5 | Patch workflow | Owners can refresh a copy and friends can avoid downloading tens of gigabytes again. Reusing folders safely is the largest risk. | Large |
| 6 | Optional time estimates | Both can decide whether to start tonight. Sampling itself costs time and CPU. | Medium |

Defer both new compression options. A smaller share-only index prevents later updates. Stronger texture compression trades a smaller transfer for a slower install that the sampler cannot predict. Reject automatic patch discovery, automatic sharing and a launcher-style catalogue. None helps someone paste a link.

## 2. Release 1

Ship ranks 1–4 first. Complete release 1 with a guarded patch workflow and optional estimates in separate increments. If time runs short, cut estimates first and hold both halves of patching until safe. Keep the ordinary path unchanged — paste, check, download, choose folder, install, finish in the launcher. No setup wizard, new required choice or background process.

## 3. Navigation

Put **Library** immediately below Home for both people. Keep Get a game and Share a game intact. Put **Settings** after Check files under Tools, above About tenfold. Keep updates inside Prepare and Download, estimates beside the decision they inform. Preserve the existing steps.

Use the same links in the sidebar and below 800 points in Menu. Scroll navigation independently when short. Preserve current-page state, Invoke, focus rings, activity text and keyboard return from Menu. Keep Home’s two choices and shortcuts. Show one relevant line above them, deduplicated against live work.

| Opening result | First screen | Home when visited |
|---|---|---|
| ResumeDownload | Download checks the saved link and folder. Resume automatically only if previously running. | “Download paused” or live status · **View download** |
| ContinueInstall | Install with both saved paths, fresh space check and no automatic writes | “Installation unfinished · {game}” · **Continue installing** opens review |
| Install | Install with that copy and the usual destination review | “Ready to install · {copy}” · **Choose install folder** |
| Installed | Home | “Installed · {game}” with destination and **View in Library** |
| Home | Home | No history panel or empty placeholders |

Recompute after transitions. Live work takes precedence. A missing copy cannot start Install. A removed game with its copy available can be installed again. A changed copy gets fresh review.

**Layout contract.** Use the existing header, card, facts, status, disclosure, progress and actions widgets with both palettes, embedded icons, 28/17/16/14 point type and 24/12 point gaps. Stack actions below text under 620 points of card space. Wrap paths and errors, allow copying full paths, scroll vertically and keep focused controls visible. Test 560 × 400, 800 and wide at 100%, 150% and 200% in both themes. No hover-only information or colour-only states.

Bold control names below are stable accessible labels. Use links for navigation, buttons for actions, labelled edits and native selection semantics. For repeated rows append “— {kind} — {full path}” to the accessible name, plus source path for duplicate installs. Key by entry identity, never position or progress. Give disclosures expanded state and Enter, Space and automation support. Announce state changes once, never every progress tick.

## 4. Settings screen

**Settings** — “These choices apply on this PC.” One scrolling card with Appearance, Downloads, Sharing and Notifications. Fold **Advanced settings** for connections and the helper. Save valid selections immediately. Text edits use the named Apply button or Enter. Escape restores the last applied value. Keep invalid drafts beside their error and retain the working value. Closed choices cannot enter invalid states.

| Label and help | Control, default and allowed values | Effect and invalid input |
|---|---|---|
| **Appearance** · “Follow Windows changes with your PC’s colour mode.” | Radio group, **Follow Windows** by default, **Light**, **Dark** | Immediate, including system changes. Invalid saved choice resets to Follow Windows. |
| **Default download folder** · “New downloads get their own folder here. Existing files stay where they are.” | Path edit, **Browse for download folder**, **Apply download folder**, **Use standard folder**. Default Downloads\tenfold. Show resolved path. | Next new link only. Require a valid absolute folder path, never a file. “Choose a folder using its full path, like D:\Games.” Recheck availability and space before starting. |
| **Download speed limit** · “Leave some speed for other apps.” | Limit editor below, unlimited | Current and future downloads |
| **Upload speed limit** · “Limit how fast you send files to everyone combined.” | Same editor, unlimited | Current and future shares |
| **Keep this PC awake while downloading** · “The screen can still turn off.” | Checkbox, off | Next download start or resume |
| **Keep this PC awake while sharing** · “If this PC sleeps, your friend loses the connection.” | Checkbox, on | Next share |
| **Flash the taskbar when a long job finishes** · “After a minute or more, only while you’re in another window.” | Checkbox, off | Next completion |
| **Download connections** · “Try 1 if your connection keeps dropping.” | Integer edit, **Apply connections**, default 2 | Next start or resume. “Enter a whole number from 1 to 16.” |
| **Internet sharing helper** · “Choose cloudflared.exe only if tenfold can’t find it. Only choose a program you trust.” | Read-only path, **Choose cloudflared.exe**, **Find automatically** by default | Next internet share. Require an existing local absolute file named cloudflared.exe. “Choose cloudflared.exe or use Find automatically.” Never launch on selection. |

For each direction use **Limit download speed** or **Limit upload speed** checkbox, **Download limit in KiB/s** or **Upload limit in KiB/s** integer edit and **Apply download limit** or **Apply upload limit**. Off means “No limit”. Enabling opens an empty draft if no prior value exists. Unchecking removes the limit immediately. “Enter a whole number from 16 to 1,048,576 KiB/s, or turn the limit off.” Reject zero in the edit. Show “1,024 KiB/s = 1 MiB/s” and a converted preview. Use the same editor everywhere.

Keep remembered compression in Prepare, default Balanced (recommended), with Fast and Smallest and their existing cost descriptions. Keep texture optimisation, exclusions, internet link consent, install target and reuse decisions per job. No switches for verification, space checks, deletion prompts, retries or taskbar progress.

**Persistence.** Show a shared status panel on the first screen and in Settings. Corrupt and moved — “We couldn’t read your settings. We kept the old file at {path} and started with defaults. Your game files are still there.” Partial reset — “We reset these invalid settings: {friendly names}. Other settings were kept.” Identify skipped records separately. Unreadable — “We can’t read your settings. Changes and progress won’t be remembered after you close tenfold.” Block every write when saving is unsafe. Failed save — “Changes are in use, but we couldn’t save them. Keep tenfold open to avoid losing your place.” Offer **Retry saving** only when safe. Keep this warning visible, including on close, and suppress promises of automatic resume. Preserve unknown fields and show technical details on demand.

## 5. Release 1 feature specifications

Each wireframe reads top to bottom. Brackets mark the single main action in that state. Examples use illustrative data.

### Library

    Library
    Downloads · 2
    Example · 8 GB of 24 GB · Paused
    D:\Downloads\tenfold\game-123
    [View download]   More options
    Installed games · 1
    Prepared copies · 1

One card with divided groups, active first then newest within each, omit empty groups. Use real folder names when no game name exists. Show “Size unknown” for unavailable totals. **Refresh Library** runs a fresh check off the UI thread. Empty — “Games and copies you work on in tenfold will appear here.” **Download a game** and secondary **Prepare a game**.

Use one main action per expanded entry, only one expanded at once. **Show details** opens it. Running or paused goes to **View download**, interrupted to **Resume download** after link review, downloaded to **Choose install folder**, prepared to **Share this copy** opening setup, installed to **Open game folder**. **More options** offers **Check this copy** for copies, **Review game update** for prepared copies and **Forget entry**. Never expose saved links. Block conflicting actions while a folder is in use.

Show “File sizes match”, “Folder found”, “Folder not found”, “{n} missing · {m} different sizes” or “Couldn’t read this folder”. Explain “Check files reads the whole copy.” For partial downloads show progress instead of damage. For installed differences say “Your launcher may have changed these files.” Use **Refresh Library** after reconnecting a drive, **Check this copy** for questionable copies and launcher guidance for installed games. Never call a size match verified.

“Forget this entry? Files stay on this PC. tenfold will no longer remember this entry.” Default **Keep entry**, secondary **Forget from Library**. Protect pending, paused and in-use records. Keep confirmed deletion solely on Install. Test forgetting one of two same-name copies leaves both folders and the other record intact.

### Live speed

    Downloading · 35% · About 12 min left
    8 GB of 24 GB · 2 MiB/s
    [Pause download]
    Download speed limit · No limit

Use the Settings editor in a disclosure below Pause and above details. Mirror **Upload speed limit** below Share’s existing controls. Keep names constant and values separate. “Changes apply now and next time.” Synchronise both views. Never reconnect or reset progress. On a real download limit change show “Estimating time left…” until fresh readings arrive. Brief bursts are normal. Keep controls during pause and retry, hide during file checks. Test applying 2,048 while running preserves bytes and stage, updates Settings and resets only the estimate. Removing it restores “No limit”.

### Owner after a patch

    Update a prepared copy
    Game folder · D:\Games\Example
    Prepared copy · E:\Copies\Example
    Protect your personal files · 3 rules kept
    [Update copy]

Enter from Library into Prepare. If sharing, show “Stop sharing before updating. Your friend’s download will be interrupted.” **Go to Share** leads to the existing explicit stop. Wait for shutdown. Never repurpose Share’s Update file list.

Rescan with saved exclusions and preset. Show kept rules, fresh suggestions, counts, sizes and **Leave out** for new items. “Check for new saves, logs and personal files. tenfold can miss some.” Require **I reviewed what my friend will receive**. Block invalid patterns, unreadable sources and missing history. If new exclusions are needed, route to **Prepare a new copy** in an empty folder with combined rules. Older packs may still contain excluded bytes. Never promise removal in place.

Show “Updating game files”, “Checking game files”, “Finishing the game copy” with **Stop update** while cancellable. On confirmed rollback show “Update stopped. Your previous copy is unchanged.” Use the existing update explanation for errors. Missing source — “Reconnect the game drive and try again.” Unreadable — “Close the game and try again.” Unsupported format or unknown rules — “This copy can’t be updated safely. Prepare a new copy.” Preserve technical reasons under details.

Success — “Copy updated” with “Full download · {store_bytes}” and “With the previous complete copy · {fetch_bytes}”. For zero changed bytes say “Nothing new to download.” **Create sharing link** opens Share. “Send your friend the new link.” Test an active share prevents mutation, a new save appears in review and cancelling before commit preserves the old copy.

### Friend after a patch

    Ready to download
    New download · 24 GB
    Earlier download found · D:\Downloads\tenfold\game-123
    Use earlier download · About 900 MB left to download
    Space verdict
    [Start download]

After Check link, offer an unchecked **Use earlier download** only for a safe match. “This replaces the earlier downloaded copy. Your installed game stays as it is until you install again.” Show exact selected folder, total, reusable bytes and remaining estimate. “Missing or damaged files may need downloading again.” Recalculate space on either choice. No match, ambiguous match or deleted copy uses the ordinary new folder. Explicit folders and pending resumes always win. A changed link during resume requires fresh review before switching copies.

After verification use **Choose install folder** and normal target review. “Matching files stay. Different game files will be replaced. Other files stay.” Keep the existing deletion confirmation and add “Keep this download to save time on future updates.” Test with two versions, a paused transfer and a same-size changed file. Verify only matching data is reused, insufficient space blocks start and no installed file changes before Install now.

### Time estimates

    Compression · Balanced (recommended)
    Estimate preparation time
    About 35–55 min · Estimated download 12–16 GB
    [Prepare game]

Use **Estimate preparation time** after exclusions and **Estimate installation time** beside the exact target. Only valid original-folder preparations and install plans qualify. “Takes about 10 seconds and can slow this PC.” For Install add “Writes and removes a small test file beside the game folder.” Never run automatically. During “Measuring on this PC…” offer **Stop estimate** and prevent overlapping work on the same inputs. Cancel or failure returns to the original form. “Couldn’t estimate the time. You can still continue.” Keep space refusals.

Round ranges outward. Show applicable notes — “Only a few files were sampled” when appropriate, otherwise “Only a few samples were measured”, “Texture processing may add time”, “Recently used files may read faster”, “Drive write speed couldn’t be measured”. For Prepare add “Repeated data can make this faster and smaller.” Clear stale results on input changes. Test changing compression discards a late result and Install shows a range without a download size.

### Taskbar and finish notification

    Windows taskbar · paused bar
    Download · Retrying in 29 s
    [Try now]

Use the engine’s combined state across screens. Failure first, then summed known progress, pause or retry, then moving progress for unknown totals. Clear finished and cancelled work. Waiting for a friend has no completion percentage. Keep text and the current screen action authoritative. A successful prepare, update, download, install or full check lasting at least 60 seconds flashes once per completion when enabled and unfocused. Stop on focus. No toast, sound, focus theft or flash on retry or cancellation. Test a fake shell at 59 and 60 seconds, repeated frames and focus return. Missing shell support leaves the app usable.

### Remembering installs

    Installation unfinished · Example
    Downloaded copy · E:\Copies\Example
    Install location · D:\Games\Example
    Enough space
    [Continue installing]

Record both paths and copy identity before work and completion only after success. Preserve the exact destination over Steam suggestions. Recheck identity and space on return. “Files already installed are still there. Continue to finish the installation.” Never resume writes on launch. Missing drive — “Reconnect the drive or choose another folder.” A different target uses **Install now**. Keep Finish in Steam or launcher guidance on success. Test restart after stopping, after success and after replacing the copy at the same path. Expect review, Home and fresh Install respectively.

## 6. Words

- **Library** — “Games and copies tenfold remembers on this PC.”
- **Prepared copy** — “The files you send to your friend.”
- **Downloaded copy** — “The files you install from. Keep them to reuse later.”
- **Installed game** — “The game folder your launcher uses.”
- **Connections** — “How many parts tenfold downloads at once.”
- **KiB/s** — “How much data can move each second.”
- **Update copy** — “Bring your prepared copy up to date after your launcher updates the game.”
- **Estimate** — “A likely range based on a short test on this PC.”

## 7. Engine changes needed

1. Add a read-only reuse preview returning candidate path, recorded identity, reusable bytes, remaining bytes and ambiguity. Restrict to finished, inactive tenfold downloads with matching recorded identity and a compatible game root. Reject overlapping source, install or prepared paths and redirected folders. Shared bytes alone cannot establish lineage. Require an unambiguous predecessor relation or omit the offer. Pin and revalidate the selected path and identities at start. Never enable blind folder selection globally.
2. Confirm changed files of equal size are replaced and interruption can resume against the new identity. If necessary persist the intended new identity alongside pending state. Test cancellation between index commit and file-list publication. Expose a distinct “File list needs updating” recovery result if rollback is no longer possible. Block sharing until repaired.
3. Bind prepared records to their last successful copy identity and mark whether exclusion history is complete, including inherited copies. Unknown provenance requires fresh preparation. Return typed refusal reasons for plain summaries if existing explanations expose format jargon.
4. Ensure opening can recover an install started from Library or a manually chosen copy by updating the last-copy pointer on start. Never equate two unknown identities for automatic continuation. Skip installed-size comparisons against a newer copy.
5. Use existing checked loading, setters, record hooks, jobs, taskbar and rate handles elsewhere. Apply preferences before startup resume. Serialize saves through one guarded writer. No new service or network lookup.

## 8. Build order

| Session | Shippable end state |
|---|---|
| 1 | Guarded persistence, all record hooks, opening and install recovery with restart tests |
| 2 | Accessible Settings, live limits, taskbar feedback and save warnings |
| 3 | Library, health states, safe routing and forgetting |
| 4 | Owner review and update incl. cancellation recovery. Ship only with safe provenance, otherwise keep the entry hidden. |
| 5 | Friend reuse after identity, interruption and space tests. Until then new links use normal downloads. |
| 6 | Optional estimates, cancellation and stale-result tests |

Each increment keeps the original friend journey passing. Check both themes, narrow Menu, keyboard and AccessKit activation before shipping. If sessions 4–5 need more time, release the first three independently.

## 9. Later

1. Locate moved folders with identity checks, then search if long libraries warrant it.
2. Offer stronger Unreal compression only after measuring install costs and explaining the trade-off.
3. Consider share-only copies only if index savings justify permanently losing updates. Never make this the default.

## 10. Risks and open questions

- Can the owner prove the previous version from existing metadata? If unavailable, add a predecessor identifier during update before enabling reuse. A link alone is insufficient.
- Old packs can retain removed files. Explain this before update — “To remove anything previously shared, prepare a new copy.” Confirm how much extra free space update needs before promising a fit.
- Saved links grant access. Keep them out of Library, accessibility labels, diagnostics and screenshots. Decide how long finished records need URLs.
- A disconnected drive can resemble deletion. Keep records and offer refresh. Run disk checks off the UI thread and discard stale results.
- Estimates can compete with other jobs. Keep them optional and clearly separate measured ranges from live time left.
