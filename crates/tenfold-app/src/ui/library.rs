//! Library: the games and copies tenfold remembers on this PC, in groups (downloads,
//! installed games, prepared copies), one entry open at a time with its single main
//! action, its health in plain words, and **More options** (check, forget).
//!
//! The list comes from [`crate::library::library`], which looks at the disk (folders,
//! sizes), so it runs on a job: on opening the screen, after the records change, and on
//! **Refresh Library**. A result from an older request is discarded. Entries hold no
//! share link, and nothing here shows one. Forgetting an entry only edits the list;
//! files stay where they are.

use std::path::{Path, PathBuf};

use eframe::egui::{self, Align, Layout, RichText, Ui, WidgetInfo};

use super::theme::{palette, semibold, size};
use super::widgets::{self, Look, Tone};
use crate::format;
use crate::icons::Icon;
use crate::job::{Job, Outcome};
use crate::library::{library, same_path, Entry, EntryKey, Health, Kind};
use crate::settings::Settings;

/// What the rest of the app is doing with folders, for the entries' actions.
#[derive(Clone, Debug, Default)]
pub struct InUse {
    /// The Download screen's folder and its live status (running, paused, retrying).
    pub download: Option<(PathBuf, String)>,
    /// The download that can be resumed after a restart (its link is saved).
    pub pending: Option<PathBuf>,
    /// An install running: its copy and game folder.
    pub install: Option<(PathBuf, PathBuf)>,
    /// The copy being shared, and whether sharing is on.
    pub sharing: Option<PathBuf>,
    /// A copy being checked.
    pub checking: Option<PathBuf>,
    /// A copy being prepared.
    pub preparing: Option<PathBuf>,
    /// A copy being updated after a patch.
    pub updating: Option<PathBuf>,
}

impl InUse {
    pub(super) fn uses(&self, p: &Path) -> bool {
        let eq = |q: &Option<PathBuf>| q.as_deref().is_some_and(|q| same_path(q, p));
        self.download.as_ref().is_some_and(|(d, _)| same_path(d, p))
            || self
                .install
                .as_ref()
                .is_some_and(|(s, d)| same_path(s, p) || same_path(d, p))
            || eq(&self.sharing)
            || eq(&self.checking)
            || eq(&self.preparing)
            || eq(&self.updating)
    }
}

/// What the user chose; the app carries it out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Show the Download screen as it is (a download running or paused).
    ViewDownload,
    /// Continue an unfinished download in its folder (its link is checked again, or
    /// asked for when it was not saved).
    ResumeDownload(PathBuf),
    ChooseInstallFolder(PathBuf),
    ShareCopy(PathBuf),
    OpenFolder(PathBuf),
    CheckCopy(PathBuf),
    /// Review an update of this prepared copy after a game patch.
    ReviewUpdate(PathBuf),
    Forget(EntryKey),
    DownloadGame,
    PrepareGame,
}

pub struct LibraryScreen {
    entries: Vec<Entry>,
    /// A list has arrived at least once.
    loaded: bool,
    /// The refresh under way and the request it answers.
    job: Option<(u64, Job<Vec<Entry>>)>,
    /// The latest request; results for older ones are dropped.
    generation: u64,
    /// The records the list was asked for (a change asks again).
    asked: Option<Records>,
    /// The entry open, by identity.
    pub open: Option<EntryKey>,
    /// More options is open for the open entry.
    more: bool,
    /// Asking whether to forget this entry.
    confirm: Option<EntryKey>,
    /// The confirmation just opened (its safe choice takes the keyboard once).
    confirm_fresh: bool,
    /// Said after an entry was forgotten.
    forgotten: Option<String>,
    error: Option<String>,
}

/// The parts of the settings the list is made from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Records {
    prepared: Vec<crate::library::PreparedRecord>,
    downloads: Vec<crate::library::DownloadRecord>,
    installs: Vec<crate::library::InstallRecord>,
    pending: Option<PathBuf>,
    downloaded: Option<PathBuf>,
    packed: Option<PathBuf>,
}

impl Records {
    fn of(s: &Settings) -> Self {
        Self {
            prepared: s.prepared.clone(),
            downloads: s.downloads.clone(),
            installs: s.installs.clone(),
            pending: s.download.as_ref().map(|d| d.dir.clone()),
            downloaded: s.downloaded_store.clone(),
            packed: s.packed_store.clone(),
        }
    }
}

impl Default for LibraryScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl LibraryScreen {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            loaded: false,
            job: None,
            generation: 0,
            asked: None,
            open: None,
            more: false,
            confirm: None,
            confirm_fresh: false,
            forgotten: None,
            error: None,
        }
    }

    /// The entries as last listed.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// A refresh is running.
    pub fn refreshing(&self) -> bool {
        self.job.is_some()
    }

    /// Ask for a fresh list (off the UI thread). An answer to an earlier request that
    /// arrives later is dropped.
    pub fn refresh(&mut self, settings: &Settings) {
        self.generation += 1;
        if let Some((_, job)) = &self.job {
            job.cancel();
        }
        self.asked = Some(Records::of(settings));
        let s = settings.clone();
        self.job = Some((
            self.generation,
            Job::spawn("library", move |_| Ok(library(&s))),
        ));
    }

    /// Collect a finished refresh, and ask again when the records changed. Call every
    /// frame while the screen is shown.
    pub fn tick(&mut self, settings: &Settings) {
        if self.asked.as_ref() != Some(&Records::of(settings)) {
            self.refresh(settings);
        }
        let Some((gen, job)) = &mut self.job else {
            return;
        };
        let gen = *gen;
        let Some(outcome) = job.poll() else { return };
        self.job = None;
        if gen != self.generation {
            return;
        }
        match outcome {
            Outcome::Done(entries) => {
                self.entries = entries;
                self.loaded = true;
                self.error = None;
            }
            Outcome::Cancelled => {}
            Outcome::Failed(e) => self.error = Some(format!("{e:#}")),
        }
    }

    /// Open the entry for `path` of `kind` (Home's View in Library).
    pub fn open_entry(&mut self, key: EntryKey) {
        self.open = Some(key);
        self.more = false;
    }

    /// Draw. Returns what to do.
    pub fn show(&mut self, ui: &mut Ui, settings: &Settings, in_use: &InUse) -> Option<Action> {
        self.tick(settings);
        let mut action = None;
        widgets::header(
            ui,
            "Library",
            "Games and copies tenfold remembers on this PC.",
        );
        if let Some(name) = &self.forgotten {
            widgets::status(ui, Tone::Info, "Entry forgotten", |ui| {
                widgets::body2(
                    ui,
                    format!("tenfold no longer remembers {name}. Its files are still on this PC."),
                );
            });
            ui.add_space(widgets::SMALL_GAP);
        }
        widgets::card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let busy = self.job.is_some();
                if widgets::action(ui, Look::Secondary, "Refresh Library", None, None, !busy)
                    .clicked()
                {
                    self.forgotten = None;
                    self.refresh(settings);
                }
                if busy {
                    ui.add(egui::Spinner::new().size(18.0).color(palette(ui).primary));
                    widgets::helper(ui, "Checking folders…");
                }
            });
            if let Some(e) = self.error.clone() {
                ui.add_space(8.0);
                let mut show = false;
                widgets::status(ui, Tone::Danger, "Couldn't check the folders", |ui| {
                    widgets::body2(ui, "Try Refresh Library again.");
                    widgets::technical(ui, &e, &mut show);
                });
            }
            ui.add_space(widgets::SMALL_GAP);
            if !self.loaded {
                widgets::working(ui, "Looking at the folders tenfold remembers…");
                return;
            }
            if self.entries.is_empty() {
                widgets::body2(
                    ui,
                    "Games and copies you work on in tenfold will appear here.",
                );
                ui.add_space(widgets::SMALL_GAP);
                widgets::actions(ui, |ui| {
                    if widgets::primary(ui, "Download a game", true) {
                        action = Some(Action::DownloadGame);
                    }
                    if widgets::secondary(ui, "Prepare a game", true) {
                        action = Some(Action::PrepareGame);
                    }
                });
                return;
            }
            let entries = self.entries.clone();
            let groups: [(&str, Vec<&Entry>); 3] = [
                (
                    "Downloads",
                    entries
                        .iter()
                        .filter(|e| matches!(e.kind, Kind::Downloading | Kind::Downloaded))
                        .collect(),
                ),
                (
                    "Installed games",
                    entries
                        .iter()
                        .filter(|e| e.kind == Kind::Installed)
                        .collect(),
                ),
                (
                    "Prepared copies",
                    entries
                        .iter()
                        .filter(|e| e.kind == Kind::Prepared)
                        .collect(),
                ),
            ];
            let mut first = true;
            for (title, list) in groups {
                if list.is_empty() {
                    continue;
                }
                if !first {
                    ui.add_space(widgets::SMALL_GAP);
                    ui.separator();
                    ui.add_space(4.0);
                }
                first = false;
                ui.label(
                    RichText::new(format!("{title} · {}", list.len()))
                        .font(semibold(size::SECTION))
                        .color(palette(ui).text),
                );
                ui.add_space(4.0);
                for e in list {
                    // Installs of the same game folder from different copies are told
                    // apart by their copy.
                    let twin = e.kind == Kind::Installed
                        && entries
                            .iter()
                            .filter(|o| o.kind == Kind::Installed && same_path(&o.path, &e.path))
                            .count()
                            > 1;
                    let update =
                        (e.kind == Kind::Prepared).then(|| update_offer(e, settings, in_use));
                    if let Some(a) = self.entry_ui(ui, e, twin, in_use, update) {
                        action = Some(a);
                    }
                }
            }
        });
        self.forget_dialog(ui, &mut action);
        if let Some(Action::Forget(key)) = &action {
            self.forgotten = self
                .entries
                .iter()
                .find(|e| &e.key == key)
                .map(|e| e.name.clone());
            if self.open.as_ref() == Some(key) {
                self.open = None;
            }
        }
        action
    }

    /// `update`: for a prepared copy, whether Review game update can be chosen, and why
    /// not.
    fn entry_ui(
        &mut self,
        ui: &mut Ui,
        e: &Entry,
        twin: bool,
        in_use: &InUse,
        update: Option<(bool, Option<String>)>,
    ) -> Option<Action> {
        let p = palette(ui);
        let mut action = None;
        let open = self.open.as_ref() == Some(&e.key);
        let kind = kind_name(e.kind);
        // Repeated rows: the accessible name says which entry it acts on.
        let mut tail = format!(" — {kind} — {}", e.path.display());
        if twin {
            if let Some(from) = &e.from {
                tail.push_str(&format!(" — from {}", from.display()));
            }
        }
        let named = |r: &egui::Response, words: &str, enabled: bool| {
            let name = format!("{words}{tail}");
            r.widget_info(|| WidgetInfo::labeled(egui::Role::Button, enabled, &name));
        };
        let frame = egui::Frame::new()
            .fill(if open { p.inset } else { p.card })
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12));
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            let narrow = ui.available_width() < 520.0;
            let summary = |ui: &mut Ui| {
                ui.horizontal_top(|ui| {
                    widgets::icon(ui, kind_icon(e.kind), 20.0, p.primary);
                    ui.vertical(|ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&e.name)
                                    .font(semibold(size::BODY))
                                    .color(p.text),
                            )
                            .wrap(),
                        );
                        ui.add(
                            egui::Label::new(RichText::new(state_line(e, in_use)).color(p.text2))
                                .wrap(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(e.path.display().to_string())
                                    .size(size::HELPER)
                                    .color(p.text2),
                            )
                            .wrap()
                            .selectable(true),
                        );
                    });
                });
            };
            let words = if open { "Hide details" } else { "Show details" };
            let mut toggle = false;
            if narrow {
                summary(ui);
                let r = widgets::action(ui, Look::Text, words, None, None, true);
                named(&r, words, true);
                toggle = r.clicked();
            } else {
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 150.0).max(120.0);
                    ui.scope(|ui| {
                        ui.set_max_width(w);
                        summary(ui);
                    });
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        let r = widgets::action(ui, Look::Text, words, None, None, true);
                        named(&r, words, true);
                        toggle = r.clicked();
                    });
                });
            }
            if toggle {
                self.open = if open { None } else { Some(e.key.clone()) };
                self.more = false;
            }
            if !open {
                return;
            }
            ui.add_space(8.0);
            health_ui(ui, e);
            ui.add_space(8.0);
            let busy = in_use.uses(&e.path);
            // The one main action of this entry's state.
            let (label, act, enabled, why) = main_action(e, in_use);
            widgets::actions(ui, |ui| {
                let r = widgets::action(ui, Look::Primary, label, None, None, enabled);
                named(&r, label, enabled);
                if r.clicked() {
                    action = Some(act.clone());
                }
                let more = "More options";
                let r = widgets::action(
                    ui,
                    Look::Secondary,
                    more,
                    None,
                    Some(if self.more {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }),
                    true,
                );
                named(&r, more, true);
                if r.clicked() {
                    self.more = !self.more;
                }
            });
            if let Some(why) = why {
                widgets::helper(ui, why);
            }
            if self.more {
                ui.add_space(4.0);
                widgets::actions(ui, |ui| {
                    if e.kind != Kind::Installed && e.kind != Kind::Downloading {
                        let ok = !busy;
                        let r =
                            widgets::action(ui, Look::Secondary, "Check this copy", None, None, ok);
                        named(&r, "Check this copy", ok);
                        if r.clicked() {
                            action = Some(Action::CheckCopy(e.path.clone()));
                        }
                    }
                    if let Some((ok, _)) = &update {
                        let words = "Review game update";
                        let r = widgets::action(ui, Look::Secondary, words, None, None, *ok);
                        named(&r, words, *ok);
                        if r.clicked() {
                            action = Some(Action::ReviewUpdate(e.path.clone()));
                        }
                    }
                    let protected = protected(e, in_use);
                    let r = widgets::action(
                        ui,
                        Look::Secondary,
                        "Forget entry",
                        None,
                        None,
                        protected.is_none(),
                    );
                    named(&r, "Forget entry", protected.is_none());
                    if r.clicked() {
                        self.confirm = Some(e.key.clone());
                        self.confirm_fresh = true;
                    }
                    if let Some(why) = protected {
                        widgets::helper(ui, why);
                    }
                });
                if let Some((_, Some(why))) = &update {
                    widgets::helper(ui, why);
                }
                widgets::helper(ui, "Forgetting never deletes files.");
            }
        });
        ui.add_space(4.0);
        action
    }

    fn forget_dialog(&mut self, ui: &mut Ui, action: &mut Option<Action>) {
        let Some(key) = self.confirm.clone() else {
            return;
        };
        let ctx = ui.ctx().clone();
        let r = egui::Modal::new(egui::Id::unique("confirm-forget"))
            .frame(widgets::dialog_frame(&ctx))
            .show(&ctx, |ui| {
                let p = palette(ui);
                ui.set_width(440.0_f32.min(ctx.content_rect().width() - 64.0));
                ui.label(
                    RichText::new("Forget this entry?")
                        .font(semibold(size::RESULT))
                        .color(p.text),
                );
                ui.add_space(8.0);
                widgets::body2(
                    ui,
                    "Files stay on this PC. tenfold will no longer remember this entry.",
                );
                ui.add_space(16.0);
                widgets::actions(ui, |ui| {
                    let mut choice = None;
                    let keep = widgets::action(ui, Look::Primary, "Keep entry", None, None, true);
                    if self.confirm_fresh {
                        keep.request_focus();
                        self.confirm_fresh = false;
                    }
                    if keep.clicked() {
                        choice = Some(false);
                    }
                    if widgets::secondary(ui, "Forget from Library", true) {
                        choice = Some(true);
                    }
                    choice
                })
            });
        match r.inner {
            Some(true) => {
                self.confirm = None;
                *action = Some(Action::Forget(key));
            }
            Some(false) => self.confirm = None,
            None if r.should_close() => self.confirm = None,
            None => {}
        }
    }
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Prepared => "Prepared copy",
        Kind::Downloading => "Unfinished download",
        Kind::Downloaded => "Downloaded copy",
        Kind::Installed => "Installed game",
    }
}

fn kind_icon(k: Kind) -> Icon {
    match k {
        Kind::Prepared => Icon::Package,
        Kind::Downloading | Kind::Downloaded => Icon::Download,
        Kind::Installed => Icon::FolderDown,
    }
}

fn size_text(n: u64) -> String {
    if n == 0 {
        "Size unknown".into()
    } else {
        format::bytes(n)
    }
}

/// The line under an entry's name: size and state.
fn state_line(e: &Entry, in_use: &InUse) -> String {
    match e.kind {
        Kind::Downloading => {
            let live = in_use
                .download
                .as_ref()
                .filter(|(d, _)| same_path(d, &e.path))
                .map(|(_, s)| s.clone());
            let amount = if e.bytes > 0 {
                format!(
                    "{} of {}",
                    format::bytes(e.present_bytes),
                    format::bytes(e.bytes)
                )
            } else {
                "Size unknown".to_string()
            };
            match live {
                // The live status already says how far along it is.
                Some(s) if e.bytes == 0 => s,
                Some(s) => format!("{amount} · {s}"),
                None => format!("{amount} · Not finished"),
            }
        }
        Kind::Downloaded => format!("{} · Downloaded", size_text(e.bytes)),
        Kind::Installed => format!("{} · Installed", size_text(e.bytes)),
        Kind::Prepared => format!("{} · Ready to share", size_text(e.bytes)),
    }
}

/// The health of an open entry in plain words. A size match is never called verified.
fn health_ui(ui: &mut Ui, e: &Entry) {
    let p = palette(ui);
    let copy = matches!(e.kind, Kind::Prepared | Kind::Downloaded);
    let (icon, color, head, next): (Icon, egui::Color32, String, &str) = match &e.health {
        Health::Ok => (
            Icon::CircleCheck,
            p.success,
            "File sizes match".into(),
            if copy {
                "Check files reads the whole copy."
            } else if e.kind == Kind::Installed {
                "Every game file of the copy is there with the right size."
            } else {
                ""
            },
        ),
        Health::Present => (
            Icon::InfoCircle,
            p.text2,
            "Folder found".into(),
            if e.kind == Kind::Installed {
                "Its sizes can't be compared: the copy it came from is gone or has changed."
            } else if copy {
                "Check this copy to read every file."
            } else {
                ""
            },
        ),
        Health::Missing => (
            Icon::AlertTriangle,
            p.warning,
            "Folder not found".into(),
            "If it is on a drive that isn't connected, connect it and choose Refresh Library.",
        ),
        Health::Incomplete { missing, wrong_size } if e.kind == Kind::Downloading => (
            Icon::Clock,
            p.text2,
            if e.bytes > 0 {
                format!(
                    "{} of {} downloaded",
                    format::bytes(e.present_bytes),
                    format::bytes(e.bytes)
                )
            } else {
                format!("{} files still to download", format::count(missing + wrong_size))
            },
            "Resume the download to finish it.",
        ),
        Health::Incomplete { missing, wrong_size } => (
            Icon::AlertTriangle,
            p.warning,
            format!(
                "{} missing · {} different sizes",
                format::count(*missing),
                format::count(*wrong_size)
            ),
            if e.kind == Kind::Installed {
                "Your launcher may have changed these files. Use its Verify or Repair to check the game."
            } else {
                "Some files may be damaged or were removed. Check this copy to find out."
            },
        ),
        Health::Unreadable(_) => (
            Icon::AlertCircle,
            p.danger,
            "Couldn't read this folder".into(),
            "Check that the drive is connected and you can open the folder, then choose Refresh Library.",
        ),
    };
    ui.horizontal(|ui| {
        widgets::icon(ui, icon, 18.0, color);
        ui.add(
            egui::Label::new(RichText::new(head).font(semibold(size::BODY)).color(color)).wrap(),
        );
    });
    if !next.is_empty() {
        ui.add(egui::Label::new(RichText::new(next).color(p.text2)).wrap());
    }
    if let Some(from) = e.from.as_ref().filter(|_| e.kind == Kind::Installed) {
        ui.add(
            egui::Label::new(
                RichText::new(format!("Installed from {}", from.display()))
                    .size(size::HELPER)
                    .color(p.text2),
            )
            .wrap()
            .selectable(true),
        );
    }
    if let Some(from) = e.from.as_ref().filter(|_| e.kind == Kind::Prepared) {
        ui.add(
            egui::Label::new(
                RichText::new(format!("Made from {}", from.display()))
                    .size(size::HELPER)
                    .color(p.text2),
            )
            .wrap()
            .selectable(true),
        );
    }
}

/// The entry's one main action, whether it can run now, and why not.
fn main_action(e: &Entry, in_use: &InUse) -> (&'static str, Action, bool, Option<&'static str>) {
    let path = e.path.clone();
    match e.kind {
        Kind::Downloading => {
            let here = in_use
                .download
                .as_ref()
                .is_some_and(|(d, _)| same_path(d, &e.path));
            if here {
                ("View download", Action::ViewDownload, true, None)
            } else if in_use.download.is_some() {
                (
                    "Resume download",
                    Action::ResumeDownload(path),
                    false,
                    Some("Another download is under way. Pause it first."),
                )
            } else {
                ("Resume download", Action::ResumeDownload(path), true, None)
            }
        }
        Kind::Downloaded => {
            let installing = in_use.install.is_some();
            let gone = e.health == Health::Missing;
            (
                "Choose install folder",
                Action::ChooseInstallFolder(path),
                !installing && !gone,
                if installing {
                    Some("An installation is under way.")
                } else if gone {
                    Some("The folder isn't there.")
                } else {
                    None
                },
            )
        }
        Kind::Prepared => {
            let other = in_use
                .sharing
                .as_ref()
                .is_some_and(|s| !same_path(s, &e.path));
            let gone = e.health == Health::Missing;
            let updating = in_use
                .updating
                .as_ref()
                .is_some_and(|s| same_path(s, &e.path));
            (
                "Share this copy",
                Action::ShareCopy(path),
                !other && !gone && !updating,
                if other {
                    Some("You're sharing another copy. Stop sharing it first.")
                } else if updating {
                    Some("This copy is being updated.")
                } else if gone {
                    Some("The folder isn't there.")
                } else {
                    None
                },
            )
        }
        Kind::Installed => {
            let gone = e.health == Health::Missing;
            (
                "Open game folder",
                Action::OpenFolder(path),
                !gone,
                gone.then_some("The folder isn't there."),
            )
        }
    }
}

/// Whether a prepared copy's Review game update can be chosen, and why not: its record
/// must know the game folder and every rule ([`crate::updating::record_refusal`]), the
/// folder must be there, and no other copy may be updating. A copy being shared can be
/// reviewed (the review says to stop sharing first).
fn update_offer(e: &Entry, settings: &Settings, in_use: &InUse) -> (bool, Option<String>) {
    let record = settings
        .prepared
        .iter()
        .rev()
        .find(|r| same_path(&r.store, &e.path));
    let refusal = match record {
        Some(r) => crate::updating::record_refusal(r),
        None => Some(crate::ops::Refusal::NoGameFolder),
    };
    if let Some(r) = refusal {
        return (false, Some(r.next()));
    }
    if e.health == Health::Missing {
        return (false, Some("The folder isn't there.".into()));
    }
    match &in_use.updating {
        Some(u) if !same_path(u, &e.path) => (false, Some("Another copy is being updated.".into())),
        _ => (true, None),
    }
}

/// Why an entry can't be forgotten now, if it can't: a download that can still be
/// resumed, or a folder in use.
fn protected(e: &Entry, in_use: &InUse) -> Option<&'static str> {
    if e.kind == Kind::Downloading
        && in_use
            .pending
            .as_deref()
            .is_some_and(|p| same_path(p, &e.path))
    {
        return Some("This download can still be resumed. Finish it first.");
    }
    if in_use.uses(&e.path) {
        return Some("tenfold is using this folder right now.");
    }
    None
}

impl super::App {
    /// What the other screens are doing with folders.
    pub(super) fn in_use(&self) -> InUse {
        use crate::download::Stage;
        let flow = &self.download.flow;
        let download = match &flow.stage {
            Stage::Idle | Stage::Checking(_) | Stage::Done { .. } => None,
            _ => flow.prepared().map(|p| {
                let s = self.download.status().unwrap_or_else(|| match &flow.stage {
                    Stage::Ready(_) => "Ready to start".into(),
                    _ => "Stopped".into(),
                });
                (p.dir.clone(), s)
            }),
        };
        let pack_dst = match self.pack.mode {
            super::pack::Mode::Pack => &self.pack.store,
            super::pack::Mode::Clean => &self.pack.clean_dst,
        };
        InUse {
            download,
            pending: self.settings.download.as_ref().map(|d| d.dir.clone()),
            install: self
                .install
                .running()
                .then(|| {
                    super::path_of(&self.install.store).zip(super::path_of(&self.install.dest))
                })
                .flatten(),
            sharing: self
                .share
                .active()
                .then(|| super::path_of(&self.share.store))
                .flatten(),
            checking: self
                .verify
                .running()
                .then(|| super::path_of(&self.verify.store))
                .flatten(),
            preparing: self
                .pack
                .running()
                .then(|| super::path_of(pack_dst))
                .flatten(),
            updating: self
                .update
                .running()
                .then(|| self.update.store().map(Path::to_path_buf))
                .flatten(),
        }
    }

    /// Draw the Library and carry out what was chosen.
    pub(super) fn library_ui(&mut self, ui: &mut Ui) {
        let in_use = self.in_use();
        let Some(action) = self.library.show(ui, &self.settings, &in_use) else {
            return;
        };
        use super::Screen;
        match action {
            Action::ViewDownload => self.go(Screen::Download),
            Action::ResumeDownload(dir) => {
                let pending = self
                    .settings
                    .download
                    .as_ref()
                    .is_some_and(|d| same_path(&d.dir, &dir));
                if !pending && !self.download.flow.busy() {
                    // Its link was not kept: paste it again; the folder is kept, so it
                    // continues from the files already there.
                    self.download.flow.reset();
                    self.download.flow.link.clear();
                    self.download.flow.dir = dir.display().to_string();
                }
                self.go(Screen::Download);
            }
            Action::ChooseInstallFolder(store) => {
                if !self.install.running() {
                    self.install.set_store(&store);
                }
                self.go(Screen::Install);
            }
            Action::ShareCopy(store) => {
                if !self.share.active() {
                    self.share.store = store.display().to_string();
                }
                self.go(Screen::Share);
            }
            Action::CheckCopy(store) => {
                if !self.verify.running() {
                    self.verify.store = store.display().to_string();
                }
                self.go(Screen::Verify);
            }
            Action::ReviewUpdate(store) => {
                if !self.update.running() {
                    let record = self
                        .settings
                        .prepared
                        .iter()
                        .rev()
                        .find(|r| same_path(&r.store, &store))
                        .cloned();
                    if let Some(r) = record {
                        self.update.open(r);
                    }
                }
                self.go(Screen::Update);
            }
            Action::OpenFolder(dir) => {
                self.opened_folder = Some(dir.clone());
                if self.env.dialogs {
                    // Explorer shows the folder; nothing is run from it.
                    let _ = std::process::Command::new("explorer").arg(&dir).spawn();
                }
            }
            Action::Forget(key) => {
                self.settings.forget(&key);
            }
            Action::DownloadGame => self.go(Screen::Download),
            Action::PrepareGame => self.go(Screen::Pack),
        }
    }

    /// The folder last asked to be opened in Explorer (from the Library).
    pub fn opened_folder(&self) -> Option<&Path> {
        self.opened_folder.as_deref()
    }
}
