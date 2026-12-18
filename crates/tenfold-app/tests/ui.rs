//! The app's window, driven headlessly with egui_kittest: the friend's Download and
//! Install flows by clicking and typing as a person would, against a store shared on
//! 127.0.0.1 and a synthetic Steam library.
//!
//! `screenshots` (ignored by default) renders every screen in its main states to PNG
//! files: `TENFOLD_SHOTS=<dir> cargo test --release -p tenfold-app --test ui -- --ignored`.
#![cfg(windows)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use common::{assert_installed, make_game, make_steam, wait};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use tenfold_app::download::Stage;
use tenfold_app::errors::{explain, Activity};
use tenfold_app::job::{Job, Op};
use tenfold_app::ops::{self, PackPlan, Sharing};
use tenfold_app::presets::Preset;
use tenfold_app::ui::{App, Env, Screen};
use tenfold_store::{NoProgress, Progress, Reporter};

const SIZE: [f32; 2] = [1000.0, 820.0];

fn env(base: &Path, steam: Option<PathBuf>, cloudflared: Option<PathBuf>) -> Env {
    Env {
        settings_path: Some(base.join("settings").join("app.json")),
        steam_root: steam,
        cloudflared,
        download_base: base.join("Downloads"),
        dialogs: false,
    }
}

fn harness(app: App) -> Harness<'static, App> {
    Harness::builder()
        .with_size(SIZE)
        .build_ui_state(|ui, app: &mut App| app.show(ui), app)
}

/// Draw frames until `done` holds for the app.
fn frames_until(h: &mut Harness<'static, App>, secs: u64, what: &str, done: impl Fn(&App) -> bool) {
    wait(secs, what, || {
        h.step();
        done(h.state()).then_some(())
    });
}

/// A packed synthetic game, shared on 127.0.0.1.
struct Shared {
    src: PathBuf,
    sharing: Sharing,
}

fn shared_game(base: &Path) -> Shared {
    let src = base.join("game");
    let store = base.join("store");
    make_game(&src);
    ops::pack(
        &PackPlan {
            src: src.clone(),
            store: store.clone(),
            preset: Preset::Fast,
            exclude: vec!["ExampleGame/Saved".into()],
            unreal: false,
        },
        Arc::new(NoProgress),
    )
    .unwrap();
    let sharing = Sharing::start(&store, None).unwrap();
    Shared { src, sharing }
}

#[test]
fn friend_downloads_and_installs() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), None)));
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);

    // A wrong paste first: a plain message, nothing starts.
    h.get_by_label("Link you were sent").click();
    h.run_steps(1);
    h.get_by_label("Link you were sent")
        .type_text("my friend's game");
    h.run_steps(2);
    h.get_by_label("Check link").click();
    h.run_steps(2);
    assert!(h
        .query_by_label_contains("does not look like a link")
        .is_some());
    assert!(matches!(h.state().download.flow.stage, Stage::Idle));

    // The real link.
    h.state_mut().download.flow.link = shared.sharing.local_url.clone();
    h.run_steps(1);
    h.get_by_label("Check link").click();
    frames_until(&mut h, 60, "the link check", |a| {
        matches!(a.download.flow.stage, Stage::Ready(_))
    });
    assert!(h.query_by_label_contains("Free on that drive").is_some());
    h.get_by_label("Start download").click();
    frames_until(&mut h, 120, "the download", |a| {
        matches!(
            a.download.flow.stage,
            Stage::Done { .. } | Stage::Failed { .. }
        )
    });
    assert!(
        h.query_by_label("Download complete and checked").is_some(),
        "download did not complete"
    );
    // Saved for next time: nothing pending, the store to install.
    let saved = tenfold_app::settings::Settings::load(&t.path().join("settings/app.json"));
    assert_eq!(saved.download, None);
    let store = saved.downloaded_store.clone().unwrap();

    // Install: the Steam game's folder is found and filled in.
    h.get_by_label("Next: Install").click();
    frames_until(&mut h, 60, "the space check", |a| {
        a.screen == Screen::Install
            && !a.install.working()
            && a.install.dest.contains("Example Game")
    });
    assert_eq!(PathBuf::from(&h.state().install.dest), steam.game_dir);
    assert!(h
        .query_by_label_contains("This looks like Example Game")
        .is_some());
    assert!(h.query_by_label_contains("Space needed").is_some());
    h.get_by_label("Install now").click();
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    assert!(h.query_by_label("The game is installed").is_some());
    assert!(h
        .query_by_label_contains("Verify integrity of game files")
        .is_some());
    assert_installed(&shared.src, &steam.game_dir);

    // Deleting the download is offered, asks first, and only then deletes.
    assert!(store.exists());
    h.get_by_label("Delete the downloaded copy…").click();
    h.run_steps(2);
    assert!(store.exists());
    h.get_by_label("Yes, delete it").click();
    frames_until(&mut h, 30, "the delete", |a| !a.install.working());
    h.run_steps(2);
    assert!(!store.exists());
    assert!(h
        .query_by_label_contains("Deleted the downloaded copy")
        .is_some());
    let saved = tenfold_app::settings::Settings::load(&t.path().join("settings/app.json"));
    assert_eq!(saved.downloaded_store, None);
}

#[test]
fn reopening_resumes_the_download_then_installs_into_a_chosen_folder() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let settings = t.path().join("settings").join("app.json");

    // A download recorded as running when the app was closed.
    let dir = t.path().join("dl");
    let pending = tenfold_app::settings::Settings {
        download: Some(tenfold_app::settings::PendingDownload {
            url: format!("{}manifest.json", shared.sharing.local_url),
            dir: dir.clone(),
            paused: false,
        }),
        ..Default::default()
    };
    pending.save(&settings).unwrap();
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), None)));
    frames_until(&mut h, 120, "the resumed download", |a| {
        matches!(
            a.download.flow.stage,
            Stage::Done { .. } | Stage::Failed { .. }
        )
    });
    assert!(h.query_by_label("Download complete and checked").is_some());

    // Install into a folder: the check shows the space, and the button needs room.
    h.get_by_label("Next: Install").click();
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working() && !a.install.dest.is_empty()
    });
    assert!(h.query_by_label("Install now").is_some());
    // With no Steam match the folder can be typed.
    h.state_mut()
        .install
        .set_dest(&t.path().join("Games").join("Example"));
    frames_until(&mut h, 60, "the new space check", |a| !a.install.working());
    h.run_steps(2);
    h.get_by_label("Install now").click();
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    assert_installed(&shared.src, &t.path().join("Games").join("Example"));
    assert!(h.query_by_label_contains("launcher").is_some());
}

// ---------------------------------------------------------------------------- Screenshots

/// A job that reports steady progress until dropped (for "running" screenshots).
fn fake_job<T: Send + 'static>(phase: &'static str, total: u64, files: u64) -> Job<T> {
    Job::spawn("fake", move |s| {
        let start = std::time::Instant::now();
        loop {
            let done = ((start.elapsed().as_secs_f64() * 42.0e6) as u64 + total / 3).min(total);
            s.update(&Progress {
                phase,
                bytes_done: done,
                bytes_total: total,
                files_done: files * done / total,
                files_total: files,
                current: Some("packs/00012.pack".into()),
            });
            tenfold_store::progress::check(&*s)?;
            std::thread::sleep(Duration::from_millis(20));
        }
    })
}

fn shot(h: &mut Harness<'static, App>, dir: &Path, name: &str) {
    h.remove_cursor();
    h.run_steps(3);
    let img = h.render().expect("render");
    let path = dir.join(format!("{name}.png"));
    img.save(&path).unwrap();
    eprintln!("wrote {}", path.display());
}

/// A stand-in for cloudflared that prints the quick-tunnel box and waits.
fn fake_cloudflared(dir: &Path) -> PathBuf {
    let p = dir.join("cloudflared.cmd");
    std::fs::write(
        &p,
        "@echo off\r\n\
         echo 2026-12-18T10:00:00Z INF Requesting new quick Tunnel on trycloudflare.com... 1>&2\r\n\
         echo 2026-12-18T10:00:01Z INF ^|  https://quiet-river-maple-oak.trycloudflare.com  ^| 1>&2\r\n\
         ping -n 120 127.0.0.1 >nul\r\n",
    )
    .unwrap();
    p
}

/// A download folder as a friend's PC would show it (docs screenshots only).
const DOC_DOWNLOAD: &str = r"C:\Users\Friend\Downloads\tenfold\game-474036eb";

#[test]
#[ignore = "writes PNG files; run with TENFOLD_SHOTS=<dir>"]
fn screenshots() {
    let out = PathBuf::from(std::env::var_os("TENFOLD_SHOTS").expect("set TENFOLD_SHOTS"));
    std::fs::create_dir_all(&out).unwrap();
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let cf = fake_cloudflared(t.path());
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), Some(cf))));

    // Download.
    h.run_steps(2);
    shot(&mut h, &out, "download-1-idle");
    h.state_mut().download.flow.link = shared.sharing.local_url.clone();
    h.get_by_label("Check link").click();
    frames_until(&mut h, 60, "check", |a| {
        matches!(a.download.flow.stage, Stage::Ready(_))
    });
    shot(&mut h, &out, "download-2-ready");
    let prepared = h.state().download.flow.prepared().unwrap().clone();
    h.state_mut().download.flow.stage = Stage::Running {
        job: fake_job("fetch", 41 << 30, 48),
        prepared: prepared.clone(),
        attempt: 0,
    };
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, &out, "download-3-running");
    // For docs/: the same screen with neutral paths in place of this PC's temp folders.
    let real = {
        let f = &mut h.state_mut().download.flow;
        let real = (f.link.clone(), f.dir.clone());
        f.link =
            "https://quiet-river-maple-oak.trycloudflare.com/3f9c2a7e5b1d48c6a0e7f2b9d4c81a65/"
                .into();
        f.dir = DOC_DOWNLOAD.into();
        real
    };
    shot(&mut h, &out, "doc-download");
    (
        h.state_mut().download.flow.link,
        h.state_mut().download.flow.dir,
    ) = real;
    let net = anyhow!("connection reset by peer")
        .context(tenfold_share::GaveUp("packs/00012.pack".into()));
    h.state_mut().download.flow.stage = Stage::Waiting {
        until: std::time::Instant::now() + Duration::from_secs(29),
        attempt: 2,
        error: explain(&net, Activity::Download),
        prepared: Some(prepared.clone()),
    };
    shot(&mut h, &out, "download-4-error-retrying");
    let gone =
        anyhow!("GET https://quiet-river-maple-oak.trycloudflare.com/x/manifest.json: status 404");
    h.state_mut().download.flow.stage = Stage::Failed {
        error: explain(&gone, Activity::CheckLink),
        prepared: None,
    };
    shot(&mut h, &out, "download-5-error-link");
    h.state_mut().download.flow.stage = Stage::Ready(prepared);
    h.run_steps(2);
    h.get_by_label("Start download").click();
    frames_until(&mut h, 120, "download", |a| {
        matches!(a.download.flow.stage, Stage::Done { .. })
    });
    shot(&mut h, &out, "download-6-done");

    // Install.
    h.get_by_label("Next: Install").click();
    frames_until(&mut h, 60, "space", |a| {
        !a.install.working() && a.install.dest.contains("Example Game")
    });
    shot(&mut h, &out, "install-1-ready");
    let dest = PathBuf::from(&h.state().install.dest);
    h.state_mut().install.run = Op::Running(fake_job("restore", 41 << 30, 2300));
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, &out, "install-2-running");
    let full = anyhow!(std::io::Error::from_raw_os_error(112)).context("write Game.pak");
    h.state_mut().install.run = Op::Failed(explain(&full, Activity::Install));
    shot(&mut h, &out, "install-3-error");
    h.state_mut().install.run = Op::Idle;
    h.run_steps(2);
    h.get_by_label("Install now").click();
    frames_until(&mut h, 120, "install", |a| !a.install.running());
    shot(&mut h, &out, "install-4-done");
    assert_installed(&shared.src, &dest);

    // Pack.
    h.state_mut().screen = Screen::Pack;
    h.state_mut().pack.src = shared.src.display().to_string();
    frames_until(&mut h, 60, "scan", |a| !a.pack.working());
    h.state_mut().pack.store = t.path().join("store2").display().to_string();
    shot(&mut h, &out, "pack-1-idle");
    h.get_by_label("Add").click();
    h.run_steps(2);
    h.state_mut().pack.run = Op::Running(fake_job("ingest", 38 << 30, 2300));
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, &out, "pack-2-running");
    let real = {
        let p = &mut h.state_mut().pack;
        let real = (p.src.clone(), p.store.clone());
        p.src = r"D:\SteamLibrary\steamapps\common\Example Game".into();
        p.store = r"D:\tenfold\Example Game".into();
        real
    };
    shot(&mut h, &out, "doc-pack");
    (h.state_mut().pack.src, h.state_mut().pack.store) = real;
    let bad = anyhow!(std::io::Error::from_raw_os_error(32)).context("open Game.pak");
    h.state_mut().pack.run = Op::Failed(explain(&bad, Activity::Pack));
    shot(&mut h, &out, "pack-3-error");
    h.state_mut().pack.run = Op::Idle;
    h.run_steps(2);
    h.get_by_label("Start packing").click();
    frames_until(&mut h, 120, "pack", |a| !a.pack.running());
    shot(&mut h, &out, "pack-4-done");

    // Share (through the stand-in tunnel).
    h.get_by_label("Next: Share").click();
    h.run_steps(2);
    shot(&mut h, &out, "share-1-idle");
    h.get_by_label("Start sharing").click();
    frames_until(&mut h, 30, "sharing", |a| a.share.active());
    std::thread::sleep(Duration::from_millis(1500));
    shot(&mut h, &out, "share-2-running");
    h.state_mut().share.store = r"D:\tenfold\Example Game".into();
    shot(&mut h, &out, "doc-share");
    h.get_by_label("Stop sharing").click();
    h.run_steps(2);

    // Verify.
    h.state_mut().screen = Screen::Verify;
    h.state_mut().verify.store = t.path().join("store2").display().to_string();
    h.run_steps(2);
    shot(&mut h, &out, "verify-1-idle");
    h.get_by_label("Check store").click();
    frames_until(&mut h, 60, "verify", |a| !a.verify.running());
    shot(&mut h, &out, "verify-2-done");
    let damaged = anyhow!("ExampleGame/Content/Paks/ExampleGame-Windows.pak: BLAKE3 mismatch");
    h.state_mut().verify.run = Op::Failed(explain(&damaged, Activity::Verify));
    shot(&mut h, &out, "verify-3-error");
}
