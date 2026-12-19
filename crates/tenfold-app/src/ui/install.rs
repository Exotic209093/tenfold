//! Install: restore a downloaded store into the game's folder, with the Steam library
//! found from Steam's own records, a free-space check before starting, resume, and a
//! plain summary with the next step in the game's launcher.

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText, Ui};
use tenfold_store::RestoreReport;

use super::theme::{palette, semibold, size};
use super::widgets::{self, Field, Look, Picker, Report, Steps, Tone};
use super::{path_of, Env, Screen};
use crate::errors::{Activity, Kind};
use crate::estimate;
use crate::estimating::{self, Estimator, InstallKey, Task};
use crate::format;
use crate::icons::Icon;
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

impl Inspected {
    /// The Steam game installed in `dest`, if any.
    fn game_in(&self, dest: &str) -> Option<&str> {
        self.libraries.iter().find_map(|lib| {
            lib.apps
                .iter()
                .find(|a| lib.game_dir(a).display().to_string() == dest)
                .map(|a| a.name.as_str())
        })
    }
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
    /// The free-space check of the chosen folder (tests set it for low or unknown space).
    pub space: Op<SpaceCheck>,
    pub run: Op<(RestoreReport, PathBuf)>,
    delete: Op<(Deleted, PathBuf)>,
    confirm_delete: bool,
    /// The confirmation just opened (its safe choice takes the keyboard once).
    confirm_fresh: bool,
    /// The downloaded store just deleted, to report once.
    deleted: Option<PathBuf>,
    show_detail: bool,
    /// The destination was filled in from the Steam match (so a new match may replace it).
    dest_auto: bool,
    /// The running install's latest progress (read once per frame).
    progress: Option<Report>,
    /// The downloaded copy's folder field is open for changing.
    edit_store: bool,
    /// Space checks started so far.
    space_checks: u32,
    /// The failed install's full drive already dropped the old space figures.
    space_dropped: bool,
    /// The folder of an unfinished install of this copy (reopened for review: nothing
    /// is written until Continue installing).
    pub continuing: Option<PathBuf>,
    /// Install now was chosen and is about to start.
    requested: Option<(PathBuf, PathBuf)>,
    /// "Estimate installation time", for the copy and folder it was started for.
    pub estimate: Estimator<InstallKey>,
    /// The copy is an update downloaded into an earlier download's folder (the app sets
    /// it every frame from that download's record, so it holds after a restart): the
    /// review says what replacing does.
    pub after_reuse: bool,
    estimate_detail: bool,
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
        self.edit_store = false;
        self.after_reuse = false;
    }

    pub fn running(&self) -> bool {
        self.run.running() || self.requested.is_some()
    }

    pub fn working(&self) -> bool {
        self.inspect.running() || self.space.running() || self.running() || self.delete.running()
    }

    /// The running install's latest progress.
    pub fn progress(&self) -> Option<&tenfold_store::Progress> {
        self.progress.as_ref().map(|(p, _, _)| p)
    }

    /// The install asked for: copy and folder (the app records it, then calls
    /// [`InstallScreen::begin`]).
    pub fn requested(&self) -> Option<&(PathBuf, PathBuf)> {
        self.requested.as_ref()
    }

    /// Start the install asked for.
    pub fn begin(&mut self) {
        if let Some((store, dest)) = self.requested.take() {
            // Measuring now would only slow the real work down.
            self.estimate.discard();
            self.run.start("install", move |s| {
                let r = ops::install(&store, &dest, &*s)?;
                Ok((r, dest))
            });
        }
    }

    pub fn cancel(&self) {
        self.run.cancel();
    }

    /// Reviewing an unfinished install: nothing ran in this session and the folder is
    /// still the one it was installing into (another folder is a new install).
    pub fn continues(&self) -> bool {
        matches!(self.run, Op::Idle)
            && self.continuing.is_some()
            && path_of(&self.dest).as_deref() == self.continuing.as_deref()
    }

    /// How many free-space checks have started (a new one runs after a full drive).
    pub fn space_checks(&self) -> u32 {
        self.space_checks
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

    /// A number for the state (the window scrolls to the top when it changes).
    pub fn state(&self) -> u8 {
        match (&self.run, &self.inspect) {
            (Op::Running(_), _) => 3,
            (Op::Done(_), _) => 4,
            (Op::Failed(_), _) => 5,
            (Op::Cancelled, _) => 6,
            (_, Op::Failed(_)) => 1,
            _ => 0,
        }
    }

    /// What installing is doing, for the navigation.
    pub fn status(&self) -> Option<String> {
        match &self.run {
            Op::Running(job) if job.cancelling() => Some("Stopping…".into()),
            Op::Running(_) => Some(
                match self
                    .progress
                    .as_ref()
                    .and_then(|(p, _, _)| widgets::short_percent(p))
                {
                    Some(pct) => format!("Installing · {pct}%"),
                    None => "Installing".into(),
                },
            ),
            _ if self.delete.running() => Some("Deleting download…".into()),
            _ => None,
        }
    }

    pub fn tick(&mut self, env: &Env) {
        self.inspect.tick(Activity::Install);
        self.space.tick(Activity::Install);
        self.run.tick(Activity::Install);
        self.progress = match &mut self.run {
            Op::Running(job) => job.progress(),
            _ => None,
        };
        // A drive that filled up during the install makes the old space figures wrong:
        // drop them, so they are measured again before anything is offered.
        match &self.run {
            Op::Failed(e) if e.kind == Kind::DiskFull => {
                if !self.space_dropped {
                    self.space = Op::Idle;
                    self.space_dropped = true;
                }
            }
            _ => self.space_dropped = false,
        }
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
        // An estimate is for the copy and exact folder it was started for.
        let key = self.install_key();
        self.estimate.tick(key.as_ref(), Activity::Install);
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
                self.space_checks += 1;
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

    /// The copy and exact folder an installation estimate would be for now: the space
    /// check of the folder as typed, for the copy inspected.
    pub fn install_key(&self) -> Option<InstallKey> {
        let (Op::Done(i), Op::Done(s)) = (&self.inspect, &self.space) else {
            return None;
        };
        let current = path_of(&self.store).as_ref() == Some(&i.store)
            && path_of(&self.dest).as_ref() == Some(&s.dest)
            && s.store == i.store;
        current.then(|| InstallKey {
            store: i.store.clone(),
            dest: s.dest.clone(),
        })
    }

    fn estimate_ui(&mut self, ui: &mut Ui) {
        let key = self.install_key();
        let view = self.estimate.view();
        let shown = match &view {
            estimating::View::Done(e) => Some(estimating::shown(e, Task::Install)),
            _ => None,
        };
        let click = widgets::estimate_panel(
            ui,
            "Estimate installation time",
            &[
                "Takes about 10 seconds and can slow this PC.",
                "Writes and removes a small test file beside the game folder.",
            ],
            &view,
            shown.as_ref(),
            key.is_some(),
            &mut self.estimate_detail,
        );
        match click {
            widgets::EstimateClick::Start => {
                let Some(key) = key else {
                    return;
                };
                let (store, dest) = (key.store.clone(), key.dest.clone());
                self.estimate_detail = false;
                self.estimate.start(key, move |s| {
                    estimate::estimate_install(&store, &dest, estimate::DEFAULT_BUDGET, &*s)
                });
                ui.ctx().request_repaint();
            }
            widgets::EstimateClick::Stop => self.estimate.stop(),
            widgets::EstimateClick::None => {}
        }
    }

    /// Draw. `here`: the downloaded copy came from this app's Download screen (so the
    /// step indicator may say the earlier steps are done). Returns a screen to go to.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        picker: &mut Picker,
        env: &Env,
        here: bool,
    ) -> Option<Screen> {
        let done = matches!(self.run, Op::Done(_));
        widgets::steps(
            ui,
            &Steps {
                labels: widgets::FRIEND,
                current: if done { 3 } else { 2 },
                current_done: done,
                earlier_done: here,
            },
        );
        ui.add_space(20.0);
        let (title, about) = match &self.run {
            Op::Running(_) => (
                "Installing the game",
                "You can keep using tenfold while the game installs.",
            ),
            Op::Done(_) => ("Install a game", "One last step in your game launcher."),
            _ => (
                "Choose where to install",
                "Choose the game's own folder, not the folder that holds all your games.",
            ),
        };
        widgets::header(ui, title, about);
        let mut go = None;
        let finished = self.run.done().cloned();
        let running = self.run.running();
        widgets::card(ui, |ui| match finished {
            Some((r, dest)) => go = self.done_ui(ui, &r, &dest, env),
            None if running => self.running_ui(ui),
            None => self.setup_ui(ui, picker, env),
        });
        self.delete_dialog(ui);
        go
    }

    fn setup_ui(&mut self, ui: &mut Ui, picker: &mut Picker, env: &Env) {
        let pal = palette(ui);
        match &self.run {
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                ui.add_space(widgets::SMALL_GAP);
            }
            Op::Cancelled => {
                widgets::status(ui, Tone::Info, "Installation stopped", |ui| {
                    widgets::body2(
                        ui,
                        "Files already installed are still there. Continue to finish the installation.",
                    );
                });
                ui.add_space(widgets::SMALL_GAP);
            }
            _ if self.continues() => {
                let dest = self.continuing.clone().unwrap_or_default();
                // A folder whose drive is not there (unplugged) can't be continued yet.
                let drive_gone = dest.ancestors().last().is_some_and(|root| !root.is_dir());
                let (tone, next) = if drive_gone {
                    (
                        Tone::Warning,
                        "Reconnect the drive or choose another folder.",
                    )
                } else {
                    (
                        Tone::Info,
                        "Files already installed are still there. Continue to finish the installation.",
                    )
                };
                widgets::status(ui, tone, "Installation unfinished", |ui| {
                    widgets::body2(ui, next);
                });
                ui.add_space(widgets::SMALL_GAP);
            }
            _ => {}
        }

        // The downloaded copy: a summary once known, the folder field otherwise.
        let known = matches!(self.inspect, Op::Done(_) | Op::Running(_));
        if self.edit_store || !known || path_of(&self.store).is_none() {
            if widgets::folder_row(
                ui,
                picker,
                Field::InstallStore,
                "Downloaded copy",
                "Choose the folder you downloaded into",
                &mut self.store,
                true,
            ) {
                self.inspect = Op::Idle;
                self.space = Op::Idle;
            }
        } else {
            let name = path_of(&self.store)
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let text = match &self.inspect {
                Op::Done(i) => format!("{name} · {}", format::bytes(i.info.bytes)),
                _ => name,
            };
            if widgets::folder_summary(ui, "Downloaded copy", &text, true) {
                self.edit_store = true;
            }
        }
        match &self.inspect {
            Op::Running(_) => {
                widgets::working(ui, "Reading the downloaded game…");
                return;
            }
            Op::Failed(e) => {
                let e = e.clone();
                ui.add_space(8.0);
                let mut choose = false;
                widgets::error_with(ui, &e, &mut self.show_detail, |ui| {
                    choose = widgets::secondary(ui, "Choose download folder", true);
                });
                if choose {
                    self.edit_store = true;
                    picker.open(Field::InstallStore, "Downloaded copy", &self.store);
                }
                return;
            }
            Op::Done(_) => {}
            _ => return,
        }
        ui.add_space(widgets::SMALL_GAP);

        // Where it goes.
        widgets::section(ui, "Install location");
        ui.add_space(4.0);
        let mut dest_changed = false;
        if let Op::Done(i) = &self.inspect {
            // The claim holds only while the folder is the matching game's own folder: a
            // name match says nothing about a folder chosen by hand.
            let matched = i.best.filter(|&(li, ai)| {
                let lib = &i.libraries[li];
                path_of(&self.dest).is_some_and(|d| d == lib.game_dir(&lib.apps[ai]))
            });
            if let Some((li, ai)) = matched {
                ui.horizontal_wrapped(|ui| {
                    widgets::icon(ui, Icon::CircleCheck, 20.0, pal.success);
                    ui.label(
                        RichText::new("Steam found a matching game")
                            .font(semibold(size::BODY))
                            .color(pal.success),
                    );
                    ui.label(RichText::new("·").color(pal.muted));
                    ui.label(
                        RichText::new(&i.libraries[li].apps[ai].name)
                            .font(semibold(size::BODY))
                            .color(pal.text),
                    );
                });
            } else if i.best.is_some() {
                // A Steam match exists, but another folder is chosen: no claim.
            } else if env.steam_root.is_none() {
                widgets::body2(ui, "Steam wasn't found. Choose the game's folder below.");
            } else if !i.libraries.is_empty() {
                widgets::body2(
                    ui,
                    "Steam didn't find this game. Select it from Steam below, or choose its folder.",
                );
            }
            ui.add_space(4.0);
        }
        let steam = matches!(&self.inspect, Op::Done(i) if !i.libraries.is_empty());
        let example = if steam {
            r"for example D:\SteamLibrary\steamapps\common\TheGame"
        } else {
            r"for example D:\Games\TheGame"
        };
        if widgets::folder_row(
            ui,
            picker,
            Field::InstallDest,
            "Game folder",
            example,
            &mut self.dest,
            true,
        ) {
            dest_changed = true;
        }
        if let Op::Done(i) = &self.inspect {
            if !i.libraries.is_empty() {
                let label = if i.best.is_some() {
                    "Choose another Steam game"
                } else {
                    "Select a game from Steam"
                };
                let selected = i
                    .game_in(&self.dest)
                    .unwrap_or("Select a game from Steam")
                    .to_string();
                let current = self.dest.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.set_min_height(40.0);
                    let l = widgets::field_label(ui, label);
                    let combo = egui::ComboBox::from_id_salt("steam-games")
                        .width(ui.available_width().clamp(160.0, 320.0))
                        .height(320.0)
                        .selected_text(selected)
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
                    combo.response.labelled_by(l.id);
                });
            }
        }
        if dest_changed {
            self.dest_auto = false;
            self.space = Op::Idle;
            // The Steam claim above was drawn for the old folder: draw again at once.
            ui.ctx().request_repaint();
        }
        ui.add_space(widgets::SMALL_GAP);

        // Room for it, the exact folder, and the go button.
        let mut can_start = false;
        let mut target_shown = false;
        match &self.space {
            Op::Running(_) => widgets::working(ui, "Checking space on this drive…"),
            Op::Done(s) => {
                let drive = format::drive(&s.dest).unwrap_or_else(|| "this drive".into());
                let files = match &self.inspect {
                    Op::Done(i) => format!(" · {}", format::files(i.info.files.len() as u64)),
                    _ => String::new(),
                };
                let mut rows = vec![(
                    "Game size",
                    format!("{}{files}", format::bytes(s.need.total)),
                )];
                if s.need.present > 0 {
                    rows.push(("Files already present", format::bytes(s.need.present)));
                }
                rows.push(("Space needed", format::bytes(s.need.required)));
                let free_label = format!("Free on {drive}");
                rows.push((
                    free_label.as_str(),
                    s.free
                        .map_or_else(|| "Couldn't check".to_string(), format::bytes),
                ));
                widgets::metrics(ui, &rows);
                ui.add_space(8.0);
                let fits = s.free.is_none_or(|f| s.need.fits(f));
                match s.free {
                    Some(_) if fits => {
                        ui.horizontal(|ui| {
                            widgets::icon(ui, Icon::CircleCheck, 20.0, pal.success);
                            ui.label(
                                RichText::new("Enough space")
                                    .font(semibold(size::BODY))
                                    .color(pal.success),
                            );
                        });
                    }
                    Some(free) => {
                        let (required, short) = (s.need.required, s.need.required - free);
                        let mut again = false;
                        widgets::status(ui, Tone::Danger, "Not enough space to install", |ui| {
                            widgets::body2(
                                ui,
                                format!(
                                    "{} needed · {} free. Free up {} or choose another drive. \
                                     Keep the downloaded copy until installation finishes.",
                                    format::bytes(required),
                                    format::bytes(free),
                                    format::bytes(short)
                                ),
                            );
                            widgets::actions(ui, |ui| {
                                if widgets::secondary(ui, "Choose another drive", true) {
                                    picker.open(Field::InstallDest, "Game folder", &self.dest);
                                }
                                again = widgets::secondary(ui, "Check space again", true);
                            });
                        });
                        if again {
                            self.space = Op::Idle;
                            return;
                        }
                    }
                    None => {
                        widgets::status(ui, Tone::Warning, "Couldn't check free space", |ui| {
                            widgets::body2(
                                ui,
                                "Windows couldn't tell tenfold how much space is free. Check the \
                                 drive before continuing.",
                            );
                        });
                    }
                }
                // The folder exactly as it will be used (never with a name added), for
                // the space check of this folder and copy only.
                let current = path_of(&self.dest).is_some_and(|d| d == s.dest)
                    && matches!(&self.inspect, Op::Done(i) if i.store == s.store);
                if current {
                    target_shown = true;
                    widgets::inset(ui, |ui| {
                        widgets::inset_note(ui, "Install into this folder", false);
                        widgets::inset_fact(ui, s.dest.display().to_string());
                        if fits && s.has_files && self.after_reuse {
                            // An update over the earlier install.
                            widgets::inset_note(
                                ui,
                                "Matching files stay. Different game files will be replaced. \
                                 Other files stay.",
                                true,
                            );
                        } else if fits && s.has_files {
                            widgets::inset_note(
                                ui,
                                "Files at the same path will be replaced if they differ.",
                                true,
                            );
                            widgets::inset_note(
                                ui,
                                "Matching files stay as they are. Files outside the copy are \
                                 left alone.",
                                false,
                            );
                        }
                    });
                }
                can_start = fits;
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
            }
            _ => {}
        }
        if target_shown {
            // Beside the exact folder: how long installing into it may take.
            self.estimate_ui(ui);
        }
        ui.add_space(widgets::SMALL_GAP);
        let label = if matches!(self.run, Op::Failed(_) | Op::Cancelled) || self.continues() {
            "Continue installing"
        } else {
            "Install now"
        };
        if widgets::primary(ui, label, can_start) {
            if let (Some(store), Some(dest)) = (path_of(&self.store), path_of(&self.dest)) {
                self.show_detail = false;
                // The app records the install first, then starts it (`begin`).
                self.requested = Some((store, dest));
                ui.ctx().request_repaint();
            }
        }
        if path_of(&self.dest).is_none() {
            widgets::helper(ui, "Choose the game's folder first.");
        }
    }

    fn running_ui(&mut self, ui: &mut Ui) {
        let Op::Running(job) = &self.run else {
            return;
        };
        let cancelling = job.cancelling();
        widgets::progress(ui, None, self.progress.as_ref(), "Starting installation…");
        ui.add_space(widgets::SMALL_GAP);
        widgets::field_label(ui, "Installing to");
        ui.add(
            egui::Label::new(RichText::new(self.dest.trim()).color(palette(ui).text))
                .wrap()
                .selectable(true),
        );
        ui.add_space(widgets::SMALL_GAP);
        if cancelling {
            widgets::working(ui, "Stopping installation…");
        } else if widgets::secondary(ui, "Stop installation", true) {
            self.run.cancel();
        }
        widgets::helper(
            ui,
            "If you stop, the files already installed stay. Continue later to finish.",
        );
        if let Some(c) = self
            .progress
            .as_ref()
            .and_then(|(p, _, _)| p.current.clone())
        {
            widgets::disclosure(ui, "inst-run", "Installation details", None, |ui| {
                widgets::field_label(ui, "Current file");
                ui.label(RichText::new(c).monospace());
            });
        }
    }

    fn done_ui(
        &mut self,
        ui: &mut Ui,
        r: &RestoreReport,
        dest: &Path,
        env: &Env,
    ) -> Option<Screen> {
        let pal = palette(ui);
        let mut go = None;
        let in_steam = env.steam_root.is_some()
            && dest
                .to_string_lossy()
                .to_ascii_lowercase()
                .contains("steamapps");
        widgets::result_heading(ui, Icon::CircleCheck, pal.success, "Game installed");
        ui.add_space(4.0);
        if let Op::Done(i) = &self.inspect {
            if let Some(name) = i.game_in(&dest.display().to_string()) {
                ui.label(
                    RichText::new(name)
                        .font(semibold(size::SECTION))
                        .color(pal.text),
                );
            }
        }
        ui.add(
            egui::Label::new(RichText::new(dest.display().to_string()).color(pal.text2))
                .wrap()
                .selectable(true),
        );
        ui.add_space(widgets::GAP);
        if in_steam {
            widgets::section(ui, "Finish in Steam");
            for line in [
                "1. Right-click the game in your Steam Library.",
                "2. Choose Properties → Installed Files.",
                "3. Choose Verify integrity of game files.",
            ] {
                ui.label(RichText::new(line).color(pal.text));
            }
            widgets::helper(
                ui,
                "Steam checks the files and fixes anything that differs.",
            );
        } else {
            widgets::section(ui, "Finish in your game launcher");
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Open the game's launcher. If it offers Verify or Repair, run it once to \
                         check the installation.",
                    )
                    .color(pal.text),
                )
                .wrap(),
            );
        }
        ui.add_space(widgets::SMALL_GAP);
        if widgets::primary(ui, "Done", !self.delete.running()) {
            go = Some(Screen::Home);
        }
        ui.add_space(8.0);
        widgets::disclosure(ui, "inst-done", "Installation details", None, |ui| {
            let mut rows = vec![(
                "Files installed",
                format!(
                    "{} · {}",
                    format::files(r.written),
                    format::bytes(r.written_bytes)
                ),
            )];
            if r.skipped > 0 {
                rows.push(("Matching files kept", format::files(r.skipped)));
            }
            if r.replaced > 0 {
                rows.push(("Files replaced", format::files(r.replaced)));
            }
            rows.push((
                "Game",
                format!("{} · {}", format::files(r.files), format::bytes(r.bytes)),
            ));
            widgets::facts(ui, &rows);
        });
        ui.add_space(widgets::SMALL_GAP);
        ui.separator();
        ui.add_space(widgets::SMALL_GAP);

        // Deleting the downloaded copy: offered, never done without asking.
        widgets::section(ui, "Free up space");
        match &self.delete {
            Op::Done((d, _)) => {
                ui.horizontal(|ui| {
                    widgets::icon(ui, Icon::CircleCheck, 18.0, pal.success);
                    ui.label(
                        RichText::new(format!(
                            "Download deleted. {} freed.",
                            format::bytes(d.bytes)
                        ))
                        .color(pal.text),
                    );
                });
            }
            Op::Running(_) => widgets::working(ui, "Deleting download…"),
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error_as(
                    ui,
                    Tone::Danger,
                    "The game is installed, but tenfold couldn't finish deleting the download",
                    &e,
                    &mut self.show_detail,
                    |_| {},
                );
            }
            _ => {
                let size = match &self.inspect {
                    Op::Done(i) if i.store_bytes > 0 => {
                        format!("{} ", format::bytes(i.store_bytes))
                    }
                    _ => String::new(),
                };
                widgets::body2(
                    ui,
                    format!(
                        "Keep the {size}download if you may install again. Delete it to free up space."
                    ),
                );
                if widgets::action(
                    ui,
                    Look::Secondary,
                    "Delete downloaded copy…",
                    None,
                    None,
                    !self.confirm_delete,
                )
                .clicked()
                {
                    self.confirm_delete = true;
                    self.confirm_fresh = true;
                }
            }
        }
        ui.add_space(widgets::SMALL_GAP);
        if !self.delete.running() && widgets::text_button(ui, "Install another game") {
            *self = InstallScreen::default();
        }
        go
    }

    /// "Delete this download?" with keeping it as the default (and on Escape).
    fn delete_dialog(&mut self, ui: &mut Ui) {
        if !self.confirm_delete {
            return;
        }
        let path = self.store.trim().to_string();
        let fresh = std::mem::take(&mut self.confirm_fresh);
        let ctx = ui.ctx().clone();
        let r = egui::Modal::new(egui::Id::unique("confirm-delete"))
            .frame(widgets::dialog_frame(&ctx))
            .show(&ctx, |ui| {
                let p = palette(ui);
                ui.set_width(460.0_f32.min(ctx.content_rect().width() - 64.0));
                ui.label(
                    RichText::new("Delete this download?")
                        .font(semibold(size::RESULT))
                        .color(p.text),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                        "This removes the downloaded copy from {path}. Your installed game stays \
                         where it is."
                    ))
                        .color(p.text2),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("Keep this download to save time on future updates.")
                            .color(p.text2),
                    )
                    .wrap(),
                );
                ui.add_space(16.0);
                widgets::actions(ui, |ui| {
                    let keep =
                        widgets::action(ui, Look::Primary, "Keep download", None, None, true);
                    if fresh {
                        keep.request_focus();
                    }
                    let delete =
                        widgets::action(ui, Look::Danger, "Delete download", None, None, true);
                    if keep.clicked() {
                        Some(false)
                    } else if delete.clicked() {
                        Some(true)
                    } else {
                        None
                    }
                })
            });
        match r.inner {
            Some(true) => {
                self.confirm_delete = false;
                if let Some(store) = path_of(&self.store) {
                    self.delete.start("delete-download", move |_| {
                        Ok((ops::delete_download(&store)?, store))
                    });
                }
            }
            Some(false) => self.confirm_delete = false,
            None if r.should_close() => self.confirm_delete = false,
            None => {}
        }
    }
}
