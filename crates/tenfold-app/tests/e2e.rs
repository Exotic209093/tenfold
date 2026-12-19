//! End to end without the internet, through the same code the app's screens run:
//! pack a synthetic game, share it on 127.0.0.1, download it with the Download flow
//! (page link as pasted, pause and resume, restart and automatic retry), find the
//! game's folder in a synthetic Steam library, install, and compare byte for byte.

mod common;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{assert_installed, make_game, make_steam, wait};
use tenfold_app::download::{Download, Stage};
use tenfold_app::library::startup_download;
use tenfold_app::ops::{self, FolderState, PackPlan, Public, Sharing, UpdatePlan};
use tenfold_app::presets::Preset;
use tenfold_app::reuse::{check_reuse, reuse_preview, ReuseInvalid, ReusePreview};
use tenfold_app::settings::{PendingDownload, Preferences, Settings};
use tenfold_app::{space, steam};
use tenfold_share::lineage::manifest_copy_id;
use tenfold_share::serve::{ServeEvents, ServeOptions, Server, Transfer};
use tenfold_share::{check_store, read_manifest};
use tenfold_store::NoProgress;

fn pack(src: &Path, store: &Path) {
    let packed = ops::pack(
        &PackPlan {
            src: src.to_path_buf(),
            store: store.to_path_buf(),
            preset: Preset::Fast,
            exclude: vec!["ExampleGame/Saved".into()],
            unreal: false,
        },
        Arc::new(NoProgress),
    )
    .unwrap();
    assert_eq!(packed.ingest.files, 6);
    assert_eq!(packed.excluded_files, 2);
}

/// Tick the flow until it is Done; panic on Failed.
fn until_done(dl: &mut Download) {
    wait(120, "download", || {
        dl.tick();
        match &dl.stage {
            Stage::Done { .. } => Some(()),
            Stage::Failed { error, .. } => panic!("download failed: {error:?}"),
            _ => None,
        }
    });
}

/// Install the downloaded store into the Steam game's folder the app would suggest.
fn install_into_steam(base: &Path, store: &Path, src: &Path) {
    let steam_dir = make_steam(base);
    let libs = steam::libraries(&steam_dir.root).unwrap();
    let info = ops::store_info(store).unwrap();
    let (li, ai) = steam::best_match(&libs, &info.tops).expect("the game is found in Steam");
    let dest = libs[li].game_dir(&libs[li].apps[ai]);
    assert_eq!(libs[li].apps[ai].name, "Example Game");
    assert_eq!(dest, steam_dir.game_dir);
    let need = ops::install_need(&info, &dest);
    assert!(need.fits(space::free_space(&dest).unwrap()));
    let r = ops::install(store, &dest, &NoProgress).unwrap();
    assert_eq!(r.files, 6);
    // The older ExampleGame.exe that was there is replaced.
    assert_eq!(r.replaced, 1);
    assert_installed(src, &dest);
}

#[test]
fn pack_share_download_install() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    pack(&src, &store);

    // The owner shares on this PC only (no tunnel in tests).
    let mut sharing = Sharing::start(&store, None).unwrap();
    assert_eq!(sharing.public(), Public::Off);
    assert!(sharing.local_url.starts_with("http://127.0.0.1:"));

    // The friend pastes the page link, with stray spaces and quotes.
    let mut dl = Download::new(t.path().join("Downloads"));
    dl.link = format!("  \"{}\"  ", sharing.local_url);
    dl.check().unwrap();
    let p = wait(60, "link check", || {
        dl.tick();
        match &dl.stage {
            Stage::Ready(p) => Some(p.clone()),
            Stage::Failed { error, .. } => panic!("check failed: {error:?}"),
            _ => None,
        }
    });
    assert_eq!(p.folder, FolderState::Empty);
    assert!(p.blocker().is_none(), "{:?}", p.blocker());
    assert!(p.dir.starts_with(t.path().join("Downloads")));
    assert_eq!(p.need.present, 0);
    assert_eq!(p.need.total, p.manifest.total_bytes);

    // Start, pause straight away, resume.
    dl.start().unwrap();
    let running = dl.pending().unwrap();
    assert!(!running.paused);
    dl.pause();
    wait(60, "pause", || {
        dl.tick();
        matches!(dl.stage, Stage::Paused(_) | Stage::Done { .. }).then_some(())
    });
    if let Stage::Paused(_) = dl.stage {
        assert!(dl.pending().unwrap().paused);
        dl.start().unwrap();
    }
    until_done(&mut dl);
    assert!(dl.pending().is_none());
    let downloaded = dl.finished().unwrap().to_path_buf();
    assert_eq!(downloaded, p.dir);
    let Stage::Done { result, .. } = &dl.stage else {
        unreachable!()
    };
    assert!(result.check.is_ok());

    // The same link again finds the finished download in the same folder.
    let mut again = Download::new(t.path().join("Downloads"));
    again.link = sharing.local_url.replace("/manifest.json", "");
    again.check().unwrap();
    let p2 = wait(60, "second check", || {
        again.tick();
        match &again.stage {
            Stage::Ready(p) => Some(p.clone()),
            _ => None,
        }
    });
    assert_eq!(p2.folder, FolderState::SameDownload);
    assert_eq!(p2.need.to_write, 0);

    // The owner sees the transfers.
    assert!(sharing.stats().bytes_sent >= p.manifest.total_bytes);
    assert!(sharing.log.snapshot().completed_files >= p.manifest.total_files);
    sharing.stop();

    install_into_steam(t.path(), &downloaded, &src);
}

/// Records nothing (the server's events are not under test here).
struct Quiet;
impl ServeEvents for Quiet {
    fn transfer(&self, _: &Transfer) {}
}

#[test]
fn restart_while_offline_waits_and_resumes() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    pack(&src, &store);

    // A port with nothing listening on it yet.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let token = "resumetest123";
    let pending = PendingDownload {
        url: format!("http://127.0.0.1:{port}/{token}/manifest.json"),
        dir: t.path().join("dl"),
        paused: false,
    };

    // The app opens with a download recorded as running; the link does not answer.
    let mut dl = Download::new(t.path().join("Downloads"));
    dl.resume(&pending);
    assert_eq!(dl.pending(), Some(pending.clone()));
    wait(90, "a scheduled retry", || {
        dl.tick();
        match &dl.stage {
            Stage::Waiting { error, .. } => Some(error.clone()),
            Stage::Failed { error, .. } => panic!("gave up instead of waiting: {error:?}"),
            _ => None,
        }
    });
    assert!(dl.retry_in().is_some());
    // Still saved, so closing the app now keeps it.
    assert_eq!(dl.pending(), Some(pending.clone()));

    // The owner starts sharing again on that port; "Try now" carries on by itself.
    let server = Arc::new(
        Server::new(
            &store,
            ServeOptions {
                bind: ([127, 0, 0, 1], port).into(),
                token: Some(token.into()),
                ..ServeOptions::default()
            },
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (server, stop) = (server.clone(), stop.clone());
        std::thread::spawn(move || server.run(&stop, &Quiet, std::time::Duration::from_secs(1)))
    };
    dl.start().unwrap();
    until_done(&mut dl);
    assert_eq!(dl.finished(), Some(pending.dir.as_path()));
    stop.store(true, Ordering::Relaxed);
    runner.join().unwrap().unwrap();

    install_into_steam(t.path(), &pending.dir, &src);
}

/// The Settings screen's speed limits and connections reach the share and the
/// download, and a change applies to a download that is running. Only upper bounds on
/// speed, with generous time allowances (the machine may be busy).
#[test]
fn settings_limit_a_share_and_a_download() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    pack(&src, &store);

    let mut prefs = Preferences::default();
    prefs.set_upload_limit_kib(Some(256)).unwrap();
    prefs.set_download_limit_kib(Some(32)).unwrap();
    prefs.set_connections(3).unwrap();
    let sharing = Sharing::start_with(&store, None, &prefs.share_options()).unwrap();
    assert_eq!(sharing.upload_limit(), Some(256 * 1024));

    let mut dl = Download::new(t.path().join("Downloads"));
    dl.set_options(&prefs.download_options());
    assert_eq!(dl.options().connections, 3);
    assert_eq!(dl.options().limit.limit(), Some(32 * 1024));
    dl.link = sharing.local_url.clone();
    dl.check().unwrap();
    let total = wait(60, "link check", || {
        dl.tick();
        match &dl.stage {
            Stage::Ready(p) => Some(p.manifest.total_bytes),
            Stage::Failed { error, .. } => panic!("check failed: {error:?}"),
            _ => None,
        }
    });
    // Over a minute at 32 KiB/s.
    assert!(total > 2 << 20, "{total}");
    let started = Instant::now();
    dl.start().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    dl.tick();
    let secs = started.elapsed().as_secs_f64();
    let Stage::Running { job, .. } = &mut dl.stage else {
        panic!("a limited download finished or failed early");
    };
    let done = job.progress().map_or(0, |(p, _, _)| p.bytes_done);
    // rate * time + burst + a chunk per connection + slack for late reports.
    let allowed = (32.0 * 1024.0 * secs) as u64 + (16 << 10) + 3 * 1638 + (256 << 10);
    assert!(done <= allowed, "{done} bytes in {secs:.2}s at 32 KiB/s");

    // Lift both limits while it runs: the rest arrives promptly.
    dl.set_download_limit(None);
    sharing.set_upload_limit(None);
    assert_eq!(sharing.upload_limit(), None);
    let lifted = Instant::now();
    until_done(&mut dl);
    assert!(
        lifted.elapsed() < Duration::from_secs(60),
        "{:?}",
        lifted.elapsed()
    );
    let downloaded = dl.finished().unwrap().to_path_buf();
    let dest = t.path().join("installed");
    ops::install(&downloaded, &dest, &NoProgress).unwrap();
    assert_installed(&src, &dest);
}

/// Check `url` with the Download flow and wait for Ready; the checked manifest.
fn check_link(dl: &mut Download, url: &str) -> Arc<tenfold_share::Manifest> {
    dl.link = url.to_string();
    dl.check().unwrap();
    wait(60, "link check", || {
        dl.tick();
        match &dl.stage {
            Stage::Ready(p) => Some(p.manifest.clone()),
            Stage::Failed { error, .. } => panic!("check failed: {error:?}"),
            _ => None,
        }
    })
}

/// Download `url` as the friend's app does, recording it in `settings`; with `reuse`,
/// use the reuse preview's offer if there is one. Returns the folder, the fetch report
/// and the preview.
fn friend_download(
    base: &Path,
    url: &str,
    settings: &mut Settings,
    reuse: bool,
) -> (PathBuf, tenfold_share::FetchReport, ReusePreview) {
    let mut dl = Download::new(base.to_path_buf());
    let m = check_link(&mut dl, url);
    let preview = check_reuse(url, settings, &m, &NoProgress).unwrap();
    if let (true, ReusePreview::Offer(o)) = (reuse, &preview) {
        dl.set_reuse(Some(o.clone()));
        assert_eq!(dl.prepared().unwrap().dir, o.dir);
    }
    let dir = dl.prepared().unwrap().dir.clone();
    settings.record_download_started(&dir, manifest_copy_id(&m).as_deref());
    dl.start().unwrap();
    until_done(&mut dl);
    let Stage::Done { result, .. } = &dl.stage else {
        unreachable!()
    };
    settings.record_download_finished(&dir);
    (dir, result.fetch.clone(), preview)
}

/// The owner's copy of the synthetic game, recorded as the app records it.
fn owner_copy(src: &Path, store: &Path) -> Settings {
    let plan = PackPlan {
        src: src.to_path_buf(),
        store: store.to_path_buf(),
        preset: Preset::Fast,
        exclude: vec!["ExampleGame/Saved".into()],
        unreal: false,
    };
    let packed = ops::pack(&plan, Arc::new(NoProgress)).unwrap();
    let mut s = Settings::default();
    s.record_prepared(&plan, &packed);
    s
}

/// Patch the game: one file changed in place with the same size, one added, and a new
/// personal file (left out).
fn patch(src: &Path, seed: u64) -> &'static str {
    let changed = "ExampleGame/Content/Movies/intro.bin";
    let len = std::fs::metadata(src.join(changed)).unwrap().len() as usize;
    std::fs::write(src.join(changed), common::bytes(seed, len)).unwrap();
    std::fs::write(
        src.join(format!("ExampleGame/Content/Paks/patch_{seed}.pak")),
        common::bytes(seed + 1, 300 << 10),
    )
    .unwrap();
    std::fs::write(src.join("ExampleGame/Saved/Logs/new.log"), b"private").unwrap();
    changed
}

fn update(owner: &mut Settings, store: &Path) -> ops::UpdatedCopy {
    let plan = UpdatePlan::from_record(&owner.prepared[0]).unwrap();
    let up = ops::update_copy(&plan, Arc::new(NoProgress)).unwrap();
    if let Some(c) = &up.committed {
        assert_eq!(c.store, store);
        assert!(owner.record_updated(c));
    }
    up
}

/// After a game patch the owner updates the prepared copy; a friend who has the
/// previous copy is offered the earlier folder, downloads only the new and changed
/// files into it, and installs the patched game over the earlier install (a changed
/// file of the same size is replaced).
#[test]
fn a_patch_is_shared_as_only_the_new_files() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    let mut owner = owner_copy(&src, &store);
    let downloads = t.path().join("Downloads");
    let mut friend = Settings::default();

    let mut sharing = Sharing::start(&store, None).unwrap();
    let (first, report, preview) =
        friend_download(&downloads, &sharing.local_url, &mut friend, true);
    assert_eq!(report.skipped, 0);
    assert_eq!(preview, ReusePreview::None, "nothing to reuse yet");
    sharing.stop();
    let dest = t.path().join("installed");
    friend.record_install_started(&first, &dest);
    let r = ops::install(&first, &dest, &NoProgress).unwrap();
    friend.record_install_finished(&first, &dest, &r);

    let changed = patch(&src, 77);
    let up = update(&mut owner, &store);
    let u = &up.update;
    assert_eq!((u.modified, u.added, u.removed), (1, 1, 0), "{u:?}");
    assert!(u.committed && up.lineage_written && up.old_data_kept);
    assert!(
        up.fetch_files >= 2 && up.fetch_files < up.store_files,
        "{up:?}"
    );
    assert!(up.fetch_bytes * 2 < up.store_bytes, "{up:?}");
    assert!(check_store(&store, &NoProgress).unwrap().is_ok());
    let info = ops::store_info(&store).unwrap();
    assert!(info.files.iter().all(|(p, _)| !p.contains("Saved")));

    let sharing = Sharing::start(&store, None).unwrap();
    let (again, report, preview) =
        friend_download(&downloads, &sharing.local_url, &mut friend, true);
    let ReusePreview::Offer(offer) = preview else {
        panic!("no offer: {preview:?}");
    };
    assert_eq!(again, first);
    assert_eq!(offer.dir, first);
    assert_eq!(offer.remaining_bytes, up.fetch_bytes);
    assert_eq!(offer.reusable_bytes + offer.remaining_bytes, up.store_bytes);
    assert_eq!(report.downloaded, up.fetch_files, "{report:?}");
    assert_eq!(report.received_bytes, up.fetch_bytes, "{report:?}");
    assert_eq!(report.skipped, up.store_files - up.fetch_files);

    // Installing over the earlier install replaces the same-size changed file.
    let before = std::fs::read(dest.join(changed)).unwrap();
    let r = ops::install(&again, &dest, &NoProgress).unwrap();
    assert!(r.replaced >= 1, "{r:?}");
    let after = std::fs::read(dest.join(changed)).unwrap();
    assert_eq!(before.len(), after.len());
    assert_ne!(before, after);
    assert_installed(&src, &dest);
    assert!(!dest.join("ExampleGame/Saved/Logs/new.log").exists());
}

/// A junction (Windows) or symbolic link (elsewhere) at `link` to `target`.
fn redirect(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "mklink /J failed");
    }
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let dst = to.join(e.file_name());
        if e.path().is_dir() {
            copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), dst).unwrap();
        }
    }
}

/// The reuse offer is made only for a proven predecessor in a safe folder, and is
/// checked again when the download starts.
#[test]
fn reuse_is_offered_only_when_proven_safe() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    let mut owner = owner_copy(&src, &store);
    let old_id = owner.prepared[0].copy_id.clone();
    // The friend's finished download of the first copy (a plain copy of the folder).
    let dl = t.path().join("Downloads").join("game-1");
    copy_dir(&store, &dl);
    let mut friend = Settings::default();
    friend.record_download_finished(&dl);
    assert_eq!(friend.downloads[0].copy_id, old_id);

    patch(&src, 91);
    update(&mut owner, &store);
    let m = read_manifest(&store).unwrap();
    let lineage = tenfold_share::read_lineage(&store).unwrap().unwrap();
    assert!(lineage.belongs_to(&m) && lineage.descends_from(&old_id));
    let offer = |s: &Settings, l: Option<&tenfold_share::Lineage>| reuse_preview(s, &m, l);

    // Proven: offered.
    let ReusePreview::Offer(o) = offer(&friend, Some(&lineage)) else {
        panic!("no offer");
    };
    assert_eq!(
        (o.dir.as_path(), o.previous_copy.as_str()),
        (dl.as_path(), old_id.as_str())
    );
    assert!(o.reusable_bytes > 0 && o.remaining_bytes > 0);

    // No lineage (a static host, an older server): shared bytes alone are no proof.
    assert_eq!(offer(&friend, None), ReusePreview::None);
    // A lineage for another copy is ignored.
    let mut other = lineage.clone();
    other.copy = "0".repeat(64);
    assert_eq!(offer(&friend, Some(&other)), ReusePreview::None);
    // Not a listed predecessor.
    let mut s = friend.clone();
    s.downloads[0].copy_id = "a".repeat(64);
    assert_eq!(offer(&s, Some(&lineage)), ReusePreview::None);
    // Unfinished, or the pending download.
    let mut s = friend.clone();
    s.downloads[0].finished = None;
    assert_eq!(offer(&s, Some(&lineage)), ReusePreview::None);
    let mut s = friend.clone();
    s.download = Some(PendingDownload {
        url: "http://127.0.0.1:1/t/manifest.json".into(),
        dir: dl.clone(),
        paused: true,
    });
    assert_eq!(offer(&s, Some(&lineage)), ReusePreview::None);
    // Another game's folders.
    let mut l = lineage.clone();
    l.roots = vec!["OtherGame".into()];
    assert_eq!(offer(&friend, Some(&l)), ReusePreview::None);
    // Overlapping an installed game, a prepared copy or its game folder.
    let mut s = friend.clone();
    s.record_install_started(&store, &dl.join("installed-here"));
    s.downloaded_store = None;
    assert_eq!(offer(&s, Some(&lineage)), ReusePreview::None);
    let mut s = friend.clone();
    s.packed_store = Some(t.path().join("Downloads"));
    assert_eq!(offer(&s, Some(&lineage)), ReusePreview::None);

    // Two finished downloads of the predecessor: ambiguous, no offer.
    let dl2 = t.path().join("Downloads").join("game-2");
    copy_dir(&dl, &dl2);
    let mut s = friend.clone();
    s.record_download_finished(&dl2);
    let ReusePreview::Ambiguous { candidates } = offer(&s, Some(&lineage)) else {
        panic!("not ambiguous");
    };
    assert_eq!(candidates.len(), 2);

    // Reached through a junction or link: refused.
    let link = t.path().join("linked");
    redirect(&dl2, &link);
    let mut s = friend.clone();
    s.downloads.clear();
    s.record_download_finished(&link);
    assert_eq!(offer(&s, Some(&lineage)), ReusePreview::None);
    assert!(tenfold_app::reuse::redirected(&link));
    assert!(!tenfold_app::reuse::redirected(&dl));
    // A link higher up the path redirects everything below it; a folder that does not
    // exist cannot be vouched for.
    let above = t.path().join("above");
    redirect(&t.path().join("Downloads"), &above);
    assert!(tenfold_app::reuse::redirected(&above.join("game-1")));
    assert!(tenfold_app::reuse::redirected(&t.path().join("missing")));

    // Pinned and checked again at start.
    assert_eq!(o.revalidate(&m), Ok(()));
    let older = read_manifest(&dl).unwrap();
    assert_eq!(o.revalidate(&older), Err(ReuseInvalid::LinkChanged));
    let mut flow = Download::new(t.path().join("Downloads"));
    let sharing = Sharing::start(&store, None).unwrap();
    check_link(&mut flow, &sharing.local_url);
    let own = flow.prepared().unwrap().dir.clone();
    assert_ne!(own, dl);
    flow.set_reuse(Some(o.clone()));
    assert_eq!(flow.prepared().unwrap().dir, dl);
    std::fs::remove_file(dl.join("index.bin")).unwrap();
    assert_eq!(o.revalidate(&m), Err(ReuseInvalid::FolderChanged));
    let why = flow.start().unwrap_err();
    assert!(why.contains("can't be reused"), "{why}");
    assert!(flow.reuse().is_none());
    assert_eq!(flow.prepared().unwrap().dir, own);
    // Dropping the offer goes back to the copy's own folder as well.
    flow.set_reuse(None);
    assert_eq!(flow.prepared().unwrap().dir, own);
}

/// A reuse download that is interrupted resumes against the new copy after a restart;
/// a link that gives yet another copy waits for review instead of continuing.
#[test]
fn an_interrupted_reuse_resumes_against_the_new_copy() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    let store = t.path().join("store");
    make_game(&src);
    let mut owner = owner_copy(&src, &store);
    let downloads = t.path().join("Downloads");
    let mut friend = Settings::default();
    let mut sharing = Sharing::start(&store, None).unwrap();
    let (first, _, _) = friend_download(&downloads, &sharing.local_url, &mut friend, false);
    sharing.stop();

    patch(&src, 55);
    update(&mut owner, &store);
    let sharing = Sharing::start(&store, None).unwrap();
    let url = format!("{}manifest.json", sharing.local_url);
    let mut dl = Download::new(downloads.clone());
    let m = check_link(&mut dl, &url);
    let ReusePreview::Offer(o) = check_reuse(&url, &friend, &m, &NoProgress).unwrap() else {
        panic!("no offer");
    };
    dl.set_reuse(Some(o.clone()));
    // Slow, so it can be stopped part way.
    dl.set_download_limit(Some(16 << 10));
    let new_id = manifest_copy_id(&m).unwrap();
    friend.record_download_started(&first, Some(&new_id));
    dl.start().unwrap();
    friend.download = dl.pending();
    // The app closes: the pending download and the expected copy are what is saved.
    drop(dl);
    let saved = t.path().join("app.json");
    friend.save(&saved).unwrap();
    let friend = Settings::load(&saved);
    assert_eq!(friend.expected_copy(&first), Some(new_id.as_str()));

    // Reopened: preferences first (no limit), then the resume, against the new copy.
    let mut dl = startup_download(&friend, downloads.clone());
    assert_eq!(dl.options().limit.limit(), None);
    until_done(&mut dl);
    assert!(!dl.link_changed());
    assert_eq!(dl.finished().unwrap(), first.as_path());
    assert_eq!(
        tenfold_app::library::copy_id(&first).as_deref(),
        Some(new_id.as_str())
    );
    let dest = t.path().join("installed");
    ops::install(&first, &dest, &NoProgress).unwrap();
    assert_installed(&src, &dest);

    // The same pending download, but the link now gives another copy: it stops at
    // Ready for review instead of carrying on.
    let mut stale = friend.clone();
    stale.downloads[0].copy_id = "b".repeat(64);
    let mut dl = startup_download(&stale, downloads);
    wait(60, "link check", || {
        dl.tick();
        matches!(dl.stage, Stage::Ready(_)).then_some(())
    });
    assert!(dl.link_changed());
    std::thread::sleep(std::time::Duration::from_millis(200));
    dl.tick();
    assert!(
        matches!(dl.stage, Stage::Ready(_)),
        "must not start by itself"
    );
}
