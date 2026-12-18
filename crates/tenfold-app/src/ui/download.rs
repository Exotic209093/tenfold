//! Download: paste a link, see the size and free space, download with pause, resume
//! and automatic retry, finish with the manifest check.

use std::path::PathBuf;

use eframe::egui::{RichText, TextEdit, Ui};

use super::widgets::{self, Field, Picker};
use crate::download::{Download, Stage};
use crate::format;

pub struct DownloadScreen {
    pub flow: Download,
    /// Message for a link that is not one, or a start that was refused.
    message: Option<String>,
    show_detail: bool,
}

impl DownloadScreen {
    pub fn new(base: PathBuf) -> Self {
        Self {
            flow: Download::new(base),
            message: None,
            show_detail: false,
        }
    }

    /// Downloading, checking, or waiting to retry.
    pub fn active(&self) -> bool {
        self.flow.busy() || matches!(self.flow.stage, Stage::Waiting { .. })
    }

    /// Draw; returns true when "Next: Install" was clicked.
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) -> bool {
        widgets::header(
            ui,
            "Download a game",
            "Paste the link you were sent. The download can be paused, survives a lost \
             connection, and continues where it stopped if you close the app.",
        );
        let mut next = false;
        let editable = matches!(
            self.flow.stage,
            Stage::Idle | Stage::Failed { prepared: None, .. }
        );

        let l = ui.label("Link you were sent");
        let r = ui
            .add_enabled(
                editable,
                TextEdit::singleline(&mut self.flow.link)
                    .hint_text("https://….trycloudflare.com/…/")
                    .desired_width(ui.available_width()),
            )
            .labelled_by(l.id);
        if r.changed() {
            self.message = None;
        }
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(eframe::egui::Key::Enter));
        ui.add_space(4.0);

        let folder_editable = matches!(
            self.flow.stage,
            Stage::Idle | Stage::Ready(_) | Stage::Paused(_) | Stage::Failed { .. }
        );
        let hint = format!(
            "Leave empty to use {}",
            self.flow.base_dir.join("game-…").display()
        );
        if widgets::folder_row(
            ui,
            picker,
            Field::DownloadDir,
            "Download into this folder",
            &hint,
            &mut self.flow.dir,
            folder_editable,
        ) {
            self.message = None;
            self.flow.refresh();
        }
        ui.add_space(widgets::GAP);

        match &mut self.flow.stage {
            Stage::Idle => {
                if widgets::primary(ui, "Check link", !self.flow.link.trim().is_empty()) || enter {
                    self.check();
                }
            }
            Stage::Checking(_) => {
                widgets::progress(ui, None, "Checking the link…");
                if widgets::secondary(ui, "Cancel", true) {
                    self.flow.pause();
                }
            }
            Stage::Ready(p) => {
                let p = p.clone();
                self.facts(ui, &p);
                if let Some(why) = p.blocker() {
                    widgets::notice(ui, &why);
                    ui.add_space(widgets::GAP);
                }
                let label = if p.need.present > 0 {
                    "Continue download"
                } else {
                    "Start download"
                };
                ui.horizontal(|ui| {
                    if widgets::primary(ui, label, p.blocker().is_none()) {
                        self.start();
                    }
                    if widgets::secondary(ui, "Use another link", true) {
                        self.flow.reset();
                    }
                });
            }
            Stage::Running { job, .. } => {
                let cancelling = job.cancelling();
                let p = job.progress();
                widgets::progress(ui, p.as_ref(), "Connecting…");
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "You can close the app; the download continues when you open it again.",
                    )
                    .weak(),
                );
                ui.add_space(widgets::GAP);
                if cancelling {
                    widgets::progress(ui, None, "Pausing…");
                } else if widgets::secondary(ui, "Pause", true) {
                    self.flow.pause();
                }
            }
            Stage::Paused(p) => {
                let p = p.clone();
                widgets::info(ui, |ui| {
                    ui.label(RichText::new("Paused").strong());
                    ui.label(format!(
                        "{} of {} downloaded. Nothing is lost; resume whenever you like.",
                        format::bytes(p.need.present),
                        format::bytes(p.need.total)
                    ));
                });
                ui.add_space(widgets::GAP);
                if let Some(why) = p.blocker() {
                    widgets::notice(ui, &why);
                    ui.add_space(widgets::GAP);
                }
                ui.horizontal(|ui| {
                    if widgets::primary(ui, "Resume", true) {
                        self.start();
                    }
                    if widgets::secondary(ui, "Use another link", true) {
                        self.flow.reset();
                    }
                });
            }
            Stage::Waiting { attempt, error, .. } => {
                let (attempt, error) = (*attempt, error.clone());
                widgets::error(ui, &error, &mut self.show_detail);
                ui.add_space(6.0);
                let left = self.flow.retry_in().unwrap_or_default();
                ui.label(format!(
                    "Trying again in {} s (attempt {attempt}).",
                    left.as_secs() + 1
                ));
                ui.add_space(widgets::GAP);
                ui.horizontal(|ui| {
                    if widgets::primary(ui, "Try now", true) {
                        self.start();
                    }
                    if widgets::secondary(ui, "Pause", true) {
                        self.flow.pause();
                    }
                });
            }
            Stage::Done { prepared, result } => {
                let (dir, fetch, check) = (
                    prepared.dir.clone(),
                    result.fetch.clone(),
                    result.check.clone(),
                );
                widgets::success(ui, "Download complete and checked", |ui| {
                    widgets::facts(
                        ui,
                        "dl-done",
                        &[
                            ("Folder", dir.display().to_string()),
                            ("Size", format::bytes(check.bytes)),
                            (
                                "This time",
                                match fetch.retries {
                                    0 => {
                                        format!("{} received", format::bytes(fetch.received_bytes))
                                    }
                                    n => format!(
                                        "{} received; {} connection problems were recovered",
                                        format::bytes(fetch.received_bytes),
                                        format::count(n)
                                    ),
                                },
                            ),
                        ],
                    );
                    ui.label("Every file matches the list the sender's app made.");
                });
                ui.add_space(widgets::GAP);
                ui.horizontal(|ui| {
                    if widgets::primary(ui, "Next: Install", true) {
                        next = true;
                    }
                    if widgets::secondary(ui, "Download another game", true) {
                        self.flow.reset();
                        self.flow.link.clear();
                        self.flow.dir.clear();
                    }
                });
            }
            Stage::Failed { error, prepared } => {
                let (error, has_prepared) = (error.clone(), prepared.is_some());
                widgets::error(ui, &error, &mut self.show_detail);
                ui.add_space(widgets::GAP);
                ui.horizontal(|ui| {
                    if has_prepared {
                        if widgets::primary(ui, "Try again", true) {
                            self.start();
                        }
                        if widgets::secondary(ui, "Use another link", true) {
                            self.flow.reset();
                        }
                    } else if widgets::primary(ui, "Check link", !self.flow.link.trim().is_empty())
                        || enter
                    {
                        self.check();
                    }
                });
            }
        }
        if let Some(m) = &self.message {
            ui.add_space(widgets::GAP);
            widgets::notice(ui, m);
        }
        next
    }

    fn check(&mut self) {
        self.show_detail = false;
        self.message = self.flow.check().err();
    }

    fn start(&mut self) {
        self.show_detail = false;
        self.message = self.flow.start().err();
    }

    fn facts(&self, ui: &mut Ui, p: &crate::download::Prepared) {
        widgets::info(ui, |ui| {
            let mut rows = vec![("Download size", format::bytes(p.manifest.total_bytes))];
            if p.need.present > 0 {
                rows.push(("Already here", format::bytes(p.need.present)));
                rows.push(("Still to download", format::bytes(p.need.to_write)));
            }
            rows.push((
                "Free on that drive",
                p.free.map_or_else(|| "unknown".to_string(), format::bytes),
            ));
            widgets::facts(ui, "dl-facts", &rows);
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "After downloading, use Install to put the game into your game folder. \
                     Installing needs room for the full game as well.",
                )
                .weak(),
            );
        });
        ui.add_space(widgets::GAP);
    }
}
