//! Pieces every screen uses, so they all look and behave the same: the page header and
//! step indicator, the working card, buttons, folder fields, status panels, the shared
//! progress layout, label/value facts, disclosures and the navigation item.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use eframe::egui::{
    self, vec2, Align, Atom, Button, Color32, CornerRadius, FontId, Frame, Layout, Margin, Painter,
    Pos2, ProgressBar, Rect, Response, RichText, Role, Sense, Stroke, StrokeKind, TextEdit, Ui,
    Vec2, WidgetInfo,
};
use tenfold_store::Progress;

use super::theme::{self, palette, semibold, size};
use crate::errors::{Explained, Kind};
use crate::format;
use crate::icons::Icon;

/// Space between groups.
pub const GAP: f32 = 24.0;
/// Space between related items.
pub const SMALL_GAP: f32 = 12.0;

/// Progress with speed and time left, as a running job reports it.
pub type Report = (Progress, Option<f64>, Option<Duration>);

// ------------------------------------------------------------------------------ Icons

/// Stroke `icon` into `rect` (square; the 24-unit grid is scaled to fit).
pub fn paint_icon(p: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let s = rect.width().min(rect.height()) / 24.0;
    let origin = rect.center() - vec2(12.0 * s, 12.0 * s);
    let width = (1.75 * s * 24.0 / 20.0).max(1.25);
    let at = |q: &[f32; 2]| origin + vec2(q[0] * s, q[1] * s);
    for line in icon.outline() {
        match line.as_slice() {
            [] => {}
            [one] => {
                p.circle_filled(at(one), width * 0.6, color);
            }
            pts => {
                let points: Vec<Pos2> = pts.iter().map(at).collect();
                // Round caps, as Tabler draws them.
                p.circle_filled(points[0], width / 2.0, color);
                p.circle_filled(points[points.len() - 1], width / 2.0, color);
                p.line(points, Stroke::new(width, color));
            }
        }
    }
}

/// An icon of `size` points in the flow of `ui`.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, r) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_icon(ui.painter(), rect, icon, color);
    r
}

/// An icon inside a button, in the colour of the button's words.
fn icon_atom<'a>(icon: Icon, size: f32, color: Color32) -> Atom<'a> {
    Atom::paint(Vec2::splat(size), move |ui, args| {
        paint_icon(ui.painter(), args.rect, icon, color);
    })
}

/// The tenfold mark: two offset sheets, the front one folded at a corner.
pub fn logo(ui: &mut Ui, size: f32) {
    let p = palette(ui);
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let s = size / 24.0;
    let at = |x: f32, y: f32| rect.min + vec2(x * s, y * s);
    let stroke = Stroke::new(1.6 * s, p.primary);
    // The back sheet.
    p_sheet(
        ui.painter(),
        &[at(9.0, 2.0), at(21.0, 2.0), at(21.0, 17.0), at(9.0, 17.0)],
        None,
        stroke,
    );
    // The front sheet, filled, with its top-right corner folded over.
    let front = [
        at(3.0, 7.0),
        at(11.0, 7.0),
        at(15.0, 11.0),
        at(15.0, 22.0),
        at(3.0, 22.0),
    ];
    p_sheet(ui.painter(), &front, Some(p.primary), stroke);
    ui.painter().add(egui::Shape::convex_polygon(
        vec![at(11.0, 7.0), at(15.0, 11.0), at(11.0, 11.0)],
        p.card,
        Stroke::new(1.2 * s, p.primary),
    ));
}

fn p_sheet(painter: &Painter, pts: &[Pos2], fill: Option<Color32>, stroke: Stroke) {
    painter.add(egui::Shape::convex_polygon(
        pts.to_vec(),
        fill.unwrap_or(Color32::TRANSPARENT),
        stroke,
    ));
}

// ---------------------------------------------------------------------------- Buttons

/// How an action looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    /// The one main action of a screen state: filled.
    Primary,
    /// Other actions: outlined.
    Secondary,
    /// A destructive action: filled with the danger colour.
    Danger,
    /// A labelled text button (shortcuts, small alternatives).
    Text,
}

/// An action button. `leading`/`trailing` icons go beside the words; the accessible
/// name is the words alone.
pub fn action(
    ui: &mut Ui,
    look: Look,
    label: &str,
    leading: Option<Icon>,
    trailing: Option<Icon>,
    enabled: bool,
) -> Response {
    action_wide(ui, look, label, leading, trailing, enabled, 0.0)
}

/// An action button at least `width` wide, its words centred, so actions in a column line
/// up.
pub fn action_wide(
    ui: &mut Ui,
    look: Look,
    label: &str,
    leading: Option<Icon>,
    trailing: Option<Icon>,
    enabled: bool,
    width: f32,
) -> Response {
    let p = palette(ui);
    let (font, color, fill, stroke, mut min) = match look {
        Look::Primary => (
            semibold(size::BODY),
            if enabled { p.on_primary } else { p.muted },
            Some(if enabled { p.primary } else { p.inset }),
            Some(Stroke::NONE),
            vec2(168.0, 44.0),
        ),
        Look::Danger => (
            semibold(size::BODY),
            if enabled { p.on_primary } else { p.muted },
            Some(if enabled { p.danger } else { p.inset }),
            Some(Stroke::NONE),
            vec2(0.0, 44.0),
        ),
        Look::Secondary => (
            FontId::proportional(size::BODY),
            if enabled { p.text } else { p.muted },
            None,
            None,
            vec2(0.0, 40.0),
        ),
        Look::Text => (
            FontId::proportional(size::BODY),
            if enabled { p.primary } else { p.muted },
            None,
            None,
            vec2(0.0, 32.0),
        ),
    };
    min.x = min.x.max(width);
    let mut atoms = egui::Atoms::default();
    // Centred in a button wider than its words.
    let centre = look == Look::Primary || width > 0.0;
    if centre {
        atoms.push_right(Atom::grow());
    }
    if let Some(i) = leading {
        atoms.push_right(icon_atom(i, 18.0, color));
    }
    atoms.push_right(RichText::new(label).font(font).color(color));
    if let Some(i) = trailing {
        atoms.push_right(icon_atom(i, 18.0, color));
    }
    if centre {
        atoms.push_right(Atom::grow());
    }
    let mut b = Button::new(atoms)
        .min_size(min)
        .corner_radius(CornerRadius::same(8));
    if let Some(f) = fill {
        b = b.fill(f);
    }
    if let Some(s) = stroke {
        b = b.stroke(s);
    }
    if look == Look::Text {
        b = b.frame(false);
    }
    // Disabled actions are drawn in their own muted colours, not faded on top.
    let r = ui
        .scope(|ui| {
            ui.visuals_mut().disabled_alpha = 1.0;
            ui.add_enabled(enabled, b)
        })
        .inner;
    if enabled && r.hovered() {
        match look {
            Look::Primary | Look::Danger => {
                ui.painter().rect_stroke(
                    r.rect.shrink(3.0),
                    CornerRadius::same(6),
                    Stroke::new(2.0, p.on_primary.gamma_multiply(0.7)),
                    StrokeKind::Inside,
                );
            }
            Look::Text => {
                let y = r.rect.bottom() - 6.0;
                ui.painter().line_segment(
                    [
                        Pos2::new(r.rect.left() + 4.0, y),
                        Pos2::new(r.rect.right() - 4.0, y),
                    ],
                    Stroke::new(1.0, p.primary),
                );
            }
            Look::Secondary => {}
        }
    }
    focus_ring(ui, &r, 8.0);
    r
}

/// The 2-point keyboard focus ring, 2 points outside the control.
pub fn focus_ring(ui: &Ui, r: &Response, radius: f32) {
    if r.has_focus() {
        let p = palette(ui);
        ui.painter().rect_stroke(
            r.rect.expand(4.0),
            CornerRadius::same((radius + 4.0) as u8),
            Stroke::new(2.0, p.focus),
            StrokeKind::Inside,
        );
    }
}

/// The main action. Returns true when clicked.
pub fn primary(ui: &mut Ui, label: &str, enabled: bool) -> bool {
    action(ui, Look::Primary, label, None, None, enabled).clicked()
}

/// The main action, leading somewhere (an arrow after the words).
pub fn primary_next(ui: &mut Ui, label: &str, enabled: bool) -> bool {
    action(
        ui,
        Look::Primary,
        label,
        None,
        Some(Icon::ChevronRight),
        enabled,
    )
    .clicked()
}

/// A secondary action.
pub fn secondary(ui: &mut Ui, label: &str, enabled: bool) -> bool {
    action(ui, Look::Secondary, label, None, None, enabled).clicked()
}

/// A text button.
pub fn text_button(ui: &mut Ui, label: &str) -> bool {
    action(ui, Look::Text, label, None, None, true).clicked()
}

/// A shortcut on Home: words only, 15-point semibold in the action colour, at least 36
/// points high, underlined on hover, with the focus ring.
pub fn shortcut(ui: &mut Ui, label: &str) -> bool {
    let p = palette(ui);
    let b = Button::new(
        RichText::new(label)
            .font(semibold(size::NAV))
            .color(p.primary),
    )
    .frame(false)
    .min_size(vec2(0.0, 36.0));
    let r = ui.add(b);
    if r.hovered() {
        let y = r.rect.bottom() - 8.0;
        ui.painter().line_segment(
            [
                Pos2::new(r.rect.left() + 4.0, y),
                Pos2::new(r.rect.right() - 4.0, y),
            ],
            Stroke::new(1.0, p.primary),
        );
    }
    focus_ring(ui, &r, 8.0);
    r.clicked()
}

/// A row of actions that wraps onto more lines when narrow.
pub fn actions<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
        add(ui)
    })
    .inner
}

// ------------------------------------------------------------------- Page and card

/// The screen heading and what the screen is for.
pub fn header(ui: &mut Ui, title: &str, about: &str) {
    let p = palette(ui);
    ui.label(
        RichText::new(title)
            .font(semibold(size::HEADING))
            .color(p.text),
    );
    ui.add_space(2.0);
    ui.label(RichText::new(about).color(p.text2));
    ui.add_space(20.0);
}

/// The inset for what to check before the main action (the folder a game goes into, what
/// a copy will hold): full width, tinted, 12 points of padding, lines 4 apart. Its
/// neighbours sit 12 points away, egui's item spacing included.
pub fn inset<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui);
    let gap = 12.0 - ui.spacing().item_spacing.y;
    ui.add_space(gap);
    let r = Frame::new()
        .fill(p.inset)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            add(ui)
        })
        .inner;
    ui.add_space(gap);
    r
}

/// The main fact in an inset: 16-point semibold, wrapping, selectable.
pub fn inset_fact(ui: &mut Ui, text: impl Into<String>) -> Response {
    let p = palette(ui);
    ui.add(
        egui::Label::new(
            RichText::new(text.into())
                .font(semibold(size::BODY))
                .color(p.text),
        )
        .wrap()
        .selectable(true),
    )
}

/// An explanation in an inset (or a caution, in the caution colour).
pub fn inset_note(ui: &mut Ui, text: impl Into<String>, caution: bool) -> Response {
    let p = palette(ui);
    ui.add(
        egui::Label::new(
            RichText::new(text.into())
                .size(size::NOTE)
                .color(if caution { p.warning } else { p.text2 }),
        )
        .wrap(),
    )
}

/// The bounded working area of a screen.
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui);
    let pad = if ui.available_width() < 560.0 { 16 } else { 24 };
    Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.divider))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(pad))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// The frame of a dialog: the card surface, rounder, with room inside and a shadow.
pub fn dialog_frame(ctx: &egui::Context) -> Frame {
    let style = ctx.global_style();
    let p = if style.visuals.dark_mode {
        &theme::DARK
    } else {
        &theme::LIGHT
    };
    Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.divider))
        .corner_radius(CornerRadius::same(16))
        .inner_margin(Margin::same(24))
        .shadow(style.visuals.window_shadow)
}

/// A heading inside a card.
pub fn section(ui: &mut Ui, title: &str) {
    let p = palette(ui);
    ui.label(
        RichText::new(title)
            .font(semibold(size::SECTION))
            .color(p.text),
    );
}

/// A result heading (bigger than a section), with its status icon.
pub fn result_heading(ui: &mut Ui, icon_kind: Icon, color: Color32, title: &str) {
    ui.horizontal(|ui| {
        icon(ui, icon_kind, 24.0, color);
        ui.label(
            RichText::new(title)
                .font(semibold(size::RESULT))
                .color(color),
        );
    });
}

/// Helper text: secondary colour, smaller.
pub fn helper(ui: &mut Ui, text: impl Into<String>) -> Response {
    let p = palette(ui);
    ui.label(RichText::new(text.into()).size(size::HELPER).color(p.text2))
}

/// The explanation under a radio button or checkbox: 14-point secondary text, 26
/// points in (in line with the control's words), 4 below the control, wrapping in the
/// width that is left.
pub fn indented_note(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.add_space(4.0 - ui.spacing().item_spacing.y);
    let w = (ui.available_width() - 26.0).max(40.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(26.0);
        ui.allocate_ui_with_layout(vec2(w, 0.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(w);
            ui.add(egui::Label::new(RichText::new(text).size(size::HELPER).color(p.text2)).wrap())
        })
        .inner
    })
    .inner
}

/// Body text in the secondary colour.
pub fn body2(ui: &mut Ui, text: impl Into<String>) -> Response {
    let p = palette(ui);
    ui.label(RichText::new(text.into()).color(p.text2))
}

/// A label for a field or a group of facts.
pub fn field_label(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui);
    ui.label(
        RichText::new(text)
            .font(semibold(size::HELPER))
            .color(p.text2),
    )
}

// ----------------------------------------------------------------------------- Steps

/// A step sequence (the friend's: Link, Download, Install, Done; the owner's: Prepare
/// a copy, Share a link). Not clickable: the navigation does that.
#[derive(Clone, Copy, Debug)]
pub struct Steps {
    pub labels: &'static [&'static str],
    /// The step in progress (0-based).
    pub current: usize,
    /// The current step is complete too (what comes next has not started).
    pub current_done: bool,
    /// Steps before `current` happened in this app. False when someone starts in the
    /// middle (say Install with a folder downloaded some other way): no ticks are
    /// claimed for them.
    pub earlier_done: bool,
}

pub const FRIEND: &[&str] = &["Link", "Download", "Install", "Done"];
pub const OWNER: &[&str] = &["Prepare a copy", "Share a link"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Done,
    Current,
    Upcoming,
}

impl Steps {
    fn state(&self, i: usize) -> StepState {
        if i < self.current {
            if self.earlier_done {
                StepState::Done
            } else {
                StepState::Upcoming
            }
        } else if i == self.current {
            if self.current_done {
                StepState::Done
            } else {
                StepState::Current
            }
        } else {
            StepState::Upcoming
        }
    }

    /// What the indicator says, for screen readers and tests.
    pub fn describe(&self) -> String {
        let (n, total) = (self.current + 1, self.labels.len());
        let label = self.labels[self.current];
        if self.current_done && n < total {
            format!(
                "Step {n} of {total} done: {label}. Next: {}",
                self.labels[self.current + 1]
            )
        } else {
            format!("Step {n} of {total}: {label}")
        }
    }
}

/// Draw the step sequence: numbered circles joined by lines, or, when narrow, "Step 2
/// of 4 · Download" over four short segments.
pub fn steps(ui: &mut Ui, s: &Steps) {
    let p = palette(ui);
    let font = FontId::proportional(size::HELPER);
    let bold = semibold(size::HELPER);
    let d = 24.0;
    let gap = 8.0;
    let galleys: Vec<_> = s
        .labels
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let st = s.state(i);
            let (f, c) = match st {
                StepState::Current => (bold.clone(), p.text),
                StepState::Done => (font.clone(), p.text2),
                StepState::Upcoming => (font.clone(), p.muted),
            };
            ui.painter().layout_no_wrap(l.to_string(), f, c)
        })
        .collect();
    let content: f32 = galleys.iter().map(|g| d + gap + g.size().x).sum();
    let width = ui.available_width();
    let min_line = 24.0;
    let lines = (s.labels.len() - 1) as f32;
    let compact = content + lines * (min_line + 2.0 * gap) > width;
    let height = if compact { 32.0 } else { d };
    let (rect, r) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let text = s.describe();
    r.widget_info(|| WidgetInfo::labeled(Role::Label, true, &text));
    let painter = ui.painter();
    if compact {
        let line = format!(
            "Step {} of {} · {}",
            s.current + 1,
            s.labels.len(),
            s.labels[s.current]
        );
        painter.text(rect.left_top(), egui::Align2::LEFT_TOP, line, bold, p.text);
        let n = s.labels.len() as f32;
        let seg_gap = 6.0;
        let seg_w = ((width - seg_gap * (n - 1.0)) / n).min(64.0);
        for i in 0..s.labels.len() {
            let x = rect.left() + i as f32 * (seg_w + seg_gap);
            let seg = Rect::from_min_size(Pos2::new(x, rect.bottom() - 4.0), vec2(seg_w, 4.0));
            let c = match s.state(i) {
                StepState::Done | StepState::Current => p.primary,
                StepState::Upcoming => p.inset,
            };
            painter.rect_filled(seg, CornerRadius::same(2), c);
        }
        return;
    }
    let line_w = ((width - content) / lines - 2.0 * gap).max(min_line);
    let mut x = rect.left();
    let cy = rect.center().y;
    for (i, g) in galleys.into_iter().enumerate() {
        let c = Pos2::new(x + d / 2.0, cy);
        match s.state(i) {
            StepState::Done => {
                painter.circle_filled(c, d / 2.0, p.primary);
                // A tick.
                let t = [
                    c + vec2(-5.0, 0.5),
                    c + vec2(-1.5, 4.0),
                    c + vec2(5.0, -3.5),
                ];
                painter.line(t.to_vec(), Stroke::new(2.0, p.on_primary));
            }
            StepState::Current => {
                painter.circle_filled(c, d / 2.0, p.primary);
                painter.text(
                    c,
                    egui::Align2::CENTER_CENTER,
                    (i + 1).to_string(),
                    semibold(size::HELPER),
                    p.on_primary,
                );
            }
            StepState::Upcoming => {
                painter.circle_stroke(c, d / 2.0 - 0.5, Stroke::new(1.0, p.outline));
                painter.text(
                    c,
                    egui::Align2::CENTER_CENTER,
                    (i + 1).to_string(),
                    FontId::proportional(size::HELPER),
                    p.muted,
                );
            }
        }
        x += d + gap;
        let gw = g.size().x;
        painter.galley(Pos2::new(x, cy - g.size().y / 2.0), g, p.text);
        x += gw;
        if i + 1 < s.labels.len() {
            let done = s.state(i + 1) != StepState::Upcoming;
            painter.line_segment(
                [Pos2::new(x + gap, cy), Pos2::new(x + gap + line_w, cy)],
                Stroke::new(
                    if done { 2.0 } else { 1.0 },
                    if done { p.primary } else { p.divider },
                ),
            );
            x += line_w + 2.0 * gap;
        }
    }
}

// ----------------------------------------------------------------------- Statuses

/// What a status panel says about its subject.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    /// Something will happen by itself (a retry): calm, not an error.
    Waiting,
    Warning,
    Danger,
}

impl Tone {
    fn look(self, p: &theme::Palette) -> (Icon, Color32, Color32) {
        // (icon, edge and icon colour, heading colour)
        match self {
            Tone::Info => (Icon::InfoCircle, p.outline, p.text),
            Tone::Success => (Icon::CircleCheck, p.success, p.success),
            Tone::Waiting => (Icon::Clock, p.primary, p.text),
            Tone::Warning => (Icon::AlertTriangle, p.warning, p.warning),
            Tone::Danger => (Icon::AlertCircle, p.danger, p.danger),
        }
    }
}

/// A status panel: icon, heading and a coloured left edge, then whatever `add` draws.
pub fn status<R>(ui: &mut Ui, tone: Tone, heading: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui);
    let (ic, edge, head) = tone.look(p);
    let r = Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.divider))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin {
            left: 20,
            right: 16,
            top: 14,
            bottom: 14,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                icon(ui, ic, 20.0, edge);
                ui.add(
                    egui::Label::new(
                        RichText::new(heading)
                            .font(semibold(size::SECTION))
                            .color(head),
                    )
                    .wrap(),
                );
            });
            ui.add_space(2.0);
            add(ui)
        });
    let rect = r.response.rect;
    let edge_rect = Rect::from_min_max(rect.min, Pos2::new(rect.left() + 4.0, rect.bottom()));
    ui.painter().rect_filled(
        edge_rect,
        CornerRadius {
            nw: 8,
            sw: 8,
            ne: 0,
            se: 0,
        },
        edge,
    );
    r.inner
}

/// Split "Heading. What to do." into its two parts.
pub fn split_message(m: &str) -> (&str, &str) {
    match m.split_once(". ") {
        Some((h, rest)) => (h, rest),
        None => (m.trim_end_matches('.'), ""),
    }
}

/// A message written as "Heading. What to do." in a status panel.
pub fn message(ui: &mut Ui, tone: Tone, m: &str) {
    let (h, rest) = split_message(m);
    status(ui, tone, h, |ui| {
        if !rest.is_empty() {
            body2(ui, rest);
        }
    });
}

/// The tone an explained error deserves.
pub fn tone_of(e: &Explained) -> Tone {
    match e.kind {
        Kind::Cancelled => Tone::Info,
        Kind::Network => Tone::Waiting,
        Kind::StaleManifest => Tone::Warning,
        _ => Tone::Danger,
    }
}

/// An error: what happened, what to do, and the raw error behind a toggle. `extra`
/// draws recovery actions inside the panel.
pub fn error_with(ui: &mut Ui, e: &Explained, show_detail: &mut bool, extra: impl FnOnce(&mut Ui)) {
    error_as(ui, tone_of(e), &e.summary, e, show_detail, extra);
}

/// [`error_with`] with its own heading and tone.
pub fn error_as(
    ui: &mut Ui,
    tone: Tone,
    heading: &str,
    e: &Explained,
    show_detail: &mut bool,
    extra: impl FnOnce(&mut Ui),
) {
    status(ui, tone, heading, |ui| {
        body2(ui, &e.next);
        ui.add_space(4.0);
        extra(ui);
        technical(ui, &e.detail, show_detail);
    });
}

/// An error with no recovery actions of its own.
pub fn error(ui: &mut Ui, e: &Explained, show_detail: &mut bool) {
    error_with(ui, e, show_detail, |_| {});
}

/// "Show technical details" / "Copy details" and the raw text.
pub fn technical(ui: &mut Ui, detail: &str, show: &mut bool) {
    ui.horizontal_wrapped(|ui| {
        let t = if *show {
            "Hide technical details"
        } else {
            "Show technical details"
        };
        if text_button(ui, t) {
            *show = !*show;
        }
        if text_button(ui, "Copy details") {
            ui.ctx().copy_text(detail.to_string());
        }
    });
    if *show {
        let mut text = detail;
        ui.add(
            TextEdit::multiline(&mut text)
                .code_editor()
                .desired_width(ui.available_width())
                .desired_rows(3),
        );
    }
}

// --------------------------------------------------------------------------- Progress

/// What a library phase is doing, in words.
pub fn phase_label(phase: &str) -> &'static str {
    match phase {
        "ingest" | "hot" | "copy" => "Preparing game",
        "update" => "Updating game files",
        "manifest" => "Finishing the game copy",
        "fetch" => "Downloading",
        "check" => "Checking downloaded files",
        "restore" => "Installing",
        "verify" => "Checking game files",
        _ => "Working…",
    }
}

/// What was chosen in an estimate panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EstimateClick {
    None,
    Start,
    Stop,
}

/// A time estimate on demand: the button with what measuring costs (`about`), then
/// "Measuring on this PC…" with Stop estimate, then the range with its notes or the
/// failure. `enabled`: the inputs allow an estimate now.
pub fn estimate_panel(
    ui: &mut Ui,
    label: &str,
    about: &[&str],
    view: &crate::estimating::View<'_>,
    shown: Option<&crate::estimating::Shown>,
    enabled: bool,
    show_detail: &mut bool,
) -> EstimateClick {
    use crate::estimating::View;
    let mut click = EstimateClick::None;
    match view {
        View::Measuring { stopping } => {
            working(ui, "Measuring on this PC…");
            if secondary(ui, "Stop estimate", !stopping) {
                click = EstimateClick::Stop;
            }
        }
        View::Done(_) => {
            if let Some(s) = shown {
                inset(ui, |ui| {
                    inset_note(ui, "Estimate", false);
                    inset_fact(ui, &s.line);
                    for n in &s.notes {
                        inset_note(ui, *n, false);
                    }
                });
            }
            if text_button(ui, "Estimate again") && enabled {
                click = EstimateClick::Start;
            }
        }
        View::Ready | View::Failed(_) => {
            if let View::Failed(e) = view {
                status(ui, Tone::Warning, "Couldn't estimate the time", |ui| {
                    body2(ui, "You can still continue.");
                    technical(ui, &e.detail, show_detail);
                });
                ui.add_space(4.0);
            }
            if secondary(ui, label, enabled) {
                click = EstimateClick::Start;
            }
            // One wrapping line, so the main action below stays close.
            helper(ui, about.join(" "));
        }
    }
    click
}

/// Something under way without a measure yet: a spinner and what it is doing.
pub fn working(ui: &mut Ui, text: &str) {
    let p = palette(ui);
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(18.0).color(p.primary));
        ui.label(RichText::new(text).color(p.text));
    });
}

/// The shared progress layout: phase, a large percentage with the time left, the bar,
/// done of total with the speed, and the file count. `title` replaces the phase name;
/// `waiting` is said (with a spinner) before the first report or without any total.
pub fn progress(ui: &mut Ui, title: Option<&str>, p: Option<&Report>, waiting: &str) {
    progress_quiet(ui, title, p, waiting, false);
}

/// [`progress`], or, when `quiet` (nothing has arrived for a while), the same figures
/// without a speed or time left, which would only be the last ones fading out.
pub fn progress_quiet(
    ui: &mut Ui,
    title: Option<&str>,
    p: Option<&Report>,
    waiting: &str,
    quiet: bool,
) {
    let pal = palette(ui);
    let Some((p, speed, left)) = p else {
        if let Some(t) = title {
            section(ui, t);
            ui.add_space(4.0);
        }
        working(ui, waiting);
        return;
    };
    section(ui, title.unwrap_or(phase_label(p.phase)));
    let (pct, frac) = match (
        format::percent(p.bytes_done, p.bytes_total),
        format::percent(p.files_done, p.files_total),
    ) {
        (Some(b), _) => (
            b,
            (p.bytes_done as f64 / p.bytes_total as f64).clamp(0.0, 1.0) as f32,
        ),
        (None, Some(f)) => (
            f,
            (p.files_done as f64 / p.files_total as f64).clamp(0.0, 1.0) as f32,
        ),
        (None, None) => {
            working(ui, waiting);
            return;
        }
    };
    let finished = p.bytes_total > 0 && p.bytes_done >= p.bytes_total;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{pct}%"))
                .font(semibold(size::PERCENT))
                .color(pal.text),
        );
        ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
            let eta = match left {
                _ if finished || p.bytes_total == 0 => String::new(),
                _ if quiet => "Waiting for data".to_string(),
                Some(l) => format::time_left(*l),
                None => "Estimating time left…".to_string(),
            };
            ui.add_space(0.0);
            ui.label(RichText::new(eta).color(pal.text2));
        });
    });
    ui.add(
        ProgressBar::new(frac)
            .desired_width(ui.available_width())
            .desired_height(10.0)
            .corner_radius(CornerRadius::same(5))
            .fill(pal.primary),
    );
    ui.horizontal(|ui| {
        if p.bytes_total > 0 {
            // The download's check reads files already saved: what it counts is checked,
            // not downloaded.
            let checked = if p.phase == "check" { " checked" } else { "" };
            ui.label(
                RichText::new(format!(
                    "{}{checked}",
                    format::bytes_of(p.bytes_done, p.bytes_total)
                ))
                .color(pal.text),
            );
        } else {
            ui.label(" ");
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let s = speed
                .filter(|_| !finished && !quiet)
                .map(format::rate)
                .unwrap_or_default();
            ui.label(RichText::new(s).color(pal.text2));
        });
    });
    if p.files_total > 0 {
        helper(
            ui,
            format!(
                "{} of {}",
                format::count(p.files_done),
                format::files(p.files_total)
            ),
        );
    }
}

/// Short progress for the navigation: `34%` (None before a total is known).
pub fn short_percent(p: &Progress) -> Option<u64> {
    format::percent(p.bytes_done, p.bytes_total)
        .or_else(|| format::percent(p.files_done, p.files_total))
}

// ------------------------------------------------------------------------------ Facts

/// Label and value rows: the label on the left, the value on the right. When the row
/// is too narrow for both, the value goes under its label.
pub fn facts(ui: &mut Ui, rows: &[(&str, String)]) {
    let p = palette(ui);
    for (k, v) in rows {
        let label = RichText::new(*k).color(p.text2);
        let value = RichText::new(v).color(p.text);
        let width = |t: &str| {
            ui.painter()
                .layout_no_wrap(t.to_string(), FontId::proportional(size::BODY), p.text)
                .size()
                .x
        };
        let need = 32.0 + width(k) + width(v);
        if need <= ui.available_width() {
            ui.horizontal(|ui| {
                ui.label(label);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(value);
                });
            });
        } else {
            ui.label(label);
            ui.add(egui::Label::new(value).wrap());
        }
    }
}

/// A few figures side by side, each a small label over its value; stacked as facts
/// when there is no room for columns.
pub fn metrics(ui: &mut Ui, items: &[(&str, String)]) {
    let p = palette(ui);
    if ui.available_width() < 150.0 * items.len() as f32 {
        facts(ui, items);
        return;
    }
    ui.columns(items.len(), |cols| {
        for (col, (k, v)) in cols.iter_mut().zip(items) {
            helper(col, *k);
            col.add(
                egui::Label::new(RichText::new(v).font(semibold(size::SECTION)).color(p.text))
                    .wrap(),
            );
        }
    });
}

// ---------------------------------------------------------------------- Disclosure

/// A section that opens and closes (closed by default), for details and advanced
/// options. `open` forces it open (or shut) this frame.
pub fn disclosure<R>(
    ui: &mut Ui,
    id: &str,
    title: &str,
    open: Option<bool>,
    add: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    disclosure_with(ui, id, title, false, open, add).0
}

/// A closed-by-default section that also says whether it is open now (after this
/// frame's clicks), for a line shown under it only while closed.
pub fn disclosure_state<R>(
    ui: &mut Ui,
    id: &str,
    title: &str,
    add: impl FnOnce(&mut Ui) -> R,
) -> (Option<R>, bool) {
    disclosure_with(ui, id, title, false, None, add)
}

/// A section that opens and closes, open until the user closes it.
pub fn disclosure_open<R>(
    ui: &mut Ui,
    id: &str,
    title: &str,
    add: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    disclosure_with(ui, id, title, true, None, add).0
}

fn disclosure_with<R>(
    ui: &mut Ui,
    id: &str,
    title: &str,
    default_open: bool,
    open: Option<bool>,
    add: impl FnOnce(&mut Ui) -> R,
) -> (Option<R>, bool) {
    let p = palette(ui);
    let mut h = egui::CollapsingHeader::new(
        RichText::new(title)
            .font(semibold(size::BODY))
            .color(p.primary),
    )
    .id_salt(id)
    .default_open(default_open);
    if open.is_some() {
        h = h.open(open);
    }
    let r = h.show(ui, add);
    let header = r.header_response.id;
    // egui marks the header expanded or collapsed for assistive technology, which then
    // offers Expand and Collapse (Windows UI Automation offers nothing else for a
    // disclosure), but egui itself only acts on Click. Act on the other two here.
    if open.is_none() {
        let id = r.header_response.id;
        let want = ui.input(|i| {
            if i.has_accesskit_action_request(id, egui::accesskit::Action::Expand) {
                Some(true)
            } else if i.has_accesskit_action_request(id, egui::accesskit::Action::Collapse) {
                Some(false)
            } else {
                None
            }
        });
        if let Some(want) = want {
            let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
                ui.ctx(),
                id,
                default_open,
            );
            if state.is_open() != want {
                state.set_open(want);
                state.store(ui.ctx());
                ui.ctx().request_repaint();
            }
        }
    }
    let open = egui::collapsing_header::CollapsingState::load_with_default_open(
        ui.ctx(),
        header,
        default_open,
    )
    .is_open();
    (r.body_returned, open)
}

// ------------------------------------------------------------------------- Folders

/// Which folder field a folder dialog is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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

/// A single-line field 40 points high.
pub fn field_edit<'t>(text: &'t mut dyn egui::TextBuffer, hint: &str, width: f32) -> TextEdit<'t> {
    TextEdit::singleline(text)
        .hint_text(hint)
        .desired_width(width)
        .margin(Margin::symmetric(10, 10))
}

/// A labelled folder field with a Browse button. Returns true when it changed. The
/// Browse button's accessible name says which folder it is for.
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
    let l = field_label(ui, label);
    ui.horizontal(|ui| {
        // The Browse button: its words, the icon, the gap and the padding.
        let words = ui
            .painter()
            .layout_no_wrap(
                "Browse…".into(),
                FontId::proportional(size::BODY),
                Color32::WHITE,
            )
            .size()
            .x;
        let browse_w =
            words + 18.0 + ui.spacing().icon_spacing + 2.0 * ui.spacing().button_padding.x + 4.0;
        let w = (ui.available_width() - browse_w - ui.spacing().item_spacing.x).max(120.0);
        let r = ui
            .add_enabled(
                enabled,
                // A fixed id: rows above it come and go as it is typed in (the Steam
                // claim), and an automatic id would then lose the keyboard.
                field_edit(value, hint, w).id(egui::Id::unique(("folder-field", field))),
            )
            .labelled_by(l.id);
        changed |= r.changed();
        let b = action(
            ui,
            Look::Secondary,
            "Browse…",
            Some(Icon::Folder),
            None,
            enabled && !picker.busy(),
        );
        let name = format!("Browse for {}", label.to_lowercase());
        b.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, &name));
        if b.clicked() {
            picker.open(field, label, value);
        }
    });
    changed
}

/// A chosen folder shown as text (wrapping, selectable), with a Change button.
/// Returns true when Change was clicked.
pub fn folder_summary(ui: &mut Ui, label: &str, path: &str, enabled: bool) -> bool {
    let p = palette(ui);
    field_label(ui, label);
    let mut clicked = false;
    ui.horizontal(|ui| {
        // As tall as the button, so the path sits level with it.
        ui.set_min_height(40.0);
        icon(ui, Icon::Folder, 20.0, p.text2);
        let w = (ui.available_width() - 120.0).max(120.0);
        ui.scope(|ui| {
            ui.set_max_width(w);
            ui.add(
                egui::Label::new(RichText::new(path).color(p.text))
                    .wrap()
                    .selectable(true),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let r = action(ui, Look::Secondary, "Change", None, None, enabled);
            let name = format!("Change {}", label.to_lowercase());
            r.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, &name));
            clicked = r.clicked();
        });
    });
    clicked
}

// ------------------------------------------------------------------------ Navigation

/// The accessibility of a navigation entry: a link named after its screen alone (so the
/// name stays the same while a status changes), marked as the current page when it is
/// the screen shown.
///
/// Not `WidgetInfo::selected`: egui turns that into a toggled state, and AccessKit
/// offers no Invoke action for anything toggled, so Windows UI Automation (and with
/// it screen readers) could not follow the link.
pub fn nav_access(r: &Response, label: &str, current: bool, status: Option<&str>) {
    r.widget_info(|| WidgetInfo::labeled(Role::Link, true, label));
    r.ctx.accesskit_node_builder(r.id, |node| {
        if current {
            node.set_aria_current(egui::accesskit::AriaCurrent::Page);
        }
        // The full status, whatever fits on screen.
        if let Some(s) = status {
            node.set_description(s.to_string());
        }
    });
    // Tab into a row the sidebar or the menu has scrolled away: bring it into view.
    if r.gained_focus() {
        r.scroll_to_me(None);
    }
}

/// The longest form of a navigation status that fits `width`: the whole status, then
/// without " left" ("37% · 4 h 16 min"), then its first part ("37%").
pub fn compact_status(status: &str, fits: impl Fn(&str) -> bool) -> String {
    let shorter = status.strip_suffix(" left");
    let first = status.split(" · ").next();
    [Some(status), shorter, first]
        .into_iter()
        .flatten()
        .find(|s| fits(s))
        .or(first)
        .unwrap_or(status)
        .to_string()
}

/// An entry of the narrow window's menu, marked like the sidebar: the current screen
/// has the inset fill, a blue bar and semibold words; hover only tints; only keyboard
/// focus gets the violet outline. A status wraps under the name.
pub fn menu_item(ui: &mut Ui, label: &str, selected: bool, status: Option<&str>) -> Response {
    let p = palette(ui);
    let status_text = status;
    let w = ui.available_width();
    let font = if selected {
        semibold(size::NAV)
    } else {
        FontId::proportional(size::NAV)
    };
    let color = if selected { p.text } else { p.text2 };
    let name = ui.painter().layout_no_wrap(label.to_string(), font, color);
    let status = status.map(|s| {
        ui.painter().layout(
            s.to_string(),
            FontId::proportional(size::HELPER),
            p.primary,
            (w - 24.0).max(40.0),
        )
    });
    let text_h = name.size().y + status.as_ref().map_or(0.0, |g| 2.0 + g.size().y);
    let h = (text_h + 12.0).max(32.0);
    let (rect, r) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    nav_access(&r, label, selected, status_text);
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, CornerRadius::same(8), p.inset);
        painter.rect_filled(
            Rect::from_min_size(rect.min + vec2(0.0, 6.0), vec2(3.0, h - 12.0)),
            CornerRadius::same(2),
            p.primary,
        );
    } else if r.hovered() {
        painter.rect_filled(rect, CornerRadius::same(8), p.inset.gamma_multiply(0.6));
    }
    let top = rect.top() + (h - text_h) / 2.0;
    let name_h = name.size().y;
    painter.galley(Pos2::new(rect.left() + 12.0, top), name, color);
    if let Some(g) = status {
        painter.galley(
            Pos2::new(rect.left() + 12.0, top + name_h + 2.0),
            g,
            p.primary,
        );
    }
    if r.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(2.0, p.focus),
            StrokeKind::Inside,
        );
    }
    r
}

/// A navigation entry: icon, name and, while its work runs, a second line saying how
/// far along it is.
pub fn nav_item(
    ui: &mut Ui,
    ic: Icon,
    label: &str,
    selected: bool,
    status: Option<&str>,
) -> Response {
    let p = palette(ui);
    let h = if status.is_some() { 56.0 } else { 44.0 };
    let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    nav_access(&r, label, selected, status);
    let painter = ui.painter();
    if selected || r.hovered() {
        painter.rect_filled(rect, CornerRadius::same(8), p.inset);
    }
    if selected {
        painter.rect_filled(
            Rect::from_min_size(rect.min + vec2(0.0, 8.0), vec2(3.0, h - 16.0)),
            CornerRadius::same(2),
            p.primary,
        );
    }
    let color = if selected { p.text } else { p.text2 };
    let icon_rect = Rect::from_min_size(rect.min + vec2(14.0, 12.0), Vec2::splat(20.0));
    paint_icon(
        painter,
        icon_rect,
        ic,
        if selected { p.primary } else { p.text2 },
    );
    let font = if selected {
        semibold(size::NAV)
    } else {
        FontId::proportional(size::NAV)
    };
    painter.text(
        Pos2::new(rect.left() + 44.0, rect.top() + 22.0),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        color,
    );
    if let Some(s) = status {
        // One line: the longest form that fits (see `compact_status`), and only then
        // cut short with an ellipsis rather than running into the next entry.
        let room = rect.width() - 52.0;
        let font = FontId::proportional(size::HELPER);
        let fits = |t: &str| {
            painter
                .layout_no_wrap(t.to_string(), font.clone(), p.primary)
                .size()
                .x
                <= room
        };
        let shown = compact_status(s, fits);
        let mut job = egui::text::LayoutJob::simple_singleline(shown, font.clone(), p.primary);
        job.wrap = egui::text::TextWrapping::truncate_at_width(room);
        let galley = painter.layout_job(job);
        painter.galley(
            Pos2::new(rect.left() + 44.0, rect.top() + 32.0),
            galley,
            p.primary,
        );
    }
    focus_ring(ui, &r, 8.0);
    r
}
