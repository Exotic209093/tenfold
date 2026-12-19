//! Update a prepared copy after the launcher patched the game (part of Prepare, entered
//! from the Library's **Review game update**): a review of the patched game folder with
//! the copy's own rules and fresh suggestions, then [`crate::ops::update_copy`] on a job.
//!
//! The update never removes anything from the copy, so leaving out more files routes to
//! **Prepare a new copy**; a copy being shared is never updated (sharing is stopped on
//! Share, never here). The plain logic is in [`crate::updating`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, RichText, Ui};

use super::pack::rule_row;
use super::theme::palette;
use super::widgets::{self, Look, Report, Steps, Tone};
use crate::errors::{explain_update, Activity, Explained, Kind};
use crate::format;
use crate::icons::Icon;
use crate::job::{Op, Shared};
use crate::library::PreparedRecord;
use crate::ops::{self, Committed, Refusal, UpdatePlan, UpdatedCopy};
use crate::presets::Preset;
use crate::updating::{self, Review};
use tenfold_store::Reporter;

/// What the screen asks the app to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Go {
    /// Share this copy (after the update).
    Share(PathBuf),
    /// Show Share as it is (to stop sharing there).
    ToShare,
    /// Prepare a new copy from the game folder with these rules, in a new folder.
    PrepareNew {
        src: Option<PathBuf>,
        rules: String,
        store: PathBuf,
        preset: Preset,
    },
    Library,
}

/// Why the update can't start because of other work on the copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// The copy is being shared (or sharing is starting).
    Sharing,
    /// Another job reads the copy (a check, an install, a new copy made from it).
    InUse,
}

type Prepared = Result<(UpdatePlan, Review), Refusal>;

#[derive(Default)]
pub struct UpdateScreen {
    /// The copy to update, as the Library recorded it.
    pub record: Option<PreparedRecord>,
    /// The plan and the review of the patched game folder, or why there is none.
    review: Op<Prepared>,
    /// Suggestions chosen with Leave out (they need a new copy).
    pub leave_out: Vec<String>,
    /// "I reviewed what my friend will receive".
    pub reviewed: bool,
    pub run: Op<UpdatedCopy>,
    /// Update file list, after an update whose file list couldn't be written.
    fix: Op<()>,
    progress: Option<Report>,
    show_detail: bool,
    fix_detail: bool,
    /// A commit the running update reported from its worker (taken once, for the
    /// record): filled the moment the new index is in place, before the file list.
    committed: Arc<Mutex<Option<Committed>>>,
}

impl UpdateScreen {
    /// Review an update of `record`'s copy. Refused while an update runs.
    pub fn open(&mut self, record: PreparedRecord) -> bool {
        if self.run.running() || self.fix.running() {
            return false;
        }
        // A commit not yet taken stays with the screen.
        let committed = self.committed.clone();
        *self = Self {
            record: Some(record),
            committed,
            ..Self::default()
        };
        self.look_again();
        true
    }

    /// Run the review (again).
    fn look_again(&mut self) {
        let Some(r) = self.record.clone() else { return };
        self.leave_out.clear();
        self.reviewed = false;
        self.review = Op::Idle;
        self.review
            .start("update-review", move |_| updating::prepare(&r));
    }

    /// The copy this screen is about.
    pub fn store(&self) -> Option<&Path> {
        self.record.as_ref().map(|r| r.store.as_path())
    }

    pub fn running(&self) -> bool {
        self.run.running()
    }

    pub fn working(&self) -> bool {
        self.run.running() || self.review.running() || self.fix.running()
    }

    pub fn cancel(&self) {
        self.run.cancel();
        self.review.cancel();
    }

    /// The running update's latest progress.
    pub fn progress(&self) -> Option<&tenfold_store::Progress> {
        self.progress.as_ref().map(|(p, _, _)| p)
    }

    /// The commit of this screen's update, once: the record takes the new identity
    /// ([`crate::settings::Settings::record_updated`]). Ready as soon as the index is
    /// committed, also while the file list is still being written.
    pub fn take_committed(&self) -> Option<Committed> {
        self.committed.lock().ok()?.take()
    }

    /// Start the update of `plan`. `progress` wraps the job's reporter (tests hold the
    /// update at a phase with it; the window passes it through).
    pub fn start_with(
        &mut self,
        plan: UpdatePlan,
        progress: impl FnOnce(Arc<Shared>) -> Arc<dyn Reporter> + Send + 'static,
    ) -> bool {
        let slot = self.committed.clone();
        self.show_detail = false;
        self.run.start("update", move |s| {
            ops::update_copy_with(&plan, progress(s), &|c| {
                if let Ok(mut g) = slot.lock() {
                    *g = Some(c.clone());
                }
            })
        })
    }

    /// A number for the state (the window scrolls to the top when it changes).
    pub fn state(&self) -> u8 {
        match (&self.run, &self.review) {
            (Op::Running(_), _) => 3,
            (Op::Done(_), _) => 4,
            (Op::Failed(_), _) => 5,
            (Op::Cancelled, _) => 6,
            (_, Op::Done(Err(_))) => 7,
            (_, Op::Done(Ok(_))) => 2,
            _ => 1,
        }
    }

    /// What the update is doing, for the navigation and Home.
    pub fn status(&self) -> Option<String> {
        match &self.run {
            Op::Running(job) if job.cancelling() => Some("Stopping…".into()),
            Op::Running(_) => Some(
                match self
                    .progress
                    .as_ref()
                    .and_then(|(p, _, _)| widgets::short_percent(p))
                {
                    Some(pct) => format!("Updating copy · {pct}%"),
                    None => "Updating copy".into(),
                },
            ),
            _ if self.fix.running() => Some("Updating file list…".into()),
            _ => None,
        }
    }

    pub fn tick(&mut self) {
        self.review.tick_with(explain_update);
        self.run.tick_with(explain_update);
        self.fix.tick(Activity::Share);
        self.progress = match &mut self.run {
            Op::Running(job) => job.progress(),
            _ => None,
        };
    }

    /// Draw. `blocked`: other work on this copy that rules the update out now.
    pub fn show(&mut self, ui: &mut Ui, blocked: Option<Blocked>) -> Option<Go> {
        widgets::steps(
            ui,
            &Steps {
                labels: widgets::OWNER,
                current: 0,
                current_done: matches!(self.run, Op::Done(_)),
                earlier_done: true,
            },
        );
        ui.add_space(20.0);
        let running = self.run.running();
        if running {
            widgets::header(
                ui,
                "Updating the copy",
                "You can keep using tenfold. Stopping leaves your previous copy as it was.",
            );
        } else {
            widgets::header(
                ui,
                "Update a prepared copy",
                "Bring your prepared copy up to date after your launcher updates the game.",
            );
        }
        let mut go = None;
        widgets::card(ui, |ui| {
            if self.record.is_none() {
                widgets::body2(ui, "Choose a prepared copy in the Library to update it.");
                ui.add_space(widgets::SMALL_GAP);
                if widgets::secondary(ui, "Go to Library", true) {
                    go = Some(Go::Library);
                }
            } else if running {
                self.running_ui(ui);
            } else if matches!(self.run, Op::Done(_)) {
                go = self.done_ui(ui);
            } else if matches!(&self.run, Op::Failed(e) if e.kind == Kind::StaleManifest) {
                go = self.stale_ui(ui);
            } else {
                go = self.setup_ui(ui, blocked);
            }
        });
        go
    }

    fn setup_ui(&mut self, ui: &mut Ui, blocked: Option<Blocked>) -> Option<Go> {
        let mut go = None;
        let record = self.record.clone()?;
        match &self.run {
            Op::Cancelled => {
                widgets::message(
                    ui,
                    Tone::Info,
                    "Update stopped. Your previous copy is unchanged.",
                );
                ui.add_space(widgets::SMALL_GAP);
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                ui.add_space(widgets::SMALL_GAP);
            }
            _ => {}
        }
        path_fact(
            ui,
            "Game folder",
            &record
                .source
                .as_ref()
                .map_or_else(|| "Not recorded".into(), |p| p.display().to_string()),
        );
        path_fact(ui, "Prepared copy", &record.store.display().to_string());
        ui.add_space(widgets::SMALL_GAP);
        match blocked {
            Some(Blocked::Sharing) => {
                widgets::status(ui, Tone::Warning, "Stop sharing before updating", |ui| {
                    widgets::body2(ui, "Your friend's download will be interrupted.");
                    ui.add_space(4.0);
                    if widgets::secondary(ui, "Go to Share", true) {
                        go = Some(Go::ToShare);
                    }
                });
                ui.add_space(widgets::SMALL_GAP);
            }
            Some(Blocked::InUse) => {
                widgets::message(
                    ui,
                    Tone::Warning,
                    "tenfold is using this copy right now. Update it when that has finished.",
                );
                ui.add_space(widgets::SMALL_GAP);
            }
            None => {}
        }
        let new_copy = |more: &[String]| Go::PrepareNew {
            src: record.source.clone(),
            rules: updating::combined_rules(&record.exclude, more),
            store: updating::new_copy_folder(&record.store),
            preset: record.preset,
        };
        match &self.review {
            Op::Idle | Op::Running(_) => {
                widgets::working(ui, "Looking at the game folder…");
            }
            Op::Cancelled => {
                if widgets::secondary(ui, "Look again", true) {
                    self.look_again();
                }
            }
            Op::Failed(e) => {
                let e = e.clone();
                let mut again = false;
                widgets::error_with(ui, &e, &mut self.show_detail, |ui| {
                    again = widgets::secondary(ui, "Try again", true);
                });
                if again {
                    self.look_again();
                }
            }
            Op::Done(Err(refusal)) => {
                let refusal = refusal.clone();
                let retry = matches!(
                    refusal,
                    Refusal::GameFolderMissing(_) | Refusal::GameFolderUnreadable
                );
                let mut again = false;
                widgets::status(ui, Tone::Warning, refusal.summary(), |ui| {
                    widgets::body2(ui, refusal.next());
                    ui.add_space(4.0);
                    if retry {
                        again = widgets::secondary(ui, "Try again", true);
                    } else if widgets::secondary(ui, "Prepare a new copy", true) {
                        go = Some(new_copy(&[]));
                    }
                });
                if again {
                    self.look_again();
                }
            }
            Op::Done(Ok((plan, review))) => {
                let (plan, review) = (plan.clone(), review.clone());
                if let Some(g) = self.review_ui(ui, &plan, &review, blocked, &new_copy) {
                    go = Some(g);
                }
            }
        }
        go
    }

    /// The review: rules kept, fresh suggestions, what the copy will hold, the room
    /// needed, the confirmation, and Update copy.
    fn review_ui(
        &mut self,
        ui: &mut Ui,
        plan: &UpdatePlan,
        review: &Review,
        blocked: Option<Blocked>,
        new_copy: &dyn Fn(&[String]) -> Go,
    ) -> Option<Go> {
        let pal = palette(ui);
        let mut go = None;
        let kept = &plan.exclude;
        widgets::section(
            ui,
            &format!(
                "Protect your personal files · {} kept",
                match kept.len() {
                    1 => "1 rule".to_string(),
                    n => format!("{} rules", format::count(n as u64)),
                }
            ),
        );
        widgets::body2(
            ui,
            "Check for new saves, logs and personal files. tenfold can miss some.",
        );
        ui.add_space(4.0);
        for pat in kept {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                widgets::icon(ui, Icon::CircleCheck, 18.0, pal.success);
                ui.add(egui::Label::new(RichText::new(pat).monospace().color(pal.text)).wrap());
            });
        }
        if !kept.is_empty() {
            widgets::helper(ui, "Left out before. They stay left out.");
            ui.add_space(4.0);
        }
        // Fresh suggestions over the files the copy would hold.
        let mut add = None;
        let fresh: Vec<_> = review
            .suggestions
            .iter()
            .filter(|s| !self.leave_out.contains(&s.pattern))
            .collect();
        if fresh.is_empty() {
            widgets::helper(
                ui,
                "No more suggestions. Check for personal files before sharing.",
            );
        }
        for s in fresh {
            let detail = format!(
                "{} · {} · {}",
                s.reason,
                format::files(s.files),
                format::bytes(s.bytes)
            );
            let name = format!("Leave out {}", s.pattern);
            if rule_row(
                ui,
                (Icon::AlertTriangle, pal.warning),
                &s.pattern,
                &detail,
                (Look::Secondary, "Leave out", &name),
            ) {
                add = Some(s.pattern.clone());
            }
        }
        if let Some(p) = add {
            self.leave_out.push(p);
        }
        let mut undo = None;
        for pat in &self.leave_out {
            let name = format!("Undo leaving out {pat}");
            if rule_row(
                ui,
                (Icon::CircleCheck, pal.success),
                pat,
                "New: needs a new copy",
                (Look::Text, "Undo", &name),
            ) {
                undo = Some(pat.clone());
            }
        }
        if let Some(p) = undo {
            self.leave_out.retain(|q| q != &p);
        }
        if !self.leave_out.is_empty() {
            ui.add_space(4.0);
            let refusal = Refusal::NewExclusions(self.leave_out.clone());
            widgets::status(ui, Tone::Warning, refusal.summary(), |ui| {
                widgets::body2(ui, refusal.next());
                ui.add_space(4.0);
                if widgets::secondary(ui, "Prepare a new copy", true) {
                    go = Some(new_copy(&self.leave_out));
                }
            });
        }
        ui.add_space(8.0);
        widgets::inset(ui, |ui| {
            widgets::inset_fact(
                ui,
                format!(
                    "In the copy · {} · {}",
                    format::files(review.kept_files),
                    format::bytes(review.kept_bytes)
                ),
            );
            widgets::inset_fact(
                ui,
                format!(
                    "Left out · {} · {}",
                    format::files(review.left_files),
                    format::bytes(review.left_bytes)
                ),
            );
        });
        ui.add_space(widgets::SMALL_GAP);
        let space = review.space_blocker();
        match &space {
            Some(m) => widgets::message(ui, Tone::Danger, m),
            None => {
                widgets::helper(
                    ui,
                    format!(
                        "Up to {} more on the copy's drive.",
                        format::bytes(review.need.required)
                    ),
                );
            }
        }
        ui.add_space(8.0);
        ui.checkbox(
            &mut self.reviewed,
            RichText::new("I reviewed what my friend will receive").color(pal.text),
        );
        ui.add_space(widgets::SMALL_GAP);
        let ready =
            self.reviewed && self.leave_out.is_empty() && blocked.is_none() && space.is_none();
        if widgets::primary(ui, "Update copy", ready) {
            self.start_with(plan.clone(), |s| s);
        }
        go
    }

    fn running_ui(&mut self, ui: &mut Ui) {
        let Op::Running(job) = &self.run else {
            return;
        };
        let cancelling = job.cancelling();
        let phase = self.progress.as_ref().map(|(p, _, _)| p.phase);
        widgets::progress(ui, None, self.progress.as_ref(), "Starting the update…");
        ui.add_space(widgets::SMALL_GAP);
        if !updating::can_stop(phase) {
            widgets::helper(ui, "Almost done. This step can't be stopped.");
        } else if cancelling {
            widgets::working(ui, "Stopping the update…");
        } else {
            if widgets::secondary(ui, "Stop update", true) {
                self.run.cancel();
            }
            widgets::helper(ui, "Stopping leaves your previous copy as it was.");
        }
    }

    fn done_ui(&mut self, ui: &mut Ui) -> Option<Go> {
        let Op::Done(u) = &self.run else {
            return None;
        };
        let u = u.clone();
        let store = self.store()?.to_path_buf();
        let pal = palette(ui);
        widgets::result_heading(ui, Icon::CircleCheck, pal.success, "Copy updated");
        ui.add_space(8.0);
        widgets::facts(
            ui,
            &[
                ("Full download", format::bytes(u.store_bytes)),
                (
                    "With the previous complete copy",
                    format::bytes(u.fetch_bytes),
                ),
            ],
        );
        if u.fetch_bytes == 0 {
            widgets::body2(ui, "Nothing new to download.");
        }
        if u.old_data_kept {
            ui.add_space(8.0);
            widgets::inset(ui, |ui| {
                widgets::inset_note(
                    ui,
                    "Data from changed or removed game files stays in the copy's older files. \
                     To remove anything previously shared, prepare a new copy.",
                    true,
                );
            });
        }
        ui.add_space(8.0);
        widgets::body2(ui, "Send your friend the new link.");
        ui.add_space(widgets::SMALL_GAP);
        let mut go = None;
        widgets::actions(ui, |ui| {
            if widgets::primary_next(ui, "Create sharing link", true) {
                go = Some(Go::Share(store.clone()));
            }
            if widgets::secondary(ui, "Back to Library", true) {
                go = Some(Go::Library);
            }
        });
        go
    }

    /// Updated, but the file list couldn't be written: Update file list, here.
    fn stale_ui(&mut self, ui: &mut Ui) -> Option<Go> {
        let Op::Failed(e) = &self.run else {
            return None;
        };
        let e: Explained = e.clone();
        let store = self.store()?.to_path_buf();
        if self.fix.done().is_some() {
            widgets::status(ui, Tone::Success, "File list updated", |ui| {
                widgets::body2(ui, "Send your friend the new link.");
            });
            ui.add_space(widgets::SMALL_GAP);
            let mut go = None;
            widgets::actions(ui, |ui| {
                if widgets::primary_next(ui, "Create sharing link", true) {
                    go = Some(Go::Share(store.clone()));
                }
            });
            return go;
        }
        let fixing = self.fix.running();
        let mut fix = false;
        widgets::error_with(ui, &e, &mut self.show_detail, |ui| {
            if fixing {
                widgets::working(ui, "Updating the file list…");
            } else {
                fix = widgets::secondary(ui, "Update file list", true);
            }
        });
        if let Op::Failed(fe) = &self.fix {
            let fe = fe.clone();
            ui.add_space(widgets::SMALL_GAP);
            widgets::error_as(
                ui,
                Tone::Danger,
                "Couldn't update the file list",
                &fe,
                &mut self.fix_detail,
                |_| {},
            );
        }
        if fix {
            self.fix.start("manifest", move |s| {
                ops::update_manifest(&store, &*s).map(|_| ())
            });
        }
        None
    }
}

/// A folder the screen is about, shown (not chosen): label, then the path, selectable.
fn path_fact(ui: &mut Ui, label: &str, path: &str) {
    let p = palette(ui);
    widgets::field_label(ui, label);
    ui.horizontal(|ui| {
        widgets::icon(ui, Icon::Folder, 20.0, p.text2);
        ui.add(
            egui::Label::new(RichText::new(path).color(p.text))
                .wrap()
                .selectable(true),
        );
    });
}
