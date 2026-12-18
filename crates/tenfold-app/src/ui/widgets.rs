//! Pieces every screen uses, so they all look and behave the same.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use eframe::egui::{
    self, Button, Color32, CornerRadius, Frame, Margin, ProgressBar, RichText, Stroke, TextEdit,
    Ui, Vec2,
};
use tenfold_store::Progress;

use crate::errors::Explained;
use crate::format;

/// Space between sections of a screen.
pub const GAP: f32 = 14.0;

/// The screen title and what the screen is for.
pub fn header(ui: &mut Ui, title: &str, about: &str) {
    ui.heading(RichText::new(title).size(24.0).strong());
    ui.add_space(4.0);
    ui.label(about);
    ui.add_space(GAP);
}

/// A section title.
pub fn section(ui: &mut Ui, title: &str) {
    ui.add_space(GAP / 2.0);
    ui.label(RichText::new(title).strong().size(16.0));
    ui.add_space(2.0);
}

/// The screen's main action: one per screen state, larger and filled.
pub fn primary(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    let accent = ui.visuals().selection.bg_fill;
    let text = RichText::new(text)
        .size(16.0)
        .strong()
        .color(Color32::WHITE);
    let button = Button::new(text)
        .fill(accent)
        .min_size(Vec2::new(180.0, 36.0));
    // In a horizontal layout the label is centred in the wider button.
    ui.horizontal(|ui| ui.add_enabled(enabled, button).clicked())
        .inner
}

/// A secondary action.
pub fn secondary(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    ui.add_enabled(enabled, Button::new(text).min_size(Vec2::new(0.0, 28.0)))
        .clicked()
}

/// Which folder field a folder dialog is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    PackSource,
    PackStore,
    CleanSource,
    CleanStore,
    ShareStore,
    DownloadDir,
    InstallStore,
    InstallDest,
    VerifyStore,
}

/// Folder dialogs run on their own thread, so the window keeps drawing (and progress
/// keeps moving) while one is open. One at a time.
pub struct Picker {
    pending: Option<(Field, Receiver<Option<PathBuf>>)>,
    /// No native dialogs (tests).
    disabled: bool,
}

impl Picker {
    /// `dialogs`: open native folder dialogs (false in tests).
    pub fn new(dialogs: bool) -> Self {
        Self {
            pending: None,
            disabled: !dialogs,
        }
    }

    pub fn open(&mut self, field: Field, title: &str, start: &str) {
        if self.disabled || self.pending.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let title = title.to_string();
        let start = PathBuf::from(start.trim());
        let spawned = std::thread::Builder::new()
            .name("folder-dialog".into())
            .spawn(move || {
                let mut d = rfd::FileDialog::new().set_title(&title);
                if start.is_dir() {
                    d = d.set_directory(&start);
                } else if let Some(parent) = start.parent().filter(|p| p.is_dir()) {
                    d = d.set_directory(parent);
                }
                let _ = tx.send(d.pick_folder());
            });
        if spawned.is_ok() {
            self.pending = Some((field, rx));
        }
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    /// A folder chosen for `field`, once.
    pub fn take(&mut self, field: Field) -> Option<PathBuf> {
        let (f, rx) = self.pending.as_ref()?;
        if *f != field {
            return None;
        }
        match rx.try_recv() {
            Ok(choice) => {
                self.pending = None;
                choice
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }
}

/// A labelled folder field with a Browse button. Returns true when it changed.
pub fn folder_row(
    ui: &mut Ui,
    picker: &mut Picker,
    field: Field,
    label: &str,
    hint: &str,
    value: &mut String,
    enabled: bool,
) -> bool {
    let mut changed = false;
    if let Some(p) = picker.take(field) {
        *value = p.display().to_string();
        changed = true;
    }
    let l = ui.label(label);
    ui.horizontal(|ui| {
        let browse_w = 96.0;
        let w = (ui.available_width() - browse_w - ui.spacing().item_spacing.x).max(120.0);
        let r = ui
            .add_enabled(
                enabled,
                TextEdit::singleline(value).hint_text(hint).desired_width(w),
            )
            .labelled_by(l.id);
        changed |= r.changed();
        let b = ui.add_enabled(
            enabled && !picker.busy(),
            Button::new("Browse…").min_size(Vec2::new(browse_w, 0.0)),
        );
        if b.clicked() {
            picker.open(field, label, value);
        }
    });
    changed
}

/// What a library phase is doing, in words.
pub fn phase_label(phase: &str) -> &'static str {
    match phase {
        "ingest" | "hot" | "copy" => "Packing",
        "manifest" => "Writing the file list",
        "fetch" => "Downloading",
        "check" => "Checking the downloaded files",
        "restore" => "Installing",
        "verify" => "Checking every file",
        _ => "Working",
    }
}

/// A progress bar with sizes, speed and time left.
pub fn progress(ui: &mut Ui, p: Option<&(Progress, Option<f64>, Option<Duration>)>, waiting: &str) {
    let Some((p, speed, left)) = p else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(waiting);
        });
        return;
    };
    let frac = if p.bytes_total > 0 {
        (p.bytes_done as f64 / p.bytes_total as f64).clamp(0.0, 1.0) as f32
    } else if p.files_total > 0 {
        (p.files_done as f32 / p.files_total as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ui.label(RichText::new(phase_label(p.phase)).strong());
    ui.add(
        ProgressBar::new(frac)
            .desired_width(ui.available_width())
            .text(format!("{:.0}%", frac * 100.0)),
    );
    let mut line = format!(
        "{} of {}",
        format::bytes(p.bytes_done),
        format::bytes(p.bytes_total)
    );
    if let Some(s) = speed {
        line.push_str(&format!("  ·  {}", format::rate(*s)));
    }
    match left {
        Some(l) if p.bytes_done < p.bytes_total => {
            line.push_str(&format!("  ·  {} left", format::duration(*l)));
        }
        None if p.bytes_done < p.bytes_total => line.push_str("  ·  estimating time left…"),
        _ => {}
    }
    ui.label(line);
    if p.files_total > 0 {
        ui.label(format!(
            "{} of {}",
            format::count(p.files_done),
            format::files(p.files_total)
        ));
    }
    if let Some(c) = &p.current {
        ui.label(RichText::new(c).weak().small());
    }
}

fn boxed<R>(ui: &mut Ui, color: Color32, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(Stroke::new(1.5, color))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// An error: what happened, what to do, and the raw error behind a toggle.
pub fn error(ui: &mut Ui, e: &Explained, show_detail: &mut bool) {
    let color = ui.visuals().error_fg_color;
    boxed(ui, color, |ui| {
        ui.label(RichText::new(&e.summary).strong().color(color).size(16.0));
        ui.add_space(4.0);
        ui.label(&e.next);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let t = if *show_detail {
                "Hide details"
            } else {
                "Show details"
            };
            if ui.button(t).clicked() {
                *show_detail = !*show_detail;
            }
            if ui.button("Copy details").clicked() {
                ui.ctx().copy_text(e.detail.clone());
            }
        });
        if *show_detail {
            ui.add_space(4.0);
            let mut text = e.detail.as_str();
            ui.add(
                TextEdit::multiline(&mut text)
                    .code_editor()
                    .desired_width(ui.available_width())
                    .desired_rows(3),
            );
        }
    });
}

/// A finished operation's summary.
pub fn success(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    let color = Color32::from_rgb(0x2e, 0x9e, 0x5b);
    boxed(ui, color, |ui| {
        ui.label(RichText::new(title).strong().color(color).size(16.0));
        ui.add_space(4.0);
        add(ui);
    });
}

/// A warning or something to know before starting.
pub fn notice(ui: &mut Ui, text: &str) {
    let color = ui.visuals().warn_fg_color;
    boxed(ui, color, |ui| {
        ui.label(text);
    });
}

/// A plain information box.
pub fn info(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let color = ui.visuals().widgets.noninteractive.bg_stroke.color;
    boxed(ui, color, add);
}

/// `label: value` rows, aligned.
pub fn facts(ui: &mut Ui, id: &str, rows: &[(&str, String)]) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([16.0, 4.0])
        .show(ui, |ui| {
            for (k, v) in rows {
                ui.label(RichText::new(*k).weak());
                ui.label(v);
                ui.end_row();
            }
        });
}
