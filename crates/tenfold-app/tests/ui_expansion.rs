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
use egui_kittest::kittest::{NodeT, Queryable};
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
    // One line for it: the live row under Current tasks, not a second history line.
    assert!(has(&h, "Download · Paused"));
    assert!(!has(&h, "Download paused"));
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
    // Below the estimate, maybe out of view: invoked as UI Automation would.
    h.get_by_label("Install now").click_accesskit();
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
    // Below the estimate, maybe out of view: invoked as UI Automation would.
    h.get_by_label("Continue installing").click_accesskit();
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

// ---------------------------------------------------------------------------- Settings

/// Click a control through the accessibility tree (also below the fold), once a
/// disclosure that just opened has finished opening.
fn click(h: &mut Harness<'static, App>, label: &str) {
    h.run_steps(12);
    h.get_by_label(label).click_accesskit();
    h.run_steps(2);
}

/// Replace a text field's contents, as typing would.
fn fill(h: &mut Harness<'static, App>, label: &str, text: &str) {
    h.run_steps(12);
    h.get_by_label(label).focus();
    h.run_steps(1);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run_steps(1);
    h.get_by_label(label).type_text(text);
    h.run_steps(1);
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

fn expanded(h: &Harness<'static, App>, label: &str) -> Option<bool> {
    h.get_by_label(label).accesskit_node().data().is_expanded()
}

fn field_value(h: &Harness<'static, App>, label: &str) -> String {
    h.get_by_label(label).value().unwrap_or_default()
}

fn open_settings(base: &Path) -> Harness<'static, App> {
    let mut h = open_with(base, &Settings::default());
    nav(&h, "Settings");
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Settings);
    h
}

#[test]
fn settings_start_from_todays_behaviour() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    assert!(has(&h, "These choices apply on this PC."));
    for label in [
        "Appearance",
        "Follow Windows",
        "Light",
        "Dark",
        "Default download folder",
        "Browse for download folder",
        "Apply download folder",
        "Use standard folder",
        "Download speed limit",
        "Limit download speed",
        "Keep this PC awake while downloading",
        "Upload speed limit",
        "Limit upload speed",
        "Keep this PC awake while sharing",
        "Flash the taskbar when a long job finishes",
        "Advanced settings",
    ] {
        assert!(has(&h, label), "{label}");
    }
    let d = tenfold_app::settings::Preferences::default();
    assert_eq!(h.state().settings.prefs, d);
    assert!(has_text(
        &h,
        &format!(
            "New downloads go in {}",
            t.path().join("Downloads").display()
        )
    ));
    // Both limits off: no limit.
    assert_eq!(h.query_all_by_label("No limit").count(), 2);
    // Advanced: 2 connections and the helper found automatically (none here).
    click(&mut h, "Advanced settings");
    assert_eq!(field_value(&h, "Download connections"), "2");
    assert!(has(&h, "Choose cloudflared.exe"));
    assert!(has_text(&h, "couldn't find cloudflared.exe"));
    // Opening Settings changed nothing on disk.
    let saved = Settings::load(&settings_path(t.path()));
    assert_eq!(saved.prefs, d);
}

#[test]
fn appearance_applies_at_once() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    click(&mut h, "Light");
    h.run_steps(2);
    assert_eq!(h.ctx.theme(), egui::Theme::Light);
    assert_eq!(
        h.state().settings.prefs.appearance,
        tenfold_app::settings::Appearance::Light
    );
    click(&mut h, "Dark");
    h.run_steps(2);
    assert_eq!(h.ctx.theme(), egui::Theme::Dark);
    click(&mut h, "Follow Windows");
    h.run_steps(2);
    assert_eq!(
        h.ctx.options(|o| o.theme_preference),
        egui::ThemePreference::System
    );
    let saved = Settings::load(&settings_path(t.path()));
    assert_eq!(
        saved.prefs.appearance,
        tenfold_app::settings::Appearance::System
    );
    // A saved choice applies on the next start.
    let mut s = saved;
    s.prefs.appearance = tenfold_app::settings::Appearance::Light;
    let h = open_with(t.path(), &s);
    assert_eq!(h.ctx.theme(), egui::Theme::Light);
}

#[test]
fn checkboxes_save_at_once_and_reach_the_next_job() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    click(&mut h, "Keep this PC awake while downloading");
    click(&mut h, "Keep this PC awake while sharing");
    click(&mut h, "Flash the taskbar when a long job finishes");
    let p = &h.state().settings.prefs;
    assert!(p.keep_awake_downloading && !p.keep_awake_sharing && p.notify_when_done);
    assert!(h.state().download.flow.options().keep_awake);
    assert!(!h.state().share.options.keep_awake);
    let saved = Settings::load(&settings_path(t.path()));
    assert_eq!(saved.prefs, h.state().settings.prefs);
}

#[test]
fn connections_keep_the_working_value_beside_an_invalid_draft() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    click(&mut h, "Advanced settings");
    fill(&mut h, "Download connections", "4");
    click(&mut h, "Apply connections");
    assert_eq!(h.state().settings.prefs.connections, 4);
    assert_eq!(h.state().download.flow.options().connections, 4);
    // Not valid: the draft stays beside its error, 4 stays in use.
    for bad in ["0", "17", "two"] {
        fill(&mut h, "Download connections", bad);
        click(&mut h, "Apply connections");
        assert!(has(&h, "Enter a whole number from 1 to 16."), "{bad}");
        assert_eq!(field_value(&h, "Download connections"), bad);
        assert_eq!(h.state().settings.prefs.connections, 4);
    }
    // Enter applies; Escape puts the value in use back.
    fill(&mut h, "Download connections", "1");
    h.key_press(egui::Key::Enter);
    h.run_steps(2);
    assert_eq!(h.state().settings.prefs.connections, 1);
    fill(&mut h, "Download connections", "9");
    h.key_press(egui::Key::Escape);
    h.run_steps(2);
    assert_eq!(field_value(&h, "Download connections"), "1");
    assert_eq!(
        Settings::load(&settings_path(t.path())).prefs.connections,
        1
    );
}

#[test]
fn the_download_folder_takes_a_full_folder_path_only() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    fill(&mut h, "Default download folder", "Games");
    click(&mut h, "Apply download folder");
    assert!(has(
        &h,
        r"Choose a folder using its full path, like D:\Games."
    ));
    assert_eq!(field_value(&h, "Default download folder"), "Games");
    assert_eq!(h.state().settings.prefs.download_folder, None);
    // A file is not a folder.
    let file = t.path().join("a-file.txt");
    fs::write(&file, b"x").unwrap();
    fill(
        &mut h,
        "Default download folder",
        &file.display().to_string(),
    );
    click(&mut h, "Apply download folder");
    assert!(has(
        &h,
        r"Choose a folder using its full path, like D:\Games."
    ));
    assert_eq!(h.state().settings.prefs.download_folder, None);
    // A full path is used for the next new link.
    let dir = t.path().join("Elsewhere");
    fill(
        &mut h,
        "Default download folder",
        &dir.display().to_string(),
    );
    click(&mut h, "Apply download folder");
    assert!(!has(
        &h,
        r"Choose a folder using its full path, like D:\Games."
    ));
    assert_eq!(h.state().settings.prefs.download_folder, Some(dir.clone()));
    assert_eq!(h.state().download.flow.base_dir, dir);
    assert!(has_text(
        &h,
        &format!("New downloads go in {}", dir.display())
    ));
    click(&mut h, "Use standard folder");
    assert_eq!(h.state().settings.prefs.download_folder, None);
    assert_eq!(h.state().download.flow.base_dir, t.path().join("Downloads"));
}

#[test]
fn the_sharing_helper_must_be_cloudflared_and_is_never_run() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    click(&mut h, "Advanced settings");
    let other = t.path().join("other.exe");
    fs::write(&other, b"not a helper").unwrap();
    {
        let a = h.state_mut();
        a.settings_screen
            .picked_helper(&mut a.settings.prefs, &other);
    }
    h.run_steps(2);
    assert!(has(&h, "Choose cloudflared.exe or use Find automatically."));
    assert_eq!(h.state().settings.prefs.cloudflared, None);
    let exe = t.path().join("bin").join("cloudflared.exe");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"a stand-in; never run").unwrap();
    {
        let a = h.state_mut();
        a.settings_screen.picked_helper(&mut a.settings.prefs, &exe);
    }
    h.run_steps(2);
    assert_eq!(h.state().settings.prefs.cloudflared, Some(exe.clone()));
    assert_eq!(h.state().env.cloudflared, Some(exe.clone()));
    assert!(has_text(&h, &exe.display().to_string()));
    click(&mut h, "Find automatically");
    assert_eq!(h.state().settings.prefs.cloudflared, None);
    assert_eq!(h.state().env.cloudflared, None);
}

#[test]
fn a_limit_set_in_settings_reaches_every_view() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_settings(t.path());
    click(&mut h, "Limit download speed");
    // Ticking alone changes nothing: an empty draft waits for a value.
    assert_eq!(field_value(&h, "Download limit in KiB/s"), "");
    assert_eq!(h.state().settings.prefs.download_limit_kib, None);
    for bad in ["0", "15", "1048577", "fast"] {
        fill(&mut h, "Download limit in KiB/s", bad);
        click(&mut h, "Apply download limit");
        assert!(has(
            &h,
            "Enter a whole number from 16 to 1,048,576 KiB/s, or turn the limit off."
        ));
        assert_eq!(h.state().settings.prefs.download_limit_kib, None);
    }
    fill(&mut h, "Download limit in KiB/s", "2048");
    assert!(has(&h, "2,048 KiB/s = 2 MiB/s"));
    click(&mut h, "Apply download limit");
    assert_eq!(h.state().settings.prefs.download_limit_kib, Some(2048));
    assert_eq!(
        h.state().download.flow.options().limit.limit(),
        Some(2048 * 1024)
    );
    assert_eq!(h.state().download.limit.summary(), "2,048 KiB/s (2 MiB/s)");
    // Upload, the same editor.
    click(&mut h, "Limit upload speed");
    fill(&mut h, "Upload limit in KiB/s", "512");
    click(&mut h, "Apply upload limit");
    assert_eq!(
        h.state().share.options.upload_limit.limit(),
        Some(512 * 1024)
    );
    // Unticking removes a limit at once.
    click(&mut h, "Limit download speed");
    assert_eq!(h.state().settings.prefs.download_limit_kib, None);
    assert_eq!(h.state().download.flow.options().limit.limit(), None);
    let saved = Settings::load(&settings_path(t.path()));
    assert_eq!(
        (saved.prefs.download_limit_kib, saved.prefs.upload_limit_kib),
        (None, Some(512))
    );
}

/// The Download screen's own editor, while a download runs: the limit changes in
/// place (same job, bytes kept, still downloading), Settings follows, and only the
/// time-left estimate starts over. Removing it says "No limit" again.
#[test]
fn a_limit_applied_while_downloading_keeps_the_progress() {
    let t = tempfile::tempdir().unwrap();
    let (_, store) = packed(t.path(), "store");
    let sharing = ops::Sharing::start(&store, None).unwrap();
    // Slow from the start, so it is still running when the limit changes.
    let mut settings = Settings::default();
    settings.prefs.set_download_limit_kib(Some(64)).unwrap();
    let mut h = open_with(t.path(), &settings);
    nav(&h, "Download");
    h.run_steps(2);
    h.state_mut().download.flow.link = sharing.local_url.clone();
    h.run_steps(1);
    h.get_by_label("Check link").click();
    frames_until(&mut h, 60, "the link check", |a| {
        matches!(
            a.download.flow.stage,
            tenfold_app::download::Stage::Ready(_)
        )
    });
    h.run_steps(1);
    h.get_by_label("Start download").click();
    frames_until(&mut h, 60, "some bytes", |a| {
        a.download.progress().is_some_and(|p| p.bytes_done > 0)
    });
    assert!(has(&h, "Download speed limit"));
    assert!(has(&h, "64 KiB/s"));
    let before = h.state().download.progress().unwrap().bytes_done;
    let started = h.state().download.flow.options().limit.clone();
    // Open the disclosure and apply 2,048 KiB/s.
    click(&mut h, "Download speed limit");
    assert_eq!(expanded(&h, "Download speed limit"), Some(true));
    assert!(has(&h, "Changes apply now and next time."));
    fill(&mut h, "Download limit in KiB/s", "2048");
    click(&mut h, "Apply download limit");
    let a = h.state();
    assert!(matches!(
        a.download.flow.stage,
        tenfold_app::download::Stage::Running { attempt: 0, .. }
    ));
    assert!(a.download.progress().unwrap().bytes_done >= before);
    // The same handle the running job holds now says 2,048 KiB/s: nothing reconnected.
    assert_eq!(started.limit(), Some(2048 * 1024));
    assert_eq!(a.settings.prefs.download_limit_kib, Some(2048));
    assert!(has(&h, "Estimating time left…"));
    // Settings shows it too.
    assert_eq!(
        Settings::load(&settings_path(t.path()))
            .prefs
            .download_limit_kib,
        Some(2048)
    );
    // Removing it: no limit.
    click(&mut h, "Limit download speed");
    assert_eq!(h.state().settings.prefs.download_limit_kib, None);
    assert_eq!(started.limit(), None);
    assert!(has(&h, "No limit"));
    frames_until(&mut h, 120, "the download", |a| {
        a.download.flow.finished().is_some()
    });
}

#[test]
fn settings_and_the_new_disclosures_work_by_accesskit_and_keyboard() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_with(t.path(), &Settings::default());
    // Navigation by AccessKit alone.
    h.get_by_role_and_label(egui::Role::Link, "Settings")
        .click_accesskit();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Settings);
    // Advanced settings: Expand and Collapse.
    assert_eq!(expanded(&h, "Advanced settings"), Some(false));
    accesskit_action(&h, "Advanced settings", egui::accesskit::Action::Expand);
    h.run_steps(12);
    assert_eq!(expanded(&h, "Advanced settings"), Some(true));
    assert!(has(&h, "Download connections"));
    accesskit_action(&h, "Advanced settings", egui::accesskit::Action::Collapse);
    h.run_steps(12);
    assert_eq!(expanded(&h, "Advanced settings"), Some(false));
    // By keyboard: focus and Space.
    h.get_by_label("Advanced settings").focus();
    h.run_steps(1);
    h.key_press(egui::Key::Space);
    h.run_steps(12);
    assert_eq!(expanded(&h, "Advanced settings"), Some(true));
    // Settings is in the narrow window's menu too.
    let mut h = harness_with(App::new(env(t.path())), [560.0, 400.0], egui::Theme::Light);
    h.run_steps(2);
    h.get_by_label_contains("Menu").click();
    h.run_steps(2);
    h.get_by_role_and_label(egui::Role::Link, "Settings")
        .click();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Settings);
}

#[test]
fn settings_show_what_loading_found() {
    let t = tempfile::tempdir().unwrap();
    let path = settings_path(t.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"[1, 2, 3]").unwrap();
    let mut h = harness(App::new(env(t.path())));
    h.run_steps(2);
    nav(&h, "Download");
    h.run_steps(2);
    assert!(!has(&h, "We couldn't read your settings"));
    nav(&h, "Settings");
    h.run_steps(2);
    assert!(has(&h, "We couldn't read your settings"));
}

#[test]
fn the_taskbar_follows_the_jobs() {
    use tenfold_app::taskbar::TaskbarState;
    let t = tempfile::tempdir().unwrap();
    let h = open_with(t.path(), &Settings::default());
    assert_eq!(h.state().taskbar_state(), TaskbarState::None);
    // A short job never flashes, even in the background.
    let mut a = App::new(env(t.path()));
    let now = std::time::Instant::now();
    a.settings.prefs.notify_when_done = true;
    assert!(!a.attention(now, false).flash);
}

#[test]
fn an_upload_limit_applies_to_the_running_share() {
    let t = tempfile::tempdir().unwrap();
    let (_, store) = packed(t.path(), "store");
    let mut h = open_with(t.path(), &Settings::default());
    h.state_mut().go(Screen::Share);
    h.state_mut().share.store = store.display().to_string();
    h.run_steps(2);
    h.get_by_label("Start sharing on this PC only").click();
    frames_until(&mut h, 30, "sharing", |a| a.share.active());
    h.run_steps(2);
    assert!(has(&h, "Upload speed limit"));
    accesskit_action(&h, "Upload speed limit", egui::accesskit::Action::Expand);
    h.run_steps(12);
    assert_eq!(expanded(&h, "Upload speed limit"), Some(true));
    click(&mut h, "Limit upload speed");
    fill(&mut h, "Upload limit in KiB/s", "512");
    click(&mut h, "Apply upload limit");
    assert_eq!(h.state().settings.prefs.upload_limit_kib, Some(512));
    assert_eq!(
        h.state().share.options.upload_limit.limit(),
        Some(512 * 1024)
    );
    assert!(h.state().share.active());
    nav(&h, "Settings");
    h.run_steps(2);
    assert_eq!(field_value(&h, "Upload limit in KiB/s"), "512");
    h.state_mut().share.stop();
}

// ----------------------------------------------------------------------------- Library

/// Open the Library and wait for its list.
fn open_library(h: &mut Harness<'static, App>) {
    nav(h, "Library");
    frames_until(h, 30, "the library list", |a| !a.library.refreshing());
    h.run_steps(2);
}

/// The accessible name of a repeated row's control.
fn row(words: &str, kind: &str, path: &Path) -> String {
    format!("{words} — {kind} — {}", path.display())
}

/// Records for a library with one of each: a downloaded copy, an unfinished download,
/// an installed game and a prepared copy.
struct Shelf {
    downloaded: PathBuf,
    partial: PathBuf,
    installed: PathBuf,
    prepared: PathBuf,
    settings: Settings,
}

fn shelf(base: &Path) -> Shelf {
    let (_, downloaded) = packed(base, "game-1111aaaa");
    let (_, prepared) = packed(base, "Example Copy");
    let partial = base.join("Downloads").join("game-2222bbbb");
    fs::create_dir_all(&partial).unwrap();
    fs::write(partial.join("data.0.part"), b"some bytes").unwrap();
    let installed = base.join("Games").join("Example");
    fs::create_dir_all(&installed).unwrap();
    fs::write(installed.join("ExampleGame.exe"), b"x").unwrap();
    let mut settings = Settings::default();
    settings.record_download_finished(&downloaded);
    settings.record_download_started(&partial, None);
    settings.record_install_started(&downloaded, &installed);
    settings.record_install_finished(
        &downloaded,
        &installed,
        &tenfold_store::RestoreReport {
            files: 6,
            bytes: 5_116_928,
            ..Default::default()
        },
    );
    settings.packed_store = Some(prepared.clone());
    Shelf {
        downloaded,
        partial,
        installed,
        prepared,
        settings,
    }
}

#[test]
fn an_empty_library_says_what_will_appear() {
    let t = tempfile::tempdir().unwrap();
    let mut h = open_with(t.path(), &Settings::default());
    open_library(&mut h);
    assert!(has(&h, "Games and copies tenfold remembers on this PC."));
    assert!(has(
        &h,
        "Games and copies you work on in tenfold will appear here."
    ));
    click(&mut h, "Prepare a game");
    assert_eq!(h.state().screen, Screen::Pack);
    open_library(&mut h);
    h.get_by_role_and_label(egui::Role::Button, "Download a game")
        .click_accesskit();
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Download);
}

#[test]
fn the_library_groups_entries_and_routes_each_main_action() {
    let t = tempfile::tempdir().unwrap();
    let s = shelf(t.path());
    let mut h = open_with(t.path(), &s.settings);
    open_library(&mut h);
    assert!(has(&h, "Downloads · 2"));
    assert!(has(&h, "Installed games · 1"));
    assert!(has(&h, "Prepared copies · 1"));
    // Closed entries show no actions but Show details; one opens at a time.
    assert!(!has_text(&h, "Choose install folder"));
    show_row(&mut h, "Downloaded copy", &s.downloaded);
    assert!(has(&h, "File sizes match"));
    assert!(has(&h, "Check files reads the whole copy."));
    show_row(&mut h, "Prepared copy", &s.prepared);
    assert!(!has(
        &h,
        &row("Choose install folder", "Downloaded copy", &s.downloaded)
    ));
    assert!(has(
        &h,
        &row("Share this copy", "Prepared copy", &s.prepared)
    ));

    // Prepared: Share this copy opens Share's setup with it.
    click(
        &mut h,
        &row("Share this copy", "Prepared copy", &s.prepared),
    );
    assert_eq!(h.state().screen, Screen::Share);
    assert_eq!(PathBuf::from(&h.state().share.store), s.prepared);
    assert!(!h.state().share.active());

    // Downloaded: Choose install folder opens Install with it, nothing written.
    open_library(&mut h);
    show_row(&mut h, "Downloaded copy", &s.downloaded);
    click(
        &mut h,
        &row("Choose install folder", "Downloaded copy", &s.downloaded),
    );
    assert_eq!(h.state().screen, Screen::Install);
    assert_eq!(PathBuf::from(&h.state().install.store), s.downloaded);
    assert!(!h.state().install.running());

    // More options: Check this copy opens Check files with it.
    open_library(&mut h);
    show_row(&mut h, "Downloaded copy", &s.downloaded);
    click(
        &mut h,
        &row("More options", "Downloaded copy", &s.downloaded),
    );
    assert!(has(&h, "Forgetting never deletes files."));
    click(
        &mut h,
        &row("Check this copy", "Downloaded copy", &s.downloaded),
    );
    assert_eq!(h.state().screen, Screen::Verify);
    assert_eq!(PathBuf::from(&h.state().verify.store), s.downloaded);
    assert!(!h.state().verify.running());

    // Installed: Open game folder (Explorer; not opened in tests).
    open_library(&mut h);
    show_row(&mut h, "Installed game", &s.installed);
    click(
        &mut h,
        &row("Open game folder", "Installed game", &s.installed),
    );
    assert_eq!(h.state().opened_folder(), Some(s.installed.as_path()));

    // An unfinished download without a saved link: Resume download keeps its folder
    // and asks for the link again.
    show_row(&mut h, "Unfinished download", &s.partial);
    click(
        &mut h,
        &row("Resume download", "Unfinished download", &s.partial),
    );
    assert_eq!(h.state().screen, Screen::Download);
    assert_eq!(PathBuf::from(&h.state().download.flow.dir), s.partial);
    assert!(h.state().download.flow.link.is_empty());
    // A copy known only as the last one prepared (no record of how it was made): the
    // update review is there but can't be chosen, and says why.
    open_library(&mut h);
    show_row(&mut h, "Prepared copy", &s.prepared);
    click(&mut h, &row("More options", "Prepared copy", &s.prepared));
    assert!(h
        .get_by_label(&row("Review game update", "Prepared copy", &s.prepared))
        .accesskit_node()
        .is_disabled());
    assert!(has_text(
        &h,
        "tenfold doesn't know exactly how this copy was made"
    ));
}

#[test]
fn health_is_said_plainly_and_never_called_verified() {
    let t = tempfile::tempdir().unwrap();
    let s = shelf(t.path());
    // A copy with a file gone, a folder gone, a copy that can't be read.
    let index = fs::read_dir(s.prepared.join("packs"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "pack"))
        .unwrap();
    fs::remove_file(index).unwrap();
    let mut settings = s.settings.clone();
    let gone = t.path().join("Unplugged").join("game-3333cccc");
    settings.record_download_finished(&gone);
    let (_, broken) = packed(t.path(), "broken");
    fs::write(broken.join("manifest.json"), b"{ not a manifest").unwrap();
    settings.record_download_finished(&broken);
    let mut h = open_with(t.path(), &settings);
    open_library(&mut h);
    show_row(&mut h, "Prepared copy", &s.prepared);
    assert!(has(&h, "1 missing · 0 different sizes"));
    assert!(has(
        &h,
        "Some files may be damaged or were removed. Check this copy to find out."
    ));
    show_row(&mut h, "Downloaded copy", &gone);
    assert!(has(&h, "Folder not found"));
    assert!(has_text(&h, "choose Refresh Library"));
    assert!(h
        .get_by_label(&row("Choose install folder", "Downloaded copy", &gone))
        .accesskit_node()
        .is_disabled());
    show_row(&mut h, "Downloaded copy", &broken);
    assert!(has(&h, "Couldn't read this folder"));
    // The unfinished download shows progress, not damage.
    show_row(&mut h, "Unfinished download", &s.partial);
    assert!(!has_text(&h, "missing ·"));
    assert!(has(&h, "Resume the download to finish it.") || has(&h, "Folder found"));
    // The installed game, its copy since replaced: found, not compared.
    fs::write(s.downloaded.join("index.bin"), b"another copy").unwrap();
    click(&mut h, "Refresh Library");
    frames_until(&mut h, 30, "the refresh", |a| !a.library.refreshing());
    h.run_steps(2);
    show_row(&mut h, "Installed game", &s.installed);
    assert!(has(&h, "Folder found"));
    assert!(h.query_by_label_contains("erified").is_none());
}

#[test]
fn forgetting_one_of_two_same_name_copies_keeps_everything_else() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("game");
    make_game(&src);
    let a = t.path().join("D1").join("Example");
    let b = t.path().join("D2").join("Example");
    pack_into(&src, &a);
    pack_into(&src, &b);
    let mut settings = Settings::default();
    for store in [&a, &b] {
        settings.record_download_finished(store);
    }
    let mut h = open_with(t.path(), &settings);
    open_library(&mut h);
    assert!(has(&h, "Downloads · 2"));
    // Two rows named Example, told apart by their accessible names.
    assert!(has(&h, &row("Show details", "Downloaded copy", &a)));
    assert!(has(&h, &row("Show details", "Downloaded copy", &b)));
    show_row(&mut h, "Downloaded copy", &a);
    click(&mut h, &row("More options", "Downloaded copy", &a));
    click(&mut h, &row("Forget entry", "Downloaded copy", &a));
    assert!(has(&h, "Forget this entry?"));
    assert!(has(
        &h,
        "Files stay on this PC. tenfold will no longer remember this entry."
    ));
    // Keep entry is the default, and Escape keeps it too.
    assert!(h.get_by_label("Keep entry").is_focused());
    h.key_press(egui::Key::Escape);
    h.run_steps(2);
    assert!(!has(&h, "Forget this entry?"));
    assert_eq!(h.state().settings.downloads.len(), 2);
    click(&mut h, &row("Forget entry", "Downloaded copy", &a));
    click(&mut h, "Keep entry");
    assert_eq!(h.state().settings.downloads.len(), 2);
    click(&mut h, &row("Forget entry", "Downloaded copy", &a));
    click(&mut h, "Forget from Library");
    frames_until(&mut h, 30, "the refresh", |a| !a.library.refreshing());
    h.run_steps(2);
    let left: Vec<_> = h
        .state()
        .settings
        .downloads
        .iter()
        .map(|d| d.dir.clone())
        .collect();
    assert_eq!(left, vec![b.clone()]);
    assert!(a.join("index.bin").is_file() && b.join("index.bin").is_file());
    assert!(has(&h, "Downloads · 1"));
    assert!(has(&h, &row("Show details", "Downloaded copy", &b)));
    assert!(has(&h, "Entry forgotten"));
    let saved = Settings::load(&settings_path(t.path()));
    assert_eq!(saved.downloads.len(), 1);
}

#[test]
fn a_running_or_resumable_download_cannot_be_forgotten() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("Downloads").join("game-4444dddd");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("x.part"), b"x").unwrap();
    let url = "http://127.0.0.1:9/0f1e2d3c4b5a69788796a5b4c3d2e1f0/manifest.json";
    let settings = Settings {
        download: Some(PendingDownload {
            url: url.into(),
            dir: dir.clone(),
            paused: true,
        }),
        ..Settings::default()
    };
    let mut h = open_with(t.path(), &settings);
    frames_until(&mut h, 30, "the link check", |a| !a.download.flow.busy());
    open_library(&mut h);
    show_row(&mut h, "Unfinished download", &dir);
    click(&mut h, &row("More options", "Unfinished download", &dir));
    assert!(h
        .get_by_label(&row("Forget entry", "Unfinished download", &dir))
        .accesskit_node()
        .is_disabled());
    assert!(has(
        &h,
        "This download can still be resumed. Finish it first."
    ));
    // The saved link is a secret: nowhere in the Library, its labels or names.
    for part in [
        "127.0.0.1:9",
        "0f1e2d3c4b5a6978",
        "manifest.json",
        "http://",
    ] {
        assert!(h.query_by_label_contains(part).is_none(), "{part}");
    }
    // Resume goes to the Download screen, which holds the saved download.
    click(&mut h, &row("Resume download", "Unfinished download", &dir));
    assert_eq!(h.state().screen, Screen::Download);
}

#[test]
fn a_late_refresh_answer_is_dropped() {
    let t = tempfile::tempdir().unwrap();
    let s = shelf(t.path());
    let mut lib = tenfold_app::ui::LibraryScreen::new();
    lib.refresh(&s.settings);
    let empty = Settings::default();
    lib.refresh(&empty);
    wait(30, "the refresh", || {
        lib.tick(&empty);
        (!lib.refreshing()).then_some(())
    });
    assert!(lib.entries().is_empty());
}

#[test]
fn home_links_an_installed_game_to_its_library_entry() {
    let t = tempfile::tempdir().unwrap();
    let s = shelf(t.path());
    let mut h = open_with(t.path(), &s.settings);
    // The last downloaded copy is the installed one.
    assert!(matches!(h.state().opening(), Opening::Installed(_)));
    assert!(has(&h, "Installed · Example"));
    click(&mut h, "View in Library");
    frames_until(&mut h, 30, "the library list", |a| !a.library.refreshing());
    h.run_steps(2);
    assert_eq!(h.state().screen, Screen::Library);
    assert!(has(
        &h,
        &row("Open game folder", "Installed game", &s.installed)
    ));
}

/// Open a Library entry (it may be open already from an earlier visit).
fn show_row(h: &mut Harness<'static, App>, kind: &str, path: &Path) {
    h.run_steps(12);
    if has(h, &row("Show details", kind, path)) {
        click(h, &row("Show details", kind, path));
    }
}

// ------------------------------------------------------------------------ Screenshots

/// The sizes rendered: the smallest window, the narrow breakpoint and wide.
const SHOT_SIZES: [(&str, [f32; 2]); 3] = [
    ("560x400", [560.0, 400.0]),
    ("800", [800.0, 720.0]),
    ("wide", [1280.0, 860.0]),
];

fn shot(h: &mut Harness<'static, App>, dir: &Path, name: &str) {
    h.remove_cursor();
    h.run_steps(12);
    let img = h.render().expect("render");
    let path = dir.join(format!("{name}.png"));
    img.save(&path).unwrap();
    eprintln!("wrote {}", path.display());
}

/// Render `name` at every size in both modes: `set_up` builds the app for a harness
/// and brings it to the state shown.
fn shots(
    dir: &Path,
    name: &str,
    make: &dyn Fn() -> App,
    set_up: &dyn Fn(&mut Harness<'static, App>),
) {
    for (theme, mode) in [(egui::Theme::Light, "light"), (egui::Theme::Dark, "dark")] {
        for (size_name, size) in SHOT_SIZES {
            let mut h = harness_with(make(), size, theme);
            h.run_steps(2);
            set_up(&mut h);
            let sub = dir.join(mode);
            fs::create_dir_all(&sub).unwrap();
            shot(&mut h, &sub, &format!("{name}-{size_name}"));
        }
    }
}

/// Where the pictures' fixtures go: a temporary folder, removed afterwards. Paths in
/// it show in the pictures, so `TENFOLD_SHOTS_BASE=<dir>` puts them in a new
/// `tenfold-shots…` folder inside a chosen (short, neutral) folder instead, also
/// removed afterwards.
fn shots_base() -> (tempfile::TempDir, PathBuf) {
    match std::env::var_os("TENFOLD_SHOTS_BASE") {
        Some(dir) => {
            let tmp = tempfile::Builder::new()
                .prefix("tenfold-shots")
                .tempdir_in(dir)
                .unwrap();
            let base = tmp.path().to_path_buf();
            (tmp, base)
        }
        None => {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            (tmp, base)
        }
    }
}

#[test]
#[ignore = "writes PNG files; run with TENFOLD_SHOTS=<dir>"]
fn expansion_screenshots() {
    let Some(dir) = std::env::var_os("TENFOLD_SHOTS").map(PathBuf::from) else {
        return;
    };
    fs::create_dir_all(&dir).unwrap();
    let (_tmp, base) = shots_base();
    let s = shelf(&base);
    let settings_at = |name: &str, settings: &Settings| {
        let root = base.join("settings").join(name);
        let path = root.join("app.json");
        fs::create_dir_all(&root).unwrap();
        settings.save(&path).unwrap();
        path
    };
    let app_at = |path: &Path| {
        let mut e = env_at(&base, path.to_path_buf());
        e.download_base = base.join("Downloads");
        // Folder buttons as in the real window (nothing here clicks them).
        e.dialogs = true;
        App::new(e)
    };

    // Settings: defaults, Advanced open with an invalid draft, limits on.
    let plain = settings_at("plain", &Settings::default());
    let go_settings = |h: &mut Harness<'static, App>| {
        h.state_mut().go(Screen::Settings);
        h.run_steps(2);
    };
    shots(&dir, "settings", &|| app_at(&plain), &go_settings);
    shots(&dir, "settings-advanced", &|| app_at(&plain), &|h| {
        go_settings(h);
        click(h, "Advanced settings");
        fill(h, "Download connections", "40");
        click(h, "Apply connections");
        h.get_by_label("Download connections").scroll_to_me();
        h.run_steps(4);
    });
    let mut limited = Settings::default();
    limited.prefs.set_download_limit_kib(Some(2048)).unwrap();
    let limited = settings_at("limited", &limited);
    shots(&dir, "settings-limits", &|| app_at(&limited), &|h| {
        go_settings(h);
        click(h, "Limit upload speed");
        fill(h, "Upload limit in KiB/s", "8");
        click(h, "Apply upload limit");
        h.get_by_label("Download limit in KiB/s").scroll_to_me();
        h.run_steps(4);
    });

    // The settings file's panels.
    let corrupt_dir = base.join("settings").join("corrupt");
    shots(
        &dir,
        "settings-corrupt",
        &|| {
            fs::create_dir_all(&corrupt_dir).unwrap();
            fs::write(corrupt_dir.join("app.json"), b"{ not json").unwrap();
            app_at(&corrupt_dir.join("app.json"))
        },
        &|_| {},
    );
    let reset_dir = base.join("settings").join("reset");
    shots(
        &dir,
        "settings-reset",
        &|| {
            fs::create_dir_all(&reset_dir).unwrap();
            fs::write(
                reset_dir.join("app.json"),
                r#"{"preferences":{"connections":99},"installs":[{"store":1}]}"#,
            )
            .unwrap();
            app_at(&reset_dir.join("app.json"))
        },
        &go_settings,
    );
    let unreadable = base.join("settings").join("unreadable").join("app.json");
    fs::create_dir_all(&unreadable).unwrap();
    shots(
        &dir,
        "settings-unreadable",
        &|| app_at(&unreadable),
        &|_| {},
    );
    let blocked = base.join("settings").join("blocked");
    fs::write(&blocked, b"not a folder").unwrap();
    shots(
        &dir,
        "settings-save-failed",
        &|| app_at(&blocked.join("app.json")),
        &|h| {
            h.state_mut().pack.preset = Preset::Fast;
            h.run_steps(2);
            go_settings(h);
        },
    );

    // Opening: Home's line and the unfinished install's review.
    let shelf_settings = settings_at("shelf", &s.settings);
    shots(&dir, "home-installed", &|| app_at(&shelf_settings), &|_| {});
    let ready = settings_at(
        "ready",
        &Settings {
            downloaded_store: Some(s.downloaded.clone()),
            ..Settings::default()
        },
    );
    shots(&dir, "home-ready", &|| app_at(&ready), &|h| {
        h.state_mut().go(Screen::Home);
        h.run_steps(2);
    });
    let mut unfinished = Settings {
        downloaded_store: Some(s.downloaded.clone()),
        ..Settings::default()
    };
    unfinished.record_install_started(&s.downloaded, &s.installed);
    let unfinished = settings_at("unfinished", &unfinished);
    shots(&dir, "install-unfinished", &|| app_at(&unfinished), &|h| {
        settle_install(h);
    });
    shots(&dir, "home-unfinished", &|| app_at(&unfinished), &|h| {
        settle_install(h);
        h.state_mut().go(Screen::Home);
        h.run_steps(2);
    });

    // Library: empty, the shelf, an entry open with More options, the confirmation,
    // and the health states.
    shots(&dir, "library-empty", &|| app_at(&plain), &|h| {
        go_library(h)
    });
    shots(&dir, "library", &|| app_at(&shelf_settings), &|h| {
        go_library(h);
        show_row(h, "Downloaded copy", &s.downloaded);
    });
    shots(&dir, "library-more", &|| app_at(&shelf_settings), &|h| {
        go_library(h);
        show_row(h, "Prepared copy", &s.prepared);
        click(h, &row("More options", "Prepared copy", &s.prepared));
        h.get_by_label(&row("Forget entry", "Prepared copy", &s.prepared))
            .scroll_to_me();
        h.run_steps(4);
    });
    shots(&dir, "library-forget", &|| app_at(&shelf_settings), &|h| {
        go_library(h);
        show_row(h, "Prepared copy", &s.prepared);
        click(h, &row("More options", "Prepared copy", &s.prepared));
        click(h, &row("Forget entry", "Prepared copy", &s.prepared));
    });
    let mut gone = s.settings.clone();
    // Never created: the copy is missing.
    let unplugged = base.join("Unplugged").join("game-3333cccc");
    gone.record_download_finished(&unplugged);
    let gone = settings_at("gone", &gone);
    shots(&dir, "library-missing", &|| app_at(&gone), &|h| {
        go_library(h);
        show_row(h, "Downloaded copy", &unplugged);
        h.get_by_label(&row("Hide details", "Downloaded copy", &unplugged))
            .scroll_to_me();
        h.run_steps(4);
    });

    // Live limits: a download running slowly with the disclosure open, and sharing.
    let (_, store) = packed(&base, "Shared Copy");
    let sharing = ops::Sharing::start(&store, None).unwrap();
    let mut slow = Settings::default();
    slow.prefs.set_download_limit_kib(Some(16)).unwrap();
    let slow_path = settings_at("slow", &slow);
    let url = sharing.local_url.clone();
    shots(
        &dir,
        "download-limit",
        &|| {
            slow.save(&slow_path).unwrap();
            app_at(&slow_path)
        },
        &|h| {
            h.state_mut().go(Screen::Download);
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            h.state_mut().download.flow.dir = base.join(format!("dl{n}")).display().to_string();
            h.state_mut().download.flow.link = url.clone();
            h.run_steps(1);
            h.state_mut().download.flow.check().unwrap();
            frames_until(h, 60, "the link check", |a| {
                matches!(
                    a.download.flow.stage,
                    tenfold_app::download::Stage::Ready(_)
                )
            });
            h.state_mut().download.flow.start().unwrap();
            frames_until(h, 60, "some bytes", |a| {
                a.download.progress().is_some_and(|p| p.bytes_done > 0)
            });
            click(h, "Download speed limit");
            h.get_by_label("Apply download limit").scroll_to_me();
            h.run_steps(4);
        },
    );
    shots(&dir, "share-limit", &|| app_at(&plain), &|h| {
        h.state_mut().go(Screen::Share);
        h.state_mut().share.store = store.display().to_string();
        h.run_steps(2);
        click(h, "Start sharing on this PC only");
        frames_until(h, 30, "sharing", |a| a.share.active());
        click(h, "Upload speed limit");
        h.get_by_label("Limit upload speed").scroll_to_me();
        h.run_steps(4);
    });

    // The pictures in docs/app.md: light mode at the size of the others there.
    let docs = dir.join("docs");
    fs::create_dir_all(&docs).unwrap();
    let mut h = harness_with(app_at(&plain), [1000.0, 820.0], egui::Theme::Light);
    h.run_steps(2);
    go_settings(&mut h);
    shot(&mut h, &docs, "app-settings");
    let mut h = harness_with(app_at(&shelf_settings), [1000.0, 820.0], egui::Theme::Light);
    h.run_steps(2);
    go_library(&mut h);
    show_row(&mut h, "Downloaded copy", &s.downloaded);
    shot(&mut h, &docs, "app-library");
}

/// Show the Library (from code: the narrow window has a menu, not links) and wait
/// for its list.
fn go_library(h: &mut Harness<'static, App>) {
    h.state_mut().go(Screen::Library);
    frames_until(h, 30, "the library list", |a| !a.library.refreshing());
    h.run_steps(2);
}
