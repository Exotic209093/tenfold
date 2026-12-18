//! Install: restore a downloaded store into the game's folder, with the Steam library
//! found from Steam's own records, a free-space check before starting, resume, and a
//! plain summary with the next step.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText, Ui};
use tenfold_store::RestoreReport;

use super::widgets::{self, Field, Picker};
use super::{path_of, Env};
use crate::errors::Activity;
use crate::format;
use crate::job::Op;
use crate::ops::{self, Deleted, StoreInfo};
use crate::space::{self, Need};
use crate::steam::{self, Library};

/// What is known about the chosen store and this PC's Steam libraries.
pub struct Inspected {
    pub store: PathBuf,
    pub info: StoreInfo,
    /// Bytes of the store's own files (what deleting it frees).
    pub store_bytes: u64,
    pub libraries: Vec<Library>,
    /// (library, app) whose folder matches the store.
    pub best: Option<(usize, usize)>,
}

/// Room needed in the chosen destination.
pub struct SpaceCheck {
    pub store: PathBuf,
    pub dest: PathBuf,
    pub need: Need,
    pub free: Option<u64>,
    /// The destination already has files.
    pub has_files: bool,
}

#[derive(Default)]
pub struct InstallScreen {
    pub store: String,
    pub dest: String,
    inspect: Op<Inspected>,
    space: Op<SpaceCheck>,
    pub run: Op<(RestoreReport, PathBuf)>,
    delete: Op<(Deleted, PathBuf)>,
    confirm_delete: bool,
    /// The downloaded store just deleted, to report once.
    deleted: Option<PathBuf>,
    show_detail: bool,
    /// The destination was filled in from the Steam match (so a new match may replace it).
    dest_auto: bool,
}

impl InstallScreen {
    pub fn set_store(&mut self, dir: &Path) {
        if self.run.running() {
            return;
        }
        self.store = dir.display().to_string();
        self.inspect = Op::Idle;
        self.space = Op::Idle;
        self.run = Op::Idle;
        self.delete = Op::Idle;
    }

    pub fn running(&self) -> bool {
        self.run.running()
    }

    pub fn working(&self) -> bool {
        self.inspect.running()
            || self.space.running()
            || self.run.running()
            || self.delete.running()
    }

    pub fn cancel(&self) {
        self.run.cancel();
    }

    /// The downloaded store that was just deleted (once).
    pub fn take_deleted(&mut self) -> Option<PathBuf> {
        self.deleted.take()
    }

    /// Choose the destination (as typing it would).
    pub fn set_dest(&mut self, dest: &Path) {
        self.dest = dest.display().to_string();
        self.dest_auto = false;
        self.space = Op::Idle;
    }

    pub fn tick(&mut self, env: &Env) {
        self.inspect.tick(Activity::Install);
        self.space.tick(Activity::Install);
        self.run.tick(Activity::Install);
        if self.delete.tick(Activity::Delete) {
            if let Some((_, store)) = self.delete.done() {
                self.deleted = Some(store.clone());
            }
        }
        // (Re)inspect the store when it changed.
        let store = path_of(&self.store);
        let stale = match (&self.inspect, &store) {
            (Op::Idle, Some(_)) => true,
            (Op::Done(i), Some(s)) => i.store != *s,
            (Op::Failed(_), Some(_)) => false,
            _ => false,
        };
        if stale {
            let s = store.clone().unwrap_or_default();
            let steam_root = env.steam_root.clone();
            self.inspect.start("inspect-store", move |_| {
                let info = ops::store_info(&s)?;
                let libraries = steam_root
                    .as_deref()
                    .and_then(|r| steam::libraries(r).ok())
                    .unwrap_or_default();
                let best = steam::best_match(&libraries, &info.tops);
                let store_bytes = tenfold_share::read_manifest(&s).map_or(0, |m| m.total_bytes);
                Ok(Inspected {
                    store: s,
                    info,
                    store_bytes,
                    libraries,
                    best,
                })
            });
        }
        // Fill in the matching Steam game's folder.
        if let Op::Done(i) = &self.inspect {
            if self.dest.trim().is_empty() || self.dest_auto {
                if let Some((li, ai)) = i.best {
                    let lib = &i.libraries[li];
                    let d = lib.game_dir(&lib.apps[ai]).display().to_string();
                    if self.dest != d {
                        self.dest = d;
                        self.dest_auto = true;
                    }
                }
            }
        }
        // (Re)check the space when store or destination changed.
        if let (Op::Done(i), Some(dest)) = (&self.inspect, path_of(&self.dest)) {
            let stale = match &self.space {
                Op::Done(s) => s.dest != dest || s.store != i.store,
                Op::Idle => true,
                Op::Failed(_) | Op::Cancelled => false,
                Op::Running(_) => false,
            };
            if stale && !self.run.running() {
                let info = i.info.clone();
                let store = i.store.clone();
                self.space.start("install-space", move |_| {
                    Ok(SpaceCheck {
                        need: ops::install_need(&info, &dest),
                        free: space::free_space(&dest).ok(),
                        has_files: ops::has_files(&dest),
                        store,
                        dest,
                    })
                });
            }
        }
    }

    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker, env: &Env) {
        widgets::header(
            ui,
            "Install a game",
            "Put a downloaded game into your game folder. Files already there that match \
             are kept, so a stopped install continues where it left off.",
        );
        let idle = !self.run.running() && !self.delete.running();
        if widgets::folder_row(
            ui,
            picker,
            Field::InstallStore,
            "Downloaded game (the folder you downloaded into)",
            "for example C:\\Users\\you\\Downloads\\tenfold\\game-1a2b3c4d",
            &mut self.store,
            idle && !matches!(self.run, Op::Done(_)),
        ) {
            self.inspect = Op::Idle;
            self.space = Op::Idle;
        }
        match &self.inspect {
            Op::Running(_) => widgets::progress(ui, None, "Reading the downloaded game…"),
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                return;
            }
            Op::Done(i) => {
                ui.label(
                    RichText::new(format!(
                        "{} to install ({})",
                        format::bytes(i.info.bytes),
                        format::files(i.info.files.len() as u64)
                    ))
                    .weak(),
                );
            }
            _ => {}
        }
        ui.add_space(widgets::GAP);

        // Destination, with Steam's libraries and games to choose from.
        let mut dest_changed = false;
        if let Op::Done(i) = &self.inspect {
            if let Some((li, ai)) = i.best {
                let lib = &i.libraries[li];
                ui.label(format!(
                    "This looks like {}, installed in your Steam library at {}.",
                    lib.apps[ai].name,
                    lib.path.display()
                ));
            } else if env.steam_root.is_none() {
                ui.label(
                    RichText::new("Steam was not found on this PC: choose the game's folder.")
                        .weak(),
                );
            }
            if !i.libraries.is_empty() {
                let current = self.dest.clone();
                egui::ComboBox::from_label("Choose a Steam game")
                    .width(ui.available_width() * 0.6)
                    .selected_text("Steam games on this PC…")
                    .show_ui(ui, |ui| {
                        for lib in &i.libraries {
                            for app in &lib.apps {
                                let d = lib.game_dir(app).display().to_string();
                                let text = format!("{}  —  {}", app.name, lib.path.display());
                                if ui.selectable_label(current == d, text).clicked() {
                                    self.dest = d;
                                    dest_changed = true;
                                }
                            }
                        }
                    });
            }
        }
        if widgets::folder_row(
            ui,
            picker,
            Field::InstallDest,
            "Install into this folder (the game's folder)",
            "for example D:\\SteamLibrary\\steamapps\\common\\TheGame",
            &mut self.dest,
            idle && !matches!(self.run, Op::Done(_)),
        ) {
            dest_changed = true;
        }
        if dest_changed {
            self.dest_auto = false;
            self.space = Op::Idle;
        }
        ui.add_space(widgets::GAP);

        match &mut self.run {
            Op::Running(job) => {
                let p = job.progress();
                let cancelling = job.cancelling();
                widgets::progress(ui, p.as_ref(), "Starting…");
                ui.add_space(widgets::GAP);
                if cancelling {
                    widgets::progress(ui, None, "Stopping…");
                } else if widgets::secondary(ui, "Stop", true) {
                    self.run.cancel();
                }
                return;
            }
            Op::Done((r, dest)) => {
                let (r, dest) = (r.clone(), dest.clone());
                self.summary(ui, &r, &dest, env);
                return;
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                ui.add_space(widgets::GAP);
            }
            Op::Cancelled => {
                widgets::info(ui, |ui| {
                    ui.label("Stopped. What was installed is kept; Install continues from there.");
                });
                ui.add_space(widgets::GAP);
            }
            Op::Idle => {}
        }

        // Space and the go button.
        let mut can_start = false;
        match &self.space {
            Op::Running(_) => widgets::progress(ui, None, "Checking free space…"),
            Op::Done(s) => {
                let fits = s.free.is_none_or(|f| s.need.fits(f));
                widgets::info(ui, |ui| {
                    let mut rows = vec![("Game size", format::bytes(s.need.total))];
                    if s.need.present > 0 {
                        rows.push(("Already in place", format::bytes(s.need.present)));
                        rows.push(("Still to write", format::bytes(s.need.to_write)));
                    }
                    rows.push((
                        "Space needed (with a safety margin)",
                        format::bytes(s.need.required),
                    ));
                    rows.push((
                        "Free on that drive",
                        s.free.map_or_else(|| "unknown".to_string(), format::bytes),
                    ));
                    widgets::facts(ui, "inst-space", &rows);
                });
                ui.add_space(widgets::GAP);
                if !fits {
                    widgets::notice(
                        ui,
                        &format!(
                            "Not enough free space: installing needs {}, and {} is free on that drive. \
                             Free up space (for example by deleting the downloaded copy after moving it \
                             to another drive) or choose another drive.",
                            format::bytes(s.need.required),
                            format::bytes(s.free.unwrap_or(0))
                        ),
                    );
                    ui.add_space(widgets::GAP);
                } else if s.has_files {
                    ui.label(
                        "This folder already has files. Game files that match are kept, the rest \
                         are written, and other files in the folder are left alone.",
                    );
                    ui.add_space(widgets::GAP);
                }
                can_start = fits;
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
            }
            _ => {}
        }
        let label = if matches!(self.run, Op::Failed(_) | Op::Cancelled) {
            "Continue installing"
        } else {
            "Install now"
        };
        if widgets::primary(ui, label, can_start && idle) {
            if let (Some(store), Some(dest)) = (path_of(&self.store), path_of(&self.dest)) {
                self.show_detail = false;
                self.run.start("install", move |s| {
                    let r = ops::install(&store, &dest, &*s)?;
                    Ok((r, dest))
                });
            }
        }
    }

    fn summary(&mut self, ui: &mut Ui, r: &RestoreReport, dest: &Path, env: &Env) {
        let in_steam = env.steam_root.is_some()
            && dest
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("steamapps");
        widgets::success(ui, "The game is installed", |ui| {
            let mut rows = vec![
                ("Folder", dest.display().to_string()),
                (
                    "Game",
                    format!("{} ({})", format::bytes(r.bytes), format::files(r.files)),
                ),
                (
                    "Written",
                    format!(
                        "{} ({})",
                        format::files(r.written),
                        format::bytes(r.written_bytes)
                    ),
                ),
            ];
            if r.skipped > 0 {
                rows.push(("Already correct", format::files(r.skipped)));
            }
            if r.replaced > 0 {
                rows.push(("Replaced", format::files(r.replaced)));
            }
            widgets::facts(ui, "inst-done", &rows);
        });
        ui.add_space(widgets::GAP);
        widgets::section(ui, "Next step");
        if in_steam {
            ui.label(
                "Open Steam, right-click the game in your Library, choose Properties, then \
                 Installed Files, then \"Verify integrity of game files\". Steam checks every \
                 file and fixes anything that differs, then the game is ready to play.",
            );
        } else {
            ui.label(
                "Open the game's launcher. If it has a \"verify\" or \"repair\" option, run it \
                 once so the launcher checks the files; then play.",
            );
        }
        ui.add_space(widgets::GAP);

        // Deleting the downloaded copy: offered, never done without asking.
        match &self.delete {
            Op::Done((d, _)) => {
                ui.label(format!(
                    "Deleted the downloaded copy ({} freed).",
                    format::bytes(d.bytes)
                ));
            }
            Op::Running(_) => widgets::progress(ui, None, "Deleting the downloaded copy…"),
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
            }
            _ => {
                let size = match &self.inspect {
                    Op::Done(i) if i.store_bytes > 0 => {
                        format!(" ({})", format::bytes(i.store_bytes))
                    }
                    _ => String::new(),
                };
                ui.label(
                    RichText::new(format!(
                        "The downloaded copy{size} is no longer needed to play. Keep it if you \
                         may want to install again; delete it to free the space."
                    ))
                    .weak(),
                );
                if self.confirm_delete {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Delete the downloaded copy?").strong());
                        if widgets::secondary(ui, "Yes, delete it", true) {
                            self.confirm_delete = false;
                            if let Some(store) = path_of(&self.store) {
                                self.delete.start("delete-download", move |_| {
                                    Ok((ops::delete_download(&store)?, store))
                                });
                            }
                        }
                        if widgets::secondary(ui, "No, keep it", true) {
                            self.confirm_delete = false;
                        }
                    });
                } else if widgets::secondary(ui, "Delete the downloaded copy…", true) {
                    self.confirm_delete = true;
                }
            }
        }
        ui.add_space(widgets::GAP);
        if widgets::secondary(ui, "Install another game", true) {
            *self = InstallScreen::default();
        }
    }
}
