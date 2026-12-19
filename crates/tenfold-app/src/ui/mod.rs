//! The window (egui through eframe, drawn with wgpu on Direct3D 12).
//!
//! [`App::show`] draws one frame into a [`egui::Ui`]: the real window calls it from
//! eframe, the headless tests from `egui_kittest`. Every long operation runs in a
//! [`crate::job::Job`]; a frame only reads progress and polls for results, and asks to
//! be drawn again shortly while anything runs.
//!
//! The window is a navigation (a sidebar, or a menu at the top when narrow) and one
//! screen in a centred column. Home offers the two everyday tasks; the five working
//! screens stay reachable directly, and their work goes on while another is shown.

mod download;
mod install;
mod library;
mod limit;
mod pack;
mod prefs;
mod settings;
mod share;
mod startup;
pub mod theme;
mod update;
mod verify;
pub mod widgets;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use eframe::egui::{
    self, vec2, Align, CornerRadius, Frame, Layout, Margin, RichText, Ui, ViewportCommand,
};

use crate::icons::Icon;
use crate::library::Opening;
use crate::settings::{SaveWarning, Settings, SettingsFile};

pub use download::DownloadScreen;
pub use install::InstallScreen;
pub use library::LibraryScreen;
pub use pack::PackScreen;
pub use settings::SettingsScreen;
pub use share::ShareScreen;
use theme::{palette, semibold, size};
pub use update::UpdateScreen;
pub use verify::VerifyScreen;
use widgets::{Look, Picker};

/// The licences of what the app embeds (fonts, icons), shown under About.
pub const NOTICES: &str = include_str!("../../THIRD-PARTY-NOTICES.md");

/// Where the app finds things, so tests can point it at temporary folders.
#[derive(Clone, Debug)]
pub struct Env {
    /// Settings file; None to keep settings in memory only.
    pub settings_path: Option<PathBuf>,
    /// Steam's folder; None if Steam is not installed.
    pub steam_root: Option<PathBuf>,
    /// The `cloudflared` program; None if not installed.
    pub cloudflared: Option<PathBuf>,
    /// Where downloads go by default.
    pub download_base: PathBuf,
    /// Native folder dialogs (off in tests).
    pub dialogs: bool,
}

impl Env {
    /// The real environment of this PC and user. For trying the app out without
    /// touching the user's own settings or Steam library, `TENFOLD_APP_SETTINGS` (a
    /// settings file), `TENFOLD_APP_STEAM` (a Steam folder, or `none`) and
    /// `TENFOLD_APP_DOWNLOADS` (the default download folder) override what is found.
    pub fn detect() -> Self {
        let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let steam_root = match var("TENFOLD_APP_STEAM") {
            Some(v) if v == "none" => None,
            Some(v) => Some(PathBuf::from(v)),
            None => crate::steam::steam_root(),
        };
        Self {
            settings_path: var("TENFOLD_APP_SETTINGS")
                .map(PathBuf::from)
                .or_else(crate::settings::default_path),
            steam_root,
            cloudflared: crate::tunnel::find_cloudflared(),
            download_base: var("TENFOLD_APP_DOWNLOADS")
                .map(PathBuf::from)
                .unwrap_or_else(crate::download::default_base_dir),
            dialogs: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Screen {
    Home,
    Library,
    Download,
    Install,
    /// Prepare (pack) a game.
    Pack,
    Share,
    /// Check files (verify a store).
    Verify,
    Settings,
    /// Update a prepared copy after a game patch: part of Prepare, entered from the
    /// Library, not in the navigation.
    Update,
}

impl Screen {
    /// The name in the navigation (also its accessible name).
    pub fn label(self) -> &'static str {
        match self {
            Screen::Home => "Home",
            Screen::Library => "Library",
            Screen::Download => "Download",
            Screen::Install => "Install",
            Screen::Pack | Screen::Update => "Prepare",
            Screen::Share => "Share",
            Screen::Verify => "Check files",
            Screen::Settings => "Settings",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Screen::Home => Icon::Home,
            Screen::Library => Icon::Books,
            Screen::Download => Icon::Download,
            Screen::Install => Icon::FolderDown,
            Screen::Pack | Screen::Update => Icon::Package,
            Screen::Share => Icon::Share,
            Screen::Verify => Icon::FileCheck,
            Screen::Settings => Icon::Settings,
        }
    }

    /// The navigation entry that stands for this screen.
    fn place(self) -> Screen {
        match self {
            Screen::Update => Screen::Pack,
            s => s,
        }
    }
}

/// The navigation, in groups.
const GROUPS: [(Option<&str>, &[Screen]); 4] = [
    (None, &[Screen::Home, Screen::Library]),
    (Some("Get a game"), &[Screen::Download, Screen::Install]),
    (Some("Share a game"), &[Screen::Pack, Screen::Share]),
    (Some("Tools"), &[Screen::Verify, Screen::Settings]),
];

/// Below this width the sidebar becomes a menu at the top.
const NARROW: f32 = 800.0;
/// The inside width of that menu.
const MENU_WIDTH: f32 = 280.0;

/// The whole app.
pub struct App {
    pub screen: Screen,
    pub env: Env,
    pub settings: Settings,
    pub picker: Picker,
    pub download: DownloadScreen,
    pub install: InstallScreen,
    pub pack: PackScreen,
    pub share: ShareScreen,
    pub verify: VerifyScreen,
    pub settings_screen: SettingsScreen,
    pub library: LibraryScreen,
    pub update: UpdateScreen,
    /// The folder the Library last asked Explorer to show.
    opened_folder: Option<PathBuf>,
    /// Settings as last saved, to save only on change.
    saved: Settings,
    /// The preferences last put to work (see `apply_prefs`).
    applied: crate::settings::Preferences,
    /// The `cloudflared` found on this PC without a setting.
    found_helper: Option<PathBuf>,
    /// The taskbar button (the real window only), whether it was tried, and the
    /// finish flash's job timer.
    taskbar: Option<crate::win_taskbar::Taskbar>,
    taskbar_tried: bool,
    watch: crate::attention::FinishWatch,
    /// The one writer of the settings file.
    file: SettingsFile,
    /// What the saved settings say to pick up (first screen, Home's line).
    opening: Opening,
    /// Which record hooks have fired.
    seen: startup::Seen,
    /// The screen the window opened on, and whether another has been shown since.
    first_screen: Screen,
    left_first: bool,
    /// The settings panel's technical details are open.
    notice_detail: bool,
    styled: bool,
    /// The user asked to close while something runs: asking whether to.
    confirm_close: bool,
    /// Closing was confirmed.
    closing: bool,
    /// The About box is open.
    about: bool,
    /// Screen and state drawn last frame (a change scrolls back to the top, once).
    shown: Option<(Screen, u8)>,
}

impl App {
    pub fn new(env: Env) -> Self {
        // An unfinished download first; else an unfinished install (for review) or a
        // download waiting to be installed; else Home (also after a finished install).
        let start = startup::start(env.settings_path.clone());
        let mut download = DownloadScreen::new(env.download_base.clone());
        let mut install = InstallScreen::default();
        startup::prepare_screens(
            &start,
            env.download_base.clone(),
            &mut download,
            &mut install,
        );
        let startup::Start {
            file,
            settings,
            opening,
            screen,
        } = start;
        let mut env = env;
        let found_helper = env.cloudflared.take();
        env.cloudflared = prefs::helper_in_use(&settings.prefs, found_helper.clone());
        let mut share = ShareScreen::new(env.cloudflared.is_some());
        if let Some(s) = &settings.packed_store {
            share.store = s.display().to_string();
        }
        let pack = PackScreen::new(settings.preset);
        let picker = Picker::new(env.dialogs);
        Self {
            screen,
            settings_screen: SettingsScreen::new(&settings.prefs),
            library: LibraryScreen::new(),
            update: UpdateScreen::default(),
            opened_folder: None,
            saved: settings.clone(),
            applied: crate::settings::Preferences::default(),
            found_helper,
            taskbar: None,
            taskbar_tried: false,
            watch: crate::attention::FinishWatch::default(),
            file,
            opening,
            seen: startup::Seen::default(),
            first_screen: screen,
            left_first: false,
            notice_detail: false,
            settings,
            env,
            picker,
            download,
            install,
            pack,
            share,
            verify: VerifyScreen::default(),
            styled: false,
            confirm_close: false,
            closing: false,
            about: false,
            shown: None,
        }
    }

    /// What closing now would interrupt: one sentence per operation (empty if nothing).
    pub fn busy(&self) -> Vec<&'static str> {
        let mut why = Vec::new();
        if let Some(note) = self.download.close_note() {
            why.push(if self.remembers() {
                note
            } else {
                "Your download will stop. tenfold can't remember it, so paste the link again next time."
            });
        }
        if self.share.active() {
            why.push("Your link will stop working. You'll need to send a new one next time.");
        }
        if self.install.running() {
            why.push("Installation will stop. Continue later to reuse matching files.");
        }
        if self.pack.running() {
            why.push("Preparation will stop and the unfinished copy will be removed.");
        }
        if self.verify.running() {
            why.push("The check will stop. You'll need to run it again.");
        }
        if self.update.running() {
            why.push(
                "The update will stop. The copy stays as it was unless it was already finishing.",
            );
        }
        why
    }

    /// The window was asked to close: ask first if something runs. Returns true when
    /// the close is to be held back.
    pub fn ask_to_close(&mut self) -> bool {
        if self.closing {
            return false;
        }
        // Unsaved changes: one more try, and say so if it fails too.
        if matches!(self.file.warning(), Some(SaveWarning::SaveFailed { .. })) {
            self.retry_saving();
        }
        let unsaved = matches!(self.file.warning(), Some(SaveWarning::SaveFailed { .. }));
        if self.busy().is_empty() && !unsaved {
            return false;
        }
        self.confirm_close = true;
        true
    }

    /// The close confirmation is showing.
    pub fn confirming_close(&self) -> bool {
        self.confirm_close
    }

    /// Draw one frame.
    pub fn show(&mut self, ui: &mut Ui) {
        if !self.styled {
            theme::install(ui.ctx());
            self.styled = true;
        }
        self.tick();
        self.apply_prefs(ui.ctx());
        let p = palette(ui);
        let width = ui.available_width();

        if width >= NARROW {
            egui::Panel::left("nav")
                .resizable(false)
                .exact_size(192.0)
                .show_separator_line(true)
                .frame(Frame::new().fill(p.card).inner_margin(Margin::same(16)))
                .show(ui, |ui| self.nav(ui));
        } else {
            egui::Panel::top("nav-top")
                .resizable(false)
                .show_separator_line(true)
                .frame(
                    Frame::new()
                        .fill(p.card)
                        .inner_margin(Margin::symmetric(12, 8)),
                )
                .show(ui, |ui| self.top_nav(ui));
        }
        let tall = ui.available_height() >= 800.0;
        let pad = if width >= 960.0 {
            32.0
        } else if width >= 600.0 {
            20.0
        } else {
            12.0
        };
        let shown = (self.screen, self.state());
        let reset = self.shown != Some(shown);
        self.shown = Some(shown);
        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.canvas))
            .show(ui, |ui| {
                let mut area = egui::ScrollArea::vertical()
                    .id_salt(("screen", self.screen))
                    .auto_shrink(false);
                if reset {
                    area = area.vertical_scroll_offset(0.0);
                }
                area.show(ui, |ui| {
                    let avail = ui.available_width();
                    let col = (avail - 2.0 * pad).clamp(0.0, 760.0);
                    let left = ((avail - col) / 2.0).max(0.0);
                    // A large window gives Home more room above.
                    let top = if self.screen == Screen::Home && width >= 1200.0 && tall {
                        48.0
                    } else {
                        pad.min(28.0)
                    };
                    ui.add_space(top);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(left);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.set_width(col);
                            self.settings_notice(ui);
                            self.screen_ui(ui);
                        });
                    });
                    ui.add_space(32.0);
                    // egui doesn't scroll to a widget that Tab moves the keyboard to:
                    // bring one below or above the window into view (screen widgets
                    // only). Only on Tab: `read_response` runs the widget's
                    // interaction again, which after a click would drop focus a
                    // dialog has just requested.
                    let tabbed = ui.input(|i| i.key_pressed(egui::Key::Tab));
                    let gained = tabbed
                        .then(|| ui.ctx().memory(|m| m.focused()))
                        .flatten()
                        .and_then(|id| ui.ctx().read_response(id))
                        .filter(|r| r.gained_focus() && ui.min_rect().contains_rect(r.rect));
                    if let Some(r) = gained {
                        ui.scroll_to_rect(r.rect, None);
                    }
                });
            });

        if self.confirm_close {
            self.close_dialog(ui.ctx());
        }
        if self.about {
            self.about_dialog(ui.ctx());
        }
        self.take_limit_changes();
        self.apply_prefs(ui.ctx());
        self.save_settings();
        // Keep drawing while anything moves (progress, retry countdowns, dialogs).
        if !self.busy().is_empty()
            || self.working()
            || self.picker.busy()
            || self.settings_screen.busy()
            || self.library.refreshing()
        {
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
    }

    fn screen_ui(&mut self, ui: &mut Ui) {
        match self.screen {
            Screen::Home => self.home_ui(ui),
            Screen::Library => self.library_ui(ui),
            Screen::Download => self.download_ui(ui),
            Screen::Install => self.install_ui(ui),
            Screen::Pack => self.pack_ui(ui),
            Screen::Share => {
                let here = self.prepared_here();
                self.share.show(ui, &mut self.picker, &self.env, here);
            }
            Screen::Verify => {
                if let Some(s) = self.verify.show(ui, &mut self.picker) {
                    self.go(s);
                }
            }
            Screen::Settings => self.settings_ui(ui),
            Screen::Update => self.update_ui(ui),
        }
    }

    /// A number for the state of the screen shown, so a change scrolls to the top.
    fn state(&self) -> u8 {
        match self.screen {
            Screen::Home => 0,
            Screen::Download => self.download.state(),
            Screen::Install => self.install.state(),
            Screen::Pack => self.pack.state(),
            Screen::Share => self.share.state(),
            Screen::Verify => self.verify.state(),
            Screen::Update => self.update.state(),
            Screen::Settings | Screen::Library => 0,
        }
    }

    /// Show `s` (work elsewhere goes on).
    pub fn go(&mut self, s: Screen) {
        self.screen = s;
        if s == Screen::Download {
            self.download.focus_link = true;
        }
        if s == Screen::Library {
            // A fresh look at the folders on every visit.
            self.library.refresh(&self.settings);
        }
    }

    /// Any background work at all (including short checks).
    pub fn working(&self) -> bool {
        self.download.active()
            || self.install.working()
            || self.pack.working()
            || self.share.working()
            || self.verify.running()
            || self.update.working()
    }

    /// What a screen's work is doing, in a few words, for the navigation; None when
    /// there is nothing to say.
    pub fn status(&self, s: Screen) -> Option<String> {
        match s {
            Screen::Home | Screen::Settings | Screen::Library => None,
            Screen::Download => self.download.status(),
            Screen::Install => self.install.status(),
            // Prepare's entry also tells of an update, which belongs to Prepare.
            Screen::Pack => self.pack.status().or_else(|| self.update.status()),
            Screen::Share => self.share.status(),
            Screen::Verify => self.verify.status(),
            Screen::Update => self.update.status(),
        }
    }

    fn tick(&mut self) {
        self.download.tick();
        self.download.tick_reuse(&self.settings);
        self.settings.download = self.download.flow.pending();
        self.install.tick(&self.env);
        // Install's words for a copy that went into an earlier download's folder come
        // from that download's record (kept across restarts).
        self.install.after_reuse = path_of(&self.install.store)
            .is_some_and(|s| self.settings.download_reused(&s).is_some());
        self.pack.tick();
        self.update.tick();
        self.record_work();
        self.settings.preset = self.pack.preset;
        self.share.tick();
        // Sharing never starts on a copy being updated.
        self.share.held = self
            .update
            .running()
            .then(|| self.update.store().map(PathBuf::from))
            .flatten();
        self.verify.tick();
    }

    fn wordmark(ui: &mut Ui) {
        let p = palette(ui);
        ui.horizontal(|ui| {
            widgets::logo(ui, 26.0);
            ui.label(
                RichText::new("tenfold")
                    .font(semibold(size::WORDMARK))
                    .color(p.text),
            );
        });
    }

    fn nav(&mut self, ui: &mut Ui) {
        let p = palette(ui);
        // A short window scrolls the sidebar (About included) instead of overlapping it.
        let full = ui.available_height();
        egui::ScrollArea::vertical()
            .id_salt("nav-scroll")
            .auto_shrink(false)
            .show(ui, |ui| {
                let top = ui.cursor().top();
                ui.add_space(4.0);
                Self::wordmark(ui);
                ui.add_space(20.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                for (title, screens) in GROUPS {
                    if let Some(t) = title {
                        ui.add_space(14.0);
                        ui.label(RichText::new(t).font(semibold(size::HELPER)).color(p.muted));
                        ui.add_space(4.0);
                    }
                    for &s in screens {
                        let status = self.status(s);
                        if widgets::nav_item(
                            ui,
                            s.icon(),
                            s.label(),
                            self.screen.place() == s,
                            status.as_deref(),
                        )
                        .clicked()
                        {
                            self.go(s);
                        }
                    }
                }
                // About at the bottom when there is room, else right after the list.
                const ABOUT_H: f32 = 32.0;
                let room = full - (ui.cursor().top() - top) - ABOUT_H - 4.0;
                ui.add_space(room.max(16.0));
                let about = widgets::action(ui, Look::Text, "About tenfold", None, None, true);
                if about.gained_focus() {
                    about.scroll_to_me(None);
                }
                if about.clicked() {
                    self.about = true;
                }
            });
    }

    /// The navigation when the window is narrow: the wordmark and a menu of screens
    /// that names the current one.
    fn top_nav(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            Self::wordmark(ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let mut text = format!("Menu · {}", self.screen.label());
                if let Some(s) = self.status(self.screen) {
                    text.push_str(&format!(" · {s}"));
                }
                let button = ui.add(egui::Button::new(RichText::new(text).size(size::NAV)));
                // 280 wide, its right edge under the button's, kept inside the window.
                let popup = egui::Popup::menu(&button)
                    .align(egui::RectAlign::BOTTOM_END)
                    .align_alternatives(&[egui::RectAlign::BOTTOM_START])
                    .gap(4.0);
                popup.show(|ui| {
                    ui.set_width(MENU_WIDTH);
                    let max_h = (ui.ctx().content_rect().height() - 96.0).max(160.0);
                    egui::ScrollArea::vertical()
                        .max_height(max_h)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (_, screens) in GROUPS {
                                for &s in screens {
                                    let status = self.status(s);
                                    if widgets::menu_item(
                                        ui,
                                        s.label(),
                                        self.screen.place() == s,
                                        status.as_deref(),
                                    )
                                    .clicked()
                                    {
                                        self.go(s);
                                        ui.close();
                                    }
                                }
                                ui.separator();
                            }
                            // A row like the screens above it, but a button: it opens a
                            // dialog, it is not a place.
                            let about = widgets::menu_item(ui, "About tenfold", false, None);
                            about.widget_info(|| {
                                egui::WidgetInfo::labeled(egui::Role::Button, true, "About tenfold")
                            });
                            if about.clicked() {
                                self.about = true;
                                ui.close();
                            }
                        });
                });
            });
        });
    }

    /// Home: what would you like to do?
    fn home_ui(&mut self, ui: &mut Ui) {
        let p = palette(ui);
        ui.label(
            RichText::new("What would you like to do?")
                .font(semibold(size::HEADING))
                .color(p.text),
        );
        ui.add_space(16.0);

        // Work under way, paused or needing a look elsewhere, with a way back to it.
        let rows: Vec<(Screen, String, &str)> = [
            (Screen::Download, "Download", "View download"),
            (Screen::Install, "", "View installation"),
            (Screen::Pack, "", "View preparation"),
            (Screen::Update, "", "View update"),
            (Screen::Share, "Sharing", "View link"),
            (Screen::Verify, "", "View check"),
        ]
        .into_iter()
        .filter_map(|(s, what, view)| {
            // One row per job: Prepare's own, and the update's.
            let status = match s {
                Screen::Pack => self.pack.status(),
                s => self.status(s),
            }?;
            let text = if what.is_empty() {
                status
            } else {
                format!("{what} · {status}")
            };
            Some((s, text, view))
        })
        .collect();
        if !rows.is_empty() {
            widgets::card(ui, |ui| {
                widgets::field_label(ui, "Current tasks");
                for (s, text, view) in rows {
                    if activity_row(ui, s.icon(), &text, view) {
                        self.go(s);
                    }
                }
            });
            ui.add_space(16.0);
        }
        self.home_line(ui);

        widgets::card(ui, |ui| {
            let go = choice(
                ui,
                Icon::Download,
                "I have a download link",
                "Paste the link, check the download size, then install the game.",
                |ui| {
                    widgets::action_wide(
                        ui,
                        Look::Primary,
                        "Download a game",
                        None,
                        Some(Icon::ChevronRight),
                        true,
                        CHOICE_ACTION,
                    )
                },
            );
            if go.clicked() {
                self.go(Screen::Download);
            }
        });
        ui.add_space(12.0);
        widgets::card(ui, |ui| {
            let go = choice(
                ui,
                Icon::Package,
                "I want to share a game",
                "Prepare a copy, then keep this PC on while your friend downloads it.",
                |ui| {
                    widgets::action_wide(
                        ui,
                        Look::Secondary,
                        "Prepare a game",
                        None,
                        None,
                        true,
                        CHOICE_ACTION,
                    )
                },
            );
            if go.clicked() {
                self.go(Screen::Pack);
            }
        });
        ui.add_space(20.0 - ui.spacing().item_spacing.y);
        ui.label(
            RichText::new("Already have the files?")
                .font(semibold(size::BODY))
                .color(p.text2),
        );
        ui.add_space(8.0 - ui.spacing().item_spacing.y);
        // One per line, left-aligned, 4 apart.
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            for (label, to) in [
                ("Install a downloaded game", Screen::Install),
                ("Share a prepared game", Screen::Share),
                ("Check a downloaded or prepared copy", Screen::Verify),
            ] {
                if widgets::shortcut(ui, label) {
                    self.go(to);
                }
            }
        });
    }

    fn download_ui(&mut self, ui: &mut Ui) {
        if self.download.show(ui, &mut self.picker) {
            // "Choose install folder" with the downloaded store.
            if let Some(dir) = self.download.flow.finished() {
                self.install.set_store(dir);
            }
            self.go(Screen::Install);
        }
    }

    /// The Install screen's store is the one this app downloaded.
    fn downloaded_here(&self) -> bool {
        let store = path_of(&self.install.store);
        store.is_some()
            && (store.as_deref() == self.settings.downloaded_store.as_deref()
                || store.as_deref() == self.download.flow.finished())
    }

    /// The Share screen's store is the one this app prepared.
    fn prepared_here(&self) -> bool {
        let store = path_of(&self.share.store);
        store.is_some() && store == self.settings.packed_store
    }

    fn install_ui(&mut self, ui: &mut Ui) {
        let here = self.downloaded_here();
        if let Some(s) = self.install.show(ui, &mut self.picker, &self.env, here) {
            self.go(s);
        }
        if let Some(gone) = self.install.take_deleted() {
            if self.settings.downloaded_store.as_ref() == Some(&gone) {
                self.settings.downloaded_store = None;
            }
            // The Download screen no longer offers a store that is gone.
            if self.download.flow.finished() == Some(gone.as_path()) {
                self.download.flow.reset();
            }
        }
    }

    fn pack_ui(&mut self, ui: &mut Ui) {
        if let Some(store) = self.pack.show(ui, &mut self.picker) {
            self.share.store = store.display().to_string();
            self.go(Screen::Share);
        }
    }

    fn update_ui(&mut self, ui: &mut Ui) {
        let blocked = self.update.store().and_then(|store| {
            let same = |p: Option<PathBuf>| p.is_some_and(|p| crate::library::same_path(&p, store));
            if self.share.working() && same(path_of(&self.share.store)) {
                Some(update::Blocked::Sharing)
            } else if self.in_use().uses(store) {
                Some(update::Blocked::InUse)
            } else {
                None
            }
        });
        let Some(go) = self.update.show(ui, blocked) else {
            return;
        };
        match go {
            update::Go::Share(store) => {
                if !self.share.working() {
                    self.share.store = store.display().to_string();
                }
                self.go(Screen::Share);
            }
            update::Go::ToShare => self.go(Screen::Share),
            update::Go::PrepareNew {
                src,
                rules,
                store,
                preset,
            } => {
                self.pack.new_copy(src, rules, store, preset);
                self.go(Screen::Pack);
            }
            update::Go::Library => self.go(Screen::Library),
        }
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        let why = self.busy();
        let r = egui::Modal::new(egui::Id::unique("confirm-close"))
            .frame(widgets::dialog_frame(ctx))
            .show(ctx, |ui| {
                let p = palette(ui);
                ui.set_width(440.0_f32.min(ctx.content_rect().width() - 64.0));
                ui.label(
                    RichText::new("Close tenfold?")
                        .font(semibold(size::RESULT))
                        .color(p.text),
                );
                ui.add_space(8.0);
                if why.is_empty() {
                    widgets::body2(ui, "All work has finished.");
                }
                if matches!(self.file.warning(), Some(SaveWarning::SaveFailed { .. })) {
                    ui.horizontal_top(|ui| {
                        widgets::icon(ui, Icon::AlertTriangle, 18.0, p.warning);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Your latest changes couldn't be saved. tenfold won't \
                                     remember them after closing.",
                                )
                                .color(p.text),
                            )
                            .wrap(),
                        );
                    });
                }
                for w in &why {
                    ui.horizontal_top(|ui| {
                        widgets::icon(ui, Icon::AlertTriangle, 18.0, p.warning);
                        ui.add(egui::Label::new(RichText::new(*w).color(p.text)).wrap());
                    });
                }
                ui.add_space(16.0);
                widgets::actions(ui, |ui| {
                    let mut choice = None;
                    if widgets::primary(ui, "Keep tenfold open", true) {
                        choice = Some(false);
                    }
                    if widgets::secondary(ui, "Close tenfold", true) {
                        choice = Some(true);
                    }
                    choice
                })
            });
        match r.inner {
            Some(true) => {
                self.confirm_close = false;
                self.closing = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Some(false) => self.confirm_close = false,
            None if r.should_close() => self.confirm_close = false,
            None => {}
        }
    }

    fn about_dialog(&mut self, ctx: &egui::Context) {
        let r = egui::Modal::new(egui::Id::unique("about"))
            .frame(widgets::dialog_frame(ctx))
            .show(ctx, |ui| {
                let p = palette(ui);
                ui.set_width(520.0_f32.min(ctx.content_rect().width() - 64.0));
                Self::wordmark(ui);
                ui.add_space(4.0);
                widgets::body2(
                    ui,
                    format!(
                        "Version {}. Share a game you own with a friend, straight from your PC.",
                        env!("CARGO_PKG_VERSION")
                    ),
                );
                ui.add_space(8.0);
                widgets::disclosure(ui, "licences", "Licences", None, |ui| {
                    widgets::helper(
                        ui,
                        "tenfold includes the Source Sans 3 font and Tabler Icons. Their licences:",
                    );
                    egui::ScrollArea::vertical()
                        .max_height(280.0_f32.min(ctx.content_rect().height() * 0.45))
                        .show(ui, |ui| {
                            // The notices file is Markdown: its headings as headings, the
                            // rest as plain paragraphs (the licence texts have no markup).
                            for para in crate::format::paragraphs(NOTICES) {
                                let t = para.trim();
                                if t.is_empty() || t.starts_with("# ") {
                                    continue;
                                }
                                if let Some(h) = t.strip_prefix("## ") {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(h).font(semibold(size::BODY)).color(p.text),
                                    );
                                    continue;
                                }
                                let plain = t.replace("**", "").replace('`', "");
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(plain).size(size::CODE).color(p.text2),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                });
                ui.add_space(12.0);
                widgets::secondary(ui, "Close", true)
            });
        if r.inner || r.should_close() {
            self.about = false;
        }
    }

    /// Stop everything because the window is closing: pause the download (it resumes
    /// next time), stop sharing and the tunnel, stop other work.
    pub fn shut_down(&mut self) {
        let resume = self.download.flow.pending().filter(|p| !p.paused);
        self.download.flow.pause();
        self.share.stop();
        self.install.cancel();
        self.pack.cancel();
        self.verify.cancel();
        self.update.cancel();
        // An update that committed keeps its record, even if the window closes before
        // the file list is written (sharing then asks for Update file list).
        self.record_update_commit();
        // A download running at close resumes by itself next time.
        if resume.is_some() {
            self.settings.download = resume;
        }
        self.save_settings();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        if ui.ctx().input(|i| i.viewport().close_requested()) && self.ask_to_close() {
            ui.ctx().send_viewport_cmd(ViewportCommand::CancelClose);
        }
        self.show(ui);
        self.update_taskbar(ui.ctx(), frame);
    }

    fn on_exit(&mut self) {
        self.shut_down();
    }
}

/// Open the window and run until it is closed.
pub fn run() -> ExitCode {
    // A panic on the window's own thread ends the app: say so in a box, as there is no
    // console. Worker panics are caught and shown as errors on their screen instead.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            crate::win::error_box(
                "tenfold stopped",
                &format!("Something went wrong inside tenfold and it has to close.\n\n{info}"),
            );
        }
        default_hook(info);
    }));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("tenfold")
            .with_inner_size([980.0, 720.0])
            .with_min_inner_size([560.0, 400.0])
            // The title bar and taskbar; the executable's own icon is a resource.
            .with_icon(egui::IconData {
                rgba: crate::mark::rgba(64),
                width: 64,
                height: 64,
            }),
        ..eframe::NativeOptions::default()
    };
    let env = Env::detect();
    let result = eframe::run_native(
        "tenfold",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(env)))),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            crate::win::error_box(
                "tenfold could not start",
                &format!(
                    "The window could not be opened. Updating the graphics driver usually fixes this.\n\n{e}"
                ),
            );
            ExitCode::FAILURE
        }
    }
}

/// The text of a path field as a path, if it names something.
pub fn path_of(text: &str) -> Option<PathBuf> {
    let t = text.trim().trim_matches('"');
    (!t.is_empty()).then(|| PathBuf::from(t))
}

/// The width kept for a Home choice's action.
const CHOICE_ACTION: f32 = 180.0;
/// The Home choice icon tile.
const CHOICE_TILE: f32 = 44.0;
/// Space between a Home choice's columns.
const CHOICE_GAP: f32 = 16.0;

/// A Home choice: icon tile, title and description, and its action. With room (620
/// points) they share one vertically centred row with the action on the right; otherwise
/// the action goes 12 points under the description, in line with its text.
fn choice(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    about: &str,
    action: impl FnOnce(&mut Ui) -> egui::Response,
) -> egui::Response {
    let p = palette(ui);
    let w = ui.available_width();
    let wide = w >= 620.0;
    let text_w = if wide {
        w - CHOICE_TILE - 2.0 * CHOICE_GAP - CHOICE_ACTION
    } else {
        w - CHOICE_TILE - CHOICE_GAP
    };
    // Measured the way the labels lay them out, to centre the row before drawing it.
    let galley = |text: &str, font: egui::FontId| {
        egui::WidgetText::from(RichText::new(text).font(font))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Wrap),
                text_w,
                egui::FontSelection::Default,
            )
            .size()
            .y
    };
    let text_h = galley(title, semibold(size::SECTION))
        + ui.spacing().item_spacing.y
        + galley(about, egui::FontId::proportional(size::BODY));
    let row_h = if wide {
        text_h.max(CHOICE_TILE).max(44.0)
    } else {
        text_h.max(CHOICE_TILE)
    };
    let (row, _) = ui.allocate_exact_size(vec2(w, row_h), egui::Sense::hover());
    let tile = egui::Rect::from_min_size(
        egui::pos2(row.left(), row.center().y - CHOICE_TILE / 2.0),
        vec2(CHOICE_TILE, CHOICE_TILE),
    );
    ui.painter()
        .rect_filled(tile, CornerRadius::same(10), p.inset);
    widgets::paint_icon(ui.painter(), tile.shrink(11.0), icon, p.primary);
    let text_left = tile.right() + CHOICE_GAP;
    let text = egui::Rect::from_min_size(
        egui::pos2(text_left, row.center().y - text_h / 2.0),
        vec2(text_w, text_h),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(text), |ui| {
        widgets::section(ui, title);
        widgets::body2(ui, about);
    });
    if wide {
        let slot =
            egui::Rect::from_min_max(egui::pos2(row.right() - CHOICE_ACTION, row.top()), row.max);
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(slot)
                .layout(Layout::right_to_left(Align::Center)),
            action,
        )
        .inner
    } else {
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(text_left - ui.cursor().left());
            action(ui)
        })
        .inner
    }
}

/// The width kept on the right of a Home activity row for its button.
const ACTIVITY_ACTION: f32 = 156.0;

/// A row of Home's current tasks: icon, what it is doing (wrapping), and the way to
/// it in a 156-point slot on the right, 12 apart, at least 44 high. Returns true when
/// the button was clicked.
fn activity_row(ui: &mut Ui, icon: Icon, text: &str, view: &str) -> bool {
    let p = palette(ui);
    let w = ui.available_width();
    ui.allocate_ui_with_layout(vec2(w, 44.0), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.set_min_height(44.0);
        widgets::icon(ui, icon, 20.0, p.primary);
        let text_w = (ui.available_width() - 12.0 - ACTIVITY_ACTION).max(80.0);
        // Lay the text out first so its block has a known height and the row
        // centres it beside the icon, on one line or several.
        let galley = egui::WidgetText::from(RichText::new(text).color(p.text)).into_galley(
            ui,
            Some(egui::TextWrapMode::Wrap),
            text_w,
            egui::TextStyle::Body,
        );
        let text_h = galley.size().y;
        ui.allocate_ui_with_layout(vec2(text_w, text_h), Layout::top_down(Align::Min), |ui| {
            ui.set_width(text_w);
            ui.add(egui::Label::new(galley));
        });
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 44.0),
            Layout::right_to_left(Align::Center),
            |ui| widgets::secondary(ui, view, true),
        )
        .inner
    })
    .inner
}
