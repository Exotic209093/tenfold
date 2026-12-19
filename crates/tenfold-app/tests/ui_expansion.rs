//! The window's newer parts, driven headlessly with egui_kittest: what the app
//! remembers between runs (the first screen and Home's line for each opening result,
//! restarts after a stopped, a finished and a replaced install) and the settings file's
//! status panel (corrupt, partly invalid, unreadable, a failed save and its retry).
//!
//! `expansion_screenshots` (ignored by default) renders these screens in their states:
//! `TENFOLD_SHOTS=<dir> cargo test --release -p tenfold-app --test ui_expansion
//! expansion_screenshots -- --ignored`.
#![cfg(windows)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{assert_installed, make_game, make_steam, wait};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use tenfold_app::library::Opening;
use tenfold_app::ops::{self, PackPlan};
use tenfold_app::presets::Preset;
use tenfold_app::settings::{PendingDownload, SaveWarning, Settings};
use tenfold_app::ui::{App, Env, Screen};
use tenfold_store::NoProgress;

use eframe::egui;

const SIZE: [f32; 2] = [1000.0, 820.0];

fn env_at(base: &Path, settings: PathBuf) -> Env {
    Env {
        settings_path: Some(settings),
        steam_root: None,
        cloudflared: None,
        download_base: base.join("Downloads"),
        dialogs: false,
    }
}

fn settings_path(base: &Path) -> PathBuf {
    base.join("settings").join("app.json")
}

fn env(base: &Path) -> Env {
    env_at(base, settings_path(base))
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

/// Click a navigation entry.
fn nav(h: &Harness<'static, App>, label: &str) {
    h.get_by_role_and_label(egui::Role::Link, label).click();
}

/// A packed synthetic game (not shared).
fn packed(base: &Path, name: &str) -> (PathBuf, PathBuf) {
    let src = base.join(format!("{name}-src"));
    let store = base.join(name);
    make_game(&src);
    pack_into(&src, &store);
    (src, store)
}

fn pack_into(src: &Path, store: &Path) {
    ops::pack(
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
}

/// Open the app on `settings`, written first.
fn open_with(base: &Path, settings: &Settings) -> Harness<'static, App> {
    settings.save(&settings_path(base)).unwrap();
    let mut h = harness(App::new(env(base)));
    h.run_steps(2);
    h
}

/// Wait for the Install screen's checks to settle.
fn settle_install(h: &mut Harness<'static, App>) {
    frames_until(h, 60, "the install checks", |a| !a.install.working());
    h.run_steps(2);
}

// ---------------------------------------------------------------------------- Opening

#[test]
fn a_fresh_start_opens_home_without_a_history_line() {
    let t = tempfile::tempdir().unwrap();
    let h = open_with(t.path(), &Settings::default());
    assert_eq!(h.state().screen, Screen::Home);
    assert_eq!(*h.state().opening(), Opening::Home);
    for line in [
        "Installed",
        "Ready to install",
        "Installation unfinished",
        "Download paused",
    ] {
        assert!(!has_text(&h, line), "{line}");
    }
}

#[test]
fn a_paused_download_opens_download_and_home_says_paused() {
    let t = tempfile::tempdir().unwrap();
    let (_, store) = packed(t.path(), "store");
    let sharing = ops::Sharing::start(&store, None).unwrap();
    let settings = Settings {
        download: Some(PendingDownload {
            url: format!("{}manifest.json", sharing.local_url),
            dir: t.path().join("dl"),
            paused: true,
        }),
        ..Settings::default()
    };
    let mut h = open_with(t.path(), &settings);
    assert_eq!(h.state().screen, Screen::Download);
    frames_until(&mut h, 60, "the link check", |a| {
        matches!(
            a.download.flow.stage,
            tenfold_app::download::Stage::Ready(_)
        )
    });
    nav(&h, "Home");
    h.run_steps(2);
    assert!(has(&h, "Download paused"));
    h.get_by_label("View download").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);
    // The link is a secret: Home never shows it.
    nav(&h, "Home");
    h.run_steps(2);
    assert!(!has_text(&h, "manifest.json"));
    assert!(!has_text(&h, &sharing.local_url));
}

#[test]
fn a_downloaded_copy_opens_install_and_home_offers_it() {
    let t = tempfile::tempdir().unwrap();
    let (_, store) = packed(t.path(), "game-1234abcd");
    let settings = Settings {
        downloaded_store: Some(store.clone()),
        ..Settings::default()
    };
    let mut h = open_with(t.path(), &settings);
    assert_eq!(h.state().screen, Screen::Install);
    settle_install(&mut h);
    assert!(has(&h, "Install now"));
    assert!(!has(&h, "Installation unfinished"));
    nav(&h, "Home");
    h.run_steps(2);
    assert!(has(&h, "Ready to install · game-1234abcd"));
    h.get_by_label("Choose install folder").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Install);
}

/// The full friend's install with the record hooks: started as the job starts,
/// finished only after success; reopening then opens Home, not Install again.
#[test]
fn reopening_after_a_finished_install_opens_home() {
    let t = tempfile::tempdir().unwrap();
    let (src, store) = packed(t.path(), "store");
    let steam = make_steam(t.path());
    let settings = Settings {
        downloaded_store: Some(store.clone()),
        ..Settings::default()
    };
    settings.save(&settings_path(t.path())).unwrap();
    let mut e = env(t.path());
    e.steam_root = Some(steam.root.clone());
    let mut h = harness(App::new(e.clone()));
    frames_until(&mut h, 60, "the Steam match", |a| {
        !a.install.working() && a.install.dest.contains("Example Game")
    });
    h.run_steps(2);
    h.get_by_label("Install now").click();
    h.run_steps(2);
    // Recorded and saved as it started: the copy and the folder, not finished.
    let saved = Settings::load(&settings_path(t.path()));
    let rec = saved.installs.last().cloned().unwrap();
    assert_eq!(rec.store, store);
    assert_eq!(rec.dest, steam.game_dir);
    assert!(rec.finished.is_none() || !h.state().install.running());
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    h.run_steps(2);
    assert!(has(&h, "Game installed"));
    assert_installed(&src, &steam.game_dir);
    let saved = Settings::load(&settings_path(t.path()));
    assert!(saved.installs.last().unwrap().finished.is_some());

    // Restart: Home with the installed game, not Install.
    drop(h);
    let mut h = harness(App::new(e));
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Home);
    assert!(matches!(h.state().opening(), Opening::Installed(_)));
    assert!(has(&h, "Installed · Example Game"));
    assert!(has_text(&h, &steam.game_dir.display().to_string()));
}

/// An install stopped part way (the app closed or the user stopped it) opens for
/// review on the same copy and folder, and writes nothing until Continue installing.
#[test]
fn reopening_after_a_stopped_install_opens_the_review() {
    let t = tempfile::tempdir().unwrap();
    let (src, store) = packed(t.path(), "store");
    let dest = t.path().join("Games").join("Example");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("ExampleGame.exe"), b"partly installed").unwrap();
    let mut settings = Settings {
        downloaded_store: Some(store.clone()),
        ..Settings::default()
    };
    settings.record_install_started(&store, &dest);
    let mut h = open_with(t.path(), &settings);
    assert_eq!(h.state().screen, Screen::Install);
    assert!(matches!(
        h.state().opening(),
        Opening::ContinueInstall { .. }
    ));
    settle_install(&mut h);
    assert!(has(&h, "Installation unfinished"));
    assert!(has(
        &h,
        "Files already installed are still there. Continue to finish the installation."
    ));
    assert!(has(&h, "Continue installing"));
    assert_eq!(PathBuf::from(&h.state().install.dest), dest);
    // Nothing was written on opening.
    assert!(!h.state().install.running());
    assert_eq!(
        fs::read(dest.join("ExampleGame.exe")).unwrap(),
        b"partly installed"
    );

    // Home says so too, and its button opens the same review.
    nav(&h, "Home");
    h.run_steps(2);
    assert!(has(&h, "Installation unfinished · Example"));
    h.get_by_label("Continue installing").click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Install);
    settle_install(&mut h);

    // Another folder is a new install.
    h.state_mut()
        .install
        .set_dest(&t.path().join("Games").join("Elsewhere"));
    settle_install(&mut h);
    assert!(has(&h, "Install now"));
    assert!(!has(&h, "Installation unfinished"));
    // Back to the same folder, and continue: it finishes.
    h.state_mut().install.set_dest(&dest);
    settle_install(&mut h);
    assert!(!has(&h, "Install now"));
    h.get_by_label("Continue installing").click_accesskit();
    h.run_steps(2);
    assert!(h.state().install.running() || h.state().install.run.done().is_some());
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    h.run_steps(2);
    if let tenfold_app::job::Op::Failed(e) = &h.state().install.run {
        panic!("install failed: {e:?}");
    }
    assert!(has(&h, "Game installed"));
    assert_installed(&src, &dest);
}

/// A copy replaced at the same folder is another copy: a fresh Install, never a
/// continuation or "installed".
#[test]
fn a_copy_replaced_at_the_same_folder_gets_a_fresh_install() {
    let t = tempfile::tempdir().unwrap();
    let (src, store) = packed(t.path(), "store");
    let dest = t.path().join("Games").join("Example");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("ExampleGame.exe"), b"x").unwrap();
    let mut settings = Settings {
        downloaded_store: Some(store.clone()),
        ..Settings::default()
    };
    settings.record_install_started(&store, &dest);
    // Another version of the game packed into the same folder.
    fs::remove_dir_all(&store).unwrap();
    fs::write(src.join("Manual.txt"), b"a patched manual").unwrap();
    pack_into(&src, &store);
    let mut h = open_with(t.path(), &settings);
    assert_eq!(h.state().screen, Screen::Install);
    assert!(matches!(h.state().opening(), Opening::Install { .. }));
    settle_install(&mut h);
    assert!(!has(&h, "Installation unfinished"));
    assert!(has(&h, "Install now"));
}

// --------------------------------------------------------------- Settings file status

#[test]
fn a_corrupt_settings_file_is_kept_and_said_once() {
    let t = tempfile::tempdir().unwrap();
    let path = settings_path(t.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"{ this is not json").unwrap();
    let mut h = harness(App::new(env(t.path())));
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Home);
    assert!(has(&h, "We couldn't read your settings"));
    let kept = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().starts_with("app.json.bad-"))
        .unwrap()
        .path();
    assert_eq!(fs::read(&kept).unwrap(), b"{ this is not json");
    assert!(has_text(&h, &kept.display().to_string()));
    assert!(has_text(&h, "Your game files are still there."));
    // Only on the first screen: gone once another is shown.
    nav(&h, "Download");
    h.run_steps(2);
    nav(&h, "Home");
    h.run_steps(2);
    assert!(!has(&h, "We couldn't read your settings"));
}

#[test]
fn partly_invalid_settings_name_what_was_reset() {
    let t = tempfile::tempdir().unwrap();
    let path = settings_path(t.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    // CRLF line ends, as a Windows editor may leave them.
    let text = "{\r\n  \"preset\": \"Fast\",\r\n  \"preferences\": { \"connections\": 99 },\r\n  \
                \"installs\": [ { \"store\": 5 } ]\r\n}\r\n";
    fs::write(&path, text).unwrap();
    let mut h = harness(App::new(env(t.path())));
    h.run_steps(2);
    assert!(has(&h, "Some settings were reset"));
    assert!(has(
        &h,
        "We reset these invalid settings: Download connections. Other settings were kept."
    ));
    assert!(has_text(&h, "A remembered install"));
    // What was valid was kept.
    assert_eq!(h.state().settings.preset, Preset::Fast);
    assert_eq!(h.state().settings.prefs.connections, 2);
}

#[test]
fn an_unreadable_settings_file_is_never_written_and_promises_nothing() {
    let t = tempfile::tempdir().unwrap();
    // A folder where the file should be: it can't be read, nor moved aside.
    let path = settings_path(t.path());
    fs::create_dir_all(&path).unwrap();
    let mut h = harness(App::new(env(t.path())));
    h.run_steps(2);
    assert!(has(&h, "We can't read your settings"));
    assert!(has(
        &h,
        "Changes and progress won't be remembered after you close tenfold."
    ));
    assert!(!has(&h, "Retry saving"));
    assert!(!h.state().remembers());
    assert!(matches!(
        h.state().settings_file().warning(),
        Some(SaveWarning::WontSave { .. })
    ));
    // A change is used but not written.
    h.state_mut().pack.preset = Preset::Smallest;
    h.run_steps(2);
    assert!(path.is_dir());
    // It stays visible on every screen.
    nav(&h, "Download");
    h.run_steps(2);
    assert!(has(&h, "We can't read your settings"));
}

#[test]
fn a_failed_save_stays_visible_until_retry_works() {
    let t = tempfile::tempdir().unwrap();
    // The settings folder's name is taken by a file: saving fails.
    let blocker = t.path().join("blocked");
    fs::write(&blocker, b"not a folder").unwrap();
    let path = blocker.join("app.json");
    let mut h = harness(App::new(env_at(t.path(), path.clone())));
    h.run_steps(2);
    assert!(!has(&h, "Changes are in use, but we couldn't save them"));
    h.state_mut().pack.preset = Preset::Fast;
    h.run_steps(2);
    assert!(has(&h, "Changes are in use, but we couldn't save them"));
    assert!(has(&h, "Keep tenfold open to avoid losing your place."));
    assert!(has(&h, "Retry saving"));
    assert!(!h.state().remembers());
    // Visible on every screen.
    nav(&h, "Prepare");
    h.run_steps(2);
    assert!(has(&h, "Retry saving"));
    // Closing asks, and says the changes are not saved.
    assert!(h.state_mut().ask_to_close());
    h.run_steps(2);
    assert!(has_text(&h, "Your latest changes couldn't be saved."));
    h.get_by_label("Keep tenfold open").click();
    h.run_steps(2);
    // Retry while still blocked: still failing.
    h.get_by_label("Retry saving").click();
    h.run_steps(2);
    assert!(has(&h, "Retry saving"));
    // Unblocked: the retry saves and the warning goes.
    fs::remove_file(&blocker).unwrap();
    h.get_by_label("Retry saving").click();
    h.run_steps(2);
    assert!(!has(&h, "Retry saving"));
    assert!(h.state().remembers());
    assert_eq!(Settings::load(&path).preset, Preset::Fast);
    assert!(!h.state_mut().ask_to_close());
}
