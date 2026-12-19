//! The speed-limit editor shared by Settings, Download and Share: a checkbox to turn
//! the limit on, a KiB/s field with an Apply button, and the converted value.
//!
//! The editor never changes a setting itself: the app reads [`LimitEditor::take_change`]
//! after drawing, sets the preference through its validating setter, applies it to the
//! running transfer, and puts the working value back into every editor with
//! [`LimitEditor::sync`], so the views agree. Unchecking removes the limit at once; a
//! typed value applies with Apply or Enter; Escape puts the working value back. An
//! invalid draft stays beside its error and the working value is kept.

use eframe::egui::{self, Key, RichText, Ui};

use super::theme::palette;
use super::widgets;
use crate::drafts::{limit_preview, limit_text, parse_limit_kib};

/// Which transfers a limit is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

impl Direction {
    /// The setting's name (Settings shows it as the field's title; Download and Share
    /// as the disclosure's).
    pub fn title(self) -> &'static str {
        match self {
            Direction::Download => "Download speed limit",
            Direction::Upload => "Upload speed limit",
        }
    }

    fn checkbox(self) -> &'static str {
        match self {
            Direction::Download => "Limit download speed",
            Direction::Upload => "Limit upload speed",
        }
    }

    fn field(self) -> &'static str {
        match self {
            Direction::Download => "Download limit in KiB/s",
            Direction::Upload => "Upload limit in KiB/s",
        }
    }

    fn apply(self) -> &'static str {
        match self {
            Direction::Download => "Apply download limit",
            Direction::Upload => "Apply upload limit",
        }
    }
}

/// One view's editor (Settings and the transfer screen each keep their own draft).
#[derive(Debug)]
pub struct LimitEditor {
    dir: Direction,
    /// Distinguishes the field's id between views.
    salt: &'static str,
    /// The checkbox.
    on: bool,
    draft: String,
    error: Option<&'static str>,
    /// The limit in use, in KiB/s.
    working: Option<u32>,
    /// The last limit used this session (offered again when the box is ticked).
    last: Option<u32>,
    /// A change asked for, for the app to apply.
    change: Option<Option<u32>>,
}

impl LimitEditor {
    pub fn new(dir: Direction, salt: &'static str, working: Option<u32>) -> Self {
        Self {
            dir,
            salt,
            on: working.is_some(),
            draft: working.map(|k| k.to_string()).unwrap_or_default(),
            error: None,
            working,
            last: working,
            change: None,
        }
    }

    /// Show `working` (the limit in use, changed here or in another view). A draft
    /// being typed is kept unless the value it edits changed.
    pub fn sync(&mut self, working: Option<u32>) {
        if working == self.working {
            return;
        }
        self.working = working;
        self.error = None;
        match working {
            Some(k) => {
                self.on = true;
                self.draft = k.to_string();
                self.last = Some(k);
            }
            None => self.on = false,
        }
    }

    /// The change asked for since the last call (`Some(None)` removes the limit).
    pub fn take_change(&mut self) -> Option<Option<u32>> {
        self.change.take()
    }

    /// The limit in use, in words (`No limit`, `2,048 KiB/s (2 MiB/s)`).
    pub fn summary(&self) -> String {
        limit_text(self.working)
    }

    /// The draft is not valid (its error is showing).
    pub fn has_error(&self) -> bool {
        self.error.is_some()
    }

    fn apply(&mut self) {
        match parse_limit_kib(&self.draft) {
            Ok(k) => {
                self.error = None;
                self.draft = k.to_string();
                if self.working != Some(k) {
                    self.change = Some(Some(k));
                }
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// Draw the editor.
    pub fn show(&mut self, ui: &mut Ui) {
        let p = palette(ui);
        let before = self.on;
        ui.checkbox(
            &mut self.on,
            RichText::new(self.dir.checkbox()).color(p.text),
        );
        if self.on != before {
            if self.on {
                // An empty draft unless a limit was used before.
                self.draft = self.last.map(|k| k.to_string()).unwrap_or_default();
                self.error = None;
            } else {
                self.error = None;
                if self.working.is_some() {
                    self.change = Some(None);
                }
            }
        }
        if !self.on {
            widgets::helper(ui, "No limit");
            return;
        }
        let l = widgets::field_label(ui, self.dir.field());
        let mut apply = false;
        ui.horizontal_wrapped(|ui| {
            let r = ui
                .add(
                    widgets::field_edit(&mut self.draft, "For example 2048", 160.0).id(
                        egui::Id::unique(("limit-field", self.salt, self.dir.field())),
                    ),
                )
                .labelled_by(l.id);
            if r.changed() {
                self.error = None;
            }
            if (r.has_focus() || r.lost_focus()) && ui.input(|i| i.key_pressed(Key::Escape)) {
                self.draft = self.working.map(|k| k.to_string()).unwrap_or_default();
                self.error = None;
            }
            apply = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if widgets::secondary(ui, self.dir.apply(), true) {
                apply = true;
            }
        });
        if apply {
            self.apply();
        }
        match self.error {
            Some(e) => {
                ui.add(egui::Label::new(RichText::new(e).color(p.danger)).wrap());
            }
            None => {
                let preview = limit_preview(&self.draft);
                widgets::helper(
                    ui,
                    match preview {
                        Some(m) => format!("{m} · 1,024 KiB/s = 1 MiB/s"),
                        None => "1,024 KiB/s = 1 MiB/s".to_string(),
                    },
                );
            }
        }
        if self.working.is_none() {
            widgets::helper(ui, "No limit until you apply one.");
        }
    }
}

/// The editor in a disclosure on the Download and Share screens, titled with the
/// setting's name, the limit in use under it while closed.
pub fn disclosure(ui: &mut Ui, id: &str, editor: &mut LimitEditor) {
    let title = editor.dir.title();
    let (_, open) = widgets::disclosure_state(ui, id, title, |ui| {
        widgets::helper(ui, "Changes apply now and next time.");
        editor.show(ui);
    });
    if !open {
        widgets::helper(ui, editor.summary());
    }
}
