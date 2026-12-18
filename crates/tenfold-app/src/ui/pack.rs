//! Pack: turn a game folder into a store (or clean an existing store), leaving out
//! saves, logs and caches, with a plain size/speed choice. The manifest is written at
//! the end, so the store is ready to share.

use std::path::PathBuf;

use eframe::egui::{RichText, TextEdit, Ui};

use super::path_of;
use super::widgets::{self, Field, Picker};
use crate::errors::Activity;
use crate::format;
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
    pub unreal: bool,
    /// Files of the chosen game folder or store, for suggestions and counts.
    scan: Op<(PathBuf, SourceInfo)>,
    pub run: Op<(Made, PathBuf)>,
    /// The finished store, reported once to the app (for Share).
    finished: Option<PathBuf>,
    show_detail: bool,
    /// Exclusion text and its result, recomputed only when either changes.
    excluded: Option<Excluded>,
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

    /// Draw; returns the store to share when "Next: Share" was clicked.
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) -> Option<PathBuf> {
        widgets::header(
            ui,
            "Pack a game",
            "Turn your game folder into a compact store that a friend can download. The \
             game folder itself is only read, never changed.",
        );
        let idle = !self.run.running();
        ui.horizontal(|ui| {
            for (m, text) in [
                (Mode::Pack, "Pack a game folder"),
                (Mode::Clean, "Clean an existing store"),
            ] {
                if ui
                    .add_enabled(idle, eframe::egui::Button::selectable(self.mode == m, text))
                    .clicked()
                    && self.mode != m
                {
                    self.mode = m;
                    self.scan = Op::Idle;
                    self.run = Op::Idle;
                    self.excluded = None;
                }
            }
        });
        ui.add_space(widgets::GAP);

        // While packing and after it, the choices shrink to a summary so the progress
        // and the result are in view.
        if matches!(self.run, Op::Running(_) | Op::Done(_)) {
            self.chosen(ui);
            ui.add_space(widgets::GAP);
            return self.action(ui);
        }
        let editable = idle;
        match self.mode {
            Mode::Pack => {
                if widgets::folder_row(
                    ui,
                    picker,
                    Field::PackSource,
                    "Game folder",
                    "for example D:\\SteamLibrary\\steamapps\\common\\TheGame",
                    &mut self.src,
                    editable,
                ) {
                    self.scan = Op::Idle;
                }
                self.scan_summary(ui);
                ui.add_space(4.0);
                widgets::folder_row(
                    ui,
                    picker,
                    Field::PackStore,
                    "Store folder (new or empty; this is what you share)",
                    "for example D:\\tenfold\\TheGame",
                    &mut self.store,
                    editable,
                );
            }
            Mode::Clean => {
                ui.label(
                    RichText::new(
                        "Writes a copy of a store without the files you exclude (for example saves \
                         or logs that were packed by mistake). The original store is not changed.",
                    )
                    .weak(),
                );
                if widgets::folder_row(
                    ui,
                    picker,
                    Field::CleanSource,
                    "Existing store",
                    "the folder with index.bin and packs",
                    &mut self.clean_src,
                    editable,
                ) {
                    self.scan = Op::Idle;
                }
                self.scan_summary(ui);
                ui.add_space(4.0);
                widgets::folder_row(
                    ui,
                    picker,
                    Field::CleanStore,
                    "New store folder (new or empty)",
                    "for example D:\\tenfold\\TheGame-clean",
                    &mut self.clean_dst,
                    editable,
                );
            }
        }

        self.exclusions(ui, editable);
        self.presets(ui, editable);
        if self.mode == Mode::Pack && self.unreal {
            ui.add_space(4.0);
            ui.add_enabled(
                editable,
                eframe::egui::Checkbox::new(
                    &mut self.unreal,
                    "Use the Unreal Engine texture transform (found Unreal Engine files; makes the store smaller)",
                ),
            );
        } else if self.mode == Mode::Clean {
            if let Op::Done((_, info)) = &self.scan {
                if info.unreal {
                    ui.label("This store uses the Unreal Engine texture transform; the new one will too.");
                }
            }
        }
        ui.add_space(widgets::GAP);
        self.action(ui)
    }

    /// The choices made, in short.
    fn chosen(&self, ui: &mut Ui) {
        let patterns = suggest::patterns(&self.exclude);
        let left_out = if patterns.is_empty() {
            "nothing".to_string()
        } else {
            patterns.join(", ")
        };
        let mut rows = match self.mode {
            Mode::Pack => vec![
                ("Game folder", self.src.trim().to_string()),
                ("Store folder", self.store.trim().to_string()),
            ],
            Mode::Clean => vec![
                ("Store", self.clean_src.trim().to_string()),
                ("New store", self.clean_dst.trim().to_string()),
            ],
        };
        rows.push(("Leaving out", left_out));
        rows.push(("Size or speed", self.preset.label().to_string()));
        if self.mode == Mode::Pack && self.unreal {
            rows.push(("Unreal Engine transform", "on".to_string()));
        }
        widgets::info(ui, |ui| widgets::facts(ui, "pack-chosen", &rows));
    }

    fn scan_summary(&mut self, ui: &mut Ui) {
        match &self.scan {
            Op::Running(_) => widgets::progress(ui, None, "Reading the folder…"),
            Op::Done((_, info)) => {
                let mut text = format!(
                    "{} ({})",
                    format::files(info.files.len() as u64),
                    format::bytes(info.bytes)
                );
                if info.skipped > 0 {
                    text.push_str(&format!(
                        "; {} could not be read and will be left out",
                        format::count(info.skipped)
                    ));
                }
                ui.label(RichText::new(text).weak());
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
            }
            _ => {}
        }
    }

    fn exclusions(&mut self, ui: &mut Ui, editable: bool) {
        widgets::section(ui, "Leave out");
        ui.label(
            RichText::new(
                "One folder or pattern per line, relative to the game folder: Game/Saved, \
                 **/*.log. Saves, settings, logs and caches should not go to someone else.",
            )
            .weak(),
        );
        let l = ui.label("Patterns to leave out");
        ui.add_enabled(
            editable,
            TextEdit::multiline(&mut self.exclude)
                .desired_rows(3)
                .desired_width(ui.available_width())
                .hint_text("Game/Saved\n**/*.log"),
        )
        .labelled_by(l.id);
        let Op::Done((_, info)) = &self.scan else {
            return;
        };
        let suggestions = suggest::suggest(&info.files, &suggest::patterns(&self.exclude));
        if !suggestions.is_empty() {
            ui.label("Suggested:");
            for s in suggestions.iter().take(8) {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(editable, eframe::egui::Button::new("Add"))
                        .clicked()
                    {
                        suggest::add_pattern(&mut self.exclude, &s.pattern);
                    }
                    ui.label(RichText::new(&s.pattern).monospace());
                    ui.label(
                        RichText::new(format!(
                            "{} · {} · {}",
                            s.reason,
                            format::files(s.files),
                            format::bytes(s.bytes)
                        ))
                        .weak(),
                    );
                });
            }
        }
        // What the patterns leave out (recomputed when the text or file list changes;
        // read after the buttons above, which may have added one).
        let patterns = suggest::patterns(&self.exclude);
        let key = (self.exclude.clone(), info.files.len());
        if self
            .excluded
            .as_ref()
            .is_none_or(|(t, n, _)| (t, *n) != (&key.0, key.1))
        {
            let r = suggest::excluded(&info.files, &patterns).map_err(|e| e.to_string());
            self.excluded = Some((key.0, key.1, r));
        }
        if let Some((_, _, r)) = &self.excluded {
            match r {
                Ok((0, _)) if patterns.is_empty() => {}
                Ok((n, b)) => {
                    ui.label(format!(
                        "Leaves out {} ({}).",
                        format::files(*n),
                        format::bytes(*b)
                    ));
                }
                Err(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            }
        }
    }

    fn presets(&mut self, ui: &mut Ui, editable: bool) {
        widgets::section(ui, "Size or speed");
        for p in Preset::ALL {
            ui.add_enabled_ui(editable, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.radio_value(&mut self.preset, p, RichText::new(p.label()).strong());
                    ui.label(RichText::new(p.cost()).weak());
                });
            });
        }
    }

    fn action(&mut self, ui: &mut Ui) -> Option<PathBuf> {
        let mut next = None;
        match &mut self.run {
            Op::Running(job) => {
                let p = job.progress();
                let cancelling = job.cancelling();
                widgets::progress(ui, p.as_ref(), "Starting…");
                ui.add_space(widgets::GAP);
                if cancelling {
                    widgets::progress(ui, None, "Stopping and removing what was packed…");
                } else if widgets::secondary(ui, "Cancel", true) {
                    self.run.cancel();
                }
                return None;
            }
            Op::Done((made, dir)) => {
                let dir = dir.clone();
                let (title, rows) = summary(made, &dir);
                widgets::success(ui, title, |ui| {
                    let rows: Vec<(&str, String)> =
                        rows.iter().map(|(k, v)| (*k, v.clone())).collect();
                    widgets::facts(ui, "pack-done", &rows);
                    ui.label("The store's file list is written: it is ready to share.");
                });
                ui.add_space(widgets::GAP);
                ui.horizontal(|ui| {
                    if widgets::primary(ui, "Next: Share", true) {
                        next = Some(dir.clone());
                    }
                    if widgets::secondary(ui, "Pack another", true) {
                        self.run = Op::Idle;
                    }
                });
                return next;
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                ui.add_space(widgets::GAP);
            }
            Op::Cancelled => {
                widgets::info(ui, |ui| {
                    ui.label("Stopped. The unfinished store was removed.");
                });
                ui.add_space(widgets::GAP);
            }
            Op::Idle => {}
        }
        let patterns = suggest::patterns(&self.exclude);
        let patterns_ok = !matches!(self.excluded, Some((_, _, Err(_))));
        match self.mode {
            Mode::Pack => {
                let ready = path_of(&self.src).is_some_and(|p| p.is_dir())
                    && path_of(&self.store).is_some()
                    && patterns_ok;
                if widgets::primary(ui, "Start packing", ready) {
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
                if widgets::primary(ui, "Start cleaning", ready) {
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
        None
    }
}

fn summary(made: &Made, dir: &std::path::Path) -> (&'static str, Vec<(&'static str, String)>) {
    let (title, ingest, excluded, store_bytes) = match made {
        Made::Packed(p) => (
            "Packed",
            &p.ingest,
            (p.excluded_files, p.excluded_bytes),
            p.store_bytes,
        ),
        Made::Cleaned(c) => (
            "Cleaned",
            &c.repack.ingest,
            (c.repack.excluded_files, c.repack.excluded_bytes),
            c.store_bytes,
        ),
    };
    let ratio = if store_bytes > 0 {
        ingest.logical_bytes as f64 / store_bytes as f64
    } else {
        0.0
    };
    let mut rows = vec![
        ("Store", dir.display().to_string()),
        (
            "Game files",
            format!(
                "{} ({})",
                format::files(ingest.files),
                format::bytes(ingest.logical_bytes)
            ),
        ),
        (
            "Store size",
            format!("{} ({ratio:.2}x smaller)", format::bytes(store_bytes)),
        ),
    ];
    if excluded.0 > 0 {
        rows.push((
            "Left out",
            format!(
                "{} ({})",
                format::files(excluded.0),
                format::bytes(excluded.1)
            ),
        ));
    }
    (title, rows)
}

/// `Documents\tenfold\<game>`, the suggested store folder.
fn default_store_dir(game: &str) -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Documents").join("tenfold").join(game)
}
