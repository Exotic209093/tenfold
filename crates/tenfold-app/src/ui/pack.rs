//! Prepare (pack): turn a game folder into a store (or make a new copy of an existing
//! store), leaving out saves, logs and caches, with a plain size/speed choice. The
//! manifest is written at the end, so the copy is ready to share.
//!
//! Personal files come first and stay in view; pattern editing and compression are
//! behind disclosures, with the current choice named on the closed header.

use std::path::PathBuf;

use eframe::egui::{self, Checkbox, Layout, RichText, Role, TextEdit, Ui, WidgetInfo};

use super::path_of;
use super::theme::{palette, semibold, size};
use super::widgets::{self, Field, Look, Picker, Report, Steps, Tone};
use crate::errors::Activity;
use crate::estimate;
use crate::estimating::{self, Estimator, PrepareKey, Task};
use crate::format;
use crate::icons::Icon;
use crate::job::Op;
use crate::ops::{self, CleanPlan, Cleaned, PackPlan, Packed, SourceInfo};
use crate::presets::Preset;
use crate::suggest;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Pack,
    Clean,
}

/// What a pack or clean produced.
pub enum Made {
    Packed(Packed),
    Cleaned(Cleaned),
}

/// The plan of the pack or clean last started, for the app's records.
pub enum StartedPlan {
    Pack(PackPlan),
    Clean(CleanPlan),
}

/// Suggestions shown before "More suggestions".
const SHOWN_SUGGESTIONS: usize = 8;

/// Exclusion text, file count, and what the patterns leave out (files, bytes) or why
/// they are not valid.
type Excluded = (String, usize, Result<(u64, u64), String>);

pub struct PackScreen {
    pub mode: Mode,
    pub src: String,
    pub store: String,
    pub clean_src: String,
    pub clean_dst: String,
    pub exclude: String,
    pub preset: Preset,
    /// Use the Unreal texture transform (offered when the game has Unreal packages).
    pub unreal: bool,
    /// Files of the chosen game folder or store, for suggestions and counts.
    scan: Op<(PathBuf, SourceInfo)>,
    pub run: Op<(Made, PathBuf)>,
    /// The finished store, reported once to the app (for Share).
    finished: Option<PathBuf>,
    show_detail: bool,
    /// Exclusion text and its result, recomputed only when either changes.
    excluded: Option<Excluded>,
    /// The running job's latest progress (read once per frame).
    progress: Option<Report>,
    /// The plan of the run last started (taken by the app when it finishes).
    pub started: Option<StartedPlan>,
    /// "Estimate preparation time", for the inputs it was started for.
    pub estimate: Estimator<PrepareKey>,
    estimate_detail: bool,
}

impl PackScreen {
    pub fn new(preset: Preset) -> Self {
        Self {
            mode: Mode::Pack,
            src: String::new(),
            store: String::new(),
            clean_src: String::new(),
            clean_dst: String::new(),
            exclude: String::new(),
            preset,
            unreal: false,
            scan: Op::Idle,
            run: Op::Idle,
            finished: None,
            show_detail: false,
            excluded: None,
            progress: None,
            started: None,
            estimate: Estimator::default(),
            estimate_detail: false,
        }
    }

    pub fn running(&self) -> bool {
        self.run.running()
    }

    pub fn working(&self) -> bool {
        self.run.running() || self.scan.running()
    }

    pub fn cancel(&self) {
        self.run.cancel();
    }

    /// The running job's latest progress.
    pub fn progress(&self) -> Option<&tenfold_store::Progress> {
        self.progress.as_ref().map(|(p, _, _)| p)
    }

    /// Set up a new copy of a game folder with these rules in a new folder (from an
    /// update that needs more files left out). Ignored while preparing.
    pub(super) fn new_copy(
        &mut self,
        src: Option<PathBuf>,
        rules: String,
        store: PathBuf,
        preset: Preset,
    ) {
        if self.run.running() {
            return;
        }
        self.mode = Mode::Pack;
        self.src = src.map(|p| p.display().to_string()).unwrap_or_default();
        self.store = store.display().to_string();
        self.exclude = rules;
        self.preset = preset;
        self.run = Op::Idle;
        self.scan = Op::Idle;
        self.excluded = None;
        self.show_detail = false;
    }

    /// A store just finished (once).
    pub fn finished_store(&mut self) -> Option<PathBuf> {
        self.finished.take()
    }

    /// A number for the state (the window scrolls to the top when it changes).
    pub fn state(&self) -> u8 {
        match &self.run {
            Op::Running(_) => 3,
            Op::Done(_) => 4,
            Op::Failed(_) => 5,
            Op::Cancelled => 6,
            Op::Idle if self.mode == Mode::Clean => 1,
            Op::Idle => 0,
        }
    }

    /// What preparing is doing, for the navigation.
    pub fn status(&self) -> Option<String> {
        match &self.run {
            Op::Running(job) if job.cancelling() => Some("Cancelling…".into()),
            Op::Running(_) => Some(
                match self
                    .progress
                    .as_ref()
                    .and_then(|(p, _, _)| widgets::short_percent(p))
                {
                    Some(pct) => format!("Preparing · {pct}%"),
                    None => "Preparing".into(),
                },
            ),
            _ => None,
        }
    }

    /// The game folder (or store) has Unreal Engine packages.
    fn unreal_found(&self) -> bool {
        matches!(&self.scan, Op::Done((_, info)) if info.unreal)
    }

    pub fn tick(&mut self) {
        let during = match self.mode {
            Mode::Pack => Activity::Pack,
            Mode::Clean => Activity::Clean,
        };
        let scanned = self.scan.tick(during);
        if self.run.tick(during) {
            if let Op::Done((_, dir)) = &self.run {
                self.finished = Some(dir.clone());
            }
        }
        self.progress = match &mut self.run {
            Op::Running(job) => job.progress(),
            _ => None,
        };
        // Scan the chosen folder or store when it changes.
        let source = match self.mode {
            Mode::Pack => path_of(&self.src).filter(|p| p.is_dir()),
            Mode::Clean => path_of(&self.clean_src).filter(|p| p.join("index.bin").is_file()),
        };
        let stale = match (&self.scan, &source) {
            (Op::Idle, Some(_)) => true,
            (Op::Done((p, _)), Some(s)) => p != s,
            (Op::Failed(_), Some(_)) | (Op::Cancelled, Some(_)) => false,
            _ => false,
        };
        if stale {
            let s = source.unwrap_or_default();
            let mode = self.mode;
            self.excluded = None;
            self.scan.start("scan", move |_| {
                let info = match mode {
                    Mode::Pack => ops::scan_source(&s)?,
                    Mode::Clean => {
                        let store = ops::open_store(&s)?;
                        let files = ops::stored_files(&store);
                        SourceInfo {
                            bytes: files.iter().map(|(_, n)| n).sum(),
                            unreal: store.index().files.iter().any(|f| f.transform != 0),
                            files,
                            skipped: 0,
                        }
                    }
                };
                Ok((s, info))
            });
        }
        // An estimate is for the inputs it was started for: a change drops it.
        let key = self.prepare_key();
        self.estimate.tick(key.as_ref(), Activity::Pack);
        // A new game folder: suggest where the store goes, and the Unreal transform.
        if scanned {
            if let Op::Done((p, info)) = &self.scan {
                if self.mode == Mode::Pack {
                    self.unreal = info.unreal;
                    if self.store.trim().is_empty() {
                        if let Some(name) = p.file_name() {
                            self.store = default_store_dir(&name.to_string_lossy())
                                .display()
                                .to_string();
                        }
                    }
                }
            }
        }
    }

    /// Draw; returns the store to share when "Create sharing link" was clicked.
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) -> Option<PathBuf> {
        let done = matches!(self.run, Op::Done(_));
        widgets::steps(
            ui,
            &Steps {
                labels: widgets::OWNER,
                current: 0,
                current_done: done,
                earlier_done: true,
            },
        );
        ui.add_space(20.0);
        let (title, about) = match &self.run {
            Op::Running(_) => (
                "Preparing the game",
                "You can keep using tenfold. Cancelling removes the unfinished copy.",
            ),
            Op::Done(_) => ("Prepare a game to share", "Your copy is ready to share."),
            _ => (
                "Prepare a game to share",
                "Make a smaller copy without changing your game.",
            ),
        };
        widgets::header(ui, title, about);
        let mut next = None;
        let running = self.run.running();
        widgets::card(ui, |ui| {
            if running {
                self.running_ui(ui);
            } else if done {
                next = self.done_ui(ui);
            } else {
                self.setup_ui(ui, picker);
            }
        });
        next
    }

    fn setup_ui(&mut self, ui: &mut Ui, picker: &mut Picker) {
        match &self.run {
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                ui.add_space(widgets::SMALL_GAP);
            }
            Op::Cancelled => {
                widgets::status(ui, Tone::Info, "Preparation cancelled", |ui| {
                    widgets::body2(ui, "The unfinished copy was removed.");
                });
                ui.add_space(widgets::SMALL_GAP);
            }
            _ => {}
        }
        match self.mode {
            Mode::Pack => {
                if widgets::folder_row(
                    ui,
                    picker,
                    Field::PackSource,
                    "Game folder",
                    r"for example D:\SteamLibrary\steamapps\common\TheGame",
                    &mut self.src,
                    true,
                ) {
                    self.scan = Op::Idle;
                }
                self.scan_summary(ui);
                ui.add_space(widgets::SMALL_GAP);
                widgets::folder_row(
                    ui,
                    picker,
                    Field::PackStore,
                    "Save the copy in",
                    r"for example D:\tenfold\TheGame",
                    &mut self.store,
                    true,
                );
                widgets::helper(ui, "Choose a new or empty folder.");
            }
            Mode::Clean => {
                widgets::section(ui, "Prepare from an existing copy");
                widgets::body2(
                    ui,
                    "Make a new copy without selected files. The original copy stays unchanged.",
                );
                ui.add_space(8.0);
                if widgets::folder_row(
                    ui,
                    picker,
                    Field::CleanSource,
                    "Existing game copy",
                    "Choose a folder previously prepared by tenfold",
                    &mut self.clean_src,
                    true,
                ) {
                    self.scan = Op::Idle;
                }
                self.scan_summary(ui);
                ui.add_space(widgets::SMALL_GAP);
                widgets::folder_row(
                    ui,
                    picker,
                    Field::CleanStore,
                    "Save the new copy in",
                    r"for example D:\tenfold\TheGame-new",
                    &mut self.clean_dst,
                    true,
                );
                widgets::helper(ui, "Choose a new or empty folder.");
                if widgets::text_button(ui, "Use a game folder instead") {
                    self.switch(Mode::Pack);
                }
            }
        }
        ui.add_space(widgets::GAP);
        let invalid = self.privacy(ui);
        ui.add_space(8.0);
        self.exclusion_editor(ui, invalid);
        self.compression(ui);
        if self.mode == Mode::Pack {
            widgets::disclosure(
                ui,
                "pack-clean",
                "Prepare from an existing copy",
                None,
                |ui| {
                    widgets::body2(
                        ui,
                        "Already prepared a copy that has files it shouldn't? Make a new copy \
                     without them. The game folder isn't needed.",
                    );
                    if widgets::secondary(ui, "Use an existing copy", true) {
                        self.switch(Mode::Clean);
                    }
                },
            );
        }
        ui.add_space(widgets::GAP);
        if self.mode == Mode::Pack && matches!(self.scan, Op::Done(_)) {
            self.estimate_ui(ui);
            ui.add_space(widgets::SMALL_GAP);
        }
        self.start_button(ui);
    }

    /// What a preparation estimate would be for now: the scanned game folder, the files
    /// the exclusions keep, compression and the texture choice. None when there is
    /// nothing to estimate (no scan, a bad pattern, everything left out).
    pub fn prepare_key(&mut self) -> Option<PrepareKey> {
        if self.mode != Mode::Pack {
            return None;
        }
        let (n, b) = self.excluded_now()?.ok()?;
        let Op::Done((src, info)) = &self.scan else {
            return None;
        };
        if path_of(&self.src).as_ref() != Some(src) {
            return None;
        }
        let files = info.files.len().saturating_sub(n as usize);
        (files > 0).then(|| PrepareKey {
            src: src.clone(),
            exclude: suggest::patterns(&self.exclude),
            files,
            bytes: info.bytes.saturating_sub(b),
            preset: self.preset,
            unreal: self.unreal,
        })
    }

    fn estimate_ui(&mut self, ui: &mut Ui) {
        let key = self.prepare_key();
        let task = Task::Prepare {
            few_files: key
                .as_ref()
                .is_some_and(|k| k.files < estimating::FEW_FILES),
        };
        let view = self.estimate.view();
        let shown = match &view {
            estimating::View::Done(e) => Some(estimating::shown(e, task)),
            _ => None,
        };
        let click = widgets::estimate_panel(
            ui,
            "Estimate preparation time",
            &["Takes about 10 seconds and can slow this PC."],
            &view,
            shown.as_ref(),
            key.is_some(),
            &mut self.estimate_detail,
        );
        match click {
            widgets::EstimateClick::Start => {
                let (Some(key), Op::Done((_, info))) = (key, &self.scan) else {
                    return;
                };
                let Ok(files) = suggest::kept(&info.files, &key.exclude) else {
                    return;
                };
                let (src, preset, unreal) = (key.src.clone(), key.preset, key.unreal);
                self.estimate_detail = false;
                self.estimate.start(key, move |s| {
                    estimate::estimate_prepare(
                        &src,
                        &files,
                        preset,
                        unreal,
                        estimate::DEFAULT_BUDGET,
                        &*s,
                    )
                });
                ui.ctx().request_repaint();
            }
            widgets::EstimateClick::Stop => self.estimate.stop(),
            widgets::EstimateClick::None => {}
        }
    }

    fn switch(&mut self, m: Mode) {
        if self.mode != m && !self.run.running() {
            self.mode = m;
            self.scan = Op::Idle;
            self.run = Op::Idle;
            self.excluded = None;
        }
    }

    fn scan_summary(&mut self, ui: &mut Ui) {
        match &self.scan {
            Op::Running(_) => widgets::working(ui, "Looking for game files…"),
            Op::Done((_, info)) => {
                let (n, bytes, skipped) = (info.files.len() as u64, info.bytes, info.skipped);
                widgets::helper(
                    ui,
                    format!("{} · {}", format::files(n), format::bytes(bytes)),
                );
                if skipped > 0 {
                    widgets::status(
                        ui,
                        Tone::Warning,
                        &format!("{} couldn't be read", format::files(skipped)),
                        |ui| widgets::body2(ui, "They won't be included."),
                    );
                }
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
            }
            _ => {}
        }
    }

    /// The exclusion result, recomputed when the text or the file list changed.
    fn excluded_now(&mut self) -> Option<Result<(u64, u64), String>> {
        let Op::Done((_, info)) = &self.scan else {
            return None;
        };
        let key = (self.exclude.clone(), info.files.len());
        if self
            .excluded
            .as_ref()
            .is_none_or(|(t, n, _)| (t, *n) != (&key.0, key.1))
        {
            let patterns = suggest::patterns(&self.exclude);
            let r = suggest::excluded(&info.files, &patterns).map_err(|e| e.to_string());
            self.excluded = Some((key.0, key.1, r));
        }
        self.excluded.as_ref().map(|(_, _, r)| r.clone())
    }

    /// Personal files: the suggestions (each one click), the rules in force with an undo,
    /// and what the copy will hold. Returns true when the patterns are not valid.
    fn privacy(&mut self, ui: &mut Ui) -> bool {
        widgets::section(ui, "Protect your personal files");
        widgets::body2(
            ui,
            "Choose Leave out to remove files from the copy. Your originals stay unchanged. \
             tenfold may miss personal files.",
        );
        ui.add_space(4.0);
        let (suggestions, scanned) = match &self.scan {
            Op::Done((_, info)) => (
                suggest::suggest(&info.files, &suggest::patterns(&self.exclude)),
                info.files.len() as u64,
            ),
            // The scan's own working line says what is happening.
            Op::Running(_) => return false,
            _ => {
                widgets::helper(
                    ui,
                    match self.mode {
                        Mode::Pack => "Choose a game folder to check for personal files.",
                        Mode::Clean => "Choose an existing copy to check for personal files.",
                    },
                );
                return false;
            }
        };
        let pal = palette(ui);
        let mut add = None;
        let mut suggestion = |ui: &mut Ui, s: &suggest::Suggestion| {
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
        };
        if suggestions.is_empty() {
            widgets::helper(
                ui,
                "No more suggestions. Check for personal files before sharing.",
            );
        }
        for s in suggestions.iter().take(SHOWN_SUGGESTIONS) {
            suggestion(ui, s);
        }
        let more = suggestions.len().saturating_sub(SHOWN_SUGGESTIONS);
        if more > 0 {
            widgets::disclosure(
                ui,
                "pack-more-suggestions",
                &format!("More suggestions ({more})"),
                None,
                |ui| {
                    for s in &suggestions[SHOWN_SUGGESTIONS..] {
                        suggestion(ui, s);
                    }
                },
            );
        }
        if let Some(p) = add {
            suggest::add_pattern(&mut self.exclude, &p);
        }
        // The rules in force, each with an undo. A rule may match nothing.
        let mut remove = None;
        for pat in suggest::patterns(&self.exclude) {
            let name = format!("Undo leaving out {pat}");
            if rule_row(
                ui,
                (Icon::CircleCheck, pal.success),
                &pat,
                "Exclusion rule",
                (Look::Text, "Undo", &name),
            ) {
                remove = Some(pat);
            }
        }
        if let Some(p) = remove {
            suggest::remove_pattern(&mut self.exclude, &p);
        }
        // What the copy will hold, from the scan and all rules together (never a sum of
        // the suggestions, which can overlap with the rules).
        match self.excluded_now() {
            Some(Ok((n, b))) => {
                widgets::inset(ui, |ui| {
                    widgets::inset_fact(
                        ui,
                        format!("In the copy · {}", format::files(scanned.saturating_sub(n))),
                    );
                    if n == 0 {
                        widgets::inset_fact(ui, format!("Left out · {}", format::files(0)));
                        widgets::inset_note(ui, "All scanned files will be included.", false);
                    } else {
                        widgets::inset_fact(
                            ui,
                            format!("Left out · {} · {}", format::files(n), format::bytes(b)),
                        );
                    }
                });
                false
            }
            Some(Err(e)) => {
                widgets::status(ui, Tone::Danger, "This exclusion isn't valid", |ui| {
                    widgets::body2(ui, "Check the folder name or pattern below.");
                    widgets::helper(ui, e);
                });
                true
            }
            None => false,
        }
    }

    fn exclusion_editor(&mut self, ui: &mut Ui, invalid: bool) {
        let open = invalid.then_some(true);
        widgets::disclosure(ui, "pack-exclude", "Edit exclusions", open, |ui| {
            widgets::helper(
                ui,
                "Enter one folder or pattern per line. For example, Game/Saved or **/*.log.",
            );
            let l = widgets::field_label(ui, "Files and folders to exclude");
            ui.add(
                TextEdit::multiline(&mut self.exclude)
                    .desired_rows(4)
                    .desired_width(ui.available_width())
                    .font(eframe::egui::TextStyle::Monospace)
                    .hint_text("Game/Saved\n**/*.log"),
            )
            .labelled_by(l.id);
        });
    }

    fn compression(&mut self, ui: &mut Ui) {
        let title = format!("Compression · {}", self.preset.label());
        let unreal_found = self.unreal_found();
        let mode = self.mode;
        let preset = self.preset;
        let (_, open) = widgets::disclosure_state(ui, "pack-compression", &title, |ui| {
            let pal = palette(ui);
            for (i, p) in Preset::ALL.into_iter().enumerate() {
                if i > 0 {
                    ui.add_space(8.0 - ui.spacing().item_spacing.y);
                }
                ui.radio_value(
                    &mut self.preset,
                    p,
                    RichText::new(p.label())
                        .font(semibold(size::BODY))
                        .color(pal.text),
                );
                widgets::indented_note(ui, p.cost());
            }
            if unreal_found {
                ui.add_space(8.0 - ui.spacing().item_spacing.y);
                match mode {
                    Mode::Pack => {
                        ui.add(Checkbox::new(
                            &mut self.unreal,
                            "Optimise Unreal Engine textures",
                        ));
                        widgets::indented_note(
                            ui,
                            "This game uses Unreal Engine. The optimisation makes the copy smaller.",
                        );
                    }
                    Mode::Clean => {
                        widgets::helper(
                            ui,
                            "The new copy will keep the existing Unreal Engine optimisation.",
                        );
                    }
                }
            }
        });
        // Closed, the chosen preset's cost stays in view, 4 points under the heading and
        // in line with its words (open, each choice has its own sentence).
        if !open {
            ui.add_space(4.0 - ui.spacing().item_spacing.y);
            ui.indent("pack-compression-cost", |ui| {
                widgets::helper(ui, preset.cost());
            });
        }
    }

    fn start_button(&mut self, ui: &mut Ui) {
        let patterns = suggest::patterns(&self.exclude);
        let patterns_ok = !matches!(self.excluded, Some((_, _, Err(_))));
        match self.mode {
            Mode::Pack => {
                let ready = path_of(&self.src).is_some_and(|p| p.is_dir())
                    && path_of(&self.store).is_some()
                    && patterns_ok;
                if widgets::primary(ui, "Prepare game", ready) {
                    if let (Some(src), Some(store)) = (path_of(&self.src), path_of(&self.store)) {
                        let plan = PackPlan {
                            src,
                            store: store.clone(),
                            preset: self.preset,
                            exclude: patterns,
                            unreal: self.unreal,
                        };
                        self.show_detail = false;
                        // Measuring now would only slow the real work down.
                        self.estimate.discard();
                        self.started = Some(StartedPlan::Pack(plan.clone()));
                        self.run.start("pack", move |s| {
                            Ok((Made::Packed(ops::pack(&plan, s)?), store))
                        });
                    }
                }
            }
            Mode::Clean => {
                let ready = path_of(&self.clean_src).is_some()
                    && path_of(&self.clean_dst).is_some()
                    && patterns_ok;
                if widgets::primary(ui, "Create new copy", ready) {
                    if let (Some(src), Some(dst)) =
                        (path_of(&self.clean_src), path_of(&self.clean_dst))
                    {
                        let plan = CleanPlan {
                            src,
                            dst: dst.clone(),
                            preset: self.preset,
                            exclude: patterns,
                        };
                        self.show_detail = false;
                        self.started = Some(StartedPlan::Clean(plan.clone()));
                        self.run.start("clean", move |s| {
                            Ok((Made::Cleaned(ops::clean(&plan, s)?), dst))
                        });
                    }
                }
            }
        }
    }

    /// The choices made, in short.
    fn chosen(&self) -> Vec<(&'static str, String)> {
        let patterns = suggest::patterns(&self.exclude);
        let left_out = if patterns.is_empty() {
            "None".to_string()
        } else {
            patterns.join(", ")
        };
        let mut rows = match self.mode {
            Mode::Pack => vec![
                ("Game folder", self.src.trim().to_string()),
                ("Prepared copy", self.store.trim().to_string()),
            ],
            Mode::Clean => vec![
                ("Existing copy", self.clean_src.trim().to_string()),
                ("New copy", self.clean_dst.trim().to_string()),
            ],
        };
        rows.push(("Excluded files", left_out));
        rows.push(("Compression", self.preset.label().to_string()));
        if self.mode == Mode::Pack && self.unreal {
            rows.push(("Unreal Engine optimisation", "On".to_string()));
        }
        rows
    }

    fn details(&self, ui: &mut Ui) {
        let pal = palette(ui);
        for (k, v) in self.chosen() {
            widgets::field_label(ui, k);
            ui.add(
                eframe::egui::Label::new(RichText::new(v).color(pal.text))
                    .wrap()
                    .selectable(true),
            );
        }
    }

    fn running_ui(&mut self, ui: &mut Ui) {
        let Op::Running(job) = &self.run else {
            return;
        };
        let cancelling = job.cancelling();
        widgets::progress(ui, None, self.progress.as_ref(), "Starting…");
        ui.add_space(widgets::SMALL_GAP);
        if cancelling {
            widgets::working(ui, "Cancelling and removing the unfinished copy…");
        } else if widgets::secondary(ui, "Cancel preparation", true) {
            self.run.cancel();
        }
        widgets::helper(ui, "Cancelling removes the unfinished copy.");
        ui.add_space(8.0);
        widgets::disclosure(ui, "pack-details", "Preparation details", None, |ui| {
            self.details(ui);
        });
    }

    fn done_ui(&mut self, ui: &mut Ui) -> Option<PathBuf> {
        let Op::Done((made, dir)) = &self.run else {
            return None;
        };
        let pal = palette(ui);
        let rows = summary(made);
        let dir = dir.clone();
        widgets::result_heading(ui, Icon::CircleCheck, pal.success, "Ready to share");
        ui.add_space(8.0);
        widgets::facts(ui, &rows);
        ui.add_space(8.0);
        widgets::body2(
            ui,
            "Your copy is ready. Create a link to send it to your friend.",
        );
        ui.add_space(widgets::SMALL_GAP);
        let mut next = None;
        widgets::actions(ui, |ui| {
            if widgets::primary_next(ui, "Create sharing link", true) {
                next = Some(dir.clone());
            }
            if widgets::secondary(ui, "Prepare another game", true) {
                self.run = Op::Idle;
            }
        });
        ui.add_space(8.0);
        widgets::disclosure(ui, "pack-details", "Preparation details", None, |ui| {
            self.details(ui);
        });
        next
    }
}

/// The result in rows: game size, download size (with the saving when there is one),
/// files left out.
fn summary(made: &Made) -> Vec<(&'static str, String)> {
    let (ingest, excluded, store_bytes) = match made {
        Made::Packed(p) => (
            &p.ingest,
            (p.excluded_files, p.excluded_bytes),
            p.store_bytes,
        ),
        Made::Cleaned(c) => (
            &c.repack.ingest,
            (c.repack.excluded_files, c.repack.excluded_bytes),
            c.store_bytes,
        ),
    };
    let mut download = format::bytes(store_bytes);
    // The saving is against the same files (the ones included), and only when real.
    if store_bytes > 0 && store_bytes < ingest.logical_bytes {
        let saved = 100 - (store_bytes as u128 * 100).div_ceil(ingest.logical_bytes as u128);
        if saved > 0 {
            download.push_str(&format!(" · {saved}% smaller"));
        }
    }
    let mut rows = vec![
        (
            "Game files",
            format!(
                "{} · {}",
                format::files(ingest.files),
                format::bytes(ingest.logical_bytes)
            ),
        ),
        ("Download size", download),
    ];
    if excluded.0 > 0 {
        rows.push((
            "Files left out",
            format!(
                "{} · {}",
                format::files(excluded.0),
                format::bytes(excluded.1)
            ),
        ));
    }
    rows
}

/// One suggestion or rule: icon, the pattern (wrapping) with a line under it, and an
/// action in a 112-point column on the right. `action` is (look, words, accessible name).
/// Returns true when the action was clicked.
pub(super) fn rule_row(
    ui: &mut Ui,
    (icon, color): (Icon, egui::Color32),
    pattern: &str,
    detail: &str,
    (look, words, name): (Look, &str, &str),
) -> bool {
    let pal = palette(ui);
    ui.push_id((pattern, words), |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.set_min_height(44.0);
            widgets::icon(ui, icon, 18.0, color);
            let text_w = (ui.available_width() - 8.0 - ROW_ACTION).max(80.0);
            ui.allocate_ui_with_layout(
                egui::vec2(text_w, 0.0),
                Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(text_w);
                    ui.add(
                        egui::Label::new(RichText::new(pattern).monospace().color(pal.text)).wrap(),
                    );
                    widgets::helper(ui, detail);
                },
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ROW_ACTION, 0.0),
                Layout::right_to_left(egui::Align::Center),
                |ui| {
                    let r = widgets::action(ui, look, words, None, None, true);
                    r.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
                    r.clicked()
                },
            )
            .inner
        })
        .inner
    })
    .inner
}

/// Room kept on the right of a suggestion or rule for its action.
const ROW_ACTION: f32 = 112.0;

/// `Documents\tenfold\<game>`, the suggested store folder.
fn default_store_dir(game: &str) -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents").join("tenfold").join(game)
}
