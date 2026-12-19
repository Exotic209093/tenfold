//! The app's window, driven headlessly with egui_kittest: the friend's Download and
//! Install flows by clicking and typing as a person would, against a store shared on
//! 127.0.0.1 and a synthetic Steam library; Home, navigation, the step indicator,
//! advanced options, sharing without a public link, the check results, both colour
//! modes and the narrow layout. Navigation and Licences are also driven through
//! AccessKit alone, as UI Automation does without a pointer.
//!
//! `screenshots` (ignored by default) renders every screen in its states to PNG files,
//! in dark and light mode, at the normal size, narrow and large:
//! `TENFOLD_SHOTS=<dir> cargo test --release -p tenfold-app --test ui screenshots -- --ignored`.
#![cfg(windows)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use common::{assert_installed, make_game, make_steam, wait};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use tenfold_app::download::Stage;
use tenfold_app::errors::{explain, Activity};
use tenfold_app::job::{Job, Op};
use tenfold_app::ops::{self, PackPlan, Sharing, Verified};
use tenfold_app::presets::Preset;
use tenfold_app::settings::{PendingDownload, Settings};
use tenfold_app::ui::{theme, App, Env, Screen};
use tenfold_store::{NoProgress, Progress, Reporter};

use eframe::egui;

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

fn harness_with(app: App, size: [f32; 2], theme: egui::Theme) -> Harness<'static, App> {
    Harness::builder()
        .with_size(size)
        .with_theme(theme)
        .build_ui_state(|ui, app: &mut App| app.show(ui), app)
}

fn harness(app: App) -> Harness<'static, App> {
    harness_with(app, SIZE, egui::Theme::Dark)
}

/// Draw frames until `done` holds for the app.
fn frames_until(h: &mut Harness<'static, App>, secs: u64, what: &str, done: impl Fn(&App) -> bool) {
    wait(secs, what, || {
        h.step();
        done(h.state()).then_some(())
    });
}

fn has(h: &Harness<'static, App>, label: &str) -> bool {
    h.query_by_label(label).is_some()
}

fn has_text(h: &Harness<'static, App>, part: &str) -> bool {
    h.query_by_label_contains(part).is_some()
}

/// Click a control wherever it is on the page (through the accessibility tree, as a
/// screen reader would), once a disclosure that just opened has finished opening.
fn click(h: &mut Harness<'static, App>, label: &str) {
    h.run_steps(12);
    h.get_by_label(label).click_accesskit();
    h.run_steps(2);
}

/// Click a navigation entry.
fn nav(h: &Harness<'static, App>, label: &str) {
    h.get_by_role_and_label(egui::Role::Link, label).click();
}

/// Click a button (where a navigation entry has the same name).
fn button(h: &Harness<'static, App>, label: &str) {
    h.get_by_role_and_label(egui::Role::Button, label).click();
}

/// Whether UI Automation offers Invoke for a control: AccessKit's own rule, which
/// excludes controls that report a toggled, expanded or selected state.
fn invocable(h: &Harness<'static, App>, role: egui::Role, label: &str) -> bool {
    h.get_by_role_and_label(role, label)
        .accesskit_node()
        .is_invocable(&accesskit_consumer::common_filter)
}

/// Whether a navigation entry is marked as the current page.
fn is_current(h: &Harness<'static, App>, label: &str) -> bool {
    h.get_by_role_and_label(egui::Role::Link, label)
        .accesskit_node()
        .aria_current()
        == Some(egui::accesskit::AriaCurrent::Page)
}

/// Send an AccessKit action (as UI Automation's Expand and Collapse do).
fn accesskit_action(h: &Harness<'static, App>, label: &str, action: egui::accesskit::Action) {
    let (target_node, target_tree) = h.get_by_label(label).accesskit_node().locate();
    h.event(egui::Event::AccessKitActionRequest(
        egui::accesskit::ActionRequest {
            action,
            target_node,
            target_tree,
            data: None,
        },
    ));
}

/// Whether a disclosure reports itself open.
fn expanded(h: &Harness<'static, App>, label: &str) -> Option<bool> {
    h.get_by_label(label).accesskit_node().data().is_expanded()
}

/// A packed synthetic game, shared on 127.0.0.1.
struct Shared {
    src: PathBuf,
    store: PathBuf,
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
    Shared {
        src,
        store,
        sharing,
    }
}

/// Paste `link` on the Download screen and wait for the check.
fn check_link(h: &mut Harness<'static, App>, link: &str) {
    h.state_mut().download.flow.link = link.to_string();
    h.run_steps(1);
    h.get_by_label("Check link").click();
    frames_until(h, 60, "the link check", |a| {
        matches!(a.download.flow.stage, Stage::Ready(_))
    });
    h.run_steps(1);
}

#[test]
fn friend_downloads_and_installs() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), None)));
    h.run_steps(2);
    // A fresh start offers the choice; the download is one click away.
    assert_eq!(h.state().screen, Screen::Home);
    h.get_by_label("Download a game").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);
    assert!(has(&h, "Step 1 of 4: Link"));
    // The link field has the keyboard.
    assert!(h.get_by_label("Download link").is_focused());

    // A wrong paste first: a plain message, nothing starts.
    h.get_by_label("Download link")
        .type_text("my friend's game");
    h.run_steps(2);
    h.get_by_label("Check link").click();
    h.run_steps(2);
    assert!(has_text(&h, "doesn't look like a download link"));
    assert!(matches!(h.state().download.flow.stage, Stage::Idle));

    // The real link.
    h.state_mut().download.flow.link = shared.sharing.local_url.clone();
    h.run_steps(1);
    h.get_by_label("Check link").click();
    frames_until(&mut h, 60, "the link check", |a| {
        matches!(a.download.flow.stage, Stage::Ready(_))
    });
    h.run_steps(1);
    assert!(has(&h, "Step 2 of 4: Download"));
    assert!(has_text(&h, "Enough space on"));
    h.get_by_label("Start download").click();
    frames_until(&mut h, 120, "the download", |a| {
        matches!(
            a.download.flow.stage,
            Stage::Done { .. } | Stage::Failed { .. }
        )
    });
    h.run_steps(1);
    assert!(has(&h, "Download complete"), "download did not complete");
    assert!(has(&h, "All downloaded files passed the check."));
    assert!(has(&h, "Step 2 of 4 done: Download. Next: Install"));
    // Saved for next time: nothing pending, the store to install.
    let saved = Settings::load(&t.path().join("settings/app.json"));
    assert_eq!(saved.download, None);
    let store = saved.downloaded_store.clone().unwrap();

    // Install: the Steam game's folder is found and filled in. Nothing is written yet.
    h.get_by_label("Choose install folder").click();
    frames_until(&mut h, 60, "the space check", |a| {
        a.screen == Screen::Install
            && !a.install.working()
            && a.install.dest.contains("Example Game")
    });
    h.run_steps(1);
    assert!(!h.state().install.running());
    assert_eq!(PathBuf::from(&h.state().install.dest), steam.game_dir);
    assert!(has(&h, "Step 3 of 4: Install"));
    assert!(has(&h, "Steam found a matching game"));
    assert!(has(&h, "Choose another Steam game"));
    assert!(has(&h, "Space needed"));
    assert!(has(&h, "Enough space"));
    h.get_by_label("Install now").click();
    h.run_steps(2);
    // While installing, the destination cannot be changed under it.
    if h.state().install.running() {
        assert!(!has(&h, "Choose another Steam game"));
        assert!(!has(&h, "Browse for game folder"));
    }
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    h.run_steps(1);
    assert!(has(&h, "Game installed"));
    assert!(has(&h, "Finish in Steam"));
    assert!(has_text(&h, "Verify integrity of game files"));
    assert!(has(&h, "Step 4 of 4: Done"));
    assert_installed(&shared.src, &steam.game_dir);

    // Deleting the download asks first; keeping it (the default) deletes nothing.
    assert!(store.exists());
    h.get_by_label("Delete downloaded copy…").click();
    h.run_steps(2);
    assert!(has(&h, "Delete this download?"));
    assert!(h.get_by_label("Keep download").is_focused());
    assert!(store.exists());
    h.get_by_label("Keep download").click();
    h.run_steps(2);
    assert!(!has(&h, "Delete this download?"));
    assert!(store.exists());
    // Escape keeps it too.
    h.get_by_label("Delete downloaded copy…").click();
    h.run_steps(2);
    h.key_press(egui::Key::Escape);
    h.run_steps(2);
    assert!(!has(&h, "Delete this download?"));
    assert!(store.exists());
    // Only a confirmed delete deletes.
    h.get_by_label("Delete downloaded copy…").click();
    h.run_steps(2);
    h.get_by_label("Delete download").click();
    frames_until(&mut h, 30, "the delete", |a| !a.install.working());
    h.run_steps(2);
    assert!(!store.exists());
    assert!(has_text(&h, "Download deleted"));
    let saved = Settings::load(&t.path().join("settings/app.json"));
    assert_eq!(saved.downloaded_store, None);

    // Done goes back to Home.
    h.get_by_label("Done").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Home);
}

#[test]
fn reopening_resumes_the_download_then_installs_into_a_chosen_folder() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let settings = t.path().join("settings").join("app.json");

    // A download recorded as running when the app was closed.
    let dir = t.path().join("dl");
    let pending = Settings {
        download: Some(PendingDownload {
            url: format!("{}manifest.json", shared.sharing.local_url),
            dir: dir.clone(),
            paused: false,
        }),
        ..Default::default()
    };
    pending.save(&settings).unwrap();
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), None)));
    assert_eq!(h.state().screen, Screen::Download);
    frames_until(&mut h, 120, "the resumed download", |a| {
        matches!(
            a.download.flow.stage,
            Stage::Done { .. } | Stage::Failed { .. }
        )
    });
    h.run_steps(1);
    assert!(has(&h, "Download complete"));

    // Install into a folder: the check shows the space, and the button needs room.
    h.get_by_label("Choose install folder").click();
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working() && !a.install.dest.is_empty()
    });
    assert!(has(&h, "Install now"));
    // With no Steam match the folder can be typed.
    h.state_mut()
        .install
        .set_dest(&t.path().join("Games").join("Example"));
    frames_until(&mut h, 60, "the new space check", |a| !a.install.working());
    h.run_steps(2);
    h.get_by_label("Install now").click();
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    h.run_steps(1);
    assert_installed(&shared.src, &t.path().join("Games").join("Example"));
    assert!(has(&h, "Finish in your game launcher"));
}

#[test]
fn reopening_a_paused_download_waits_for_the_user() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let settings = t.path().join("settings").join("app.json");
    Settings {
        download: Some(PendingDownload {
            url: format!("{}manifest.json", shared.sharing.local_url),
            dir: t.path().join("dl"),
            paused: true,
        }),
        ..Default::default()
    }
    .save(&settings)
    .unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    assert_eq!(h.state().screen, Screen::Download);
    h.run_steps(1);
    if matches!(h.state().download.flow.stage, Stage::Checking(_)) {
        assert!(has(&h, "Checking your saved download…"));
        assert!(has(&h, "It stays paused until you resume it."));
    }
    frames_until(&mut h, 60, "the link check", |a| {
        !matches!(a.download.flow.stage, Stage::Checking(_))
    });
    for _ in 0..20 {
        h.step();
        assert!(
            !matches!(h.state().download.flow.stage, Stage::Running { .. }),
            "a paused download started by itself"
        );
    }
    assert!(matches!(h.state().download.flow.stage, Stage::Ready(_)));
    assert!(has(&h, "Download paused"));
    assert!(has(&h, "Start download"));
    // Still saved as paused.
    let saved = Settings::load(&settings);
    assert!(saved.download.is_some_and(|d| d.paused));
}

#[test]
fn a_finished_download_opens_install() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    Settings {
        downloaded_store: Some(shared.store.clone()),
        ..Default::default()
    }
    .save(&t.path().join("settings").join("app.json"))
    .unwrap();
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), None)));
    assert_eq!(h.state().screen, Screen::Install);
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working() && !a.install.dest.is_empty()
    });
    h.run_steps(1);
    assert!(has(&h, "Step 3 of 4: Install"));
    assert!(has(&h, "Install now"));
    // Opened from the saved download: its folder is summarised, and can be changed.
    assert!(has(&h, "Change downloaded copy"));
    h.get_by_label("Change downloaded copy").click();
    h.run_steps(2);
    assert!(has(&h, "Downloaded copy"));
    assert!(has(&h, "Browse for downloaded copy"));
}

#[test]
fn home_offers_the_tasks_and_every_screen_stays_reachable() {
    let t = tempfile::tempdir().unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Home);
    assert!(has(&h, "What would you like to do?"));
    for (label, screen) in [
        ("Download a game", Screen::Download),
        ("Prepare a game", Screen::Pack),
        ("Install a downloaded game", Screen::Install),
        ("Share a prepared game", Screen::Share),
        ("Check a downloaded or prepared copy", Screen::Verify),
    ] {
        nav(&h, "Home");
        h.run_steps(2);
        assert_eq!(h.state().screen, Screen::Home);
        h.get_by_label(label).click();
        h.run_steps(2);
        assert_eq!(h.state().screen, screen, "{label}");
    }
    // The navigation reaches every screen directly.
    for s in [
        Screen::Download,
        Screen::Install,
        Screen::Pack,
        Screen::Share,
        Screen::Verify,
        Screen::Home,
    ] {
        nav(&h, s.label());
        h.run_steps(2);
        assert_eq!(h.state().screen, s);
    }
    // Old names are gone from the navigation.
    assert!(!has(&h, "Pack"));
    assert!(!has(&h, "Verify"));
}

#[test]
fn keyboard_reaches_the_main_actions() {
    let t = tempfile::tempdir().unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.run_steps(2);
    // Tab through the window until the Home screen's main action has the keyboard.
    let mut reached = false;
    for _ in 0..30 {
        h.key_press(egui::Key::Tab);
        h.run_steps(1);
        if h.get_by_label("Download a game").is_focused() {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never reached Download a game");
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert_eq!(h.state().screen, Screen::Download);
    // On Download the link field takes the keyboard and Enter checks the link.
    assert!(h.get_by_label("Download link").is_focused());
    h.get_by_label("Download link").type_text("not a link");
    h.run_steps(1);
    h.key_press(egui::Key::Enter);
    h.run_steps(2);
    assert!(has_text(&h, "doesn't look like a download link"));
}

#[test]
fn the_friends_steps_follow_the_download() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    h.run_steps(2);
    assert!(has(&h, "Step 1 of 4: Link"));
    check_link(&mut h, &shared.sharing.local_url);
    assert!(has(&h, "Step 2 of 4: Download"));
    let prepared = h.state().download.flow.prepared().unwrap().clone();
    let cases: Vec<(Stage, &str)> = vec![
        (
            Stage::Running {
                job: fake_job("fetch", 1 << 30, 10),
                prepared: prepared.clone(),
                attempt: 0,
            },
            "Step 2 of 4: Download",
        ),
        (Stage::Paused(prepared.clone()), "Step 2 of 4: Download"),
        (
            Stage::Waiting {
                until: Instant::now() + Duration::from_secs(30),
                attempt: 1,
                error: explain(
                    &anyhow!("reset").context(tenfold_share::GaveUp("x".into())),
                    Activity::Download,
                ),
                prepared: Some(prepared.clone()),
            },
            "Step 2 of 4: Download",
        ),
        (
            Stage::Failed {
                error: explain(&anyhow!("status 404"), Activity::CheckLink),
                prepared: None,
            },
            "Step 1 of 4: Link",
        ),
    ];
    for (stage, want) in cases {
        h.state_mut().download.flow.stage = stage;
        h.run_steps(2);
        assert!(has(&h, want), "{want}");
    }
}

#[test]
fn space_verdicts_and_a_blocked_download() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    check_link(&mut h, &shared.sharing.local_url);
    let mut p = h.state().download.flow.prepared().unwrap().clone();
    assert!(has_text(&h, "Enough space on"));

    // Not enough room: said plainly, and the download cannot start.
    p.free = Some(1024);
    h.state_mut().download.flow.stage = Stage::Ready(p.clone());
    h.run_steps(2);
    assert!(has(&h, "Not enough space to download"));
    assert!(!has_text(&h, "Enough space on"));
    assert!(has(&h, "Check space again"));
    h.get_by_label("Start download").click();
    h.run_steps(2);
    assert!(matches!(h.state().download.flow.stage, Stage::Ready(_)));

    // Unknown free space: a caution, not a verdict, and starting stays possible.
    p.free = None;
    h.state_mut().download.flow.stage = Stage::Ready(p.clone());
    h.run_steps(2);
    assert!(has(&h, "Couldn't check free space"));
    assert!(!has_text(&h, "Enough space on"));
    assert!(!has(&h, "Not enough space to download"));
}

#[test]
fn an_interrupted_download_counts_down_calmly() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    check_link(&mut h, &shared.sharing.local_url);
    let p = h.state().download.flow.prepared().unwrap().clone();
    let net = anyhow!("connection reset").context(tenfold_share::GaveUp("packs/0.pack".into()));
    h.state_mut().download.flow.stage = Stage::Waiting {
        until: Instant::now() + Duration::from_secs(29),
        attempt: 2,
        error: explain(&net, Activity::Download),
        prepared: Some(p),
    };
    h.run_steps(2);
    assert!(has(&h, "Connection interrupted"));
    assert!(has_text(&h, "Trying again in"));
    assert!(has(&h, "Try now"));
    assert!(has(&h, "Pause download"));
    // The attempt number is in the details, not the headline.
    assert!(!has_text(&h, "Attempt 2"));
    h.get_by_label("Technical details").click();
    h.run_steps(2);
    assert!(has_text(&h, "Attempt 2"));
    assert!(h
        .state()
        .status(Screen::Download)
        .is_some_and(|s| s.starts_with("Retrying in")));
    h.get_by_label("Pause download").click();
    h.run_steps(2);
    assert!(matches!(h.state().download.flow.stage, Stage::Paused(_)));
    assert!(has(&h, "Download paused"));
    assert_eq!(
        h.state().status(Screen::Download).as_deref(),
        Some("Paused")
    );
}

#[test]
fn a_pause_counts_what_arrived_since_the_start() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    check_link(&mut h, &shared.sharing.local_url);
    // Figures from before anything was downloaded.
    let before = h.state().download.flow.prepared().unwrap().clone();
    assert_eq!(before.need.present, 0);
    h.get_by_label("Start download").click();
    frames_until(&mut h, 120, "the download", |a| {
        matches!(a.download.flow.stage, Stage::Done { .. })
    });
    // A pause shown with those old figures is read again: everything is here now.
    h.state_mut().download.flow.stage = Stage::Paused(before.clone());
    h.run_steps(2);
    let now = h.state().download.flow.prepared().unwrap().clone();
    assert_eq!(now.need.present, now.need.total);
    assert!(has_text(
        &h,
        &format!(
            "{} of {} downloaded",
            tenfold_app::format::bytes(now.need.total),
            tenfold_app::format::bytes(now.need.total)
        )
    ));
}

#[test]
fn navigation_says_what_each_job_is_doing() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    check_link(&mut h, &shared.sharing.local_url);
    let p = h.state().download.flow.prepared().unwrap().clone();
    h.state_mut().download.flow.stage = Stage::Running {
        job: fake_job("fetch", 1 << 30, 40),
        prepared: p,
        attempt: 0,
    };
    h.state_mut().install.run = Op::Running(fake_job("restore", 1 << 30, 40));
    h.state_mut().verify.run = Op::Running(fake_job("verify", 1 << 30, 40));
    frames_until(&mut h, 10, "progress", |a| {
        [Screen::Download, Screen::Install, Screen::Verify]
            .iter()
            .all(|&s| a.status(s).is_some_and(|s| s.contains('%')))
    });
    let s = |h: &Harness<'static, App>, screen| h.state().status(screen).unwrap_or_default();
    assert!(s(&h, Screen::Install).starts_with("Installing · "));
    assert!(s(&h, Screen::Verify).starts_with("Checking · "));
    assert_eq!(h.state().status(Screen::Pack), None);
    assert_eq!(h.state().status(Screen::Share), None);
    // Home lists the work under way, with a way back to it that restarts nothing.
    nav(&h, "Home");
    h.run_steps(2);
    assert!(has(&h, "View download"));
    assert!(has(&h, "View installation"));
    assert!(has(&h, "View check"));
    h.get_by_label("View download").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);
    assert!(matches!(
        h.state().download.flow.stage,
        Stage::Running { .. }
    ));
    // Closing names every consequence; keeping it open is the default.
    assert!(h.state_mut().ask_to_close());
    h.run_steps(2);
    assert!(has(&h, "Close tenfold?"));
    assert!(has(
        &h,
        "Your download will pause and continue when you reopen tenfold."
    ));
    assert!(has(
        &h,
        "Installation will stop. Continue later to reuse matching files."
    ));
    assert!(has(&h, "The check will stop. You'll need to run it again."));
    h.get_by_label("Keep tenfold open").click();
    h.run_steps(2);
    assert!(!h.state().confirming_close());
    h.state_mut().download.flow.pause();
    h.state_mut().install.cancel();
    h.state_mut().verify.cancel();
}

#[test]
fn prepare_keeps_privacy_in_view_and_advanced_options_folded() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    make_game(&src);
    // An Unreal package, so the texture option is offered.
    std::fs::write(
        src.join("ExampleGame/Content/Map.umap"),
        b"not really unreal",
    )
    .unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Pack);
    h.state_mut().pack.src = src.display().to_string();
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    h.run_steps(2);
    assert!(has(&h, "Step 1 of 2: Prepare a copy"));
    // The suggestion is visible without opening anything.
    assert!(has(&h, "Protect your personal files"));
    assert!(has(&h, "Leave out ExampleGame/Saved"));
    // Pattern editing and compression are folded, and named.
    assert!(!has(&h, "Files and folders to exclude"));
    assert!(!has(&h, "Fast"));
    assert!(has(&h, "Compression · Balanced (recommended)"));
    // What the copy holds, before and after leaving the suggestion out, and after undo.
    // Nothing is left out until the owner says so.
    // (Eight game files and the Unreal package.)
    assert!(h.state().pack.exclude.is_empty());
    assert_totals(&h, 9, None);
    h.get_by_label("Leave out ExampleGame/Saved").click();
    h.run_steps(2);
    assert!(h.state().pack.exclude.contains("ExampleGame/Saved"));
    assert!(has(&h, "Undo leaving out ExampleGame/Saved"));
    assert!(has(&h, "Exclusion rule"));
    assert_totals(&h, 7, Some("2 files · 25.0 KB"));
    h.get_by_label("Undo leaving out ExampleGame/Saved").click();
    h.run_steps(2);
    assert!(!h.state().pack.exclude.contains("ExampleGame/Saved"));
    assert_totals(&h, 9, None);
    // Both still reachable.
    h.get_by_label("Edit exclusions").click();
    h.run_steps(2);
    assert!(has(&h, "Files and folders to exclude"));
    // The totals moved it down: scroll to it, then click it with the pointer.
    h.get_by_label("Compression · Balanced (recommended)")
        .scroll_to_me();
    h.run_steps(4);
    h.get_by_label("Compression · Balanced (recommended)")
        .click();
    h.run_steps(2);
    assert!(has(&h, "Fast"));
    assert!(has(&h, "Smallest"));
    // The Unreal option stays after it is turned off.
    assert!(h.state().pack.unreal);
    click(&mut h, "Optimise Unreal Engine textures");
    h.run_steps(2);
    assert!(!h.state().pack.unreal);
    assert!(has(&h, "Optimise Unreal Engine textures"));
    // A bad pattern opens the editor and blocks starting.
    h.state_mut().pack.exclude = "a/../b\n".into();
    h.run_steps(3);
    assert!(has(&h, "This exclusion isn't valid"));
    assert!(has(&h, "Files and folders to exclude"));
    assert!(
        !has_text(&h, "In the copy"),
        "no totals for rules that aren't valid"
    );
    assert!(h
        .get_by_label("Prepare game")
        .accesskit_node()
        .is_disabled());
    // The existing-copy mode is reachable, and back.
    click(&mut h, "Prepare from an existing copy");
    click(&mut h, "Use an existing copy");
    h.run_steps(2);
    assert!(has(&h, "Existing game copy"));
    assert!(has(&h, "Create new copy"));
    click(&mut h, "Use a game folder instead");
    h.run_steps(2);
    assert!(has(&h, "Game folder"));
}

#[test]
fn sharing_without_cloudflared_is_plainly_local() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Share);
    h.state_mut().share.store = shared.store.display().to_string();
    h.run_steps(2);
    assert!(has(&h, "Step 2 of 2: Share a link"));
    assert!(has(&h, "Internet sharing needs cloudflared"));
    assert!(!has(&h, "Start sharing"));
    h.get_by_label("Start sharing on this PC only").click();
    frames_until(&mut h, 30, "sharing", |a| a.share.active());
    h.run_steps(2);
    assert!(has(&h, "This link works on this PC only"));
    assert!(has(&h, "Copy local link"));
    assert!(!has(&h, "Your link is ready"));
    assert!(has(&h, "Waiting for your friend to connect"));
    h.get_by_label("Copy local link").click();
    h.run_steps(2);
    assert!(has(&h, "Link copied"));
    h.get_by_label("Stop sharing").click();
    h.run_steps(2);
    assert!(has(&h, "Sharing stopped"));
    assert!(has(&h, "The old link no longer works."));
}

#[test]
fn a_failed_public_link_does_not_look_shared() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    // A cloudflared that gives no link.
    let cf = t.path().join("cloudflared.cmd");
    std::fs::write(
        &cf,
        "@echo off\r\necho no tunnel today 1>&2\r\nexit /b 1\r\n",
    )
    .unwrap();
    let mut h = harness(App::new(env(t.path(), None, Some(cf))));
    h.state_mut().go(Screen::Share);
    h.state_mut().share.store = shared.store.display().to_string();
    h.run_steps(2);
    assert!(has(&h, "Create an internet link"));
    h.get_by_label("Start sharing").click();
    frames_until(&mut h, 60, "the tunnel to fail", |a| {
        a.status(Screen::Share).as_deref() == Some("No internet link")
    });
    h.run_steps(2);
    assert!(has(&h, "Couldn't create an internet link"));
    assert!(!has(&h, "Your link is ready"));
    assert!(!has(&h, "Copy link"));
    assert!(!has(&h, "Copy local link"));
    h.get_by_label("Stop sharing").click();
    h.run_steps(2);
}

#[test]
fn a_failed_file_list_update_is_shown() {
    let t = tempfile::tempdir().unwrap();
    let broken = t.path().join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    // No manifest and no index: sharing asks for the list, and updating it fails.
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Share);
    h.state_mut().share.store = broken.display().to_string();
    h.run_steps(2);
    h.get_by_label("Start sharing on this PC only").click();
    frames_until(&mut h, 30, "the start to fail", |a| !a.share.working());
    h.run_steps(2);
    assert!(has(&h, "The file list needs updating"));
    h.get_by_label("Update file list").click();
    frames_until(&mut h, 30, "the update to fail", |a| !a.share.working());
    h.run_steps(2);
    assert!(has(&h, "Couldn't update the file list"));
    assert!(has(&h, "Update file list"));
}

#[test]
fn checking_says_which_checks_passed() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Verify);
    h.state_mut().verify.store = shared.store.display().to_string();
    h.run_steps(2);
    button(&h, "Check files");
    frames_until(&mut h, 60, "the check", |a| !a.verify.running());
    h.run_steps(2);
    assert!(has(&h, "All checks passed"));

    // Without its file list the game data still passes, but the result says what
    // was not checked.
    std::fs::remove_file(shared.store.join("manifest.json")).unwrap();
    h.get_by_label("Check again").click();
    frames_until(&mut h, 60, "the check", |a| !a.verify.running());
    h.run_steps(2);
    assert!(has(&h, "Game files passed the check"));
    assert!(!has(&h, "All checks passed"));

    // A list that does not match.
    h.state_mut().verify.run = Op::Done(Verified {
        files: 6,
        bytes: 5 << 20,
        manifest: Some(tenfold_share::CheckReport {
            files: 3,
            missing: vec!["packs/00001.pack".into()],
            ..Default::default()
        }),
    });
    h.run_steps(2);
    assert!(has(&h, "The file list doesn't match"));
    assert!(has(&h, "Go to Download"));

    // Damaged data offers the ways back, which only navigate.
    let bad = anyhow!("ExampleGame.pak: BLAKE3 mismatch");
    h.state_mut().verify.run = Op::Failed(explain(&bad, Activity::Verify));
    h.run_steps(2);
    assert!(has(&h, "Some files are damaged"));
    h.get_by_label("Download again").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);
    assert!(matches!(h.state().download.flow.stage, Stage::Idle));
}

#[test]
fn install_screen_rechecks_space_after_the_drive_fills() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&shared.store);
    h.state_mut()
        .install
        .set_dest(&t.path().join("Games").join("Example"));
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working() && a.install.space_checks() > 0
    });
    let before = h.state().install.space_checks();
    let full = anyhow!(std::io::Error::from_raw_os_error(112)).context("write Game.pak");
    h.state_mut().install.run = Op::Failed(explain(&full, Activity::Install));
    frames_until(&mut h, 60, "the new space check", |a| {
        !a.install.working() && a.install.space_checks() > before
    });
    h.run_steps(2);
    assert_eq!(h.state().install.space_checks(), before + 1);
    assert!(has(&h, "The drive ran out of space"));
    assert!(has(&h, "Continue installing"));
}

#[test]
fn both_colour_modes_get_their_own_colours() {
    for (th, p) in [
        (egui::Theme::Light, &theme::LIGHT),
        (egui::Theme::Dark, &theme::DARK),
    ] {
        let t = tempfile::tempdir().unwrap();
        let mut h = harness_with(App::new(env(t.path(), None, None)), SIZE, th);
        h.run_steps(2);
        let style = h.ctx.global_style();
        assert_eq!(style.visuals.dark_mode, th == egui::Theme::Dark);
        assert_eq!(style.visuals.panel_fill, p.canvas);
        assert_eq!(style.visuals.window_fill, p.card);
        assert_eq!(style.visuals.hyperlink_color, p.primary);
        assert!(has(&h, "What would you like to do?"));
    }
}

#[test]
fn a_narrow_window_has_a_menu_instead_of_the_sidebar() {
    for th in [egui::Theme::Light, egui::Theme::Dark] {
        let t = tempfile::tempdir().unwrap();
        let mut h = harness_with(App::new(env(t.path(), None, None)), [560.0, 400.0], th);
        h.run_steps(2);
        assert!(has(&h, "Menu · Home"));
        assert!(!has(&h, "Prepare"));
        h.get_by_label("Menu · Home").click();
        h.run_steps(2);
        // Every destination is a plain link, the current one marked as the page.
        for s in [
            Screen::Home,
            Screen::Download,
            Screen::Install,
            Screen::Pack,
            Screen::Share,
            Screen::Verify,
        ] {
            assert!(invocable(&h, egui::Role::Link, s.label()), "{s:?}");
            assert_eq!(is_current(&h, s.label()), s == Screen::Home, "{s:?}");
        }
        assert!(has(&h, "About tenfold"));
        // Choosing one goes there and closes the menu.
        h.get_by_label("Prepare").click();
        h.run_steps(2);
        assert_eq!(h.state().screen, Screen::Pack);
        assert!(has(&h, "Menu · Prepare"));
        assert!(!has(&h, "Share"), "the menu closes");
        // Through AccessKit alone.
        click(&mut h, "Menu · Prepare");
        click(&mut h, "Check files");
        assert_eq!(h.state().screen, Screen::Verify);
        assert!(!h.state().verify.running(), "navigating starts no check");
        // About is in the menu too.
        click(&mut h, "Menu · Check files");
        assert!(invocable(&h, egui::Role::Button, "About tenfold"));
        click(&mut h, "About tenfold");
        assert!(has(&h, "Licences"));
    }
}

#[test]
fn navigation_works_through_accesskit_alone() {
    let t = tempfile::tempdir().unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.run_steps(2);
    let all = [
        Screen::Download,
        Screen::Install,
        Screen::Pack,
        Screen::Share,
        Screen::Verify,
        Screen::Home,
    ];
    for s in all {
        // UI Automation offers Invoke for every entry, the current one included.
        for other in all {
            assert!(invocable(&h, egui::Role::Link, other.label()), "{other:?}");
            assert_eq!(is_current(&h, other.label()), other == h.state().screen);
        }
        h.get_by_role_and_label(egui::Role::Link, s.label())
            .click_accesskit();
        h.run_steps(2);
        assert_eq!(h.state().screen, s, "{s:?}");
        assert!(is_current(&h, s.label()));
    }
    // "Check files" is both a link and, on its screen, a button: the link only
    // navigates.
    h.get_by_role_and_label(egui::Role::Link, "Check files")
        .click_accesskit();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Verify);
    assert!(!h.state().verify.running());
    assert!(invocable(&h, egui::Role::Button, "Check files"));
}

#[test]
fn navigation_works_from_the_keyboard() {
    let t = tempfile::tempdir().unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.run_steps(2);
    for (label, key, screen) in [
        ("Install", egui::Key::Enter, Screen::Install),
        ("Share", egui::Key::Space, Screen::Share),
    ] {
        let mut reached = false;
        for _ in 0..40 {
            h.key_press(egui::Key::Tab);
            h.run_steps(1);
            if h.get_by_role_and_label(egui::Role::Link, label)
                .is_focused()
            {
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab never reached {label}");
        h.key_press(key);
        h.run_steps(2);
        assert_eq!(h.state().screen, screen, "{key:?} on {label}");
    }
}

#[test]
fn about_shows_the_licences() {
    let t = tempfile::tempdir().unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.run_steps(2);
    h.get_by_label("About tenfold").click();
    h.run_steps(2);
    let shown = |h: &Harness<'static, App>| {
        [
            "SIL Open Font License",
            "Copyright (c) 2020-2026 Paweł Kuna",
        ]
        .iter()
        .all(|part| h.query_all_by_label_contains(part).next().is_some())
    };
    assert!(!shown(&h));
    assert_eq!(expanded(&h, "Licences"), Some(false));
    h.get_by_label("Licences").click();
    h.run_steps(12);
    assert!(shown(&h), "a pointer click opens the licences");
    assert_eq!(expanded(&h, "Licences"), Some(true));
    h.get_by_label("Licences").click();
    h.run_steps(12);
    assert!(!shown(&h), "and a second one closes them");

    // Through AccessKit: Click toggles once per activation.
    for open in [true, false] {
        click(&mut h, "Licences");
        h.run_steps(12);
        assert_eq!(shown(&h), open);
        assert_eq!(expanded(&h, "Licences"), Some(open));
    }
    // UI Automation's Expand and Collapse (its ExpandCollapse pattern) set the state.
    for (action, open) in [
        (egui::accesskit::Action::Expand, true),
        (egui::accesskit::Action::Expand, true),
        (egui::accesskit::Action::Collapse, false),
        (egui::accesskit::Action::Collapse, false),
        (egui::accesskit::Action::Expand, true),
    ] {
        accesskit_action(&h, "Licences", action);
        h.run_steps(12);
        assert_eq!(shown(&h), open, "{action:?}");
        assert_eq!(expanded(&h, "Licences"), Some(open), "{action:?}");
    }

    click(&mut h, "Close");
    h.run_steps(2);
    assert!(!has(&h, "Licences"));
    // Escape closes it too.
    h.get_by_label("About tenfold").click();
    h.run_steps(2);
    assert!(has(&h, "Licences"));
    h.key_press(egui::Key::Escape);
    h.run_steps(2);
    assert!(!has(&h, "Licences"));
}

/// The Share screen's setup in its states: what it says and offers, top to bottom.
#[test]
fn share_makes_internet_setup_the_route() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let store = shared.store.display().to_string();
    let top = |h: &Harness<'static, App>, label: &str| h.get_by_label(label).rect().top();

    // No cloudflared, in the smallest window: the setup comes first, open, with the
    // command to copy; the local action is secondary and says what it can't do.
    let mut h = harness_with(
        App::new(env(t.path(), None, None)),
        [560.0, 400.0],
        egui::Theme::Light,
    );
    h.state_mut().go(Screen::Share);
    h.state_mut().share.store = store.clone();
    h.run_steps(12);
    let how = "Choose Copy command. Open Windows PowerShell from Start, paste the command \
               and press Enter. When installation finishes, close and reopen tenfold.";
    for text in [
        "Internet sharing needs cloudflared",
        "To send a link to a friend, install cloudflared on this PC first.",
        how,
        "winget install Cloudflare.cloudflared",
        "Only share links with people you trust.",
        "Keep tenfold open and this PC on while sharing.",
        "Your friend can't use this link on another PC.",
        "Start sharing on this PC only",
    ] {
        assert!(has(&h, text), "{text}");
    }
    assert!(!has(&h, "Anyone with this link can download the game"));
    assert!(!has(&h, "Start sharing"));
    assert_eq!(expanded(&h, "How to get cloudflared"), Some(true));
    assert!(top(&h, "Copy command") < top(&h, "Start sharing on this PC only"));
    let gap = top(&h, "Start sharing on this PC only")
        - h.get_by_label("Your friend can't use this link on another PC.")
            .rect()
            .bottom();
    assert!((gap - 8.0).abs() < 1.0, "warning to button: {gap}");
    // Copying runs nothing.
    click(&mut h, "Copy command");
    assert!(has(&h, "Command copied"));
    assert!(!h.state().share.working() && !h.state().share.active());
    // The instructions still fold away.
    click(&mut h, "How to get cloudflared");
    h.run_steps(12);
    assert!(!has(&h, how));
    click(&mut h, "How to get cloudflared");
    h.run_steps(12);
    assert!(has(&h, how));

    // With cloudflared: an internet link by default, with the public warning.
    let cf = fake_cloudflared(t.path());
    let mut h = harness(App::new(env(t.path(), None, Some(cf))));
    h.state_mut().go(Screen::Share);
    h.state_mut().share.store = store;
    h.run_steps(2);
    assert!(has(&h, "Create an internet link"));
    assert!(has(&h, "Anyone with this link can download the game"));
    assert!(has(&h, "Only send it to someone you trust."));
    assert!(has(&h, "Start sharing"));
    assert!(!has(&h, "Your friend can't use this link on another PC."));
    assert!(!has(&h, "Internet sharing needs cloudflared"));
    // Unchecked: the local wording and action.
    click(&mut h, "Create an internet link");
    assert!(has(&h, "Without it, the link works on this PC only."));
    assert!(has(&h, "Only share links with people you trust."));
    assert!(has(&h, "Your friend can't use this link on another PC."));
    assert!(has(&h, "Start sharing on this PC only"));
    assert!(!has(&h, "Start sharing"));
    assert!(!has(&h, "Anyone with this link can download the game"));
    click(&mut h, "Create an internet link");
    assert!(has(&h, "Start sharing"));
}

#[test]
fn home_lays_out_its_choices_at_every_width() {
    for th in [egui::Theme::Light, egui::Theme::Dark] {
        for busy in [false, true] {
            for width in [560.0, 800.0, 980.0, 1600.0] {
                let t = tempfile::tempdir().unwrap();
                let mut h = harness_with(App::new(env(t.path(), None, None)), [width, 820.0], th);
                if busy {
                    h.state_mut().verify.run = Op::Running(fake_job("verify", 1 << 30, 40));
                }
                h.run_steps(4);
                let at = format!("{width} wide, {th:?}, busy {busy}");
                let get = |label: &str| h.get_by_label(label).rect();
                let (go, prep) = (get("Download a game"), get("Prepare a game"));
                let rows = [
                    (
                        go,
                        get("I have a download link"),
                        get("Paste the link, check the download size, then install the game."),
                    ),
                    (
                        prep,
                        get("I want to share a game"),
                        get("Prepare a copy, then keep this PC on while your friend downloads it."),
                    ),
                ];
                // The cards are one row from 620 points inside the card. Beside the
                // 192-point sidebar that takes a 980-point window; with the menu (the
                // harness at 800 gives the app a little less than 800) 800 is enough.
                let menu = has(&h, "Menu · Home");
                let wide = width >= 980.0 || (menu && width >= 800.0);
                for (action, title, about) in rows {
                    assert!(action.width() >= 179.5, "{at}: action {action:?}");
                    assert!((about.left() - title.left()).abs() < 0.5, "{at}");
                    if wide {
                        assert!(action.left() >= about.right() + 15.5, "{at}: overlap");
                        let text_mid = (title.top() + about.bottom()) / 2.0;
                        assert!((action.center().y - text_mid).abs() < 1.5, "{at}: centred");
                    } else {
                        assert!(action.top() >= about.bottom() + 11.5, "{at}: under");
                        assert!((action.left() - about.left()).abs() < 0.5, "{at}: aligned");
                    }
                }
                if wide {
                    assert!((go.right() - prep.right()).abs() < 0.5, "{at}: line up");
                } else {
                    assert!((go.left() - prep.left()).abs() < 0.5, "{at}: line up");
                }
                if busy {
                    assert!(get("Under way").top() < get("I have a download link").top());
                }
                h.state_mut().verify.cancel();
            }
        }
    }
}

/// The Prepare totals: files in the copy, and what is left out (None: nothing).
fn assert_totals(h: &Harness<'static, App>, kept: u64, left_out: Option<&str>) {
    let files = |n: u64| {
        if n == 1 {
            "1 file".to_string()
        } else {
            format!("{n} files")
        }
    };
    assert!(
        has(h, &format!("In the copy · {}", files(kept))),
        "In the copy · {}",
        files(kept)
    );
    match left_out {
        Some(l) => {
            assert!(has(h, &format!("Left out · {l}")), "Left out · {l}");
            assert!(!has(h, "All scanned files will be included."));
        }
        None => {
            assert!(has(h, "Left out · 0 files"));
            assert!(has(h, "All scanned files will be included."));
        }
    }
}

/// A Prepare screen on `src`, scanned.
fn prepare_on(t: &Path, src: &Path, size: [f32; 2]) -> Harness<'static, App> {
    let mut h = harness_with(App::new(env(t, None, None)), size, egui::Theme::Light);
    h.state_mut().go(Screen::Pack);
    h.state_mut().pack.src = src.display().to_string();
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    h.run_steps(2);
    h
}

#[test]
fn install_shows_the_exact_folder_and_claims_steam_only_for_its_match() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    // A long library path, ending in the game's folder.
    let deep = t
        .path()
        .join("Games on the second drive with a long folder name")
        .join("SteamLibrary for everything installed this year");
    let steam = make_steam(&deep);
    let mut h = harness_with(
        App::new(env(t.path(), Some(steam.root.clone()), None)),
        [560.0, 400.0],
        egui::Theme::Light,
    );
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&shared.store);
    let checked = |h: &mut Harness<'static, App>, dest: &Path| {
        let want = dest.to_path_buf();
        frames_until(h, 60, "the space check", move |a| {
            !a.install.working() && matches!(&a.install.space, Op::Done(s) if s.dest == want)
        });
        h.run_steps(2);
    };
    checked(&mut h, &steam.game_dir);
    let game = steam.game_dir.display().to_string();
    assert!(has(
        &h,
        "Choose the game's own folder, not the folder that holds all your games."
    ));
    assert!(has(&h, "Steam found a matching game"));
    assert!(has(&h, "Install into this folder"));
    assert!(has(&h, &game), "the complete folder, as it will be used");
    // The folder has the game's files: what happens to them is in the block.
    assert!(has(
        &h,
        "Files at the same path will be replaced if they differ."
    ));
    assert!(has(
        &h,
        "Matching files stay as they are. Files outside the copy are left alone."
    ));
    assert!(!has_text(&h, "Matching files will be kept"));
    // Above the action, which stays reachable in the smallest window.
    assert!(h.get_by_label(&game).rect().bottom() <= h.get_by_label("Install now").rect().top());
    let checks = h.state().install.space_checks();

    // Another folder, chosen by hand: no claim, the new folder in full, a new check.
    let other = t.path().join("Games").join("Other Game");
    h.state_mut().install.set_dest(&other);
    checked(&mut h, &other);
    assert!(!has(&h, "Steam found a matching game"));
    assert!(has(&h, &other.display().to_string()));
    assert!(!has(&h, &game));
    assert!(h.state().install.space_checks() > checks);
    assert!(
        !has(
            &h,
            "Files at the same path will be replaced if they differ."
        ),
        "empty folder"
    );
    assert!(
        has(&h, "Choose another Steam game"),
        "the Steam chooser stays"
    );

    // Back to the match: the claim returns.
    h.state_mut().install.set_dest(&steam.game_dir);
    checked(&mut h, &steam.game_dir);
    assert!(has(&h, "Steam found a matching game"));
    assert!(has(&h, &game));

    // Low space: the folder still shows, the action is blocked.
    if let Op::Done(s) = &mut h.state_mut().install.space {
        s.free = Some(1);
    }
    h.run_steps(2);
    assert!(has(&h, "Not enough space to install"));
    assert!(has(&h, "Install into this folder"));
    assert!(h.get_by_label("Install now").accesskit_node().is_disabled());
    // Unknown space: the folder shows, with the caution.
    if let Op::Done(s) = &mut h.state_mut().install.space {
        s.free = None;
    }
    h.run_steps(2);
    assert!(has(&h, "Couldn't check free space"));
    assert!(has(&h, "Install into this folder"));
    assert!(has(&h, &game));

    // A stopped installation continues into the same folder, shown the same way.
    if let Op::Done(s) = &mut h.state_mut().install.space {
        s.free = Some(u64::MAX);
    }
    h.state_mut().install.run = Op::Cancelled;
    h.run_steps(2);
    assert!(has(&h, "Installation stopped"));
    assert!(has(&h, "Continue installing"));
    assert!(has(&h, "Install into this folder"));
    assert!(has(&h, &game));
    assert!(
        h.get_by_label(&game).rect().bottom() <= h.get_by_label("Continue installing").rect().top()
    );
}

#[test]
fn typing_over_steams_folder_keeps_the_keyboard() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let steam = make_steam(t.path());
    let mut h = harness(App::new(env(t.path(), Some(steam.root.clone()), None)));
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&shared.store);
    frames_until(&mut h, 60, "the inspection", |a| !a.install.working());
    h.run_steps(2);
    assert!(has(&h, "Steam found a matching game"));
    // The first key removes the claim above the field; the field keeps the keyboard.
    h.get_by_label("Game folder").click();
    h.run_steps(1);
    h.key_press(egui::Key::End);
    for c in ["2", "3", "4"] {
        h.get_by_label("Game folder").type_text(c);
        h.run_steps(2);
    }
    assert!(!has(&h, "Steam found a matching game"));
    assert!(h.get_by_label("Game folder").is_focused());
    let want = format!("{}234", steam.game_dir.display());
    assert_eq!(h.state().install.dest, want);
}

#[test]
fn install_without_steam_shows_the_folder_typed() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&shared.store);
    frames_until(&mut h, 60, "the inspection", |a| !a.install.working());
    h.run_steps(2);
    assert!(has(
        &h,
        "Steam wasn't found. Choose the game's folder below."
    ));
    // Nothing chosen yet: no folder block.
    assert!(!has(&h, "Install into this folder"));
    assert!(has(&h, "Choose the game's folder first."));
    let dest = t.path().join("Games").join("Example Game");
    h.get_by_label("Game folder").click();
    h.run_steps(1);
    h.get_by_label("Game folder")
        .type_text(&dest.display().to_string());
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working() && matches!(&a.install.space, Op::Done(_))
    });
    h.run_steps(2);
    assert!(!has(&h, "Steam found a matching game"));
    assert!(has(&h, "Install into this folder"));
    assert!(has(&h, &dest.display().to_string()));
    // A drive that isn't there: the folder shows, with free space unknown.
    let missing = ('E'..='Z')
        .map(|d| PathBuf::from(format!("{d}:\\")))
        .find(|p| !p.exists())
        .expect("a free drive letter");
    let far = missing.join("Games").join("Example Game");
    h.state_mut().install.set_dest(&far);
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working()
            && matches!(&a.install.space, Op::Done(s) if s.dest.starts_with(&missing))
    });
    h.run_steps(2);
    assert!(has(&h, "Couldn't check free space"));
    assert!(has(&h, &far.display().to_string()));
}

#[test]
fn prepare_totals_follow_the_scan_and_every_rule() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    make_game(&src);
    let mut h = prepare_on(t.path(), &src, SIZE);
    // The eight-file game: 8/0, then 6/2 with the suggestion, then 8/0 after Undo.
    assert_totals(&h, 8, None);
    h.get_by_label("Leave out ExampleGame/Saved").click();
    h.run_steps(2);
    assert_totals(&h, 6, Some("2 files · 25.0 KB"));
    h.get_by_label("Undo leaving out ExampleGame/Saved").click();
    h.run_steps(2);
    assert_totals(&h, 8, None);
    // A rule that overlaps the suggestion: counted once, from the files themselves; the
    // suggestion (a different pattern) is still offered.
    h.state_mut().pack.exclude = "ExampleGame/Saved/Logs\n".into();
    h.run_steps(2);
    assert_totals(&h, 7, Some("1 file · 20.0 KB"));
    assert!(has(&h, "Leave out ExampleGame/Saved"));
    h.get_by_label("Leave out ExampleGame/Saved").click();
    h.run_steps(2);
    assert_totals(&h, 6, Some("2 files · 25.0 KB"));
    // A rule that matches nothing is still listed, and leaves the totals alone.
    h.state_mut().pack.exclude = "NoSuchFolder\n".into();
    h.run_steps(2);
    assert!(has(&h, "Undo leaving out NoSuchFolder"));
    assert_totals(&h, 8, None);
    // Editing the rules by hand keeps the totals in step.
    h.state_mut().pack.exclude = "Manual.txt\n".into();
    h.run_steps(2);
    assert_totals(&h, 7, Some("1 file · 2.93 KB"));
}

/// Tabs until `label` has the keyboard, then checks it was scrolled into the window.
fn tab_into_view(h: &mut Harness<'static, App>, label: &str, height: f32) {
    let mut reached = false;
    for _ in 0..60 {
        h.key_press(egui::Key::Tab);
        h.run_steps(2);
        if h.get_by_label(label).is_focused() {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab never reached {label}");
    h.run_steps(4);
    let r = h.get_by_label(label).rect();
    assert!(
        r.top() >= 0.0 && r.bottom() <= height,
        "{label} out of view: {r:?}"
    );
}

#[test]
fn the_main_actions_are_reached_by_keyboard_in_the_smallest_window() {
    let t = tempfile::tempdir().unwrap();
    // Install, with the folder block and both consequence lines above the action.
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let steam = make_steam(&t.path().join("Library on a drive with a long folder name"));
    let mut h = harness_with(
        App::new(env(t.path(), Some(steam.root.clone()), None)),
        [560.0, 400.0],
        egui::Theme::Light,
    );
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&shared.store);
    frames_until(&mut h, 60, "the space check", |a| {
        !a.install.working() && matches!(&a.install.space, Op::Done(_))
    });
    h.run_steps(2);
    assert!(has(&h, "Install into this folder"));
    tab_into_view(&mut h, "Install now", 400.0);

    // Prepare, with a rule left out and the totals above the action.
    let src = t.path().join("game");
    make_game(&src);
    let mut h = prepare_on(t.path(), &src, [560.0, 400.0]);
    h.state_mut().pack.store = t.path().join("copy").display().to_string();
    h.get_by_label("Leave out ExampleGame/Saved")
        .click_accesskit();
    h.run_steps(2);
    assert_totals(&h, 6, Some("2 files · 25.0 KB"));
    tab_into_view(&mut h, "Prepare game", 400.0);
}

#[test]
fn prepare_without_suggestions_and_with_many() {
    let t = tempfile::tempdir().unwrap();
    // Nothing to suggest.
    let plain = t.path().join("plain");
    std::fs::create_dir_all(plain.join("Data")).unwrap();
    std::fs::write(plain.join("Data/a.bin"), b"a").unwrap();
    std::fs::write(plain.join("game.exe"), b"b").unwrap();
    let h = prepare_on(t.path(), &plain, SIZE);
    assert!(has(
        &h,
        "No more suggestions. Check for personal files before sharing."
    ));
    assert_totals(&h, 2, None);

    // Nine suggestions: eight in view, the ninth (the smallest) under a closed
    // disclosure; one with a long folder name that wraps beside its action.
    let many = t.path().join("many");
    let long = "A folder name long enough to need more than one line in a narrow window";
    let mut dirs: Vec<String> = (1..=8).map(|i| format!("Part{i}/Logs")).collect();
    dirs.insert(0, format!("{long}/Saved"));
    for (i, d) in dirs.iter().enumerate() {
        std::fs::create_dir_all(many.join(d)).unwrap();
        std::fs::write(many.join(d).join("f.txt"), vec![0u8; 1000 * (20 - i)]).unwrap();
    }
    std::fs::write(many.join("game.exe"), b"x").unwrap();
    let mut h = prepare_on(t.path(), &many, [560.0, 760.0]);
    let ninth = "Leave out Part8/Logs";
    for d in &dirs[..8] {
        assert!(has(&h, &format!("Leave out {d}")), "{d}");
    }
    assert!(!has(&h, ninth));
    assert!(has(&h, "More suggestions (1)"));
    assert_eq!(expanded(&h, "More suggestions (1)"), Some(false));
    let row = h.get_by_label(&format!("Leave out {long}/Saved")).rect();
    assert!(
        row.right() <= 560.0,
        "the action stays in the window: {row:?}"
    );
    click(&mut h, "More suggestions (1)");
    h.run_steps(12);
    assert_eq!(expanded(&h, "More suggestions (1)"), Some(true));
    assert!(has(&h, ninth));
    assert_totals(&h, 10, None);
    // Leaving the hidden one out works the same way.
    click(&mut h, ninth);
    h.run_steps(2);
    assert!(h.state().pack.exclude.contains("Part8/Logs"));
    assert!(!has(&h, "More suggestions (1)"));
    assert_totals(&h, 9, Some("1 file · 11.7 KB"));
}

#[test]
fn prepare_totals_leave_skipped_files_apart() {
    use std::os::windows::ffi::OsStringExt;
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    make_game(&src);
    // A name that isn't valid Unicode: the scan skips it.
    let bad = std::ffi::OsString::from_wide(&[0xD800, 'x' as u16]);
    std::fs::write(src.join(bad), b"?").unwrap();
    let h = prepare_on(t.path(), &src, SIZE);
    assert!(has(&h, "1 file couldn't be read"));
    assert_totals(&h, 8, None);
}

#[test]
fn prepare_from_an_existing_copy_counts_the_copy() {
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Pack);
    h.run_steps(2);
    assert!(has(&h, "Choose a game folder to check for personal files."));
    click(&mut h, "Prepare from an existing copy");
    click(&mut h, "Use an existing copy");
    h.run_steps(2);
    assert!(has(
        &h,
        "Choose an existing copy to check for personal files."
    ));
    h.state_mut().pack.clean_src = shared.store.display().to_string();
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    h.run_steps(2);
    // The copy was made without ExampleGame/Saved: six files.
    assert_totals(&h, 6, None);
}

#[test]
fn compression_cost_shows_before_starting() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    make_game(&src);
    let mut h = prepare_on(t.path(), &src, SIZE);
    let count = |h: &Harness<'static, App>, text: &str| h.query_all_by_label(text).count();
    // Closed: the chosen cost only, under the heading.
    for p in Preset::ALL {
        h.state_mut().pack.preset = p;
        h.run_steps(2);
        let title = format!("Compression · {}", p.label());
        assert_eq!(expanded(&h, &title), Some(false));
        assert_eq!(count(&h, p.cost()), 1, "{p:?}");
        for other in Preset::ALL.into_iter().filter(|&o| o != p) {
            assert_eq!(count(&h, other.cost()), 0, "{other:?} while {p:?}");
        }
        let heading = h.get_by_label(&title).rect();
        let cost = h.get_by_label(p.cost()).rect();
        assert!(
            (cost.top() - heading.bottom() - 4.0).abs() < 1.0,
            "4 under: {heading:?} {cost:?}"
        );
    }
    // Open: each sentence once, under its own choice.
    h.state_mut().pack.preset = Preset::Balanced;
    h.run_steps(2);
    click(&mut h, "Compression · Balanced (recommended)");
    h.run_steps(12);
    assert_eq!(
        expanded(&h, "Compression · Balanced (recommended)"),
        Some(true)
    );
    for p in Preset::ALL {
        assert_eq!(count(&h, p.cost()), 1, "{p:?}");
    }
    assert_eq!(
        Preset::Fast.cost(),
        "Fastest to prepare. Your friend gets the largest download."
    );

    // Reopening with Smallest saved: its cost is in view without opening anything.
    let saved = t.path().join("settings").join("app.json");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(&saved, r#"{"preset":"Smallest"}"#).unwrap();
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Pack);
    h.run_steps(2);
    assert!(has(&h, "Compression · Smallest"));
    assert!(has(&h, Preset::Smallest.cost()));
}

// ---------------------------------------------------------------------------- Screenshots

/// A job that reports steady progress until dropped (for "running" screenshots): a
/// third done, then `total / 120` a second.
fn fake_job<T: Send + 'static>(phase: &'static str, total: u64, files: u64) -> Job<T> {
    fake_job_at(phase, total, files, total as f64 / 120.0)
}

/// [`fake_job`] at `rate` bytes a second.
fn fake_job_at<T: Send + 'static>(
    phase: &'static str,
    total: u64,
    files: u64,
    rate: f64,
) -> Job<T> {
    Job::spawn("fake", move |s| {
        let start = Instant::now();
        loop {
            let done = ((start.elapsed().as_secs_f64() * rate) as u64 + total / 3).min(total);
            s.update(&Progress {
                phase,
                bytes_done: done,
                bytes_total: total,
                files_done: files * done / total.max(1),
                files_total: files,
                current: Some("packs/00012.pack".into()),
            });
            tenfold_store::progress::check(&*s)?;
            std::thread::sleep(Duration::from_millis(20));
        }
    })
}

/// A job that reports nothing until cancelled (a check under way).
fn quiet_job<T: Send + 'static>() -> Job<T> {
    Job::spawn("quiet", move |s| loop {
        tenfold_store::progress::check(&*s)?;
        std::thread::sleep(Duration::from_millis(20));
    })
}

fn shot(h: &mut Harness<'static, App>, dir: &Path, name: &str) {
    h.remove_cursor();
    // Long enough for disclosures and dialogs to finish opening.
    h.run_steps(12);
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

/// Paths as a friend's or an owner's PC would show them (docs screenshots only).
const DOC_DOWNLOAD: &str = r"C:\Users\Friend\Downloads\tenfold\game-474036eb";
const DOC_LINK: &str =
    "https://quiet-river-maple-oak.trycloudflare.com/3f9c2a7e5b1d48c6a0e7f2b9d4c81a65/";
const DOC_GAME: &str = r"D:\SteamLibrary\steamapps\common\Example Game";
const DOC_STORE: &str = r"D:\tenfold\Example Game";

/// Wait for sharing to have its public link.
fn until_shared(h: &mut Harness<'static, App>) {
    frames_until(h, 30, "sharing", |a| {
        a.status(Screen::Share).as_deref() == Some("Link active")
    });
}

/// Every screen in its states, in one colour mode, into `out`.
fn main_set(out: &Path, th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let cf = fake_cloudflared(t.path());
    let mut h = harness_with(
        App::new(env(t.path(), Some(steam.root.clone()), Some(cf.clone()))),
        SIZE,
        th,
    );

    // Home.
    h.run_steps(2);
    shot(&mut h, out, "home");
    h.get_by_label("About tenfold").click();
    h.run_steps(2);
    click(&mut h, "Licences");
    shot(&mut h, out, "about");
    click(&mut h, "Close");

    // Download.
    h.get_by_label("Download a game").click();
    h.run_steps(2);
    shot(&mut h, out, "download-1-idle");
    h.state_mut().download.flow.link = shared.sharing.local_url.clone();
    h.state_mut().download.flow.stage = Stage::Checking(quiet_job());
    shot(&mut h, out, "download-1b-checking");
    h.state_mut().download.flow.stage = Stage::Idle;
    check_link(&mut h, &shared.sharing.local_url);
    shot(&mut h, out, "download-2-ready");
    let prepared = h.state().download.flow.prepared().unwrap().clone();
    let size = prepared.manifest.total_bytes;
    let mut blocked = prepared.clone();
    blocked.free = Some(1 << 20);
    h.state_mut().download.flow.stage = Stage::Ready(blocked);
    shot(&mut h, out, "download-9-blocked-space");
    h.state_mut().download.flow.stage = Stage::Running {
        job: fake_job("fetch", size, 7),
        prepared: prepared.clone(),
        attempt: 0,
    };
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "download-3-running");
    // For docs/: a realistic game and neutral paths.
    let real = {
        let f = &mut h.state_mut().download.flow;
        let real = (f.link.clone(), f.dir.clone());
        f.link = DOC_LINK.into();
        f.dir = DOC_DOWNLOAD.into();
        f.stage = Stage::Running {
            job: fake_job_at("fetch", 41 << 30, 48, 40.0 * 1024.0 * 1024.0),
            prepared: prepared.clone(),
            attempt: 0,
        };
        real
    };
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "doc-download");
    (
        h.state_mut().download.flow.link,
        h.state_mut().download.flow.dir,
    ) = real;
    h.state_mut().download.flow.stage = Stage::Running {
        job: fake_job("check", size, 7),
        prepared: prepared.clone(),
        attempt: 0,
    };
    h.run_steps(2);
    shot(&mut h, out, "download-8-checking-files");
    let net = anyhow!("connection reset by peer")
        .context(tenfold_share::GaveUp("packs/00012.pack".into()));
    h.state_mut().download.flow.stage = Stage::Waiting {
        until: Instant::now() + Duration::from_secs(29),
        attempt: 2,
        error: explain(&net, Activity::Download),
        prepared: Some(prepared.clone()),
    };
    shot(&mut h, out, "download-4-error-retrying");
    h.state_mut().download.flow.stage = Stage::Paused(prepared.clone());
    shot(&mut h, out, "download-7-paused");
    let gone =
        anyhow!("GET https://quiet-river-maple-oak.trycloudflare.com/x/manifest.json: status 404");
    h.state_mut().download.flow.stage = Stage::Failed {
        error: explain(&gone, Activity::CheckLink),
        prepared: None,
    };
    shot(&mut h, out, "download-5-error-link");
    h.state_mut().download.flow.stage = Stage::Ready(prepared);
    h.run_steps(2);
    h.get_by_label("Start download").click();
    frames_until(&mut h, 120, "download", |a| {
        matches!(a.download.flow.stage, Stage::Done { .. })
    });
    shot(&mut h, out, "download-6-done");
    let downloaded = h.state().download.flow.finished().unwrap().to_path_buf();

    // Install.
    h.get_by_label("Choose install folder").click();
    frames_until(&mut h, 60, "space", |a| {
        !a.install.working() && a.install.dest.contains("Example Game")
    });
    shot(&mut h, out, "install-1-ready");
    let dest = PathBuf::from(&h.state().install.dest);
    let game_bytes: u64 = common::GAME
        .iter()
        .filter(|(p, _)| !common::excluded(p))
        .map(|(_, n)| *n as u64)
        .sum();
    h.state_mut().install.run = Op::Running(fake_job("restore", game_bytes, 6));
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "install-2-running");
    let full = anyhow!(std::io::Error::from_raw_os_error(112)).context("write Game.pak");
    h.state_mut().install.run = Op::Failed(explain(&full, Activity::Install));
    frames_until(&mut h, 60, "space again", |a| !a.install.working());
    shot(&mut h, out, "install-3-error");
    h.state_mut().install.run = Op::Idle;
    h.run_steps(2);
    h.get_by_label("Install now").click();
    frames_until(&mut h, 120, "install", |a| !a.install.running());
    shot(&mut h, out, "install-4-done");
    assert_installed(&shared.src, &dest);
    h.get_by_label("Delete downloaded copy…").click();
    h.run_steps(2);
    shot(&mut h, out, "install-6-delete-confirm");
    h.get_by_label("Keep download").click();
    h.run_steps(2);

    // Prepare.
    h.state_mut().go(Screen::Pack);
    h.state_mut().pack.src = shared.src.display().to_string();
    frames_until(&mut h, 60, "scan", |a| !a.pack.working());
    h.state_mut().pack.store = t.path().join("store2").display().to_string();
    shot(&mut h, out, "pack-1-idle");
    h.get_by_label("Leave out ExampleGame/Saved")
        .click_accesskit();
    h.run_steps(2);
    h.get_by_label("Edit exclusions").click_accesskit();
    h.run_steps(1);
    h.get_by_label("Compression · Balanced (recommended)")
        .click_accesskit();
    h.run_steps(2);
    shot(&mut h, out, "pack-5-advanced");
    h.get_by_label("Edit exclusions").click_accesskit();
    h.run_steps(1);
    h.get_by_label("Compression · Balanced (recommended)")
        .click_accesskit();
    h.run_steps(2);
    let src_bytes: u64 = common::GAME.iter().map(|(_, n)| *n as u64).sum();
    h.state_mut().pack.run = Op::Running(fake_job("ingest", src_bytes, 8));
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "pack-2-running");
    let real = {
        let p = &mut h.state_mut().pack;
        let real = (p.src.clone(), p.store.clone());
        p.src = DOC_GAME.into();
        p.store = DOC_STORE.into();
        p.run = Op::Running(fake_job_at(
            "ingest",
            38 << 30,
            2300,
            30.0 * 1024.0 * 1024.0,
        ));
        real
    };
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "doc-pack");
    (h.state_mut().pack.src, h.state_mut().pack.store) = real;
    let bad = anyhow!(std::io::Error::from_raw_os_error(32)).context("open Game.pak");
    h.state_mut().pack.run = Op::Failed(explain(&bad, Activity::Pack));
    shot(&mut h, out, "pack-3-error");
    h.state_mut().pack.run = Op::Idle;
    h.run_steps(2);
    h.get_by_label("Prepare game").click_accesskit();
    frames_until(&mut h, 120, "pack", |a| !a.pack.running());
    shot(&mut h, out, "pack-4-done");

    // Share (through the stand-in tunnel).
    h.get_by_label("Create sharing link").click();
    h.run_steps(2);
    shot(&mut h, out, "share-1-idle");
    click(&mut h, "Create an internet link");
    shot(&mut h, out, "share-6-local-only");
    click(&mut h, "Create an internet link");
    h.get_by_label("Start sharing").click();
    until_shared(&mut h);
    std::thread::sleep(Duration::from_millis(1500));
    shot(&mut h, out, "share-2-running");
    // A friend's download through the local link, for the transfer counters.
    let friend = t.path().join("friend");
    let link = format!("{}manifest.json", shared.sharing.local_url);
    ops::download(&link, &friend, &NoProgress).unwrap();
    shot(&mut h, out, "share-4-transfers");
    // The running share shows no paths: the same screen serves for docs/.
    shot(&mut h, out, "doc-share");
    h.get_by_label("Stop sharing").click();
    h.run_steps(2);
    shot(&mut h, out, "share-5-stopped");

    // Check files.
    h.state_mut().go(Screen::Verify);
    h.state_mut().verify.store = t.path().join("store2").display().to_string();
    h.run_steps(2);
    shot(&mut h, out, "verify-1-idle");
    h.state_mut().verify.run = Op::Running(fake_job("verify", game_bytes, 6));
    h.run_steps(2);
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "verify-4-running");
    h.state_mut().verify.run = Op::Idle;
    h.run_steps(2);
    button(&h, "Check files");
    frames_until(&mut h, 60, "verify", |a| !a.verify.running());
    shot(&mut h, out, "verify-2-done");
    h.state_mut().verify.run = Op::Done(Verified {
        files: 6,
        bytes: game_bytes,
        manifest: None,
    });
    shot(&mut h, out, "verify-5-no-file-list");
    let damaged = anyhow!("ExampleGame/Content/Paks/ExampleGame-Windows.pak: BLAKE3 mismatch");
    h.state_mut().verify.run = Op::Failed(explain(&damaged, Activity::Verify));
    shot(&mut h, out, "verify-3-error");

    // Closing while work runs.
    h.state_mut().verify.run = Op::Running(fake_job("verify", game_bytes, 6));
    h.state_mut().share.store = t.path().join("store2").display().to_string();
    h.state_mut().go(Screen::Share);
    h.run_steps(1);
    h.get_by_label("Start sharing again").click();
    until_shared(&mut h);
    h.state_mut().go(Screen::Home);
    h.run_steps(2);
    shot(&mut h, out, "home-2-busy");
    h.state_mut().ask_to_close();
    shot(&mut h, out, "close-confirm");
    h.get_by_label("Keep tenfold open").click();
    h.run_steps(1);
    h.state_mut().verify.cancel();
    h.state_mut().share.stop();

    // Without Steam and without cloudflared.
    let mut h2 = harness_with(App::new(env(t.path(), None, None)), SIZE, th);
    h2.state_mut().install.set_store(&downloaded);
    h2.state_mut().go(Screen::Install);
    frames_until(&mut h2, 60, "inspect", |a| !a.install.working());
    shot(&mut h2, out, "install-5-manual-no-steam");
    h2.state_mut().share.store = t.path().join("store2").display().to_string();
    h2.state_mut().go(Screen::Share);
    h2.run_steps(2);
    shot(&mut h2, out, "share-3-no-cloudflared");
}

/// A few screens at another window size.
fn size_set(out: &Path, size: [f32; 2], th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    let steam = make_steam(t.path());
    let cf = fake_cloudflared(t.path());
    let mut h = harness_with(
        App::new(env(t.path(), Some(steam.root.clone()), Some(cf))),
        size,
        th,
    );
    h.run_steps(2);
    shot(&mut h, out, "home");
    if has(&h, "Menu · Home") {
        h.get_by_label("Menu · Home").click();
        shot(&mut h, out, "menu-open");
        h.key_press(egui::Key::Escape);
        h.run_steps(2);
    }
    h.state_mut().go(Screen::Download);
    check_link(&mut h, &shared.sharing.local_url);
    let prepared = h.state().download.flow.prepared().unwrap().clone();
    h.state_mut().download.flow.stage = Stage::Running {
        job: fake_job("fetch", prepared.manifest.total_bytes, 7),
        prepared,
        attempt: 0,
    };
    std::thread::sleep(Duration::from_millis(2500));
    shot(&mut h, out, "download-3-running");
    h.state_mut().download.flow.pause();
    frames_until(&mut h, 30, "pause", |a| !a.download.active());
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&shared.store);
    frames_until(&mut h, 60, "space", |a| {
        !a.install.working() && !a.install.dest.is_empty()
    });
    shot(&mut h, out, "install-1-ready");
    h.state_mut().go(Screen::Pack);
    h.state_mut().pack.src = shared.src.display().to_string();
    frames_until(&mut h, 60, "scan", |a| !a.pack.working());
    let bad = anyhow!(std::io::Error::from_raw_os_error(32)).context("open Game.pak");
    h.state_mut().pack.run = Op::Failed(explain(&bad, Activity::Pack));
    shot(&mut h, out, "pack-3-error");
    h.state_mut().pack.run = Op::Idle;
    h.state_mut().share.store = shared.store.display().to_string();
    h.state_mut().go(Screen::Share);
    h.run_steps(2);
    h.get_by_label("Start sharing").click();
    until_shared(&mut h);
    shot(&mut h, out, "share-2-running");
    h.get_by_label("Stop sharing").click();
    h.run_steps(2);
}

/// The smallest window (560 by 400): Home, the open menu with another screen current,
/// and the Share screen without cloudflared, from the top and scrolled to its action.
fn small_set(out: &Path, th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let mut h = harness_with(App::new(env(t.path(), None, None)), [560.0, 400.0], th);
    h.run_steps(2);
    shot(&mut h, out, "home");
    h.state_mut().share.store = shared.store.display().to_string();
    h.state_mut().go(Screen::Share);
    h.run_steps(2);
    shot(&mut h, out, "share-3-no-cloudflared");
    h.get_by_label("Start sharing on this PC only")
        .scroll_to_me();
    h.run_steps(4);
    shot(&mut h, out, "share-3b-no-cloudflared-end");
    h.get_by_label("Menu · Share").click();
    shot(&mut h, out, "menu-open");
    // Keyboard focus on another entry: only it gets the outline, the bar stays.
    h.get_by_role_and_label(egui::Role::Link, "Install").focus();
    shot(&mut h, out, "menu-open-focus");
}

/// Home at four widths, idle and busy.
fn home_set(out: &Path, th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    for width in [560.0, 800.0, 980.0, 1600.0] {
        let t = tempfile::tempdir().unwrap();
        let mut h = harness_with(App::new(env(t.path(), None, None)), [width, 820.0], th);
        h.run_steps(2);
        shot(&mut h, out, &format!("home-{width}"));
        h.state_mut().verify.run = Op::Running(fake_job("verify", 1 << 30, 40));
        h.state_mut().install.run = Op::Running(fake_job("restore", 1 << 30, 40));
        std::thread::sleep(Duration::from_millis(500));
        shot(&mut h, out, &format!("home-{width}-busy"));
        h.state_mut().verify.cancel();
        h.state_mut().install.cancel();
    }
}

/// Install and Prepare, the two forms of round 2, at one size: from the top and
/// scrolled to the main action. Names start with `tag` (the size).
fn forms_set(out: &Path, size: [f32; 2], tag: &str, th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    let t = tempfile::tempdir().unwrap();
    let shared = shared_game(t.path());
    drop(shared.sharing);
    let deep = t
        .path()
        .join("Games on the second drive with a long folder name")
        .join("SteamLibrary for everything installed this year");
    let steam = make_steam(&deep);
    let mut h = harness_with(
        App::new(env(t.path(), Some(steam.root.clone()), None)),
        size,
        th,
    );
    let both = |h: &mut Harness<'static, App>, name: &str, bottom: &str| {
        shot(h, out, &format!("{tag}-{name}-top"));
        h.get_by_label(bottom).scroll_to_me();
        h.run_steps(4);
        shot(h, out, &format!("{tag}-{name}-bottom"));
        h.state_mut().go(Screen::Home);
        h.run_steps(1);
    };
    let checked = |h: &mut Harness<'static, App>, dest: &Path| {
        let want = dest.to_path_buf();
        frames_until(h, 60, "the space check", move |a| {
            !a.install.working() && matches!(&a.install.space, Op::Done(s) if s.dest == want)
        });
    };

    // Install: the Steam match, another folder, low and unknown space, stopped.
    h.state_mut().install.set_store(&shared.store);
    h.state_mut().go(Screen::Install);
    checked(&mut h, &steam.game_dir);
    both(&mut h, "install-1-match", "Install now");
    let other = t.path().join("Games").join("Other Game");
    h.state_mut().install.set_dest(&other);
    h.state_mut().go(Screen::Install);
    checked(&mut h, &other);
    both(&mut h, "install-2-other-folder", "Install now");
    h.state_mut().install.set_dest(&steam.game_dir);
    h.state_mut().go(Screen::Install);
    checked(&mut h, &steam.game_dir);
    for (name, free) in [
        ("install-3-low-space", Some(1)),
        ("install-4-unknown-space", None),
    ] {
        if let Op::Done(s) = &mut h.state_mut().install.space {
            s.free = free;
        }
        h.state_mut().go(Screen::Install);
        both(&mut h, name, "Install now");
    }
    if let Op::Done(s) = &mut h.state_mut().install.space {
        s.free = Some(u64::MAX);
    }
    h.state_mut().install.run = Op::Cancelled;
    h.state_mut().go(Screen::Install);
    both(&mut h, "install-5-stopped", "Continue installing");
    h.state_mut().install.run = Op::Idle;

    // Prepare: nothing left out, the suggestion left out, each compression choice.
    h.state_mut().pack.src = shared.src.display().to_string();
    h.state_mut().go(Screen::Pack);
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    h.state_mut().pack.store = t.path().join("store2").display().to_string();
    both(&mut h, "pack-1-nothing-left-out", "Prepare game");
    h.state_mut().go(Screen::Pack);
    h.run_steps(2);
    h.get_by_label("Leave out ExampleGame/Saved")
        .click_accesskit();
    h.run_steps(2);
    both(&mut h, "pack-2-left-out", "Prepare game");
    for p in Preset::ALL {
        h.state_mut().pack.preset = p;
        h.state_mut().go(Screen::Pack);
        h.run_steps(2);
        h.get_by_label("Prepare game").scroll_to_me();
        h.run_steps(4);
        shot(
            &mut h,
            out,
            &format!("{tag}-pack-3-{:?}-closed", p).to_lowercase(),
        );
    }
    h.state_mut().pack.preset = Preset::Balanced;
    h.run_steps(2);
    click(&mut h, "Compression · Balanced (recommended)");
    h.get_by_label("Prepare game").scroll_to_me();
    h.run_steps(4);
    shot(&mut h, out, &format!("{tag}-pack-4-compression-open"));
    click(&mut h, "Compression · Balanced (recommended)");

    // Nine suggestions, one with a long folder name.
    let many = t.path().join("many");
    let long = "A folder name long enough to need more than one line in a narrow window";
    let mut dirs: Vec<String> = (1..=8).map(|i| format!("Part{i}/Logs")).collect();
    dirs.insert(0, format!("{long}/Saved"));
    for (i, d) in dirs.iter().enumerate() {
        std::fs::create_dir_all(many.join(d)).unwrap();
        std::fs::write(many.join(d).join("f.txt"), vec![0u8; 1000 * (20 - i)]).unwrap();
    }
    h.state_mut().pack.exclude.clear();
    h.state_mut().pack.src = many.display().to_string();
    h.state_mut().go(Screen::Pack);
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    both(&mut h, "pack-5-nine-suggestions", "More suggestions (1)");

    // From an existing copy.
    h.state_mut().go(Screen::Pack);
    h.run_steps(2);
    click(&mut h, "Prepare from an existing copy");
    click(&mut h, "Use an existing copy");
    h.state_mut().pack.clean_src = shared.store.display().to_string();
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    both(&mut h, "pack-6-existing-copy", "Create new copy");
}

#[test]
#[ignore = "writes PNG files; run with TENFOLD_SHOTS=<dir>"]
fn screenshots() {
    let out = PathBuf::from(std::env::var_os("TENFOLD_SHOTS").expect("set TENFOLD_SHOTS"));
    main_set(&out.join("dark"), egui::Theme::Dark);
    main_set(&out.join("light"), egui::Theme::Light);
    size_set(&out.join("narrow"), [560.0, 760.0], egui::Theme::Light);
    size_set(&out.join("narrow-dark"), [560.0, 760.0], egui::Theme::Dark);
    size_set(&out.join("large"), [1600.0, 1000.0], egui::Theme::Dark);
    small_set(&out.join("small"), egui::Theme::Light);
    small_set(&out.join("small-dark"), egui::Theme::Dark);
    home_set(&out.join("home-widths"), egui::Theme::Light);
    home_set(&out.join("home-widths-dark"), egui::Theme::Dark);
    for (th, dir) in [
        (egui::Theme::Light, "forms"),
        (egui::Theme::Dark, "forms-dark"),
    ] {
        forms_set(&out.join(dir), [560.0, 400.0], "560x400", th);
        forms_set(&out.join(dir), [800.0, 720.0], "800", th);
        forms_set(&out.join(dir), [980.0, 720.0], "980", th);
    }
}
