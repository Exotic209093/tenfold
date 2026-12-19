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
use tenfold_app::download::{Prepared, Stage};
use tenfold_app::errors::{explain, Activity};
use tenfold_app::job::{Job, Op};
use tenfold_app::ops::{self, PackPlan, Sharing, Verified};
use tenfold_app::ops::{Downloaded, FolderState};
use tenfold_app::presets::Preset;
use tenfold_app::settings::{PendingDownload, Settings};
use tenfold_app::space::Need;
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
    // Below the estimate, maybe out of view: invoked as UI Automation would.
    h.get_by_label("Install now").click_accesskit();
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
    // Below the estimate, maybe out of view: invoked as UI Automation would.
    h.get_by_label("Install now").click_accesskit();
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
    // Reopened paused: resumed, not started; one heading, not "Ready to download" too.
    assert!(has(&h, "Resume download"));
    assert!(!has(&h, "Start download"));
    assert!(!has(&h, "Ready to download"));
    // The folder and space controls stay.
    assert!(has(&h, "Change save download to"));
    // Home, the menu and the sidebar call it paused.
    assert_eq!(
        h.state().status(Screen::Download).as_deref(),
        Some("Paused")
    );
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
    assert!(has(
        &h,
        &format!(
            "{} downloaded",
            tenfold_app::format::bytes_of(now.need.total, now.need.total)
        )
    ));
    // Nothing left: the action checks the files rather than downloading.
    assert!(has(&h, "All files are downloaded. Check them to finish."));
    assert!(has(&h, "Check downloaded files"));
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
                    assert!(get("Current tasks").top() < get("I have a download link").top());
                    // The way back sits in the row's right-hand slot, inside the window.
                    let view = get("View check");
                    assert!(view.right() <= width + 0.5 && view.height() >= 39.5, "{at}");
                }
                // The three shortcuts: one per line, left-aligned, 36 high, 4 apart, 8
                // under their heading, which is 20 under the choices.
                let heading = get("Already have the files?");
                assert!(
                    heading.top() - prep.bottom() >= 19.5 || !wide,
                    "{at}: 20 above"
                );
                let links = [
                    get("Install a downloaded game"),
                    get("Share a prepared game"),
                    get("Check a downloaded or prepared copy"),
                ];
                assert!(
                    (links[0].top() - heading.bottom() - 8.0).abs() < 1.0,
                    "{at}: 8"
                );
                for l in &links {
                    assert!(l.height() >= 35.5, "{at}: {l:?}");
                    assert!(
                        (l.left() - links[0].left()).abs() < 0.5,
                        "{at}: left-aligned"
                    );
                }
                for pair in links.windows(2) {
                    assert!(
                        (pair[1].top() - pair[0].bottom() - 4.0).abs() < 1.0,
                        "{at}: 4"
                    );
                }
                assert!(!has(&h, "·"), "{at}: no dot between the shortcuts");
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
    // Below the estimate, maybe out of view: invoked as UI Automation would.
    h.get_by_label("Install now").click_accesskit();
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
    journey_set(&out.join("journey"), egui::Theme::Light);
    journey_set(&out.join("journey-dark"), egui::Theme::Dark);
    two_jobs_set(&out.join("small"), egui::Theme::Light);
    two_jobs_set(&out.join("small-dark"), egui::Theme::Dark);
}

/// The 48 GB download from start to finish, in order: each step on the Download screen
/// (with the sidebar) and on Home.
fn journey_set(out: &Path, th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    let t = tempfile::tempdir().unwrap();
    let dir = PathBuf::from(DOC_DOWNLOAD);
    let url = format!("{DOC_LINK}manifest.json");
    let mut h = harness_with(App::new(env(t.path(), None, None)), SIZE, th);
    h.state_mut().download.flow.link = DOC_LINK.into();
    let p18 = copy_48(&url, &dir, 18 << 30);
    let both = |h: &mut Harness<'static, App>, name: &str| {
        h.state_mut().go(Screen::Download);
        shot(h, out, name);
        h.state_mut().go(Screen::Home);
        shot(h, out, &format!("{name}-home"));
        h.state_mut().go(Screen::Download);
        h.run_steps(2);
    };
    h.state_mut().go(Screen::Download);
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    both(&mut h, "01-downloading");
    h.state_mut()
        .download
        .quiet_since(Instant::now() - Duration::from_secs(42));
    both(&mut h, "01b-no-data-42s");
    waiting_48(&mut h, Some(&p18), 28.6);
    both(&mut h, "02-retrying-29s");
    waiting_48(&mut h, Some(&p18), 299.4);
    both(&mut h, "02b-retrying-300s");
    paused_48(&mut h, &p18);
    both(&mut h, "03-paused");
    h.state_mut().download.flow.stage = Stage::Idle;
    h.state_mut().download.flow.resume(&PendingDownload {
        url: url.clone(),
        dir: dir.clone(),
        paused: true,
    });
    h.state_mut().download.flow.stage = Stage::Checking(quiet_job());
    both(&mut h, "04-reopened-checking-link");
    h.state_mut().download.flow.stage = Stage::Ready(p18.clone());
    both(&mut h, "05-reopened-paused");
    running_48(&mut h, &p18, report_48("check", 12 << 30));
    both(&mut h, "06-checking-files");
    h.state_mut().download.pin_report(None);
    h.state_mut().download.flow.stage = Stage::Done {
        prepared: copy_48(&url, &dir, COPY_BYTES),
        result: Downloaded {
            fetch: tenfold_share::FetchReport {
                received_bytes: 30 << 30,
                ..Default::default()
            },
            check: tenfold_share::CheckReport {
                files: COPY_FILES,
                bytes: COPY_BYTES,
                ok: COPY_FILES,
                ..Default::default()
            },
        },
    };
    both(&mut h, "07-complete");
    let gone = anyhow!("GET {url}: status 404");
    h.state_mut().download.flow.stage = Stage::Failed {
        error: explain(&gone, Activity::Download),
        prepared: Some(p18.clone()),
    };
    both(&mut h, "08-failed-link-gone");
}

/// The narrow menu and the short sidebar with two jobs at once.
fn two_jobs_set(out: &Path, th: egui::Theme) {
    std::fs::create_dir_all(out).unwrap();
    for (w, tag) in [(560.0, "560x400"), (700.0, "700x400"), (820.0, "820x400")] {
        for second in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let mut h = harness_with(App::new(env(t.path(), None, None)), [w, 400.0], th);
            two_jobs(&mut h, second);
            let which = if second {
                "checking-and-install"
            } else {
                "retrying-and-share"
            };
            if w < 800.0 {
                h.get_by_label("Menu · Home").click();
                h.run_steps(3);
                shot(&mut h, out, &format!("menu-{tag}-{which}"));
                h.key_press(egui::Key::Escape);
            } else {
                shot(&mut h, out, &format!("sidebar-{tag}-{which}"));
            }
            h.state_mut().share.update = Op::Idle;
            h.state_mut().install.run = Op::Idle;
            h.run_steps(2);
        }
    }
}

// ------------------------------------------------------------- One download's story

/// The test copy of the round 3 plan: 48.0 GB in 96 equal files, at 2.00 MB/s.
const COPY_BYTES: u64 = 48 << 30;
const COPY_FILES: u64 = 96;
const COPY_RATE: f64 = 2.0 * 1024.0 * 1024.0;

/// The 48 GB copy, checked from `url` and saved in `dir`, with `present` bytes there.
fn copy_48(url: &str, dir: &Path, present: u64) -> Prepared {
    let per = COPY_BYTES / COPY_FILES;
    let files = (0..COPY_FILES)
        .map(|i| tenfold_share::ManifestEntry {
            path: format!("packs/{i:05}.pack"),
            size: per,
            blake3: "0".repeat(64),
        })
        .collect();
    let manifest = tenfold_share::Manifest {
        format: "tenfold-manifest".into(),
        version: 1,
        total_files: COPY_FILES,
        total_bytes: COPY_BYTES,
        files,
    };
    let to_write = COPY_BYTES - present;
    Prepared {
        url: url.into(),
        dir: dir.to_path_buf(),
        manifest: Arc::new(manifest),
        folder: if present > 0 {
            FolderState::SameDownload
        } else {
            FolderState::Empty
        },
        need: Need {
            total: COPY_BYTES,
            present,
            to_write,
            required: to_write + (1 << 30),
        },
        free: Some(500 << 30),
    }
}

/// A report of the 48 GB copy: `done` bytes of `phase`, with the files in proportion,
/// at 2.00 MB/s and the time that leaves.
fn report_48(phase: &'static str, done: u64) -> tenfold_app::ui::widgets::Report {
    // Checking reads the disk, far faster than the 2.00 MB/s download.
    let rate = if phase == "check" {
        200.0 * COPY_RATE
    } else {
        COPY_RATE
    };
    let left = Duration::from_secs_f64((COPY_BYTES - done) as f64 / rate);
    (
        Progress {
            phase,
            bytes_done: done,
            bytes_total: COPY_BYTES,
            files_done: COPY_FILES * done / COPY_BYTES,
            files_total: COPY_FILES,
            current: Some("packs/00036.pack".into()),
        },
        Some(rate),
        Some(left),
    )
}

/// The copy running, with `report` shown.
fn running_48(
    h: &mut Harness<'static, App>,
    p: &Prepared,
    report: tenfold_app::ui::widgets::Report,
) {
    h.state_mut().download.pin_report(Some(report));
    h.state_mut().download.flow.stage = Stage::Running {
        job: quiet_job(),
        prepared: p.clone(),
        attempt: 0,
    };
    h.run_steps(3);
}

/// Waiting `secs` seconds to retry the copy after a dropped connection.
fn waiting_48(h: &mut Harness<'static, App>, p: Option<&Prepared>, secs: f64) {
    if let Stage::Running { job, .. } = &h.state().download.flow.stage {
        job.cancel();
    }
    let net = anyhow!("connection reset by peer")
        .context(tenfold_share::GaveUp("packs/00036.pack".into()));
    h.state_mut().download.pin_report(None);
    h.state_mut().download.flow.stage = Stage::Waiting {
        until: Instant::now() + Duration::from_secs_f64(secs),
        attempt: 1,
        error: explain(&net, Activity::Download),
        prepared: p.cloned(),
    };
    h.run_steps(2);
}

/// Paused with `p`'s figures (the screen measures the folder once on pausing; the
/// fixture's 48 GB are not on disk, so its figures are put back after that).
fn paused_48(h: &mut Harness<'static, App>, p: &Prepared) {
    h.state_mut().download.flow.stage = Stage::Paused(p.clone());
    h.run_steps(1);
    h.state_mut().download.flow.stage = Stage::Paused(p.clone());
    h.run_steps(2);
}

/// The status Home, the menu and the sidebar show for the download.
fn dl_status(h: &Harness<'static, App>) -> Option<String> {
    h.state().status(Screen::Download)
}

/// Home's row for the download, or None when Home has no row for it.
fn home_row(h: &mut Harness<'static, App>) -> Option<String> {
    let back = h.state().screen;
    h.state_mut().go(Screen::Home);
    h.run_steps(2);
    let row = dl_status(h).map(|s| format!("Download · {s}"));
    let shown = row.as_ref().filter(|r| has(h, r)).cloned();
    if row.is_some() {
        assert!(has(h, "Current tasks"));
        assert!(has(h, "View download"));
    }
    h.state_mut().go(back);
    h.run_steps(2);
    shown
}

#[test]
fn the_48_gb_download_tells_one_story() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("Downloads").join("game-48");
    let url = "http://127.0.0.1:9/abc/manifest.json";
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);

    // Downloading: 18.0 of 48.0 GB, 36 of 96 files, 37 %, about 4 h 16 min left.
    let p18 = copy_48(url, &dir, 18 << 30);
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    for s in [
        "37%",
        "About 4 h 16 min left",
        "18.0 of 48.0 GB",
        "36 of 96 files",
        "2.00 MB/s",
    ] {
        assert!(has(&h, s), "running: {s}");
    }
    assert_eq!(dl_status(&h).as_deref(), Some("37% · 4 h 16 min left"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · 37% · 4 h 16 min left")
    );
    // View download goes back to it without starting anything again.
    h.state_mut().go(Screen::Home);
    h.run_steps(2);
    h.get_by_label("View download").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);
    assert!(matches!(
        h.state().download.flow.stage,
        Stage::Running { attempt: 0, .. }
    ));

    // Nothing arrives for 42 s (the fetch waits on a read or retries by itself before
    // the app's own retry): the panel, the navigation and Home say so, and a new amount
    // clears it.
    h.state_mut()
        .download
        .quiet_since(Instant::now() - Duration::from_secs(42));
    h.run_steps(2);
    assert!(h
        .query_by_label_contains("No data received for 42 s")
        .is_some());
    assert!(has(&h, "Pause download"));
    // The last speed and time left would be stale: neither is shown.
    assert!(has(&h, "Waiting for data"));
    assert!(!has(&h, "About 4 h 16 min left"));
    assert!(!has(&h, "2.00 MB/s"));
    assert!(has(&h, "18.0 of 48.0 GB"));
    assert_eq!(dl_status(&h).as_deref(), Some("37% · waiting for data"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · 37% · waiting for data")
    );
    running_48(&mut h, &p18, report_48("fetch", (18 << 30) + (1 << 20)));
    assert!(h.query_by_label_contains("No data received").is_none());
    assert_eq!(dl_status(&h).as_deref(), Some("37% · 4 h 16 min left"));

    // The connection drops: the last amount stays, no speed and no time left.
    waiting_48(&mut h, Some(&p18), 29.0);
    for s in [
        "Connection interrupted",
        "Trying again in 29 seconds",
        "Last progress · 18.0 of 48.0 GB",
        "Leave tenfold open. It will try again automatically.",
        "Try now",
        "Pause download",
    ] {
        assert!(has(&h, s), "waiting: {s}");
    }
    assert!(!has_text(&h, "left"), "no time left while stopped");
    assert!(!has_text(&h, "/s"), "no speed while stopped");
    assert_eq!(dl_status(&h).as_deref(), Some("Retrying in 29 s"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · Retrying in 29 s")
    );
    // 1 second and 300 seconds read the same way.
    waiting_48(&mut h, Some(&p18), 0.8);
    assert!(has(&h, "Trying again in 1 second"));
    assert_eq!(dl_status(&h).as_deref(), Some("Retrying in 1 s"));
    waiting_48(&mut h, Some(&p18), 299.5);
    assert!(has(&h, "Trying again in 300 seconds"));
    assert_eq!(dl_status(&h).as_deref(), Some("Retrying in 300 s"));
    assert!(has(&h, "Last progress · 18.0 of 48.0 GB"));

    // Paused: what the folder holds, measured, and what is left.
    paused_48(&mut h, &p18);
    for s in [
        "Download paused",
        "18.0 of 48.0 GB downloaded",
        "30.0 GB left",
        "Resume download",
    ] {
        assert!(has(&h, s), "paused: {s}");
    }
    assert!(!has_text(&h, "Last progress"));
    assert_eq!(dl_status(&h).as_deref(), Some("Paused"));
    assert_eq!(home_row(&mut h).as_deref(), Some("Download · Paused"));
    // A recount that finds less than the last report shows what it found.
    let p17 = copy_48(url, &dir, (35 << 30) / 2);
    paused_48(&mut h, &p17);
    assert!(has(&h, "17.5 of 48.0 GB downloaded"));
    assert!(!has(&h, "18.0 of 48.0 GB downloaded"));

    // Checking the files after the download: checked, not downloaded.
    running_48(&mut h, &p18, report_48("check", 12 << 30));
    for s in [
        "Checking downloaded files",
        "25%",
        "12.0 of 48.0 GB checked",
        "24 of 96 files",
        "Download finished. This percentage shows how much has been checked.",
        "Pause check",
        "When you resume, tenfold checks the files again.",
    ] {
        assert!(has(&h, s), "checking: {s}");
    }
    assert!(!has(&h, "Pause download"));
    assert!(!has(&h, "Download complete"), "no early success");
    assert_eq!(dl_status(&h).as_deref(), Some("Checking · 25%"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · Checking · 25%")
    );
    // The check's figures are not kept as downloaded bytes for a retry.
    waiting_48(&mut h, Some(&p18), 29.0);
    assert!(has(&h, "Last progress · 18.0 of 48.0 GB"));

    // Complete: the checked total, then the way on; Home keeps the row until then.
    h.state_mut().download.flow.stage = Stage::Done {
        prepared: copy_48(url, &dir, COPY_BYTES),
        result: Downloaded {
            fetch: tenfold_share::FetchReport {
                received_bytes: 30 << 30,
                ..Default::default()
            },
            check: tenfold_share::CheckReport {
                files: COPY_FILES,
                bytes: COPY_BYTES,
                ok: COPY_FILES,
                ..Default::default()
            },
        },
    };
    h.run_steps(2);
    for s in [
        "Download complete",
        "48.0 GB downloaded.",
        "All downloaded files passed the check.",
        "Choose install folder",
    ] {
        assert!(has(&h, s), "done: {s}");
    }
    assert!(!has(&h, "You can now choose where to install the game."));
    assert_eq!(dl_status(&h).as_deref(), Some("Ready to install"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · Ready to install")
    );
    click(&mut h, "Download details");
    assert!(has(&h, "Received on the last attempt"));
    h.get_by_label("Choose install folder").click_accesskit();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Install);
    assert_eq!(dl_status(&h), None, "handed to Install");
    assert_eq!(home_row(&mut h), None);
    assert!(!has(&h, "Current tasks"));

    // A failure stays on Home, and points at the button that is there.
    let gone = anyhow!("GET {url}: status 404");
    h.state_mut().go(Screen::Download);
    h.state_mut().download.flow.stage = Stage::Failed {
        error: explain(&gone, Activity::Download),
        prepared: Some(p18.clone()),
    };
    h.run_steps(2);
    assert!(has(
        &h,
        "Ask your friend for a new link. Choose Use another link and keep the same download folder."
    ));
    assert!(has(&h, "Use another link"));
    assert!(!has_text(&h, "Paste it here"));
    assert_eq!(dl_status(&h).as_deref(), Some("Needs attention"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · Needs attention")
    );
    // On the link form, where there is a field, the paste instruction stays.
    h.state_mut().download.flow.stage = Stage::Failed {
        error: explain(&gone, Activity::CheckLink),
        prepared: None,
    };
    h.run_steps(2);
    assert!(has_text(&h, "Paste it here"));
}

#[test]
fn the_last_progress_belongs_to_its_copy_and_folder() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("Downloads").join("game-48");
    let url = "http://127.0.0.1:9/abc/manifest.json";
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    let p18 = copy_48(url, &dir, 18 << 30);

    // No report yet (the attempt never reported): no amount, never a zero.
    waiting_48(&mut h, Some(&p18), 29.0);
    assert!(has(&h, "Connection interrupted"));
    assert!(!has_text(&h, "Last progress"));

    // A replacement link for the same copy and folder keeps it.
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    let new_link = copy_48("http://127.0.0.1:9/new/manifest.json", &dir, 18 << 30);
    waiting_48(&mut h, Some(&new_link), 29.0);
    assert!(has(&h, "Last progress · 18.0 of 48.0 GB"));

    // Another folder drops it.
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    let moved = copy_48(url, &t.path().join("elsewhere"), 0);
    waiting_48(&mut h, Some(&moved), 29.0);
    assert!(!has_text(&h, "Last progress"));

    // A new attempt that recounts from the folder reports less at first: shown as is,
    // not held at the earlier, larger amount.
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    running_48(&mut h, &p18, report_48("fetch", 6 << 30));
    waiting_48(&mut h, Some(&p18), 29.0);
    assert!(has(&h, "Last progress · 6.00 of 48.0 GB"));

    // Waiting to check the link (no copy yet): the link is checked again, and the way
    // out cancels the check.
    waiting_48(&mut h, None, 29.0);
    assert!(has(&h, "The link will be checked again automatically."));
    assert!(has(&h, "Cancel check"));
    assert!(!has(&h, "Pause download"));
    assert!(!has_text(&h, "Last progress"));
}

#[test]
fn a_reopened_download_reads_as_paused_or_carries_on() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("Downloads").join("game-48");
    // Nothing listens on this port: the link check fails as a network error.
    let url = "http://127.0.0.1:9/abc/manifest.json";
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);

    // Reopened paused: the saved link is checked, and the screen says why.
    h.state_mut().download.flow.resume(&PendingDownload {
        url: url.into(),
        dir: dir.clone(),
        paused: true,
    });
    h.state_mut().download.flow.stage = Stage::Checking(quiet_job());
    h.run_steps(2);
    assert!(has(&h, "Checking the link for your saved download."));
    assert!(!has(&h, "Paste the link your friend sent you."));
    assert!(has(&h, "Checking your saved download…"));
    assert!(has(&h, "It stays paused until you resume it."));
    assert_eq!(dl_status(&h).as_deref(), Some("Checking link…"));
    assert_eq!(
        h.state().busy(),
        vec!["The link check will stop. Your download will stay paused."]
    );
    // Checked: paused, with the measured figures and the folder and space controls.
    h.state_mut().download.flow.stage = Stage::Ready(copy_48(url, &dir, 18 << 30));
    h.run_steps(2);
    for s in [
        "Download paused",
        "18.0 of 48.0 GB downloaded",
        "30.0 GB left",
        "Resume download",
        "Change save download to",
    ] {
        assert!(has(&h, s), "reopened paused: {s}");
    }
    assert!(!has(&h, "Ready to download"));
    assert!(!has(&h, "Start download"));
    assert!(!has(&h, "Continue download"));
    assert_eq!(dl_status(&h).as_deref(), Some("Paused"));
    assert_eq!(home_row(&mut h).as_deref(), Some("Download · Paused"));
    assert!(h.state().busy().is_empty());

    // Reopened to carry on, offline: it waits to check the link, with no amount.
    h.state_mut().download.flow.stage = Stage::Idle;
    h.state_mut().download.flow.resume(&PendingDownload {
        url: url.into(),
        dir: dir.clone(),
        paused: false,
    });
    frames_until(&mut h, 30, "the failed link check", |a| {
        matches!(a.download.flow.stage, Stage::Waiting { prepared: None, .. })
    });
    h.run_steps(2);
    assert!(has(&h, "Connection interrupted"));
    assert!(has(&h, "The link will be checked again automatically."));
    assert!(has(&h, "Cancel check"));
    assert!(!has_text(&h, "Last progress"));
    assert!(dl_status(&h).is_some_and(|s| s.starts_with("Retrying in ")));
    assert_eq!(
        h.state().busy(),
        vec!["Your download will pause and continue when you reopen tenfold."]
    );
    // Carrying on but blocked (no room on the drive): it needs attention.
    let mut blocked = copy_48(url, &dir, 18 << 30);
    blocked.free = Some(1 << 30);
    h.state_mut().download.flow.stage = Stage::Ready(blocked);
    h.run_steps(2);
    assert!(has(&h, "Not enough space to download"));
    assert_eq!(dl_status(&h).as_deref(), Some("Needs attention"));
    assert_eq!(
        home_row(&mut h).as_deref(),
        Some("Download · Needs attention")
    );

    // A first link check, closed: it will not continue by itself.
    h.state_mut().download.flow.stage = Stage::Idle;
    h.state_mut().download.flow.link = url.into();
    h.state_mut().download.flow.check().unwrap();
    h.run_steps(1);
    if matches!(h.state().download.flow.stage, Stage::Checking(_)) {
        assert_eq!(
            h.state().busy(),
            vec!["The link check will stop. Check the link again next time."]
        );
    }
}

// ------------------------------------------------------ Steam's claim: exact path only

#[test]
fn steams_claim_needs_the_exact_folder() {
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
    let exact = steam.game_dir.clone();
    // Only the case changed: no claim (a conservative miss), and the spelling is kept.
    let case = exact.with_file_name("example game");
    h.state_mut().install.set_dest(&case);
    h.run_steps(3);
    assert!(!has(&h, "Steam found a matching game"), "case-only edit");
    assert_eq!(h.state().install.dest, case.display().to_string());
    // Back to the exact folder: the claim returns.
    h.state_mut().install.set_dest(&exact);
    h.run_steps(3);
    assert!(has(&h, "Steam found a matching game"), "exact return");
    // A different folder beside it: no claim.
    let sibling = exact.with_file_name("Other");
    h.state_mut().install.set_dest(&sibling);
    h.run_steps(3);
    assert!(!has(&h, "Steam found a matching game"), "sibling");
}

// --------------------------------------------------- The open compression comparison

#[test]
fn the_open_comparison_wraps_inside_the_card() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    make_game(&src);
    // An Unreal package, so the texture option and its explanation show too.
    std::fs::write(
        src.join("ExampleGame/Content/Map.umap"),
        b"not really a map",
    )
    .unwrap();
    // The window widths, and the right edge of the card's inside at each: 560 (12
    // padding, 16 in the card) and just wider than the sidebar's breakpoint (beside the
    // 192-point sidebar: 20 padding, 24 in the card).
    for (w, inner_right) in [(560.0, 560.0 - 12.0 - 16.0), (820.0, 820.0 - 20.0 - 24.0)] {
        for th in [egui::Theme::Light, egui::Theme::Dark] {
            let mut h = harness_with(App::new(env(t.path(), None, None)), [w, 400.0], th);
            h.state_mut().go(Screen::Pack);
            h.state_mut().pack.src = src.display().to_string();
            h.state_mut().pack.store = t.path().join("copy").display().to_string();
            frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
            h.run_steps(2);
            click(&mut h, "Compression · Balanced (recommended)");
            assert!(h.state().pack.unreal, "{w}: the Unreal option is on");
            let line = h.get_by_label("Fast").rect().height();
            let texts = [
                Preset::Fast.cost(),
                Preset::Balanced.cost(),
                Preset::Smallest.cost(),
                "This game uses Unreal Engine. The optimisation makes the copy smaller.",
            ];
            for text in texts {
                // Scrolled to, as a person would: inside the window and inside the card.
                h.get_by_label(text).scroll_to_me();
                h.run_steps(4);
                let r = h.get_by_label(text).rect();
                assert!(
                    r.right() <= inner_right + 0.5,
                    "{w} {th:?}: {text:?} runs to {} (card inside ends at {inner_right})",
                    r.right()
                );
                assert!(
                    r.top() >= 0.0 && r.bottom() <= 400.0,
                    "{w}: {text:?} in view"
                );
            }
            // The sentences that ran past the card now wrap onto a second line.
            if w < 600.0 {
                for text in [Preset::Balanced.cost(), Preset::Smallest.cost()] {
                    assert!(
                        h.get_by_label(text).rect().height() > line,
                        "{text:?} wraps"
                    );
                }
            }
            assert!(Preset::Balanced.cost().ends_with("as quickly."));
            assert!(Preset::Smallest.cost().ends_with("to install."));
            // In line with the choices' words, 26 points in.
            let fast = h.get_by_label("Fast").rect();
            let cost = h.get_by_label(Preset::Fast.cost()).rect();
            assert!(cost.left() > fast.left(), "{w}: indented");
            tab_into_view(&mut h, "Prepare game", 400.0);
        }
    }
}

// ------------------------------------------------------------------ Home and the menu

/// Download waiting 300 s to retry beside Share updating its file list, then a download
/// being checked beside an installation.
fn two_jobs(h: &mut Harness<'static, App>, second: bool) {
    let t = std::env::temp_dir();
    let p = copy_48(
        "http://127.0.0.1:9/abc/manifest.json",
        &t.join("tf-none"),
        18 << 30,
    );
    if second {
        running_48(h, &p, report_48("check", 12 << 30));
        h.state_mut().share.update = Op::Idle;
        h.state_mut().install.run = Op::Running(fake_job("restore", 1 << 30, 10));
    } else {
        waiting_48(h, Some(&p), 299.5);
        h.state_mut().share.update = Op::Running(quiet_job());
    }
    h.run_steps(3);
}

#[test]
fn the_menu_holds_two_jobs_beside_its_button() {
    for (w, h_) in [(560.0, 400.0), (700.0, 400.0)] {
        for second in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let mut h = harness_with(
                App::new(env(t.path(), None, None)),
                [w, h_],
                egui::Theme::Light,
            );
            two_jobs(&mut h, second);
            let trigger = h.get_by_label("Menu · Home").rect();
            h.get_by_label("Menu · Home").click();
            h.run_steps(3);
            let (download, other, other_status) = if second {
                ("Download", "Install", "Installing")
            } else {
                ("Download", "Share", "Updating file list…")
            };
            let row = h.get_by_role_and_label(egui::Role::Link, download).rect();
            // 280 wide, right edge under the button's, inside the window.
            assert!((row.width() - 280.0).abs() < 1.0, "{w}: row {row:?}");
            assert!(
                row.right() <= trigger.right() + 0.5,
                "{w}: right of the button"
            );
            assert!(
                row.right() >= trigger.right() - 16.0,
                "{w}: anchored to the button"
            );
            assert!(row.left() >= 0.0 && row.right() <= w, "{w}: in the window");
            // The full status is the row's description, and shown under its name.
            let want = if second {
                "Checking · 25%"
            } else {
                "Retrying in 300 s"
            };
            let node = h.get_by_role_and_label(egui::Role::Link, download);
            assert_eq!(node.accesskit_node().description().as_deref(), Some(want));
            assert!(has_text(&h, want), "{w}: {want}");
            let o = h.get_by_role_and_label(egui::Role::Link, other);
            assert!(
                o.accesskit_node()
                    .description()
                    .is_some_and(|d| d.starts_with(other_status)),
                "{w}: {other}"
            );
            // Escape closes it.
            h.key_press(egui::Key::Escape);
            h.run_steps(3);
            assert!(
                h.query_by_role_and_label(egui::Role::Link, "Check files")
                    .is_none(),
                "{w}: Escape closes the menu"
            );
            h.state_mut().share.update = Op::Idle;
            h.state_mut().install.run = Op::Idle;
        }
    }
}

#[test]
fn a_long_status_wraps_onto_a_second_line_in_the_menu() {
    let long = "Checking downloaded files · 25% · about 4 h 16 min left before installing";
    let mut harness = Harness::builder()
        .with_size(egui::vec2(320.0, 200.0))
        .build_ui(move |ui| {
            ui.set_width(280.0);
            tenfold_app::ui::widgets::menu_item(ui, "Download", false, Some(long));
            tenfold_app::ui::widgets::menu_item(ui, "Install", false, Some("Installing · 10%"));
        });
    harness.run();
    let two = harness.get_by_label("Download").rect();
    let one = harness.get_by_label("Install").rect();
    assert!(two.height() > one.height() + 10.0, "{two:?} vs {one:?}");
    assert!(two.width() <= 280.5);
    assert!(two.bottom() <= one.top() + 0.5, "no overlap");
}

#[test]
fn the_narrow_menu_and_the_short_sidebar_work_from_the_keyboard() {
    // The menu: each route once, Tab down to About and Shift+Tab back.
    for w in [560.0, 700.0] {
        let t = tempfile::tempdir().unwrap();
        let mut h = harness_with(
            App::new(env(t.path(), None, None)),
            [w, 400.0],
            egui::Theme::Light,
        );
        two_jobs(&mut h, false);
        for s in [
            Screen::Library,
            Screen::Download,
            Screen::Install,
            Screen::Pack,
            Screen::Share,
            Screen::Verify,
            Screen::Settings,
            Screen::Home,
        ] {
            h.query_by_label_contains("Menu · ")
                .expect("the menu button")
                .click();
            h.run_steps(3);
            // Eight entries and About: at 400 high the menu scrolls to the lower ones.
            h.get_by_role_and_label(egui::Role::Link, s.label())
                .scroll_to_me();
            h.run_steps(3);
            h.get_by_role_and_label(egui::Role::Link, s.label()).click();
            h.run_steps(3);
            assert_eq!(h.state().screen, s, "{w}: {}", s.label());
            assert!(h
                .query_by_role_and_label(egui::Role::Link, "Install")
                .is_none());
        }
        h.get_by_label("Menu · Home").click();
        h.run_steps(3);
        let mut reached = false;
        for _ in 0..20 {
            h.key_press(egui::Key::Tab);
            h.run_steps(2);
            if h.get_by_role_and_label(egui::Role::Button, "About tenfold")
                .is_focused()
            {
                reached = true;
                break;
            }
        }
        assert!(reached, "{w}: Tab reaches About in the menu");
        let about = h
            .get_by_role_and_label(egui::Role::Button, "About tenfold")
            .rect();
        assert!(about.bottom() <= 400.0, "{w}: About in view {about:?}");
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Tab);
        h.run_steps(2);
        assert!(
            h.get_by_role_and_label(egui::Role::Link, "Settings")
                .is_focused(),
            "{w}: Shift+Tab goes back to the last entry, Settings"
        );
        h.key_press(egui::Key::Escape);
        h.run_steps(3);
        assert!(h
            .query_by_role_and_label(egui::Role::Link, "Settings")
            .is_none());
    }

    // The sidebar at 820 by 400: it scrolls, About included, and every route works.
    let t = tempfile::tempdir().unwrap();
    let mut h = harness_with(
        App::new(env(t.path(), None, None)),
        [820.0, 400.0],
        egui::Theme::Light,
    );
    two_jobs(&mut h, false);
    for s in [
        Screen::Library,
        Screen::Download,
        Screen::Install,
        Screen::Pack,
        Screen::Share,
        Screen::Verify,
        Screen::Settings,
        Screen::Home,
    ] {
        let link = h.get_by_role_and_label(egui::Role::Link, s.label());
        link.scroll_to_me();
        h.run_steps(3);
        h.get_by_role_and_label(egui::Role::Link, s.label()).click();
        h.run_steps(2);
        assert_eq!(h.state().screen, s);
    }
    let mut reached = false;
    for _ in 0..30 {
        h.key_press(egui::Key::Tab);
        h.run_steps(2);
        if h.get_by_label("About tenfold").is_focused() {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches About in the sidebar");
    h.run_steps(3);
    let about = h.get_by_label("About tenfold").rect();
    assert!(
        about.top() >= 0.0 && about.bottom() <= 400.0,
        "About in view {about:?}"
    );
    // The sidebar's statuses: the full one for assistive technology.
    // (The countdown is live: compare with the status of the same frame, not a fixed
    // number of seconds that a slow run would have ticked past.)
    let node = h.get_by_role_and_label(egui::Role::Link, "Download");
    let status = h.state().status(Screen::Download);
    assert!(status
        .as_deref()
        .is_some_and(|s| s.starts_with("Retrying in ") && s.ends_with(" s")));
    assert_eq!(node.accesskit_node().description(), status);
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(has(&h, "Licences"), "Enter opens About");
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(!has(&h, "Licences"), "Escape closes About");
}

#[test]
fn the_sidebar_shortens_a_status_that_does_not_fit() {
    use tenfold_app::ui::widgets::compact_status;
    let fits = |room: usize| move |s: &str| s.chars().count() <= room;
    let s = "37% · 4 h 16 min left";
    assert_eq!(compact_status(s, fits(30)), s);
    assert_eq!(compact_status(s, fits(18)), "37% · 4 h 16 min");
    assert_eq!(compact_status(s, fits(8)), "37%");
    assert_eq!(compact_status(s, fits(1)), "37%");
    assert_eq!(
        compact_status("Retrying in 300 s", fits(30)),
        "Retrying in 300 s"
    );
    assert_eq!(compact_status("Checking · 25%", fits(9)), "Checking");
}

/// Tab from the top of the window to the button `label`; it must end inside the window.
fn tab_to_in_view(h: &mut Harness<'static, App>, label: &str, height: f32) {
    for _ in 0..40 {
        h.key_press(egui::Key::Tab);
        h.run_steps(2);
        if h.get_by_label(label).is_focused() {
            h.run_steps(3);
            let r = h.get_by_label(label).rect();
            assert!(
                r.top() >= 0.0 && r.bottom() <= height,
                "{label} in view {r:?}"
            );
            return;
        }
    }
    panic!("Tab never reached {label}");
}

#[test]
fn the_save_warning_leaves_the_download_actions_in_reach() {
    let t = tempfile::tempdir().unwrap();
    // The settings folder's name is taken by a file: every save fails.
    let blocker = t.path().join("blocked");
    std::fs::write(&blocker, b"not a folder").unwrap();
    let mut e = env(t.path(), None, None);
    e.settings_path = Some(blocker.join("app.json"));
    let mut h = harness_with(App::new(e), [560.0, 400.0], egui::Theme::Light);
    h.run_steps(2);
    h.state_mut().pack.preset = Preset::Fast;
    h.run_steps(2);
    assert!(has(&h, "Retry saving"), "the save warning is up");
    assert!(!h.state().remembers());

    // Downloading at 560 by 400 under the warning: Pause is reached by Tab and in view,
    // and nothing promises to carry on after closing.
    let dir = t.path().join("Downloads").join("game-48");
    let p18 = copy_48("http://127.0.0.1:9/abc/manifest.json", &dir, 18 << 30);
    h.state_mut().go(Screen::Download);
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    assert!(has(&h, "Retry saving"));
    tab_to_in_view(&mut h, "Pause download", 400.0);
    assert!(has(
        &h,
        "Keep tenfold open until the download finishes. It can't remember your place."
    ));
    assert!(!has(
        &h,
        "You can close tenfold and continue when you reopen it."
    ));
    assert!(h.state().busy().contains(
        &"Your download will stop. tenfold can't remember it, so paste the link again next time."
    ));

    // Paused: Resume is reached the same way.
    paused_48(&mut h, &p18);
    h.state_mut().go(Screen::Home);
    h.run_steps(2);
    h.state_mut().go(Screen::Download);
    h.run_steps(2);
    tab_to_in_view(&mut h, "Resume download", 400.0);
}

#[test]
fn the_speed_limit_sits_in_each_transfer_state_and_not_in_the_check() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("Downloads").join("game-48");
    let p18 = copy_48("http://127.0.0.1:9/abc/manifest.json", &dir, 18 << 30);
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    // Downloading: below Pause, above the closing sentence.
    running_48(&mut h, &p18, report_48("fetch", 18 << 30));
    let limit = h.get_by_label("Download speed limit").rect();
    assert!(limit.top() > h.get_by_label("Pause download").rect().bottom());
    assert!(
        limit.bottom()
            < h.get_by_label("You can close tenfold and continue when you reopen it.")
                .rect()
                .top()
    );
    // Nothing arrives: the limit stays, under the note.
    h.state_mut()
        .download
        .quiet_since(Instant::now() - Duration::from_secs(42));
    h.run_steps(2);
    assert!(has(&h, "Download speed limit"));
    // Retrying: inside the panel, under Try now and Pause download.
    waiting_48(&mut h, Some(&p18), 29.0);
    let limit = h.get_by_label("Download speed limit").rect();
    assert!(limit.top() > h.get_by_label("Try now").rect().bottom());
    // Paused: under Resume download.
    paused_48(&mut h, &p18);
    let limit = h.get_by_label("Download speed limit").rect();
    assert!(limit.top() > h.get_by_label("Resume download").rect().bottom());
    // Checking the downloaded files: nothing is transferred, so no limit.
    running_48(&mut h, &p18, report_48("check", 12 << 30));
    assert!(has(&h, "Pause check"));
    assert!(!has(&h, "Download speed limit"));
}

#[test]
fn the_taskbar_waits_at_the_last_progress_the_panel_shows() {
    use tenfold_app::taskbar::TaskbarState;
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("Downloads").join("game-48");
    // 6.00 GB were on disk when this attempt started; it reached 18.0 GB.
    let p6 = copy_48("http://127.0.0.1:9/abc/manifest.json", &dir, 6 << 30);
    let mut h = harness(App::new(env(t.path(), None, None)));
    h.state_mut().go(Screen::Download);
    running_48(&mut h, &p6, report_48("fetch", 18 << 30));
    assert_eq!(
        h.state().taskbar_state(),
        TaskbarState::Normal(18 << 30, COPY_BYTES)
    );
    waiting_48(&mut h, Some(&p6), 29.0);
    assert!(has(&h, "Last progress · 18.0 of 48.0 GB"));
    assert_eq!(
        h.state().taskbar_state(),
        TaskbarState::Paused(18 << 30, COPY_BYTES)
    );
    // Without a last amount for this copy (another folder), the copy's own figures.
    let moved = copy_48(
        "http://127.0.0.1:9/abc/manifest.json",
        &t.path().join("Elsewhere"),
        6 << 30,
    );
    waiting_48(&mut h, Some(&moved), 29.0);
    assert_eq!(
        h.state().taskbar_state(),
        TaskbarState::Paused(6 << 30, COPY_BYTES)
    );
}
