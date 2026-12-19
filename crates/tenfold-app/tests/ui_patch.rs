//! The screens for after a patch, driven headlessly with egui_kittest: time estimates
//! on Prepare and Install, and reusing an earlier download (two versions of a synthetic
//! game shared on 127.0.0.1).
//!
//! Every folder is inside the test's own temporary folder; nothing here uses the
//! network beyond 127.0.0.1.
#![cfg(windows)]

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{assert_installed, make_game, make_steam, wait};
use egui_kittest::kittest::{NodeT, Queryable};
use egui_kittest::Harness;
use tenfold_app::download::{Download, Stage as DlStage};
use tenfold_app::estimate::{Estimate, Span};
use tenfold_app::estimating::View;
use tenfold_app::ops::{self, PackPlan, UpdatePlan};
use tenfold_app::presets::Preset;
use tenfold_app::settings::{PendingDownload, Settings};
use tenfold_app::ui::{App, Env, Screen};
use tenfold_share::lineage::manifest_copy_id;
use tenfold_store::NoProgress;

use eframe::egui;

const SIZE: [f32; 2] = [1000.0, 820.0];
const SMALL: [f32; 2] = [560.0, 400.0];

fn env(base: &Path, steam: Option<PathBuf>) -> Env {
    Env {
        settings_path: Some(base.join("settings").join("app.json")),
        steam_root: steam,
        cloudflared: None,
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

/// Click a control through the accessibility tree (also below the fold).
fn click(h: &mut Harness<'static, App>, label: &str) {
    h.run_steps(2);
    h.get_by_label(label).click_accesskit();
    h.run_steps(2);
}

/// Press Tab until a control whose name contains `label` has the keyboard focus (at
/// most `max` presses).
fn tab_to(h: &mut Harness<'static, App>, label: &str, max: usize) -> bool {
    for _ in 0..max {
        h.key_press(egui::Key::Tab);
        h.run_steps(1);
        if h.query_all_by_label_contains(label).any(|n| n.is_focused()) {
            return true;
        }
    }
    false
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

// -------------------------------------------------------------------------- Estimates

/// Prepare with the synthetic game chosen and scanned.
fn prepare(base: &Path, size: [f32; 2], theme: egui::Theme) -> Harness<'static, App> {
    let src = base.join("ExampleGame-src");
    if !src.is_dir() {
        make_game(&src);
    }
    let mut h = harness_with(App::new(env(base, None)), size, theme);
    h.run_steps(2);
    h.state_mut().go(Screen::Pack);
    h.state_mut().pack.src = src.display().to_string();
    h.state_mut().pack.exclude = "ExampleGame/Saved\n".into();
    // Inside the test's folder, not the default under Documents.
    h.state_mut().pack.store = base.join("ExampleGame copy").display().to_string();
    frames_until(&mut h, 60, "the scan", |a| !a.pack.working());
    h.run_steps(4);
    h
}

fn measuring(a: &App) -> bool {
    matches!(a.pack.estimate.view(), View::Measuring { .. })
}

#[test]
fn an_estimate_is_never_automatic_and_says_its_cost() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SIZE, egui::Theme::Dark);
    assert!(has(&h, "Estimate preparation time"));
    assert!(has(&h, "Takes about 10 seconds and can slow this PC."));
    h.run_steps(20);
    assert!(matches!(h.state().pack.estimate.view(), View::Ready));
}

#[test]
fn a_preparation_estimate_shows_a_range_size_and_notes() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SIZE, egui::Theme::Light);
    click(&mut h, "Estimate preparation time");
    assert!(measuring(h.state()));
    assert!(has(&h, "Measuring on this PC…"));
    assert!(has(&h, "Stop estimate"));
    assert!(!has(&h, "Estimate preparation time"));
    frames_until(&mut h, 60, "the estimate", |a| !measuring(a));
    h.run_steps(2);
    let View::Done(e) = h.state().pack.estimate.view() else {
        panic!("no estimate: {:?}", h.state().pack.estimate.view());
    };
    assert!(e.size.is_some());
    assert!(has_text(&h, "Estimated download"));
    assert!(
        has_text(&h, "About ") || has_text(&h, "Under "),
        "a rounded range"
    );
    assert!(has(&h, "Repeated data can make this faster and smaller."));
    assert!(has(&h, "Estimate again"));
    // The game folder holds 6 files after the exclusion: if the sample was short, it
    // says so in files.
    if !e.caveats.is_empty() && e.samples < 8 {
        assert!(has(&h, "Only a few files were sampled."));
    }
    // Prepare game stays where it was.
    assert!(has(&h, "Prepare game"));
}

#[test]
fn changing_compression_discards_a_late_estimate() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SIZE, egui::Theme::Dark);
    let first = h.state().pack.preset;
    let other = Preset::ALL.into_iter().find(|p| *p != first).unwrap();
    click(&mut h, "Estimate preparation time");
    assert!(measuring(h.state()));
    // The compression changes while measuring: the measurement is dropped at once...
    h.state_mut().pack.preset = other;
    h.run_steps(1);
    assert!(matches!(h.state().pack.estimate.view(), View::Ready));
    // ...and whatever it would have said never shows, however late it would arrive.
    std::thread::sleep(Duration::from_millis(300));
    h.run_steps(20);
    assert!(matches!(h.state().pack.estimate.view(), View::Ready));
    assert!(!has_text(&h, "Estimated download"));
    assert!(has(&h, "Estimate preparation time"));

    // A finished estimate goes too when the choice changes back.
    click(&mut h, "Estimate preparation time");
    frames_until(&mut h, 60, "the estimate", |a| !measuring(a));
    h.run_steps(2);
    assert!(matches!(h.state().pack.estimate.view(), View::Done(_)));
    h.state_mut().pack.preset = first;
    h.run_steps(2);
    assert!(matches!(h.state().pack.estimate.view(), View::Ready));
    assert!(!has_text(&h, "Estimated download"));
}

#[test]
fn changing_the_exclusions_or_textures_discards_an_estimate() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SIZE, egui::Theme::Dark);
    click(&mut h, "Estimate preparation time");
    frames_until(&mut h, 60, "the estimate", |a| !measuring(a));
    h.run_steps(2);
    assert!(matches!(h.state().pack.estimate.view(), View::Done(_)));
    h.state_mut().pack.exclude.push_str("**/*.txt\n");
    h.run_steps(2);
    assert!(matches!(h.state().pack.estimate.view(), View::Ready));

    click(&mut h, "Estimate preparation time");
    frames_until(&mut h, 60, "the estimate", |a| !measuring(a));
    h.run_steps(2);
    let unreal = h.state().pack.unreal;
    h.state_mut().pack.unreal = !unreal;
    h.run_steps(2);
    assert!(matches!(h.state().pack.estimate.view(), View::Ready));
}

#[test]
fn stop_estimate_returns_to_the_form() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SIZE, egui::Theme::Dark);
    click(&mut h, "Estimate preparation time");
    if !measuring(h.state()) {
        // Too quick to stop on this PC: nothing more to check.
        return;
    }
    click(&mut h, "Stop estimate");
    frames_until(&mut h, 60, "the stop", |a| !measuring(a));
    h.run_steps(2);
    // Stopped, or finished just before the stop was seen.
    let view = h.state().pack.estimate.view();
    assert!(matches!(view, View::Ready | View::Done(_)), "{view:?}");
    assert!(has(&h, "Estimate preparation time") || has(&h, "Estimate again"));
}

#[test]
fn a_failed_estimate_says_so_and_prepare_stays_open() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SIZE, egui::Theme::Dark);
    // The files go after the scan, so measuring can't read them.
    let src = t.path().join("ExampleGame-src");
    for e in fs::read_dir(&src).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            fs::remove_dir_all(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }
    click(&mut h, "Estimate preparation time");
    frames_until(&mut h, 60, "the estimate", |a| !measuring(a));
    h.run_steps(2);
    assert!(matches!(h.state().pack.estimate.view(), View::Failed(_)));
    assert!(has(&h, "Couldn't estimate the time"));
    assert!(has(&h, "You can still continue."));
    assert!(has(&h, "Estimate preparation time"), "the form is back");
    assert!(has(&h, "Prepare game"));
}

#[test]
fn the_estimate_is_reachable_by_keyboard_at_the_smallest_size() {
    let t = tempfile::tempdir().unwrap();
    let mut h = prepare(t.path(), SMALL, egui::Theme::Dark);
    assert!(
        tab_to(&mut h, "Estimate preparation time", 80),
        "Tab never reached the estimate button"
    );
    h.key_press(egui::Key::Enter);
    h.run_steps(2);
    if measuring(h.state()) {
        assert!(tab_to(&mut h, "Stop estimate", 80) || !measuring(h.state()));
    }
    frames_until(&mut h, 60, "the estimate", |a| !measuring(a));
}

/// Install with a packed copy chosen and the matching Steam game's folder filled in.
fn install(base: &Path, size: [f32; 2]) -> (Harness<'static, App>, PathBuf, PathBuf) {
    let src = base.join("ExampleGame-src");
    make_game(&src);
    let store = base.join("copy");
    pack_into(&src, &store);
    let steam = make_steam(base);
    let mut h = harness_with(
        App::new(env(base, Some(steam.root.clone()))),
        size,
        egui::Theme::Dark,
    );
    h.run_steps(2);
    h.state_mut().go(Screen::Install);
    h.state_mut().install.set_store(&store);
    h.state_mut().install.set_dest(&steam.game_dir);
    frames_until(&mut h, 60, "the install checks", |a| !a.install.working());
    h.run_steps(4);
    (h, src, steam.game_dir)
}

fn install_measuring(a: &App) -> bool {
    matches!(a.install.estimate.view(), View::Measuring { .. })
}

#[test]
fn an_installation_estimate_shows_a_range_without_a_download_size() {
    let t = tempfile::tempdir().unwrap();
    let (mut h, src, game) = install(t.path(), SIZE);
    assert!(has(&h, "Install into this folder"));
    assert!(has(&h, "Estimate installation time"));
    assert!(has(
        &h,
        "Takes about 10 seconds and can slow this PC. Writes and removes a small test file \
         beside the game folder."
    ));
    let before: Vec<_> = fs::read_dir(&game)
        .map(|d| d.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    click(&mut h, "Estimate installation time");
    frames_until(&mut h, 60, "the estimate", |a| !install_measuring(a));
    h.run_steps(2);
    assert!(matches!(h.state().install.estimate.view(), View::Done(_)));
    assert!(has_text(&h, "About ") || has_text(&h, "Under "));
    assert!(!has_text(&h, "Estimated download"));
    assert!(!has(&h, "Repeated data can make this faster and smaller."));
    // The test file is gone again and nothing was installed.
    let after: Vec<_> = fs::read_dir(&game)
        .map(|d| d.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert_eq!(before, after);
    // The space verdict and Install now are as they were.
    assert!(has(&h, "Enough space"));
    click(&mut h, "Install now");
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    assert_installed(&src, &game);
}

#[test]
fn another_install_folder_discards_the_estimate() {
    let t = tempfile::tempdir().unwrap();
    let (mut h, _, _) = install(t.path(), SIZE);
    click(&mut h, "Estimate installation time");
    frames_until(&mut h, 60, "the estimate", |a| !install_measuring(a));
    h.run_steps(2);
    assert!(matches!(h.state().install.estimate.view(), View::Done(_)));
    let other = t.path().join("Games").join("Other");
    h.state_mut().install.set_dest(&other);
    h.run_steps(1);
    assert!(matches!(h.state().install.estimate.view(), View::Ready));
    frames_until(&mut h, 60, "the space check", |a| !a.install.working());
    h.run_steps(2);
    assert!(has(&h, "Estimate installation time"));
}

// ------------------------------------------------------------------------------ Reuse

/// Two versions of the synthetic game: the friend downloaded and installed the first,
/// the owner patched the game (a file changed in place with the same size, one added)
/// and updated the copy, which is now shared on 127.0.0.1.
struct Patched {
    src: PathBuf,
    /// The friend's finished download of the first copy.
    earlier: PathBuf,
    /// Where the friend installed the first copy.
    dest: PathBuf,
    friend: Settings,
    sharing: ops::Sharing,
    /// The game file changed in place (same size).
    changed: &'static str,
}

impl Patched {
    fn url(&self) -> String {
        format!("{}manifest.json", self.sharing.local_url)
    }
}

/// Every file under `dir` with its contents.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(
                    p.strip_prefix(dir).unwrap().to_path_buf(),
                    fs::read(&p).unwrap(),
                );
            }
        }
    }
    out
}

/// Download `url` into the folder the flow suggests, as the app does, and record it.
fn friend_download(base: &Path, url: &str, friend: &mut Settings) -> PathBuf {
    let mut dl = Download::new(base.join("Downloads"));
    dl.link = url.to_string();
    dl.check().unwrap();
    wait(60, "the link check", || {
        dl.tick();
        matches!(dl.stage, DlStage::Ready(_)).then_some(())
    });
    let p = dl.prepared().unwrap();
    let (dir, id) = (p.dir.clone(), manifest_copy_id(&p.manifest));
    friend.record_download_started(&dir, id.as_deref());
    dl.start().unwrap();
    wait(120, "the download", || {
        dl.tick();
        match &dl.stage {
            DlStage::Done { .. } => Some(()),
            DlStage::Failed { error, .. } => panic!("download failed: {error:?}"),
            _ => None,
        }
    });
    friend.record_download_finished(&dir);
    dir
}

fn patched(base: &Path) -> Patched {
    let src = base.join("ExampleGame-src");
    make_game(&src);
    let store = base.join("Shared copy");
    let plan = PackPlan {
        src: src.clone(),
        store: store.clone(),
        preset: Preset::Fast,
        exclude: vec!["ExampleGame/Saved".into()],
        unreal: false,
    };
    let packed = ops::pack(&plan, Arc::new(NoProgress)).unwrap();
    let mut owner = Settings::default();
    owner.record_prepared(&plan, &packed);

    // The friend's first download and install.
    let mut friend = Settings::default();
    let mut sharing = ops::Sharing::start(&store, None).unwrap();
    let earlier = friend_download(
        base,
        &format!("{}manifest.json", sharing.local_url),
        &mut friend,
    );
    sharing.stop();
    let dest = base.join("Games").join("ExampleGame");
    friend.record_install_started(&earlier, &dest);
    let r = ops::install(&earlier, &dest, &NoProgress).unwrap();
    friend.record_install_finished(&earlier, &dest, &r);
    friend.downloaded_store = None;

    // The patch, and the owner's update.
    let changed = "ExampleGame/Content/Movies/intro.bin";
    let len = fs::metadata(src.join(changed)).unwrap().len() as usize;
    fs::write(src.join(changed), common::bytes(77, len)).unwrap();
    fs::write(
        src.join("ExampleGame/Content/Paks/patch_1.pak"),
        common::bytes(78, 300 << 10),
    )
    .unwrap();
    let up = UpdatePlan::from_record(&owner.prepared[0]).unwrap();
    ops::update_copy(&up, Arc::new(NoProgress)).unwrap();
    let sharing = ops::Sharing::start(&store, None).unwrap();
    Patched {
        src,
        earlier,
        dest,
        friend,
        sharing,
        changed,
    }
}

/// The friend's app with `friend` saved, on Download with `url` checked and the
/// reuse question answered.
fn friend_app(
    base: &Path,
    friend: &Settings,
    url: &str,
    size: [f32; 2],
    theme: egui::Theme,
) -> Harness<'static, App> {
    let settings = base.join("settings").join("app.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    friend.save(&settings).unwrap();
    let mut h = harness_with(App::new(env(base, None)), size, theme);
    h.run_steps(2);
    h.state_mut().go(Screen::Download);
    h.state_mut().download.flow.link = url.to_string();
    h.run_steps(1);
    click(&mut h, "Check link");
    reviewed(&mut h);
    h
}

/// Wait for the link check and the reuse question.
fn reviewed(h: &mut Harness<'static, App>) {
    frames_until(h, 60, "the link and reuse checks", |a| {
        matches!(a.download.flow.stage, DlStage::Ready(_)) && !a.download.checking_reuse()
    });
    h.run_steps(4);
}

fn ready_dir(a: &App) -> PathBuf {
    a.download.flow.prepared().unwrap().dir.clone()
}

const USE: &str = "Use earlier download";

/// Tick or untick "Use earlier download" (as UI Automation's Toggle would).
fn toggle_use(h: &mut Harness<'static, App>) {
    h.get_by_label_contains(USE).click_accesskit();
    h.run_steps(3);
}

#[test]
fn an_earlier_download_is_offered_unchecked_and_reused_only_where_it_matches() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let installed = snapshot(&p.dest);
    let mut h = friend_app(t.path(), &p.friend, &p.url(), SIZE, egui::Theme::Dark);
    let new_folder = ready_dir(h.state());
    assert_ne!(new_folder, p.earlier, "a new folder by default");

    // The offer: the exact folder, what is there, what is left, unchecked.
    assert!(has(&h, "Earlier download found"));
    assert!(has(&h, &p.earlier.display().to_string()));
    let total = h
        .state()
        .download
        .flow
        .prepared()
        .unwrap()
        .manifest
        .total_bytes;
    assert!(has_text(&h, "is already there."));
    assert!(has_text(
        &h,
        &format!("of the new {}", tenfold_app::format::bytes(total))
    ));
    assert!(has(
        &h,
        "This replaces the earlier downloaded copy. Your installed game stays as it is until \
         you install again."
    ));
    assert!(has(
        &h,
        "Missing or damaged files may need downloading again."
    ));
    assert_eq!(
        h.get_by_label_contains(USE).accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::False)
    );
    let full = h.state().download.flow.prepared().unwrap().need;
    assert_eq!(full.present, 0);

    // Chosen: the earlier folder, and the space measured for what is left.
    toggle_use(&mut h);
    assert!(h.state().download.flow.reuse().is_some());
    assert_eq!(ready_dir(h.state()), p.earlier);
    let reused = h.state().download.flow.prepared().unwrap().need;
    let o = h.state().download.flow.reuse().unwrap().clone();
    assert_eq!(reused.present, o.reusable_bytes);
    assert_eq!(reused.to_write, o.remaining_bytes);
    assert!(reused.required < full.required);
    assert!(has(&h, "Already downloaded"));
    assert!(has_text(
        &h,
        &format!(
            "About {} left to download",
            tenfold_app::format::bytes(o.remaining_bytes)
        )
    ));

    // Not chosen again: back to the new folder and the full size.
    toggle_use(&mut h);
    assert!(h.state().download.flow.reuse().is_none());
    assert_eq!(ready_dir(h.state()), new_folder);
    assert_eq!(h.state().download.flow.prepared().unwrap().need, full);

    // Chosen and downloaded: only what did not match arrives.
    toggle_use(&mut h);
    click(&mut h, "Start download");
    frames_until(&mut h, 120, "the download", |a| {
        matches!(
            a.download.flow.stage,
            DlStage::Done { .. } | DlStage::Failed { .. }
        )
    });
    h.run_steps(2);
    let DlStage::Done { result, prepared } = &h.state().download.flow.stage else {
        panic!("the download did not finish");
    };
    assert_eq!(prepared.dir, p.earlier);
    assert_eq!(result.fetch.received_bytes, o.remaining_bytes);
    assert!(result.fetch.skipped > 0);
    assert!(!new_folder.exists(), "nothing went into a new folder");
    // Nothing installed changed yet.
    assert_eq!(snapshot(&p.dest), installed);

    // The Install review says what replacing does; nothing changes until Install now.
    click(&mut h, "Choose install folder");
    h.state_mut().install.set_dest(&p.dest);
    h.state_mut().install.after_reuse = true;
    frames_until(&mut h, 60, "the install checks", |a| !a.install.working());
    h.run_steps(4);
    assert!(has(
        &h,
        "Matching files stay. Different game files will be replaced. Other files stay."
    ));
    assert!(!has(
        &h,
        "Files at the same path will be replaced if they differ."
    ));
    assert_eq!(snapshot(&p.dest), installed);
    click(&mut h, "Install now");
    frames_until(&mut h, 120, "the install", |a| !a.install.running());
    h.run_steps(2);
    assert_installed(&p.src, &p.dest);
    let before = &installed[Path::new(p.changed)];
    let after = fs::read(p.dest.join(p.changed)).unwrap();
    assert_eq!(before.len(), after.len());
    assert_ne!(*before, after, "the same-size changed file was replaced");

    // Deleting the download is still asked first, with why to keep it.
    click(&mut h, "Delete downloaded copy…");
    h.run_steps(2);
    assert!(has(
        &h,
        "Keep this download to save time on future updates."
    ));
}

#[test]
fn the_handoff_says_the_copy_went_into_the_earlier_folder() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut h = friend_app(t.path(), &p.friend, &p.url(), SIZE, egui::Theme::Light);
    toggle_use(&mut h);
    click(&mut h, "Start download");
    frames_until(&mut h, 120, "the download", |a| {
        matches!(a.download.flow.stage, DlStage::Done { .. })
    });
    h.run_steps(2);
    assert!(h.state().download.reused());
    click(&mut h, "Choose install folder");
    h.run_steps(2);
    assert!(h.state().install.after_reuse);
}

#[test]
fn not_enough_space_for_what_is_left_blocks_the_start() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut h = friend_app(t.path(), &p.friend, &p.url(), SIZE, egui::Theme::Dark);
    toggle_use(&mut h);
    // The drive has a byte less than the reused download needs.
    if let DlStage::Ready(prep) = &mut h.state_mut().download.flow.stage {
        prep.free = Some(prep.need.required - 1);
    }
    h.run_steps(2);
    assert!(has(&h, "Not enough space to download"));
    click(&mut h, "Start download");
    assert!(matches!(h.state().download.flow.stage, DlStage::Ready(_)));
    assert!(!p
        .earlier
        .join("packs")
        .read_dir()
        .unwrap()
        .any(|e| { e.unwrap().file_name().to_string_lossy().ends_with(".part") }));
}

#[test]
fn a_folder_that_changed_before_the_start_falls_back_and_says_why() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut h = friend_app(t.path(), &p.friend, &p.url(), SIZE, egui::Theme::Dark);
    let own = ready_dir(h.state());
    toggle_use(&mut h);
    assert_eq!(ready_dir(h.state()), p.earlier);
    fs::remove_file(p.earlier.join("index.bin")).unwrap();
    click(&mut h, "Start download");
    h.run_steps(2);
    assert!(matches!(h.state().download.flow.stage, DlStage::Ready(_)));
    assert!(h.state().download.flow.reuse().is_none());
    assert_eq!(ready_dir(h.state()), own);
    assert!(has_text(&h, "can't be reused"));
    assert!(!has(&h, "Earlier download found"), "the offer is gone");
}

#[test]
fn a_paused_reuse_download_resumes_in_the_earlier_folder() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut h = friend_app(t.path(), &p.friend, &p.url(), SIZE, egui::Theme::Dark);
    toggle_use(&mut h);
    h.state_mut()
        .download
        .flow
        .set_download_limit(Some(32 << 10));
    click(&mut h, "Start download");
    assert!(matches!(
        h.state().download.flow.stage,
        DlStage::Running { .. }
    ));
    h.state_mut().download.flow.pause();
    frames_until(&mut h, 60, "the pause", |a| {
        matches!(a.download.flow.stage, DlStage::Paused(_))
    });
    // Part of the new copy is in the folder now: the earlier one is no longer there
    // complete (as when the new index arrived before the pause).
    fs::write(p.earlier.join("index.bin"), b"new index, part way").unwrap();
    h.state_mut().download.flow.set_download_limit(None);
    h.run_steps(2);
    click(&mut h, "Resume download");
    assert!(
        matches!(h.state().download.flow.stage, DlStage::Running { .. }),
        "{:?}",
        h.state().download.status()
    );
    assert_eq!(ready_dir(h.state()), p.earlier);
    frames_until(&mut h, 120, "the download", |a| {
        matches!(
            a.download.flow.stage,
            DlStage::Done { .. } | DlStage::Failed { .. }
        )
    });
    assert_eq!(
        h.state().download.flow.finished(),
        Some(p.earlier.as_path())
    );
}

#[test]
fn a_saved_download_being_resumed_is_never_offered_another_folder() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut friend = p.friend.clone();
    let paused = t.path().join("Downloads").join("paused here");
    friend.download = Some(PendingDownload {
        url: p.url(),
        dir: paused.clone(),
        paused: true,
    });
    let settings = t.path().join("settings").join("app.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    friend.save(&settings).unwrap();
    let mut h = harness_with(App::new(env(t.path(), None)), SIZE, egui::Theme::Dark);
    frames_until(&mut h, 60, "the saved download's check", |a| {
        matches!(a.download.flow.stage, DlStage::Ready(_))
    });
    h.run_steps(20);
    assert_eq!(h.state().screen, Screen::Download);
    assert_eq!(ready_dir(h.state()), paused);
    assert!(!h.state().download.checking_reuse());
    assert!(!has(&h, "Earlier download found"));
    assert!(h.query_by_label_contains(USE).is_none());
}

#[test]
fn a_typed_folder_wins_over_the_offer() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let settings = t.path().join("settings").join("app.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    p.friend.save(&settings).unwrap();
    let mut h = harness_with(App::new(env(t.path(), None)), SIZE, egui::Theme::Dark);
    h.run_steps(2);
    h.state_mut().go(Screen::Download);
    let typed = t.path().join("My downloads").join("ExampleGame");
    h.state_mut().download.flow.dir = typed.display().to_string();
    h.state_mut().download.flow.link = p.url();
    h.run_steps(1);
    click(&mut h, "Check link");
    reviewed(&mut h);
    assert_eq!(ready_dir(h.state()), typed);
    assert!(!has(&h, "Earlier download found"));
}

#[test]
fn two_earlier_downloads_of_the_same_copy_make_no_offer() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut friend = p.friend.clone();
    let twin = t.path().join("Downloads").join("twin");
    fs::create_dir_all(twin.join("packs")).unwrap();
    for (rel, bytes) in snapshot(&p.earlier) {
        fs::create_dir_all(twin.join(&rel).parent().unwrap()).unwrap();
        fs::write(twin.join(rel), bytes).unwrap();
    }
    friend.record_download_finished(&twin);
    let h = friend_app(t.path(), &friend, &p.url(), SIZE, egui::Theme::Dark);
    assert!(!has(&h, "Earlier download found"));
    assert_ne!(ready_dir(h.state()), p.earlier);
}

#[test]
fn the_offer_is_reachable_by_keyboard_at_the_smallest_size() {
    let t = tempfile::tempdir().unwrap();
    let p = patched(t.path());
    let mut h = friend_app(t.path(), &p.friend, &p.url(), SMALL, egui::Theme::Light);
    assert!(
        tab_to(&mut h, USE, 80),
        "Tab never reached the reuse choice"
    );
    h.key_press(egui::Key::Space);
    h.run_steps(3);
    assert!(h.state().download.flow.reuse().is_some());
}

// ------------------------------------------------------------------------ Screenshots

/// The sizes rendered: the smallest window and large.
const SHOT_SIZES: [(&str, [f32; 2]); 2] = [("560x400", SMALL), ("large", [1280.0, 900.0])];

/// Where the pictures' fixtures go (as in `ui_expansion.rs`): a temporary folder, or a
/// new folder inside `TENFOLD_SHOTS_BASE`; removed afterwards.
fn shots_base() -> (tempfile::TempDir, PathBuf) {
    let tmp = match std::env::var_os("TENFOLD_SHOTS_BASE") {
        Some(dir) => tempfile::Builder::new()
            .prefix("tenfold-shots")
            .tempdir_in(dir)
            .unwrap(),
        None => tempfile::tempdir().unwrap(),
    };
    let base = tmp.path().to_path_buf();
    (tmp, base)
}

fn shot(h: &mut Harness<'static, App>, dir: &Path, name: &str) {
    h.remove_cursor();
    h.run_steps(12);
    let img = h.render().expect("render");
    let path = dir.join(format!("{name}.png"));
    img.save(&path).unwrap();
    eprintln!("wrote {}", path.display());
}

/// A new window at a size and mode.
type Make<'a> = dyn Fn([f32; 2], egui::Theme) -> Harness<'static, App> + 'a;

/// Render `name` at both sizes in both modes; `set_up` brings a new window to the
/// state, and `focus` (if any) is scrolled into view first.
fn shots(
    dir: &Path,
    name: &str,
    make: &Make<'_>,
    set_up: &dyn Fn(&mut Harness<'static, App>),
    focus: Option<&str>,
) {
    for (theme, mode) in [(egui::Theme::Light, "light"), (egui::Theme::Dark, "dark")] {
        for (size_name, size) in SHOT_SIZES {
            let mut h = make(size, theme);
            set_up(&mut h);
            if let Some(label) = focus {
                h.run_steps(4);
                if let Some(n) = h.query_by_label_contains(label) {
                    n.scroll_to_me();
                }
                h.run_steps(8);
            }
            let sub = dir.join(mode);
            fs::create_dir_all(&sub).unwrap();
            shot(&mut h, &sub, &format!("{name}-{size_name}"));
        }
    }
}

/// An estimate as a large game would get it.
fn sample_estimate(size: bool, caveats: Vec<tenfold_app::estimate::Caveat>) -> Estimate {
    const GB: u64 = 1 << 30;
    Estimate {
        time: Span {
            low: Duration::from_secs(37 * 60),
            high: Duration::from_secs(52 * 60),
        },
        size: size.then_some((12 * GB + GB / 4, 15 * GB + GB / 2)),
        bytes: 48 * GB,
        sample_bytes: 256 << 20,
        samples: 32,
        measured_for: Duration::from_secs(10),
        read_rate: Some(900e6),
        work_rate: 400e6,
        write_rate: None,
        caveats,
    }
}

/// A measurement that stays under way until stopped (for the picture).
fn hold(s: Arc<tenfold_app::job::Shared>) -> anyhow::Result<Estimate> {
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < end && !tenfold_store::Reporter::cancelled(&*s) {
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!(tenfold_store::Cancelled)
}

#[test]
#[ignore = "writes PNG files; run with TENFOLD_SHOTS=<dir>"]
fn patch_screenshots() {
    use tenfold_app::estimate::Caveat;
    let Some(dir) = std::env::var_os("TENFOLD_SHOTS").map(PathBuf::from) else {
        return;
    };
    fs::create_dir_all(&dir).unwrap();
    let (_tmp, base) = shots_base();
    let at = |name: &str| {
        let b = base.join(name);
        fs::create_dir_all(&b).unwrap();
        b
    };

    // Prepare: the button, measuring, a result with every caveat, a failure.
    let pb = at("prepare");
    let make_prepare = |size, theme| prepare(&pb, size, theme);
    shots(
        &dir,
        "estimate-prepare-ready",
        &make_prepare,
        &|_| {},
        Some("Estimate preparation time"),
    );
    shots(
        &dir,
        "estimate-prepare-measuring",
        &make_prepare,
        &|h| {
            let key = h.state_mut().pack.prepare_key().unwrap();
            h.state_mut().pack.estimate.start(key, hold);
        },
        Some("Stop estimate"),
    );
    shots(
        &dir,
        "estimate-prepare-done",
        &make_prepare,
        &|h| {
            let key = h.state_mut().pack.prepare_key().unwrap();
            let e = sample_estimate(
                true,
                vec![
                    Caveat::FewSamples,
                    Caveat::UnrealNotMeasured,
                    Caveat::CacheMayFlatter,
                ],
            );
            h.state_mut().pack.estimate.start(key, move |_| Ok(e));
            frames_until(h, 30, "the estimate", |a| !measuring(a));
        },
        Some("Estimate again"),
    );
    let fb = at("failed");
    shots(
        &dir,
        "estimate-prepare-failed",
        &|size, theme| prepare(&fb, size, theme),
        &|h| {
            let key = h.state_mut().pack.prepare_key().unwrap();
            h.state_mut().pack.estimate.start(key, |_| {
                anyhow::bail!("open ExampleGame.exe: file not found")
            });
            frames_until(h, 30, "the estimate", |a| !measuring(a));
        },
        Some("Prepare game"),
    );

    // Install: the button beside the folder, and a result (time only).
    let ib = at("install");
    let src = ib.join("ExampleGame-src");
    make_game(&src);
    let store = ib.join("copy");
    pack_into(&src, &store);
    let steam = make_steam(&ib);
    let make_install = |size, theme| {
        let mut h = harness_with(App::new(env(&ib, Some(steam.root.clone()))), size, theme);
        h.run_steps(2);
        h.state_mut().go(Screen::Install);
        h.state_mut().install.set_store(&store);
        h.state_mut().install.set_dest(&steam.game_dir);
        frames_until(&mut h, 60, "the install checks", |a| !a.install.working());
        h.run_steps(4);
        h
    };
    shots(
        &dir,
        "estimate-install-ready",
        &make_install,
        &|_| {},
        Some("Estimate installation time"),
    );
    shots(
        &dir,
        "estimate-install-done",
        &make_install,
        &|h| {
            let key = h.state().install.install_key().unwrap();
            let e = sample_estimate(false, vec![Caveat::WriteNotMeasured]);
            h.state_mut().install.estimate.start(key, move |_| Ok(e));
            frames_until(h, 30, "the estimate", |a| !install_measuring(a));
        },
        Some("Install now"),
    );

    // Reuse: the offer, chosen, a folder that changed before the start, the Install
    // review of the update, and the deletion question.
    let rb = at("reuse");
    let p = patched(&rb);
    let url = p.url();
    let make_friend = |size, theme| friend_app(&rb, &p.friend, &url, size, theme);
    shots(
        &dir,
        "reuse-offer",
        &make_friend,
        &|_| {},
        Some("Earlier download found"),
    );
    shots(
        &dir,
        "reuse-chosen",
        &make_friend,
        &|h| toggle_use(h),
        Some("Start download"),
    );
    shots(
        &dir,
        "reuse-not-enough-space",
        &make_friend,
        &|h| {
            toggle_use(h);
            if let DlStage::Ready(prep) = &mut h.state_mut().download.flow.stage {
                prep.free = Some(prep.need.required / 2);
            }
        },
        Some("Not enough space to download"),
    );
    shots(
        &dir,
        "reuse-fell-back",
        &make_friend,
        &|h| {
            toggle_use(h);
            // As if the earlier download were removed before the start (put back after).
            let index = p.earlier.join("index.bin");
            let kept = fs::read(&index).unwrap();
            fs::remove_file(&index).unwrap();
            click(h, "Start download");
            fs::write(&index, kept).unwrap();
        },
        Some("Start download"),
    );
    let installs = std::cell::Cell::new(0);
    let make_review = |size, theme| {
        let mut h = harness_with(App::new(env(&rb, None)), size, theme);
        h.run_steps(2);
        h.state_mut().go(Screen::Install);
        h.state_mut().install.set_store(&p.earlier);
        h.state_mut().install.after_reuse = true;
        h.state_mut().install.set_dest(&p.dest);
        frames_until(&mut h, 60, "the install checks", |a| !a.install.working());
        h.run_steps(4);
        h
    };
    shots(
        &dir,
        "reuse-install-review",
        &make_review,
        &|_| {},
        Some("Install now"),
    );
    shots(
        &dir,
        "reuse-delete-question",
        &make_review,
        &|h| {
            installs.set(installs.get() + 1);
            let dest = rb.join(format!("Installed {}", installs.get()));
            h.state_mut().install.set_dest(&dest);
            frames_until(h, 60, "the install checks", |a| !a.install.working());
            h.run_steps(2);
            click(h, "Install now");
            frames_until(h, 120, "the install", |a| !a.install.running());
            h.run_steps(2);
            click(h, "Delete downloaded copy…");
        },
        None,
    );
}
