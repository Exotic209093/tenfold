//! Check files (verify): decode every file of a store and check it, and check the
//! store's own files against its manifest. The result says which checks ran.

use eframe::egui::Ui;

use super::path_of;
use super::theme::palette;
use super::widgets::{self, Field, Picker, Report, Tone};
use super::Screen;
use crate::errors::{Activity, Kind};
use crate::format;
use crate::icons::Icon;
use crate::job::Op;
use crate::ops::{self, Verified};

#[derive(Default)]
pub struct VerifyScreen {
    pub store: String,
    pub run: Op<Verified>,
    show_detail: bool,
    /// The running check's latest progress (read once per frame).
    progress: Option<Report>,
}

impl VerifyScreen {
    pub fn running(&self) -> bool {
        self.run.running()
    }

    pub fn cancel(&self) {
        self.run.cancel();
    }

    /// The running check's latest progress.
    pub fn progress(&self) -> Option<&tenfold_store::Progress> {
        self.progress.as_ref().map(|(p, _, _)| p)
    }

    pub fn tick(&mut self) {
        self.run.tick(Activity::Verify);
        self.progress = match &mut self.run {
            Op::Running(job) => job.progress(),
            _ => None,
        };
    }

    /// A number for the state (the window scrolls to the top when it changes).
    pub fn state(&self) -> u8 {
        match &self.run {
            Op::Idle => 0,
            Op::Running(_) => 3,
            Op::Done(_) => 4,
            Op::Failed(_) => 5,
            Op::Cancelled => 6,
        }
    }

    /// What checking is doing, for the navigation.
    pub fn status(&self) -> Option<String> {
        match &self.run {
            Op::Running(job) if job.cancelling() => Some("Stopping…".into()),
            Op::Running(_) => Some(
                match self
                    .progress
                    .as_ref()
                    .and_then(|(p, _, _)| widgets::short_percent(p))
                {
                    Some(pct) => format!("Checking · {pct}%"),
                    None => "Checking".into(),
                },
            ),
            _ => None,
        }
    }

    /// Draw; returns a screen to go to (recovery routes only navigate: nothing starts).
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) -> Option<Screen> {
        widgets::header(
            ui,
            "Check a game copy",
            "Check a downloaded or prepared copy for missing or damaged files.",
        );
        let mut go = None;
        widgets::card(ui, |ui| {
            if self.run.running() {
                self.running_ui(ui);
            } else {
                go = self.setup_ui(ui, picker);
            }
        });
        go
    }

    fn running_ui(&mut self, ui: &mut Ui) {
        let Op::Running(job) = &self.run else {
            return;
        };
        let cancelling = job.cancelling();
        let title = self
            .progress
            .as_ref()
            .filter(|(p, _, _)| p.phase == "check")
            .map(|_| "Checking the file list");
        widgets::progress(ui, title, self.progress.as_ref(), "Starting the check…");
        ui.add_space(widgets::SMALL_GAP);
        if cancelling {
            widgets::working(ui, "Stopping the check…");
        } else if widgets::secondary(ui, "Stop checking", true) {
            self.run.cancel();
        }
    }

    fn setup_ui(&mut self, ui: &mut Ui, picker: &mut Picker) -> Option<Screen> {
        let pal = palette(ui);
        let mut go = None;
        let mut again = false;
        let mut finished_ok = false;
        match &self.run {
            Op::Done(v) => {
                let v = v.clone();
                match &v.manifest {
                    Some(m) if m.is_ok() => {
                        finished_ok = true;
                        widgets::result_heading(
                            ui,
                            Icon::CircleCheck,
                            pal.success,
                            "All checks passed",
                        );
                        ui.add_space(4.0);
                        widgets::body2(
                            ui,
                            format!(
                                "All {} ({}) match the original game data.",
                                format::files(v.files),
                                format::bytes(v.bytes)
                            ),
                        );
                        widgets::body2(
                            ui,
                            format!(
                                "All {} in the copy match the file list.",
                                format::files(m.files)
                            ),
                        );
                        ui.add_space(widgets::SMALL_GAP);
                        widgets::actions(ui, |ui| {
                            if widgets::primary(ui, "Done", true) {
                                go = Some(Screen::Home);
                            }
                            again = widgets::secondary(ui, "Check again", true);
                        });
                    }
                    None => {
                        widgets::status(ui, Tone::Info, "Game files passed the check", |ui| {
                            widgets::body2(
                                ui,
                                format!(
                                    "All {} ({}) match the original game data. No file list was \
                                     found, so tenfold couldn't check the copy against its file list.",
                                    format::files(v.files),
                                    format::bytes(v.bytes)
                                ),
                            );
                        });
                    }
                    Some(m) => {
                        widgets::status(ui, Tone::Warning, "The file list doesn't match", |ui| {
                            widgets::body2(
                                ui,
                                format!(
                                    "The game files passed, but the file list doesn't match. {} \
                                     missing · {} incomplete · {} different.",
                                    m.missing.len(),
                                    m.incomplete.len(),
                                    m.corrupt.len()
                                ),
                            );
                            widgets::body2(
                                ui,
                                "If you downloaded this copy, download it again into the same \
                                 folder. If you prepared it and changed it afterwards, update its \
                                 file list from Share.",
                            );
                            widgets::actions(ui, |ui| {
                                if widgets::secondary(ui, "Go to Download", true) {
                                    go = Some(Screen::Download);
                                }
                                if widgets::secondary(ui, "Go to Share", true) {
                                    go = Some(Screen::Share);
                                }
                            });
                        });
                    }
                }
                ui.add_space(widgets::GAP);
            }
            Op::Failed(e) => {
                let e = e.clone();
                let mut choose = false;
                widgets::error_with(ui, &e, &mut self.show_detail, |ui| match e.kind {
                    Kind::Damaged => widgets::actions(ui, |ui| {
                        if widgets::secondary(ui, "Download again", true) {
                            go = Some(Screen::Download);
                        }
                        if widgets::secondary(ui, "Prepare another copy", true) {
                            go = Some(Screen::Pack);
                        }
                    }),
                    Kind::NotAStore => {
                        choose = widgets::secondary(ui, "Choose another folder", true);
                    }
                    _ => {}
                });
                if choose {
                    picker.open(Field::VerifyStore, "Game copy folder", &self.store);
                }
                ui.add_space(widgets::GAP);
            }
            Op::Cancelled => {
                widgets::status(ui, Tone::Info, "Check stopped", |ui| {
                    widgets::body2(ui, "Run the check again to get a complete result.");
                });
                ui.add_space(widgets::GAP);
            }
            Op::Idle | Op::Running(_) => {}
        }
        if widgets::folder_row(
            ui,
            picker,
            Field::VerifyStore,
            "Game copy folder",
            "Choose a downloaded or prepared copy",
            &mut self.store,
            true,
        ) {
            self.run = Op::Idle;
        }
        widgets::helper(
            ui,
            "This checks the copy used by tenfold. Use your game launcher to check an installed game.",
        );
        if !finished_ok {
            ui.add_space(widgets::SMALL_GAP);
            let label = if matches!(self.run, Op::Idle) {
                "Check files"
            } else {
                "Check again"
            };
            again |= widgets::primary(ui, label, path_of(&self.store).is_some());
        }
        if again {
            if let Some(store) = path_of(&self.store) {
                self.show_detail = false;
                self.run.start("verify", move |s| ops::verify(&store, &*s));
            }
        }
        go
    }
}
