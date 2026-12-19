//! Download: paste a link, see the size and whether there is room, download with
//! pause, resume and automatic retry, finish with the manifest check. Once a download
//! runs, its progress is the screen; once it is done, installing is.

use std::path::PathBuf;

use eframe::egui::{Key, RichText, Ui};

use super::limit::{self, Direction, LimitEditor};
use super::theme::{palette, semibold, size};
use super::widgets::{self, Field, Look, Picker, Report, Steps, Tone};
use crate::download::{default_base_dir, Download, Prepared, Stage};
use crate::format;
use crate::icons::Icon;
use crate::ops::FolderState;

pub struct DownloadScreen {
    pub flow: Download,
    /// Message for a link that is not one, or a start that was refused.
    message: Option<String>,
    show_detail: bool,
    /// The running download's latest progress (read once per frame).
    progress: Option<Report>,
    /// Put the keyboard in the link field on the next frame.
    pub focus_link: bool,
    /// The folder field is open for changing.
    edit_folder: bool,
    /// The paused download's figures were read again since it paused.
    paused_fresh: bool,
    /// The last frame showed a failed link (to focus the field once when it fails).
    link_failed: bool,
    /// The settings are being saved, so closing keeps the download for next time.
    pub remembers: bool,
    /// The download speed limit (the app keeps it in step with Settings).
    pub limit: LimitEditor,
}

impl DownloadScreen {
    pub fn new(base: PathBuf) -> Self {
        Self {
            limit: LimitEditor::new(Direction::Download, "download", None),
            flow: Download::new(base),
            message: None,
            show_detail: false,
            progress: None,
            focus_link: false,
            edit_folder: false,
            paused_fresh: false,
            link_failed: false,
            remembers: true,
        }
    }

    /// The running download's latest progress.
    pub fn progress(&self) -> Option<&tenfold_store::Progress> {
        self.progress.as_ref().map(|(p, _, _)| p)
    }

    /// Downloading, checking, or waiting to retry.
    pub fn active(&self) -> bool {
        self.flow.busy() || matches!(self.flow.stage, Stage::Waiting { .. })
    }

    /// Advance the flow and read the progress for this frame.
    pub fn tick(&mut self) {
        self.flow.tick();
        self.progress = match &mut self.flow.stage {
            Stage::Running { job, .. } => job.progress(),
            _ => None,
        };
        // A pause keeps the figures from when the download started: read the folder
        // again once, so "x of y downloaded" counts what arrived since.
        if matches!(self.flow.stage, Stage::Paused(_)) {
            if !self.paused_fresh {
                self.flow.refresh();
                self.paused_fresh = true;
            }
        } else {
            self.paused_fresh = false;
        }
        let failed = matches!(self.flow.stage, Stage::Failed { prepared: None, .. });
        if failed && !self.link_failed {
            self.focus_link = true;
        }
        self.link_failed = failed;
    }

    /// A number for the stage (the window scrolls to the top when it changes).
    pub fn state(&self) -> u8 {
        match self.flow.stage {
            Stage::Idle => 0,
            Stage::Checking(_) => 1,
            Stage::Ready(_) => 2,
            Stage::Running { .. } => 3,
            Stage::Paused(_) => 4,
            Stage::Waiting { .. } => 5,
            Stage::Done { .. } => 6,
            Stage::Failed { .. } => 7,
        }
    }

    /// Where the friend is in Link, Download, Install, Done.
    pub fn steps(&self) -> Steps {
        let saved = self.flow.resuming().is_some();
        let (current, current_done) = match &self.flow.stage {
            Stage::Idle | Stage::Failed { prepared: None, .. } => (0, false),
            Stage::Checking(_) | Stage::Waiting { prepared: None, .. } => {
                (usize::from(saved), false)
            }
            Stage::Done { .. } => (1, true),
            _ => (1, false),
        };
        Steps {
            labels: widgets::FRIEND,
            current,
            current_done,
            earlier_done: true,
        }
    }

    /// What the download is doing, for the navigation.
    pub fn status(&self) -> Option<String> {
        Some(match &self.flow.stage {
            Stage::Checking(_) if self.flow.resuming().is_some() => {
                "Checking saved download…".into()
            }
            Stage::Checking(_) => "Checking link…".into(),
            Stage::Running { job, .. } if job.cancelling() => "Pausing…".into(),
            Stage::Running { .. } => match &self.progress {
                None => "Connecting…".into(),
                Some((p, _, left)) => match (widgets::short_percent(p), p.phase) {
                    (Some(pct), "check") => format!("Checking files · {pct}%"),
                    (Some(pct), _) => match left {
                        Some(l) => format!("{pct}% · {} left", format::duration(*l)),
                        None => format!("Downloading · {pct}%"),
                    },
                    (None, _) => "Downloading".into(),
                },
            },
            Stage::Waiting { .. } => {
                let s = self.flow.retry_in().unwrap_or_default().as_secs() + 1;
                format!("Retrying in {s} s")
            }
            Stage::Paused(_) => "Paused".into(),
            _ => return None,
        })
    }

    /// Draw; returns true when "Choose install folder" was clicked.
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) -> bool {
        widgets::steps(ui, &self.steps());
        ui.add_space(20.0);
        let about = match &self.flow.stage {
            Stage::Idle | Stage::Checking(_) | Stage::Failed { prepared: None, .. } => {
                "Paste the link your friend sent you."
            }
            Stage::Ready(_) => "Check there is room, then start the download.",
            Stage::Done { .. } => "Next, choose where to install the game.",
            _ => "If anything interrupts the download, it continues where it stopped.",
        };
        widgets::header(ui, "Download a game", about);
        enum View {
            Link,
            Ready(Prepared),
            Running,
            Paused(Prepared),
            Waiting,
            Done,
            Failed,
        }
        let view = match &self.flow.stage {
            Stage::Idle | Stage::Checking(_) | Stage::Failed { prepared: None, .. } => View::Link,
            Stage::Ready(p) => View::Ready(p.clone()),
            Stage::Running { .. } => View::Running,
            Stage::Paused(p) => View::Paused(p.clone()),
            Stage::Waiting { .. } => View::Waiting,
            Stage::Done { .. } => View::Done,
            Stage::Failed { .. } => View::Failed,
        };
        let mut next = false;
        widgets::card(ui, |ui| match view {
            View::Link => self.link_ui(ui, picker),
            View::Ready(p) => self.ready_ui(ui, picker, &p),
            View::Running => self.running_ui(ui),
            View::Paused(p) => self.paused_ui(ui, &p),
            View::Waiting => self.waiting_ui(ui),
            View::Done => next = self.done_ui(ui),
            View::Failed => self.failed_ui(ui),
        });
        next
    }

    /// Paste and check a link (also while checking it, and after a link failed).
    fn link_ui(&mut self, ui: &mut Ui, picker: &mut Picker) {
        let checking = matches!(self.flow.stage, Stage::Checking(_));
        let l = widgets::field_label(ui, "Download link");
        let r = ui
            .add_enabled(
                !checking,
                widgets::field_edit(
                    &mut self.flow.link,
                    "Paste the link here",
                    ui.available_width(),
                ),
            )
            .labelled_by(l.id);
        if self.focus_link && !checking {
            r.request_focus();
            self.focus_link = false;
        }
        if r.changed() {
            self.message = None;
        }
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if let Stage::Failed { error, .. } = &self.flow.stage {
            let error = error.clone();
            ui.add_space(8.0);
            widgets::error(ui, &error, &mut self.show_detail);
        }
        if let Some(m) = &self.message {
            ui.add_space(8.0);
            widgets::message(ui, Tone::Warning, m);
        }
        ui.add_space(widgets::SMALL_GAP);
        widgets::body2(
            ui,
            format!("Your download will go in {}.", self.destination()),
        );
        widgets::disclosure(ui, "dl-folder", "Change download folder", None, |ui| {
            if widgets::folder_row(
                ui,
                picker,
                Field::DownloadDir,
                "Download folder",
                "Leave empty to use the suggested folder",
                &mut self.flow.dir,
                !checking,
            ) {
                self.message = None;
            }
        });
        ui.add_space(widgets::SMALL_GAP);
        if checking {
            match self.flow.resuming() {
                Some(auto) => {
                    widgets::working(ui, "Checking your saved download…");
                    widgets::helper(
                        ui,
                        if auto {
                            "It continues by itself once the link is checked."
                        } else {
                            "It stays paused until you resume it."
                        },
                    );
                }
                None => widgets::working(ui, "Checking the link…"),
            }
            ui.add_space(8.0);
            if widgets::secondary(ui, "Cancel check", true) {
                self.flow.pause();
            }
        } else {
            let empty = self.flow.link.trim().is_empty();
            if widgets::primary(ui, "Check link", !empty) || enter {
                self.check();
            }
            widgets::helper(
                ui,
                if empty {
                    "Paste the link first. This checks the size before anything downloads."
                } else {
                    "This checks the size before anything downloads."
                },
            );
        }
    }

    /// Where a new download goes, as the friend would read it.
    fn destination(&self) -> String {
        let typed = self.flow.dir.trim();
        if !typed.is_empty() {
            return typed.to_string();
        }
        let base = &self.flow.base_dir;
        if *base == default_base_dir() {
            r"Downloads\tenfold".to_string()
        } else {
            base.display().to_string()
        }
    }

    fn ready_ui(&mut self, ui: &mut Ui, picker: &mut Picker, p: &Prepared) {
        let pal = palette(ui);
        // Reopened after a pause: it waits for the user, and says so.
        if self.flow.resuming() == Some(false) {
            widgets::status(ui, Tone::Info, "Download paused", |ui| {
                widgets::body2(ui, "Your download is paused. Resume when you're ready.");
            });
            ui.add_space(widgets::SMALL_GAP);
        }
        widgets::section(ui, "Ready to download");
        ui.add_space(4.0);
        let mut rows = vec![("Download size", format::bytes(p.manifest.total_bytes))];
        if p.need.present > 0 {
            rows.push(("Already downloaded", format::bytes(p.need.present)));
            rows.push(("Left to download", format::bytes(p.need.to_write)));
        }
        widgets::facts(ui, &rows);
        ui.add_space(widgets::SMALL_GAP);
        let drive = format::drive(&p.dir).unwrap_or_else(|| "this drive".into());
        if p.folder == FolderState::Other {
            widgets::status(
                ui,
                Tone::Warning,
                "This folder contains other files",
                |ui| {
                    widgets::body2(
                        ui,
                        "Choose a new or empty folder, or the folder for this unfinished download.",
                    );
                    if widgets::secondary(ui, "Change folder", true) {
                        self.edit_folder = true;
                    }
                },
            );
        } else if !p.dir.as_os_str().is_empty() {
            match p.free {
                Some(free) if p.need.fits(free) => {
                    ui.horizontal(|ui| {
                        widgets::icon(ui, Icon::CircleCheck, 20.0, pal.success);
                        ui.label(
                            RichText::new(format!("Enough space on {drive}"))
                                .font(semibold(size::BODY))
                                .color(pal.success),
                        );
                    });
                    widgets::helper(
                        ui,
                        format!(
                            "{} free · {} needed",
                            format::bytes(free),
                            format::bytes(p.need.required)
                        ),
                    );
                }
                Some(free) => {
                    widgets::status(ui, Tone::Danger, "Not enough space to download", |ui| {
                        widgets::body2(
                            ui,
                            format!(
                                "{} needed · {} free on {drive}",
                                format::bytes(p.need.required),
                                format::bytes(free),
                            ),
                        );
                        widgets::body2(
                            ui,
                            format!(
                                "Free up {} or choose another drive.",
                                format::bytes(p.need.required - free)
                            ),
                        );
                        widgets::actions(ui, |ui| {
                            if widgets::secondary(ui, "Change folder", true) {
                                self.edit_folder = true;
                            }
                            if widgets::secondary(ui, "Check space again", true) {
                                self.flow.refresh();
                            }
                        });
                    });
                }
                None => {
                    widgets::status(ui, Tone::Warning, "Couldn't check free space", |ui| {
                        widgets::body2(
                            ui,
                            format!(
                                "Windows couldn't tell tenfold how much space is free. Check the \
                                 drive before continuing: the download needs {}.",
                                format::bytes(p.need.required)
                            ),
                        );
                    });
                }
            }
        }
        ui.add_space(widgets::SMALL_GAP);
        if self.edit_folder {
            if widgets::folder_row(
                ui,
                picker,
                Field::DownloadDir,
                "Save download to",
                "Leave empty to use the suggested folder",
                &mut self.flow.dir,
                true,
            ) {
                self.message = None;
                self.flow.refresh();
            }
        } else if widgets::folder_summary(
            ui,
            "Save download to",
            &p.dir.display().to_string(),
            true,
        ) {
            self.edit_folder = true;
        }
        ui.add_space(8.0);
        widgets::helper(ui, "Installing the game needs extra space later.");
        if let Some(m) = &self.message {
            ui.add_space(8.0);
            widgets::message(ui, Tone::Warning, m);
        }
        ui.add_space(widgets::SMALL_GAP);
        let label = if p.need.present > 0 && p.need.to_write == 0 {
            "Check downloaded files"
        } else if p.need.present > 0 {
            "Continue download"
        } else {
            "Start download"
        };
        widgets::actions(ui, |ui| {
            if widgets::primary(ui, label, p.blocker().is_none()) {
                self.start();
            }
            if widgets::secondary(ui, "Use another link", true) {
                self.another_link();
            }
        });
    }

    fn running_ui(&mut self, ui: &mut Ui) {
        let Stage::Running { job, prepared, .. } = &self.flow.stage else {
            return;
        };
        let cancelling = job.cancelling();
        let dir = prepared.dir.clone();
        let checking = self
            .progress
            .as_ref()
            .is_some_and(|(p, _, _)| p.phase == "check");
        widgets::progress(
            ui,
            None,
            self.progress.as_ref(),
            "Connecting to your friend's computer…",
        );
        if checking {
            widgets::helper(
                ui,
                "Checking downloaded files. You're almost ready to install.",
            );
        }
        ui.add_space(widgets::SMALL_GAP);
        if cancelling {
            widgets::working(ui, "Pausing download…");
        } else if widgets::action(
            ui,
            Look::Secondary,
            "Pause download",
            Some(Icon::PlayerPause),
            None,
            true,
        )
        .clicked()
        {
            self.flow.pause();
        }
        ui.add_space(8.0);
        // Not while the downloaded files are checked: nothing is transferred then.
        if !checking {
            limit::disclosure(ui, "dl-limit", &mut self.limit);
            ui.add_space(8.0);
        }
        widgets::body2(
            ui,
            if self.remembers {
                "You can close tenfold and continue when you reopen it."
            } else {
                "Keep tenfold open until the download finishes. It can't remember your place."
            },
        );
        ui.add_space(8.0);
        let current = self
            .progress
            .as_ref()
            .and_then(|(p, _, _)| p.current.clone());
        let link = self.flow.link.clone();
        widgets::disclosure(ui, "dl-details", "Download details", None, |ui| {
            details(ui, &link, &dir.display().to_string(), current.as_deref());
        });
    }

    fn paused_ui(&mut self, ui: &mut Ui, p: &Prepared) {
        widgets::status(ui, Tone::Info, "Download paused", |ui| {
            widgets::body2(
                ui,
                format!(
                    "{} of {} downloaded. Resume when you're ready.",
                    format::bytes(p.need.present),
                    format::bytes(p.need.total)
                ),
            );
        });
        if let Some(why) = p.blocker() {
            ui.add_space(8.0);
            widgets::message(ui, Tone::Warning, &why);
        }
        if let Some(m) = &self.message {
            ui.add_space(8.0);
            widgets::message(ui, Tone::Warning, m);
        }
        ui.add_space(widgets::SMALL_GAP);
        widgets::actions(ui, |ui| {
            if widgets::primary(ui, "Resume download", true) {
                self.start();
            }
            if widgets::secondary(ui, "Use another link", true) {
                self.another_link();
            }
        });
        ui.add_space(8.0);
        limit::disclosure(ui, "dl-limit", &mut self.limit);
        ui.add_space(8.0);
        let link = self.flow.link.clone();
        widgets::disclosure(ui, "dl-details", "Download details", None, |ui| {
            details(ui, &link, &p.dir.display().to_string(), None);
        });
    }

    fn waiting_ui(&mut self, ui: &mut Ui) {
        let Stage::Waiting {
            attempt,
            error,
            prepared,
            ..
        } = &self.flow.stage
        else {
            return;
        };
        let (attempt, error, has_prepared) = (*attempt, error.clone(), prepared.is_some());
        let left = self.flow.retry_in().unwrap_or_default().as_secs() + 1;
        let pal = palette(ui);
        widgets::status(ui, Tone::Waiting, "Connection interrupted", |ui| {
            ui.label(
                RichText::new(format!(
                    "Trying again in {left} {}",
                    if left == 1 { "second" } else { "seconds" }
                ))
                .font(semibold(size::BODY))
                .color(pal.text),
            );
            widgets::body2(
                ui,
                if has_prepared {
                    "You can leave tenfold open. It will try again automatically using the \
                     files already downloaded."
                } else {
                    "You can leave tenfold open. It will check the link again automatically."
                },
            );
            ui.add_space(8.0);
            widgets::actions(ui, |ui| {
                if widgets::primary(ui, "Try now", true) {
                    self.start();
                }
                if widgets::action(
                    ui,
                    Look::Secondary,
                    "Pause download",
                    Some(Icon::PlayerPause),
                    None,
                    true,
                )
                .clicked()
                {
                    self.flow.pause();
                }
            });
            if has_prepared {
                limit::disclosure(ui, "dl-limit", &mut self.limit);
            }
            widgets::disclosure(ui, "dl-retry", "Technical details", None, |ui| {
                widgets::helper(ui, format!("Attempt {attempt}. {}", error.summary));
                widgets::technical(ui, &error.detail, &mut self.show_detail);
            });
        });
    }

    fn done_ui(&mut self, ui: &mut Ui) -> bool {
        let Stage::Done { prepared, result } = &self.flow.stage else {
            return false;
        };
        let (dir, fetch, check) = (
            prepared.dir.clone(),
            result.fetch.clone(),
            result.check.clone(),
        );
        let pal = palette(ui);
        widgets::result_heading(ui, Icon::CircleCheck, pal.success, "Download complete");
        ui.add_space(4.0);
        widgets::body2(ui, "All downloaded files passed the check.");
        widgets::body2(ui, "You can now choose where to install the game.");
        ui.add_space(widgets::SMALL_GAP);
        let mut next = false;
        widgets::actions(ui, |ui| {
            if widgets::primary_next(ui, "Choose install folder", true) {
                next = true;
            }
            if widgets::secondary(ui, "Download another game", true) {
                self.flow.reset();
                self.flow.link.clear();
                self.flow.dir.clear();
                self.edit_folder = false;
                self.focus_link = true;
            }
        });
        ui.add_space(8.0);
        widgets::disclosure(ui, "dl-done", "Download details", None, |ui| {
            let mut rows = vec![
                ("Size", format::bytes(check.bytes)),
                ("Received this session", format::bytes(fetch.received_bytes)),
            ];
            if fetch.retries > 0 {
                rows.push((
                    "Reconnected",
                    format!("{} times", format::count(fetch.retries)),
                ));
            }
            widgets::facts(ui, &rows);
            widgets::field_label(ui, "Folder");
            ui.add(egui_wrap(&dir.display().to_string()));
        });
        next
    }

    fn failed_ui(&mut self, ui: &mut Ui) {
        let Stage::Failed { error, .. } = &self.flow.stage else {
            return;
        };
        let error = error.clone();
        let link_gone = error.kind == crate::errors::Kind::LinkGone;
        let mut retry = false;
        let mut another = false;
        widgets::error_with(ui, &error, &mut self.show_detail, |ui| {
            widgets::actions(ui, |ui| {
                if link_gone {
                    another = widgets::primary(ui, "Use another link", true);
                    retry = widgets::secondary(ui, "Try again", true);
                } else {
                    retry = widgets::primary(ui, "Try again", true);
                    another = widgets::secondary(ui, "Use another link", true);
                }
            });
        });
        if let Some(m) = &self.message {
            ui.add_space(8.0);
            widgets::message(ui, Tone::Warning, m);
        }
        if retry {
            self.start();
        }
        if another {
            self.another_link();
        }
    }

    /// Back to pasting a link; the folder is kept, so a new link for the same game
    /// continues the same download.
    fn another_link(&mut self) {
        self.flow.reset();
        self.edit_folder = false;
        self.focus_link = true;
    }

    fn check(&mut self) {
        self.show_detail = false;
        self.message = self.flow.check().err();
    }

    fn start(&mut self) {
        self.show_detail = false;
        self.message = self.flow.start().err();
    }
}

/// A wrapping, selectable path or link.
fn egui_wrap(text: &str) -> eframe::egui::Label {
    eframe::egui::Label::new(RichText::new(text).monospace())
        .wrap()
        .selectable(true)
}

/// The link, the folder and the file being transferred.
fn details(ui: &mut Ui, link: &str, dir: &str, current: Option<&str>) {
    widgets::field_label(ui, "Link");
    ui.add(egui_wrap(link));
    widgets::field_label(ui, "Folder");
    ui.add(egui_wrap(dir));
    if let Some(c) = current {
        widgets::field_label(ui, "Current file");
        ui.add(egui_wrap(c));
    }
}
