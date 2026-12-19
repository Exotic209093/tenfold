//! Download: paste a link, see the size and whether there is room, download with
//! pause, resume and automatic retry, finish with the manifest check. Once a download
//! runs, its progress is the screen; once it is done, installing is.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{Checkbox, Key, RichText, Ui};
use tenfold_share::Manifest;

use super::limit::{self, Direction, LimitEditor};
use super::theme::{palette, semibold, size};
use super::widgets::{self, Field, Look, Picker, Report, Steps, Tone};
use crate::download::{default_base_dir, folder_for, Download, Prepared, Stage};
use crate::errors::Activity;
use crate::format;
use crate::icons::Icon;
use crate::job::Op;
use crate::library::same_path;
use crate::ops::FolderState;
use crate::reuse::{self, ReuseOffer, ReusePreview};
use crate::settings::Settings;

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
    /// The last amount the download reported, for its copy and folder: shown as "Last
    /// progress" while a retry waits.
    last: Option<Last>,
    /// Whole seconds to the next automatic retry, read once per frame, so the panel,
    /// Home and the navigation count down together.
    retry_secs: Option<u64>,
    /// "Choose install folder" handed the finished download to Install (Home stops
    /// listing it).
    handed_off: bool,
    /// A report shown instead of the running job's (tests and screenshots: a fixed
    /// speed and time left).
    pinned: Option<Report>,
    /// The downloaded amount and when it was first reported, while downloading: no new
    /// bytes for [`QUIET`] is said on screen (the fetch is waiting on a read or retrying
    /// by itself before the app's own retry takes over).
    quiet: Option<(u64, Instant)>,
    /// The settings are being saved, so closing keeps the download for next time.
    pub remembers: bool,
    /// The download speed limit (the app keeps it in step with Settings).
    pub limit: LimitEditor,
    /// After Check link: whether an earlier download can hold this copy (asked on a
    /// job, for the copy `reuse_key` names). Kept while that copy downloads.
    reuse_check: Op<ReusePreview>,
    reuse_key: Option<String>,
    /// What the folder's download record says an earlier download already had (a
    /// reuse download resumed after a restart), read every frame.
    recorded_reuse: Option<u64>,
}

/// How long a download may receive nothing before the screen says so.
const QUIET: Duration = Duration::from_secs(10);

/// The amount a download reported last, and the copy and folder it was for.
#[derive(Clone, Debug)]
struct Last {
    dir: PathBuf,
    copy: String,
    done: u64,
    total: u64,
}

impl Last {
    fn of(&self, p: &Prepared) -> bool {
        self.dir == p.dir && self.copy == copy_id(&p.manifest)
    }
}

/// Which copy a manifest describes: its index file's hash and the total size.
fn copy_id(m: &Manifest) -> String {
    let index = m
        .files
        .iter()
        .find(|e| e.path == "index.bin")
        .map_or("", |e| e.blake3.as_str());
    format!("{index}:{}", m.total_bytes)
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
            last: None,
            retry_secs: None,
            handed_off: false,
            pinned: None,
            quiet: None,
            remembers: true,
            reuse_check: Op::Idle,
            reuse_key: None,
            recorded_reuse: None,
        }
    }

    /// After Check link, ask (on a job) whether an earlier download of the same game can
    /// hold this copy; the app calls it every frame with its settings. Not while a saved
    /// download is being resumed (its folder wins) or after its link changed. A folder
    /// typed after pinning the offer wins too: the offer is dropped.
    pub fn tick_reuse(&mut self, settings: &Settings) {
        self.recorded_reuse = self
            .flow
            .prepared()
            .and_then(|p| settings.download_reused(&p.dir));
        self.reuse_check.tick(Activity::CheckLink);
        let review = match &self.flow.stage {
            Stage::Ready(p) if self.flow.resuming().is_none() && !self.flow.link_changed() => {
                Some(p)
            }
            _ => None,
        };
        if let Some(p) = review {
            let key = copy_id(&p.manifest);
            if self.reuse_key.as_deref() != Some(key.as_str()) {
                let (url, m, settings) = (p.url.clone(), p.manifest.clone(), settings.clone());
                self.reuse_check.cancel();
                self.reuse_check = Op::Idle;
                self.reuse_key = Some(key);
                self.reuse_check.start("check-reuse", move |s| {
                    reuse::check_reuse(&url, &settings, &m, &*s)
                });
            }
            let typed_over = self
                .flow
                .reuse()
                .is_some_and(|o| !same_path(&o.dir, &p.dir));
            if typed_over {
                self.flow.set_reuse(None);
            }
        } else if matches!(
            self.flow.stage,
            Stage::Idle | Stage::Checking(_) | Stage::Failed { prepared: None, .. }
        ) && self.reuse_key.is_some()
        {
            // Back to a link: the next check asks again.
            self.reuse_check.cancel();
            self.reuse_check = Op::Idle;
            self.reuse_key = None;
        }
    }

    /// The earlier download offered for the copy under review, if the folder is still
    /// the suggested one or the offer's (a typed folder wins).
    fn offer(&self, p: &Prepared) -> Option<&ReuseOffer> {
        let Op::Done(ReusePreview::Offer(o)) = &self.reuse_check else {
            return None;
        };
        let suggested = folder_for("", &self.flow.base_dir, &p.manifest);
        let ours = self.reuse_key.as_deref() == Some(copy_id(&p.manifest).as_str());
        (ours
            && self.flow.resuming().is_none()
            && !self.flow.link_changed()
            && (same_path(&p.dir, &suggested) || same_path(&p.dir, &o.dir)))
        .then_some(o)
    }

    /// Whether the reuse check is still under way for the copy under review.
    pub fn checking_reuse(&self) -> bool {
        self.reuse_check.running()
    }

    /// The download in progress or finished went into an earlier download's folder.
    pub fn reused(&self) -> bool {
        match (self.flow.reuse(), self.flow.prepared()) {
            (Some(o), Some(p)) => same_path(&o.dir, &p.dir),
            _ => false,
        }
    }

    /// Show `report` for the running download instead of what its job reports, until
    /// cleared with None (tests and screenshots use it for fixed figures).
    pub fn pin_report(&mut self, report: Option<Report>) {
        self.pinned = report;
    }

    /// Say that nothing has arrived since `since` (tests and screenshots, which cannot
    /// wait for the real quiet time). The next new amount starts the count again.
    pub fn quiet_since(&mut self, since: Instant) {
        if let Some((p, _, _)) = &self.progress {
            self.quiet = Some((p.bytes_done, since));
        }
    }

    /// How long the download has received nothing, once that is [`QUIET`] or longer.
    fn quiet_for(&self) -> Option<Duration> {
        let (_, since) = self.quiet?;
        Some(since.elapsed()).filter(|d| *d >= QUIET)
    }

    /// The running download's latest progress.
    pub fn progress(&self) -> Option<&tenfold_store::Progress> {
        self.progress.as_ref().map(|(p, _, _)| p)
    }

    /// The taskbar's state for the download. While a retry waits, the bar stays at the
    /// last progress the panel shows (the copy's figures predate the attempt).
    pub fn taskbar(&self) -> crate::taskbar::TaskbarState {
        if let Stage::Waiting {
            prepared: Some(p), ..
        } = &self.flow.stage
        {
            if let Some(l) = self.last.as_ref().filter(|l| l.of(p) && l.total > 0) {
                return crate::taskbar::TaskbarState::Paused(l.done.min(l.total), l.total);
            }
        }
        crate::taskbar::for_download(&self.flow.stage, self.progress())
    }

    /// Downloading, checking, or waiting to retry.
    pub fn active(&self) -> bool {
        self.flow.busy() || matches!(self.flow.stage, Stage::Waiting { .. })
    }

    /// Advance the flow and read the progress for this frame.
    pub fn tick(&mut self) {
        self.flow.tick();
        self.progress = match &mut self.flow.stage {
            Stage::Running { job, .. } => self.pinned.clone().or_else(|| job.progress()),
            _ => None,
        };
        self.retry_secs = self.flow.retry_in().map(|d| d.as_secs() + 1);
        self.quiet = match &self.progress {
            Some((p, _, _)) if p.phase == "fetch" => match self.quiet {
                Some((done, since)) if done == p.bytes_done => Some((done, since)),
                _ => Some((p.bytes_done, Instant::now())),
            },
            _ => None,
        };
        // Keep the download's last amount (not the check's: checked is not downloaded)
        // for a retry to show; forget it for another copy or folder, and once done.
        if let (Some((p, _, _)), Some(prep)) = (&self.progress, self.flow.prepared()) {
            if p.phase == "fetch" && p.bytes_total > 0 {
                self.last = Some(Last {
                    dir: prep.dir.clone(),
                    copy: copy_id(&prep.manifest),
                    done: p.bytes_done,
                    total: p.bytes_total,
                });
            }
        }
        let keep = match (&self.last, self.flow.prepared()) {
            (Some(_), _) if matches!(self.flow.stage, Stage::Done { .. }) => false,
            (Some(l), Some(p)) => l.of(p),
            _ => true,
        };
        if !keep {
            self.last = None;
        }
        if !matches!(self.flow.stage, Stage::Done { .. }) {
            self.handed_off = false;
        }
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

    /// What the download is doing, for Home and the navigation: the same phase and the
    /// same countdown as the panel. None when there is nothing to report (also once a
    /// finished download was handed to Install).
    pub fn status(&self) -> Option<String> {
        Some(match &self.flow.stage {
            Stage::Checking(_) => "Checking link…".into(),
            Stage::Running { job, .. } if job.cancelling() => "Pausing…".into(),
            Stage::Running { .. } => match &self.progress {
                None => "Connecting…".into(),
                Some((p, _, left)) => match (widgets::short_percent(p), p.phase) {
                    (Some(pct), "check") => format!("Checking · {pct}%"),
                    (None, "check") => "Checking".into(),
                    (Some(pct), _) if self.quiet_for().is_some() => {
                        format!("{pct}% · waiting for data")
                    }
                    (None, _) if self.quiet_for().is_some() => "Waiting for data".into(),
                    (Some(pct), _) => match left {
                        Some(l) => format!("{pct}% · {} left", format::duration(*l)),
                        None => format!("{pct}%"),
                    },
                    (None, _) => "Downloading".into(),
                },
            },
            Stage::Waiting { .. } => format!("Retrying in {} s", self.retry_secs.unwrap_or(1)),
            Stage::Paused(_) => "Paused".into(),
            // Reopened after a pause: still paused, waiting for the user.
            Stage::Ready(_) if self.flow.resuming() == Some(false) => "Paused".into(),
            // Reopened to carry on, but something (space, the folder) stopped it.
            Stage::Ready(_) if self.flow.resuming() == Some(true) => "Needs attention".into(),
            Stage::Done { .. } if !self.handed_off => "Ready to install".into(),
            Stage::Failed { .. } => "Needs attention".into(),
            _ => return None,
        })
    }

    /// What closing the window now would do to the download, if it is doing anything.
    pub fn close_note(&self) -> Option<&'static str> {
        if !self.active() {
            return None;
        }
        Some(match (&self.flow.stage, self.flow.resuming()) {
            (Stage::Checking(_), None) => {
                "The link check will stop. Check the link again next time."
            }
            (Stage::Checking(_), Some(false)) => {
                "The link check will stop. Your download will stay paused."
            }
            _ => "Your download will pause and continue when you reopen tenfold.",
        })
    }

    /// Draw; returns true when "Choose install folder" was clicked.
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) -> bool {
        widgets::steps(ui, &self.steps());
        ui.add_space(20.0);
        let about = match &self.flow.stage {
            Stage::Checking(_) if self.flow.resuming().is_some() => {
                "Checking the link for your saved download."
            }
            Stage::Idle | Stage::Checking(_) | Stage::Failed { prepared: None, .. } => {
                "Paste the link your friend sent you."
            }
            Stage::Ready(_) if self.flow.resuming() == Some(false) => {
                "Check there is room, then resume the download."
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
        // Reopened after a pause: it waits for the user, says so, and shows what the
        // folder holds (measured when the link was checked).
        let reopened_paused = self.flow.resuming() == Some(false);
        if reopened_paused {
            widgets::status(ui, Tone::Info, "Download paused", |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                if p.need.present > 0 {
                    saved_amount(ui, p);
                }
                widgets::inset_note(
                    ui,
                    "Your download is paused. Resume when you're ready.",
                    false,
                );
            });
        } else {
            widgets::section(ui, "Ready to download");
            ui.add_space(4.0);
            let mut rows = vec![("Download size", format::bytes(p.manifest.total_bytes))];
            if p.need.present > 0 {
                rows.push(("Already downloaded", format::bytes(p.need.present)));
                rows.push(("Left to download", format::bytes(p.need.to_write)));
            }
            widgets::facts(ui, &rows);
            if let Some(o) = self.offer(p).cloned() {
                self.offer_ui(ui, &o);
            }
        }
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
        } else if reopened_paused {
            "Resume download"
        } else if p.need.present > 0 && !self.reused() {
            // (Into an earlier download's folder, the files there are the earlier copy:
            // this download has not started.)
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

    /// "Earlier download found": the folder, what is already there, and the choice,
    /// unchecked until chosen. Choosing it (or not) measures the folder and space again.
    fn offer_ui(&mut self, ui: &mut Ui, o: &ReuseOffer) {
        let mut on = self.flow.reuse().is_some();
        widgets::inset(ui, |ui| {
            widgets::inset_note(ui, "Earlier download found", false);
            widgets::inset_fact(ui, o.dir.display().to_string());
            widgets::inset_note(
                ui,
                format!(
                    "{} of the new {} is already there.",
                    format::bytes(o.reusable_bytes),
                    format::bytes(o.total_bytes)
                ),
                false,
            );
            let label = format!(
                "Use earlier download · About {} left to download",
                format::bytes(o.remaining_bytes)
            );
            if ui.add(Checkbox::new(&mut on, label)).changed() {
                self.message = None;
                self.flow.set_reuse(if on { Some(o.clone()) } else { None });
                self.edit_folder = false;
                ui.ctx().request_repaint();
            }
            widgets::inset_note(
                ui,
                "This replaces the earlier downloaded copy. Your installed game stays as it \
                 is until you install again.",
                true,
            );
            widgets::inset_note(
                ui,
                "Missing or damaged files may need downloading again.",
                false,
            );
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
        let quiet = self.quiet_for().filter(|_| !checking && !cancelling);
        widgets::progress_quiet(
            ui,
            None,
            self.progress.as_ref(),
            "Connecting to your friend's computer…",
            quiet.is_some(),
        );
        if checking {
            widgets::helper(
                ui,
                "Download finished. This percentage shows how much has been checked.",
            );
        }
        if let Some(quiet) = quiet {
            ui.add_space(8.0);
            widgets::message(
                ui,
                Tone::Info,
                &format!(
                    "No data received for {} s. tenfold keeps trying to reach your \
                     friend's computer and continues by itself.",
                    quiet.as_secs()
                ),
            );
        }
        ui.add_space(widgets::SMALL_GAP);
        if cancelling {
            widgets::working(
                ui,
                if checking {
                    "Pausing check…"
                } else {
                    "Pausing download…"
                },
            );
        } else if widgets::action(
            ui,
            Look::Secondary,
            if checking {
                "Pause check"
            } else {
                "Pause download"
            },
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
            if checking {
                "When you resume, tenfold checks the files again."
            } else if self.remembers {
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
            ui.spacing_mut().item_spacing.y = 4.0;
            saved_amount(ui, p);
            widgets::inset_note(ui, "Resume when you're ready.", false);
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
        let resume = if p.need.to_write == 0 {
            "Check downloaded files"
        } else {
            "Resume download"
        };
        widgets::actions(ui, |ui| {
            if widgets::primary(ui, resume, true) {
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
        let (attempt, error) = (*attempt, error.clone());
        // What the download reported last for this copy and folder; nothing without a
        // report (never a made-up zero, never the check's figures).
        let last = prepared
            .as_ref()
            .and_then(|p| self.last.as_ref().filter(|l| l.of(p)))
            .map(|l| format::bytes_of(l.done, l.total));
        let has_prepared = prepared.is_some();
        let left = self.retry_secs.unwrap_or(1);
        let pal = palette(ui);
        widgets::status(ui, Tone::Waiting, "Connection interrupted", |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(
                RichText::new(format!(
                    "Trying again in {left} {}",
                    if left == 1 { "second" } else { "seconds" }
                ))
                .font(semibold(size::BODY))
                .color(pal.text),
            );
            if let Some(amount) = last {
                widgets::inset_fact(ui, format!("Last progress · {amount}"));
            }
            widgets::inset_note(
                ui,
                if has_prepared {
                    "Leave tenfold open. It will try again automatically."
                } else {
                    "The link will be checked again automatically."
                },
                false,
            );
            ui.add_space(12.0 - 4.0);
            widgets::actions(ui, |ui| {
                if widgets::primary(ui, "Try now", true) {
                    self.start();
                }
                let stop = if has_prepared {
                    widgets::action(
                        ui,
                        Look::Secondary,
                        "Pause download",
                        Some(Icon::PlayerPause),
                        None,
                        true,
                    )
                } else {
                    widgets::action(ui, Look::Secondary, "Cancel check", None, None, true)
                };
                if stop.clicked() {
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
        // The total the check confirmed, not what this attempt received. After a reuse,
        // what the folder lacked at the start, and what was already there.
        let reused = self.flow.reused_bytes().or(self.recorded_reuse);
        widgets::inset_fact(ui, done_line(check.bytes, reused));
        widgets::body2(ui, "All downloaded files passed the check.");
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
                (
                    "Received on the last attempt",
                    format::bytes(fetch.received_bytes),
                ),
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
        if next {
            self.handed_off = true;
        }
        next
    }

    fn failed_ui(&mut self, ui: &mut Ui) {
        let Stage::Failed { error, .. } = &self.flow.stage else {
            return;
        };
        let mut error = error.clone();
        let link_gone = error.kind == crate::errors::Kind::LinkGone;
        // Mid-download there is no link field here: point at the button that is.
        if link_gone {
            error.next = "Ask your friend for a new link. Choose Use another link and keep the \
                          same download folder."
                .into();
        }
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
        let pinned = self.flow.reuse().is_some();
        self.message = self.flow.start().err();
        // The offer no longer held: the reason is shown and the offer goes (the
        // download is back on its own folder).
        if pinned && self.flow.reuse().is_none() && self.message.is_some() {
            self.reuse_check = Op::Done(ReusePreview::None);
        }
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

/// What a paused download's folder holds: "18.0 of 48.0 GB downloaded", then what is
/// left (as measured from the folder, not from the last report).
fn saved_amount(ui: &mut Ui, p: &Prepared) {
    widgets::inset_fact(
        ui,
        format!(
            "{} downloaded",
            format::bytes_of(p.need.present, p.need.total)
        ),
    );
    widgets::inset_note(
        ui,
        if p.need.to_write == 0 {
            "All files are downloaded. Check them to finish.".to_string()
        } else {
            format!("{} left", format::bytes(p.need.to_write))
        },
        false,
    );
}

/// The finished line: the copy's checked size, or after a reuse what was downloaded
/// (the copy less what the earlier download already had) and what was already there.
fn done_line(total: u64, reused: Option<u64>) -> String {
    match reused.filter(|&r| r > 0) {
        Some(r) => format!(
            "{} downloaded. {} was already there.",
            format::bytes(total.saturating_sub(r)),
            format::bytes(r.min(total))
        ),
        None => format!("{} downloaded.", format::bytes(total)),
    }
}
