//! What the window remembers between runs: the first screen and Home's line from
//! [`crate::library::opening`], the record hooks called as work starts and finishes,
//! and the status panel for the settings file (corrupt, partly reset, unreadable, or a
//! save that failed). Every save goes through the one [`crate::settings::SettingsFile`].

use std::path::{Path, PathBuf};

use eframe::egui::{self, Align, Layout, RichText, Ui};

use super::download::DownloadScreen;
use super::install::InstallScreen;
use super::pack::{Made, StartedPlan};
use super::theme::{palette, semibold, size};
use super::widgets::{self, Tone};
use super::{path_of, App, Screen};
use crate::icons::Icon;
use crate::job::Op;
use crate::library::{self, Opening};
use crate::settings::{friendly_name, LoadProblem, SaveWarning, Settings, SettingsFile};
use tenfold_share::lineage::manifest_copy_id;

/// Which hooks have fired for the work seen so far (so each fires once).
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// The download folder last seen running (cleared when it stops).
    running_download: Option<PathBuf>,
    /// The finished download last seen.
    finished_download: Option<PathBuf>,
    /// The finished install was recorded.
    installed: bool,
}

/// The settings file opened and the first screen decided: what [`App::new`] starts
/// from.
pub(super) struct Start {
    pub file: SettingsFile,
    pub settings: Settings,
    pub opening: Opening,
    pub screen: Screen,
}

pub(super) fn start(path: Option<PathBuf>) -> Start {
    let (file, settings) = SettingsFile::open(path);
    let opening = library::opening(&settings);
    let screen = match &opening {
        Opening::ResumeDownload(_) => Screen::Download,
        Opening::ContinueInstall { .. } | Opening::Install { .. } => Screen::Install,
        Opening::Installed(_) | Opening::Home => Screen::Home,
    };
    Start {
        file,
        settings,
        opening,
        screen,
    }
}

/// Set up the Download and Install screens for the opening: the preferences first,
/// then a pending download; an unfinished install for review, with nothing written.
pub(super) fn prepare_screens(
    s: &Start,
    default_base: PathBuf,
    download: &mut DownloadScreen,
    install: &mut InstallScreen,
) {
    download.flow = library::startup_download(&s.settings, default_base);
    download.remembers = s.file.may_save();
    if let Some(store) = &s.settings.downloaded_store {
        install.set_store(store);
    }
    match &s.opening {
        Opening::ContinueInstall { store, dest } => continue_install(install, store, dest),
        Opening::Install { store } => install.set_store(store),
        _ => {}
    }
}

/// The Install screen for an unfinished install: the same copy and folder, a fresh
/// space check, and nothing written until **Continue installing**.
fn continue_install(install: &mut InstallScreen, store: &Path, dest: &Path) {
    if install.running() {
        return;
    }
    if path_of(&install.store).as_deref() != Some(store) {
        install.set_store(store);
    }
    install.set_dest(dest);
    install.continuing = Some(dest.to_path_buf());
}

/// The folder's last part, for "Installed · {game}".
fn name_of(p: &Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

impl App {
    /// Call the record hooks for work that started or finished since the last frame.
    pub(super) fn record_work(&mut self) {
        // A download running: recorded with the copy it is for (also when resumed).
        let running = match &self.download.flow.stage {
            crate::download::Stage::Running { prepared, .. } => Some(prepared),
            _ => None,
        };
        match running {
            Some(p) if self.seen.running_download.as_deref() != Some(p.dir.as_path()) => {
                let id = manifest_copy_id(&p.manifest);
                let dir = p.dir.clone();
                self.settings.record_download_started(&dir, id.as_deref());
                if let Some(bytes) = self.download.flow.reused_bytes() {
                    self.settings.record_download_reused(&dir, bytes);
                }
                self.seen.running_download = Some(dir);
            }
            Some(_) => {}
            None => self.seen.running_download = None,
        }
        // A download done and checked.
        let finished = self.download.flow.finished().map(PathBuf::from);
        if finished != self.seen.finished_download {
            if let Some(dir) = &finished {
                self.settings.record_download_finished(dir);
            }
            self.seen.finished_download = finished;
        }
        // An install: recorded and saved before it starts writing, and recorded as
        // finished only after success.
        if let Some((store, dest)) = self.install.requested().cloned() {
            self.settings.record_install_started(&store, &dest);
            self.save_settings();
            self.install.continuing = None;
            self.seen.installed = false;
            self.install.begin();
        }
        if let Op::Done((report, dest)) = &self.install.run {
            if !self.seen.installed {
                if let Some(store) = path_of(&self.install.store) {
                    self.settings.record_install_finished(&store, dest, report);
                }
                self.seen.installed = true;
            }
        }
        self.record_update_commit();
        // A copy prepared (from a game folder, or from another copy).
        if let Some(store) = self.pack.finished_store() {
            match (&self.pack.run, self.pack.started.take()) {
                (Op::Done((Made::Packed(p), _)), Some(StartedPlan::Pack(plan))) => {
                    self.settings.record_prepared(&plan, p);
                }
                (Op::Done((Made::Cleaned(c), _)), Some(StartedPlan::Clean(plan))) => {
                    self.settings.record_cleaned(&plan, c);
                }
                _ => self.settings.packed_store = Some(store),
            }
        }
    }

    /// An update committed (also while its file list is still being written, or if
    /// that fails): the copy's record takes the identity this update produced.
    pub(super) fn record_update_commit(&mut self) {
        if let Some(c) = self.update.take_committed() {
            self.settings.record_updated(&c);
        }
    }

    /// Save the settings if they changed, through the one guarded writer, and work out
    /// again what Home shows.
    pub(super) fn save_settings(&mut self) {
        if self.settings == self.saved {
            return;
        }
        // A failure is kept by the writer and shown until a save works.
        let _ = self.file.save(&self.settings);
        self.saved = self.settings.clone();
        self.opening = library::opening(&self.settings);
        self.download.remembers = self.remembers();
    }

    /// **Retry saving**.
    pub fn retry_saving(&mut self) {
        let _ = self.file.retry(&self.settings);
        self.saved = self.settings.clone();
        self.download.remembers = self.remembers();
    }

    /// The settings file and what loading it found.
    pub fn settings_file(&self) -> &SettingsFile {
        &self.file
    }

    /// Work in progress will be picked up after closing (the settings are being saved).
    pub fn remembers(&self) -> bool {
        self.file.may_save() && self.file.warning().is_none()
    }

    /// What the window opened on, or would open on now (worked out again after each
    /// change).
    pub fn opening(&self) -> &Opening {
        &self.opening
    }

    /// The status panel for the settings file at the top of a screen: a failed save on
    /// every screen; what loading found on the first screen (until another is shown)
    /// and on Settings.
    pub(super) fn settings_notice(&mut self, ui: &mut Ui) {
        if self.screen != self.first_screen {
            self.left_first = true;
        }
        let load = self.screen == Screen::Settings || !self.left_first;
        if settings_panel(ui, &self.file, load, &mut self.notice_detail) {
            self.retry_saving();
        }
    }

    /// Home's one line about what the app remembers (none when live work already says
    /// it, or when there is nothing to pick up).
    pub(super) fn home_line(&mut self, ui: &mut Ui) {
        enum Go {
            Download,
            Continue(PathBuf, PathBuf),
            Install(PathBuf),
            Library(crate::library::EntryKey),
        }
        let p = palette(ui);
        let live_download = self.status(Screen::Download).is_some();
        let live_install = self.install.running();
        let line = match self.opening.clone() {
            Opening::ResumeDownload(d) if !live_download => Some((
                Icon::Download,
                if d.paused {
                    "Download paused".to_string()
                } else {
                    "Download not finished".to_string()
                },
                None,
                "View download",
                Go::Download,
            )),
            Opening::ContinueInstall { store, dest } if !live_install => Some((
                Icon::FolderDown,
                format!("Installation unfinished · {}", name_of(&dest)),
                Some(dest.display().to_string()),
                "Continue installing",
                Go::Continue(store, dest),
            )),
            Opening::Install { store } if !live_install && !live_download => Some((
                Icon::FolderDown,
                format!("Ready to install · {}", name_of(&store)),
                None,
                "Choose install folder",
                Go::Install(store),
            )),
            Opening::Installed(r) if !live_install => Some((
                Icon::CircleCheck,
                format!("Installed · {}", name_of(&r.dest)),
                Some(r.dest.display().to_string()),
                "View in Library",
                Go::Library(crate::library::EntryKey::Installed {
                    store: r.store,
                    dest: r.dest,
                }),
            )),
            _ => None,
        };
        let Some((icon, text, path, action, go)) = line else {
            return;
        };
        let mut clicked = false;
        widgets::card(ui, |ui| {
            let words = |ui: &mut Ui| {
                ui.horizontal_top(|ui| {
                    widgets::icon(ui, icon, 20.0, p.primary);
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&text)
                                    .font(semibold(size::BODY))
                                    .color(p.text),
                            )
                            .wrap(),
                        );
                        if let Some(path) = &path {
                            ui.add(
                                egui::Label::new(RichText::new(path).color(p.text2))
                                    .wrap()
                                    .selectable(true),
                            );
                        }
                    });
                });
            };
            // The action beside the words with room (620 points), else under them.
            if ui.available_width() < 620.0 {
                words(ui);
                ui.add_space(4.0);
                clicked = widgets::secondary(ui, action, true);
            } else {
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 220.0).max(120.0);
                    ui.scope(|ui| {
                        ui.set_max_width(w);
                        words(ui);
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        clicked = widgets::secondary(ui, action, true);
                    });
                });
            }
        });
        ui.add_space(16.0);
        if clicked {
            match go {
                Go::Download => self.go(Screen::Download),
                Go::Continue(store, dest) => {
                    continue_install(&mut self.install, &store, &dest);
                    self.go(Screen::Install);
                }
                Go::Install(store) => {
                    if path_of(&self.install.store).as_deref() != Some(store.as_path()) {
                        self.install.set_store(&store);
                    }
                    self.go(Screen::Install);
                }
                Go::Library(key) => {
                    self.go(Screen::Library);
                    self.library.open_entry(key);
                }
            }
        }
    }
}

/// The settings file's status panel. `load`: also say what loading found. Returns true
/// when **Retry saving** was chosen.
pub(super) fn settings_panel(
    ui: &mut Ui,
    file: &SettingsFile,
    load: bool,
    show_detail: &mut bool,
) -> bool {
    let mut retry = false;
    let mut shown = false;
    match file.warning() {
        Some(SaveWarning::SaveFailed { reason }) => {
            widgets::status(
                ui,
                Tone::Warning,
                "Changes are in use, but we couldn't save them",
                |ui| {
                    widgets::body2(ui, "Keep tenfold open to avoid losing your place.");
                    ui.add_space(4.0);
                    retry = widgets::secondary(ui, "Retry saving", true);
                    widgets::technical(ui, &reason, show_detail);
                },
            );
            shown = true;
        }
        Some(SaveWarning::WontSave { reason }) => {
            widgets::status(ui, Tone::Warning, "We can't read your settings", |ui| {
                widgets::body2(
                    ui,
                    "Changes and progress won't be remembered after you close tenfold.",
                );
                widgets::technical(ui, &reason, show_detail);
            });
            shown = true;
        }
        None => {}
    }
    if load {
        match file.problem() {
            Some(LoadProblem::Corrupt { kept, reason }) => {
                if shown {
                    ui.add_space(8.0);
                }
                widgets::status(ui, Tone::Warning, "We couldn't read your settings", |ui| {
                    let text = format!(
                        "We kept the old file at {} and started with defaults. Your game \
                         files are still there.",
                        kept.display()
                    );
                    ui.add(
                        egui::Label::new(RichText::new(text).color(palette(ui).text2))
                            .wrap()
                            .selectable(true),
                    );
                    widgets::technical(ui, reason, show_detail);
                });
                shown = true;
            }
            Some(LoadProblem::Reset { fields }) => {
                if shown {
                    ui.add_space(8.0);
                }
                let (settings, records) = reset_names(fields);
                widgets::status(ui, Tone::Info, "Some settings were reset", |ui| {
                    if !settings.is_empty() {
                        widgets::body2(
                            ui,
                            format!(
                                "We reset these invalid settings: {}. Other settings were kept.",
                                settings.join(", ")
                            ),
                        );
                    }
                    if !records.is_empty() {
                        widgets::body2(
                            ui,
                            format!(
                                "We skipped these remembered items because they couldn't be \
                                 read: {}. Their files are still there.",
                                records.join(", ")
                            ),
                        );
                    }
                    widgets::technical(ui, &fields.join("\n"), show_detail);
                });
                shown = true;
            }
            // Said by the warning above.
            Some(LoadProblem::Unreadable { .. }) | None => {}
        }
    }
    if shown {
        ui.add_space(widgets::SMALL_GAP);
    }
    retry
}

/// The plain names of reset values: settings, and skipped records apart (each name
/// once, with a count when it repeats).
pub fn reset_names(fields: &[String]) -> (Vec<String>, Vec<String>) {
    let mut settings: Vec<String> = Vec::new();
    let mut records: Vec<(String, usize)> = Vec::new();
    for f in fields {
        let name = friendly_name(f);
        if f.contains('[') {
            match records.iter_mut().find(|(n, _)| *n == name) {
                Some((_, c)) => *c += 1,
                None => records.push((name, 1)),
            }
        } else if !settings.contains(&name) {
            settings.push(name);
        }
    }
    let records = records
        .into_iter()
        .map(|(n, c)| if c > 1 { format!("{n} ({c})") } else { n })
        .collect();
    (settings, records)
}
