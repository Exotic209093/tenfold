//! Settings: the choices that apply on this PC, in one card (Appearance, Downloads,
//! Sharing, Notifications, and Advanced settings folded away).
//!
//! Closed choices (radio buttons, checkboxes) are saved as soon as they change. Text
//! fields apply with their named Apply button or Enter; Escape puts the value in use
//! back; a value that is not valid stays in the field beside its error while the value
//! in use is kept. Every change goes through the validating setters of
//! [`crate::settings::Preferences`]; the app then applies it to running work and saves
//! it through the one settings writer.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use eframe::egui::{self, Key, RichText, Ui};

use super::limit::{Direction, LimitEditor};
use super::theme::{palette, semibold, size};
use super::widgets::{self, Look};
use crate::drafts::{parse_connections, FOLDER_ERROR};
use crate::icons::Icon;
use crate::settings::{Appearance, Preferences};

/// What a dialog was opened for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Folder,
    Helper,
}

/// What the Settings screen needs to know about this PC.
pub struct Context<'a> {
    /// The standard download folder (`Downloads\tenfold`, or the test override).
    pub standard_folder: &'a Path,
    /// The `cloudflared` found without a setting, if any.
    pub found_helper: Option<&'a Path>,
    /// Native dialogs (off in tests).
    pub dialogs: bool,
}

pub struct SettingsScreen {
    folder: String,
    folder_error: Option<&'static str>,
    /// The folder setting the draft was last filled from.
    folder_shown: Option<Option<PathBuf>>,
    connections: String,
    connections_error: Option<&'static str>,
    connections_shown: Option<u32>,
    helper_error: Option<String>,
    pub download_limit: LimitEditor,
    pub upload_limit: LimitEditor,
    dialog: Option<(Pick, Receiver<Option<PathBuf>>)>,
}

impl SettingsScreen {
    pub fn new(prefs: &Preferences) -> Self {
        Self {
            folder: String::new(),
            folder_error: None,
            folder_shown: None,
            connections: String::new(),
            connections_error: None,
            connections_shown: None,
            helper_error: None,
            download_limit: LimitEditor::new(
                Direction::Download,
                "settings",
                prefs.download_limit_kib,
            ),
            upload_limit: LimitEditor::new(Direction::Upload, "settings", prefs.upload_limit_kib),
            dialog: None,
        }
    }

    /// A folder was chosen for new downloads (from the dialog; tests call it directly).
    pub fn picked_folder(&mut self, prefs: &mut Preferences, dir: &Path) {
        self.folder = dir.display().to_string();
        self.apply_folder(prefs);
    }

    /// A program was chosen as the internet sharing helper (from the dialog; tests call
    /// it directly). It is checked, never run.
    pub fn picked_helper(&mut self, prefs: &mut Preferences, exe: &Path) {
        self.helper_error = prefs
            .set_cloudflared(Some(exe.to_path_buf()))
            .err()
            .map(|_| "Choose cloudflared.exe or use Find automatically.".to_string());
    }

    fn apply_folder(&mut self, prefs: &mut Preferences) {
        let t = self.folder.trim().trim_matches('"');
        if t.is_empty() {
            self.folder_error = Some(FOLDER_ERROR);
            return;
        }
        match prefs.set_download_folder(Some(PathBuf::from(t))) {
            Ok(()) => self.folder_error = None,
            Err(_) => self.folder_error = Some(FOLDER_ERROR),
        }
    }

    fn apply_connections(&mut self, prefs: &mut Preferences) {
        match parse_connections(&self.connections) {
            Ok(n) => {
                // In range, so the setter accepts it.
                self.connections_error = prefs
                    .set_connections(n)
                    .err()
                    .map(|_| crate::drafts::CONNECTIONS_ERROR);
                self.connections = n.to_string();
            }
            Err(e) => self.connections_error = Some(e),
        }
    }

    fn open_dialog(&mut self, pick: Pick, start: &str, dialogs: bool) {
        if !dialogs || self.dialog.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let start = PathBuf::from(start.trim());
        let spawned = std::thread::Builder::new()
            .name("settings-dialog".into())
            .spawn(move || {
                let mut d = rfd::FileDialog::new();
                let dir = if start.is_dir() {
                    Some(start.as_path())
                } else {
                    start.parent().filter(|p| p.is_dir())
                };
                if let Some(dir) = dir {
                    d = d.set_directory(dir);
                }
                let chosen = match pick {
                    Pick::Folder => d.set_title("Default download folder").pick_folder(),
                    Pick::Helper => d
                        .set_title("Choose cloudflared.exe")
                        .add_filter("cloudflared.exe", &["exe"])
                        .pick_file(),
                };
                let _ = tx.send(chosen);
            });
        if spawned.is_ok() {
            self.dialog = Some((pick, rx));
        }
    }

    /// A dialog is open.
    pub fn busy(&self) -> bool {
        self.dialog.is_some()
    }

    fn poll_dialog(&mut self, prefs: &mut Preferences) {
        let Some((pick, rx)) = &self.dialog else {
            return;
        };
        let pick = *pick;
        match rx.try_recv() {
            Ok(chosen) => {
                self.dialog = None;
                match (pick, chosen) {
                    (Pick::Folder, Some(dir)) => self.picked_folder(prefs, &dir),
                    (Pick::Helper, Some(exe)) => self.picked_helper(prefs, &exe),
                    (_, None) => {}
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => self.dialog = None,
        }
    }

    /// Draw. Changes go straight into `prefs` through its setters.
    pub fn show(&mut self, ui: &mut Ui, prefs: &mut Preferences, cx: &Context) {
        self.poll_dialog(prefs);
        // Drafts follow the values in use unless they are being corrected.
        if self.folder_shown.as_ref() != Some(&prefs.download_folder) {
            self.folder = prefs
                .download_folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.folder_error = None;
            self.folder_shown = Some(prefs.download_folder.clone());
        }
        if self.connections_shown != Some(prefs.connections) {
            self.connections = prefs.connections.to_string();
            self.connections_error = None;
            self.connections_shown = Some(prefs.connections);
        }
        self.download_limit.sync(prefs.download_limit_kib);
        self.upload_limit.sync(prefs.upload_limit_kib);

        widgets::header(ui, "Settings", "These choices apply on this PC.");
        widgets::card(ui, |ui| {
            // Appearance.
            widgets::section(ui, "Appearance");
            help(ui, "Follow Windows changes with your PC's colour mode.");
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                for (a, label) in [
                    (Appearance::System, "Follow Windows"),
                    (Appearance::Light, "Light"),
                    (Appearance::Dark, "Dark"),
                ] {
                    ui.radio_value(
                        &mut prefs.appearance,
                        a,
                        RichText::new(label).color(palette(ui).text),
                    );
                }
            });

            divider(ui);
            widgets::section(ui, "Downloads");
            ui.add_space(4.0);
            self.folder_ui(ui, prefs, cx);
            ui.add_space(widgets::GAP);
            title(ui, Direction::Download.title());
            help(ui, "Leave some speed for other apps.");
            self.download_limit.show(ui);
            if let Some(c) = self.download_limit.take_change() {
                // Values from the editor are in range: the setter accepts them.
                let _ = prefs.set_download_limit_kib(c);
            }
            helper_note(ui, "Applies now and to later downloads.");
            ui.add_space(widgets::GAP);
            check(
                ui,
                &mut prefs.keep_awake_downloading,
                "Keep this PC awake while downloading",
                "The screen can still turn off.",
                "From the next download you start or resume.",
            );

            divider(ui);
            widgets::section(ui, "Sharing");
            ui.add_space(4.0);
            title(ui, Direction::Upload.title());
            help(ui, "Limit how fast you send files to everyone combined.");
            self.upload_limit.show(ui);
            if let Some(c) = self.upload_limit.take_change() {
                let _ = prefs.set_upload_limit_kib(c);
            }
            helper_note(ui, "Applies now and to later shares.");
            ui.add_space(widgets::GAP);
            check(
                ui,
                &mut prefs.keep_awake_sharing,
                "Keep this PC awake while sharing",
                "If this PC sleeps, your friend loses the connection.",
                "From the next time you share.",
            );

            divider(ui);
            widgets::section(ui, "Notifications");
            ui.add_space(4.0);
            check(
                ui,
                &mut prefs.notify_when_done,
                "Flash the taskbar when a long job finishes",
                "After a minute or more, only while you're in another window.",
                "",
            );

            divider(ui);
            widgets::disclosure(ui, "settings-advanced", "Advanced settings", None, |ui| {
                ui.add_space(4.0);
                self.connections_ui(ui, prefs);
                ui.add_space(widgets::GAP);
                self.helper_ui(ui, prefs, cx);
            });
        });
    }

    fn folder_ui(&mut self, ui: &mut Ui, prefs: &mut Preferences, cx: &Context) {
        let p = palette(ui);
        let l = title(ui, "Default download folder");
        help(
            ui,
            "New downloads get their own folder here. Existing files stay where they are.",
        );
        let r = ui
            .add(
                widgets::field_edit(
                    &mut self.folder,
                    "Leave empty for the standard folder",
                    ui.available_width(),
                )
                .id(egui::Id::unique("settings-download-folder")),
            )
            .labelled_by(l.id);
        if r.changed() {
            self.folder_error = None;
        }
        if (r.has_focus() || r.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.folder_shown = None;
        }
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if let Some(e) = self.folder_error {
            ui.add(egui::Label::new(RichText::new(e).color(p.danger)).wrap());
        }
        let mut apply = enter;
        widgets::actions(ui, |ui| {
            if widgets::action(
                ui,
                Look::Secondary,
                "Browse for download folder",
                Some(Icon::Folder),
                None,
                cx.dialogs && self.dialog.is_none(),
            )
            .clicked()
            {
                let start = if self.folder.trim().is_empty() {
                    cx.standard_folder.display().to_string()
                } else {
                    self.folder.clone()
                };
                self.open_dialog(Pick::Folder, &start, cx.dialogs);
            }
            if widgets::secondary(ui, "Apply download folder", true) {
                apply = true;
            }
            if widgets::secondary(
                ui,
                "Use standard folder",
                prefs.download_folder.is_some() || !self.folder.trim().is_empty(),
            ) {
                // Clearing goes back to the default: always valid.
                let _ = prefs.set_download_folder(None);
                self.folder_shown = None;
                self.folder_error = None;
                apply = false;
            }
        });
        if apply {
            if self.folder.trim().is_empty() {
                let _ = prefs.set_download_folder(None);
                self.folder_error = None;
            } else {
                self.apply_folder(prefs);
            }
        }
        let resolved = prefs.download_base(cx.standard_folder.to_path_buf());
        ui.add(
            egui::Label::new(
                RichText::new(format!("New downloads go in {}", resolved.display()))
                    .size(size::HELPER)
                    .color(p.text2),
            )
            .wrap()
            .selectable(true),
        );
        helper_note(ui, "Used from the next link you check.");
    }

    fn connections_ui(&mut self, ui: &mut Ui, prefs: &mut Preferences) {
        let p = palette(ui);
        let l = title(ui, "Download connections");
        help(ui, "Try 1 if your connection keeps dropping.");
        let mut apply = false;
        ui.horizontal_wrapped(|ui| {
            let r = ui
                .add(
                    widgets::field_edit(&mut self.connections, "2", 80.0)
                        .id(egui::Id::unique("settings-connections")),
                )
                .labelled_by(l.id);
            if r.changed() {
                self.connections_error = None;
            }
            if (r.has_focus() || r.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.connections_shown = None;
            }
            apply = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if widgets::secondary(ui, "Apply connections", true) {
                apply = true;
            }
        });
        if apply {
            self.apply_connections(prefs);
        }
        if let Some(e) = self.connections_error {
            ui.add(egui::Label::new(RichText::new(e).color(p.danger)).wrap());
        }
        helper_note(
            ui,
            "How many parts tenfold downloads at once. From the next download you start or resume.",
        );
    }

    fn helper_ui(&mut self, ui: &mut Ui, prefs: &mut Preferences, cx: &Context) {
        let p = palette(ui);
        title(ui, "Internet sharing helper");
        help(
            ui,
            "Choose cloudflared.exe only if tenfold can't find it. Only choose a program you trust.",
        );
        let (what, path) = match &prefs.cloudflared {
            Some(exe) => ("Chosen", exe.display().to_string()),
            None => match cx.found_helper {
                Some(f) => ("Find automatically · found", f.display().to_string()),
                None => (
                    "Find automatically",
                    "tenfold couldn't find cloudflared.exe on this PC.".to_string(),
                ),
            },
        };
        widgets::inset(ui, |ui| {
            widgets::inset_note(ui, what, false);
            ui.add(
                egui::Label::new(RichText::new(path).font(semibold(size::BODY)).color(p.text))
                    .wrap()
                    .selectable(true),
            );
        });
        if let Some(e) = &self.helper_error {
            ui.add(egui::Label::new(RichText::new(e).color(p.danger)).wrap());
        }
        widgets::actions(ui, |ui| {
            if widgets::secondary(
                ui,
                "Choose cloudflared.exe",
                cx.dialogs && self.dialog.is_none(),
            ) {
                let start = prefs
                    .cloudflared
                    .as_ref()
                    .or(cx.found_helper.map(Path::to_path_buf).as_ref())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                self.open_dialog(Pick::Helper, &start, cx.dialogs);
            }
            if widgets::secondary(ui, "Find automatically", prefs.cloudflared.is_some()) {
                let _ = prefs.set_cloudflared(None);
                self.helper_error = None;
            }
        });
        helper_note(ui, "Used the next time you share over the internet.");
    }
}

/// A setting's name.
fn title(ui: &mut Ui, text: &str) -> egui::Response {
    let p = palette(ui);
    ui.label(RichText::new(text).font(semibold(size::BODY)).color(p.text))
}

/// A setting's explanation.
fn help(ui: &mut Ui, text: &str) {
    let p = palette(ui);
    ui.add(egui::Label::new(RichText::new(text).color(p.text2)).wrap());
}

/// When a setting takes effect (smaller, muted).
fn helper_note(ui: &mut Ui, text: &str) {
    let p = palette(ui);
    ui.add(egui::Label::new(RichText::new(text).size(size::HELPER).color(p.muted)).wrap());
}

/// A checkbox setting with its explanation and when it takes effect under it.
fn check(ui: &mut Ui, value: &mut bool, label: &str, about: &str, when: &str) {
    let p = palette(ui);
    ui.checkbox(
        value,
        RichText::new(label)
            .font(semibold(size::BODY))
            .color(p.text),
    );
    ui.horizontal_top(|ui| {
        ui.add_space(26.0);
        ui.vertical(|ui| {
            help(ui, about);
            if !when.is_empty() {
                helper_note(ui, when);
            }
        });
    });
}

/// The rule between groups.
fn divider(ui: &mut Ui) {
    ui.add_space(widgets::SMALL_GAP);
    ui.separator();
    ui.add_space(widgets::SMALL_GAP);
}
