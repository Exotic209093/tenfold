//! Prepare (pack): turn a game folder into a store (or make a new copy of an existing
//! store), leaving out saves, logs and caches, with a plain size/speed choice. The
//! manifest is written at the end, so the copy is ready to share.
//!
//! Personal files come first and stay in view; pattern editing and compression are
//! behind disclosures, with the current choice named on the closed header.

use std::path::PathBuf;

use eframe::egui::{Checkbox, RichText, Role, TextEdit, Ui, WidgetInfo};

use super::path_of;
use super::theme::{palette, semibold, size};
use super::widgets::{self, Field, Look, Picker, Report, Steps, Tone};
use crate::errors::Activity;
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
        self.start_button(ui);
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

    /// Personal files: the suggestions (each one click), what is left out so far with
    /// an undo, and the total. Returns true when the patterns are not valid.
    fn privacy(&mut self, ui: &mut Ui) -> bool {
        let pal = palette(ui);
        widgets::section(ui, "Protect your personal files");
        widgets::body2(
            ui,
            "These files may contain your saves or settings. Review them before sharing. \
             tenfold may not find every personal file.",
        );
        ui.add_space(4.0);
        let Op::Done((_, info)) = &self.scan else {
            widgets::helper(ui, "Choose the game folder to see what to leave out.");
            return false;
        };
        let current = suggest::patterns(&self.exclude);
        let suggestions = suggest::suggest(&info.files, &current);
        let mut add = None;
        for s in suggestions.iter().take(8) {
            ui.horizontal(|ui| {
                ui.set_min_height(44.0);
                widgets::icon(ui, Icon::AlertTriangle, 18.0, pal.warning);
                ui.vertical(|ui| {
                    ui.set_max_width((ui.available_width() - 140.0).max(120.0));
                    ui.label(RichText::new(&s.pattern).monospace().color(pal.text));
                    widgets::helper(
                        ui,
                        format!(
                            "{} · {} · {}",
                            s.reason,
                            format::files(s.files),
                            format::bytes(s.bytes)
                        ),
                    );
                });
                ui.with_layout(
                    eframe::egui::Layout::right_to_left(eframe::egui::Align::Center),
                    |ui| {
                        let r = widgets::action(ui, Look::Secondary, "Leave out", None, None, true);
                        let name = format!("Leave out {}", s.pattern);
                        r.widget_info(|| WidgetInfo::labeled(Role::Button, true, &name));
                        if r.clicked() {
                            add = Some(s.pattern.clone());
                        }
                    },
                );
            });
        }
        if let Some(p) = add {
            suggest::add_pattern(&mut self.exclude, &p);
        }
        // What is left out now, each with an undo.
        let current = suggest::patterns(&self.exclude);
        let mut remove = None;
        for pat in &current {
            ui.horizontal(|ui| {
                widgets::icon(ui, Icon::CircleCheck, 18.0, pal.success);
                ui.label(RichText::new(pat).monospace().color(pal.text));
                ui.label(RichText::new("left out").color(pal.text2));
                let r = widgets::action(ui, Look::Text, "Undo", None, None, true);
                let name = format!("Undo leaving out {pat}");
                r.widget_info(|| WidgetInfo::labeled(Role::Button, true, &name));
                if r.clicked() {
                    remove = Some(pat.clone());
                }
            });
        }
        if let Some(p) = remove {
            suggest::remove_pattern(&mut self.exclude, &p);
        }
        match self.excluded_now() {
            Some(Ok((n, b))) if !suggest::patterns(&self.exclude).is_empty() => {
                ui.label(
                    RichText::new(format!(
                        "Excluding {} · {}",
                        format::files(n),
                        format::bytes(b)
                    ))
                    .font(semibold(size::BODY))
                    .color(pal.text),
                );
                false
            }
            Some(Err(e)) => {
                widgets::status(ui, Tone::Danger, "This exclusion isn't valid", |ui| {
                    widgets::body2(ui, "Check the folder name or pattern below.");
                    widgets::helper(ui, e);
                });
                true
            }
            _ => false,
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
        widgets::disclosure(ui, "pack-compression", &title, None, |ui| {
            let pal = palette(ui);
            for p in Preset::ALL {
                ui.radio_value(
                    &mut self.preset,
                    p,
                    RichText::new(p.label())
                        .font(semibold(size::BODY))
                        .color(pal.text),
                );
                ui.horizontal(|ui| {
                    ui.add_space(26.0);
                    widgets::helper(ui, p.cost());
                });
            }
            if unreal_found {
                ui.add_space(8.0);
                match mode {
                    Mode::Pack => {
                        ui.add(Checkbox::new(
                            &mut self.unreal,
                            "Optimise Unreal Engine textures",
                        ));
                        ui.horizontal(|ui| {
                            ui.add_space(26.0);
                            widgets::helper(
                                ui,
                                "This game uses Unreal Engine. The optimisation makes the copy smaller.",
                            );
                        });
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

/// `Documents\tenfold\<game>`, the suggested store folder.
fn default_store_dir(game: &str) -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents").join("tenfold").join(game)
}
