//! Colours, type and spacing, for Windows' light and dark mode.
//!
//! egui keeps a style for each mode and picks the one matching the system (eframe
//! passes Windows' choice on), so [`install`] sets both from the two [`Palette`]s.
//! Widgets read colours through [`palette`], which follows the style being drawn with.
//!
//! The text is Source Sans 3 (regular and semibold, SIL Open Font License 1.1; see
//! `THIRD-PARTY-NOTICES.md`), embedded in the executable, with egui's own fonts behind
//! it for anything it lacks. Code and patterns keep egui's monospace font.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow,
    Stroke, Style, TextStyle, Theme, Visuals,
};

/// The colours of one mode.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Behind everything.
    pub canvas: Color32,
    /// Cards, the navigation, dialogs.
    pub card: Color32,
    /// Selected navigation, the progress track, hover.
    pub inset: Color32,
    pub text: Color32,
    pub text2: Color32,
    /// Hints and helper text (still readable: 5:1 or more).
    pub muted: Color32,
    /// Main actions, links, progress.
    pub primary: Color32,
    /// Text on a primary (or danger) fill.
    pub on_primary: Color32,
    pub success: Color32,
    pub warning: Color32,
    pub danger: Color32,
    pub focus: Color32,
    /// Edges of things you can use: fields, checkboxes, outlined buttons.
    pub outline: Color32,
    /// Edges that only group.
    pub divider: Color32,
}

const fn hex(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub const LIGHT: Palette = Palette {
    canvas: hex(0xF3F6FA),
    card: hex(0xFFFFFF),
    inset: hex(0xE8EEF5),
    text: hex(0x17263B),
    text2: hex(0x45576D),
    muted: hex(0x56677C),
    primary: hex(0x1053B7),
    on_primary: hex(0xFFFFFF),
    success: hex(0x106B49),
    warning: hex(0x874B08),
    danger: hex(0xB32D42),
    focus: hex(0x6936C1),
    outline: hex(0x71839B),
    divider: hex(0xD4DEE9),
};

pub const DARK: Palette = Palette {
    canvas: hex(0x101823),
    card: hex(0x192536),
    inset: hex(0x223249),
    text: hex(0xF3F7FF),
    text2: hex(0xC2CFE1),
    muted: hex(0xA6B7CE),
    primary: hex(0x87BCFF),
    on_primary: hex(0x101823),
    success: hex(0x69DBAC),
    warning: hex(0xFFC777),
    danger: hex(0xFF98A6),
    focus: hex(0xC3A5FF),
    outline: hex(0x8196B3),
    divider: hex(0x35475D),
};

/// The palette of the style `ui` draws with.
pub fn palette(ui: &egui::Ui) -> &'static Palette {
    if ui.visuals().dark_mode {
        &DARK
    } else {
        &LIGHT
    }
}

const REGULAR: &[u8] = include_bytes!("../../assets/fonts/SourceSans3-Regular.ttf");
const SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/SourceSans3-Semibold.ttf");

/// The family name of the semibold face.
const SEMIBOLD_FAMILY: &str = "semibold";

/// Semibold text of `size` points (headings and main actions: `strong()` alone only
/// changes the colour).
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD_FAMILY.into()))
}

/// Type sizes (logical points).
pub mod size {
    pub const PERCENT: f32 = 36.0;
    pub const HEADING: f32 = 28.0;
    pub const WORDMARK: f32 = 23.0;
    pub const RESULT: f32 = 21.0;
    pub const SECTION: f32 = 17.0;
    pub const BODY: f32 = 16.0;
    pub const NAV: f32 = 15.0;
    /// Explanations inside an inset.
    pub const NOTE: f32 = 15.0;
    pub const HELPER: f32 = 14.0;
    pub const CODE: f32 = 13.0;
}

/// Fonts and both modes' styles. Once per context (the window and the tests share it).
pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "source-sans-3".into(),
        Arc::new(FontData::from_static(REGULAR)),
    );
    fonts.font_data.insert(
        "source-sans-3-semibold".into(),
        Arc::new(FontData::from_static(SEMIBOLD)),
    );
    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    let fallbacks = proportional.clone();
    proportional.insert(0, "source-sans-3".into());
    let mut semi = vec!["source-sans-3-semibold".to_string()];
    semi.extend(fallbacks);
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD_FAMILY.into()), semi);
    ctx.set_fonts(fonts);
    ctx.style_mut_of(Theme::Light, |s| apply(s, &LIGHT, false));
    ctx.style_mut_of(Theme::Dark, |s| apply(s, &DARK, true));
}

fn apply(s: &mut Style, p: &Palette, dark: bool) {
    s.text_styles = [
        (TextStyle::Heading, semibold(size::HEADING)),
        (TextStyle::Body, FontId::proportional(size::BODY)),
        (TextStyle::Button, FontId::proportional(size::BODY)),
        (TextStyle::Small, FontId::proportional(size::HELPER)),
        (TextStyle::Monospace, FontId::monospace(size::CODE)),
    ]
    .into();
    s.spacing.item_spacing = egui::vec2(8.0, 8.0);
    s.spacing.button_padding = egui::vec2(16.0, 8.0);
    s.spacing.interact_size.y = 28.0;
    s.spacing.icon_width = 18.0;
    s.spacing.icon_width_inner = 10.0;
    s.spacing.icon_spacing = 8.0;
    s.spacing.combo_height = 320.0;

    let mut v = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    v.panel_fill = p.canvas;
    v.window_fill = p.card;
    v.extreme_bg_color = p.inset;
    v.faint_bg_color = p.inset;
    v.text_edit_bg_color = Some(p.canvas);
    v.weak_text_color = Some(p.muted);
    v.hyperlink_color = p.primary;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.danger;
    v.selection.bg_fill = p.primary.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(2.0, p.focus);
    v.text_cursor.stroke = Stroke::new(2.0, p.primary);
    v.window_corner_radius = CornerRadius::same(16);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_stroke = Stroke::new(1.0, p.divider);
    let shadow = Shadow {
        offset: [0, 6],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 110 } else { 40 }),
    };
    v.window_shadow = shadow;
    v.popup_shadow = shadow;
    v.collapsing_header_frame = false;
    v.indent_has_left_vline = false;

    let r = CornerRadius::same(8);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.card;
    w.noninteractive.weak_bg_fill = p.card;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.divider);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.corner_radius = r;
    w.inactive.bg_fill = p.canvas;
    w.inactive.weak_bg_fill = p.card;
    w.inactive.bg_stroke = Stroke::new(1.0, p.outline);
    w.inactive.fg_stroke = Stroke::new(1.0, p.text);
    w.inactive.corner_radius = r;
    w.inactive.expansion = 0.0;
    for state in [&mut w.hovered, &mut w.open] {
        state.bg_fill = p.inset;
        state.weak_bg_fill = p.inset;
        state.bg_stroke = Stroke::new(1.0, p.outline);
        state.fg_stroke = Stroke::new(1.5, p.text);
        state.corner_radius = r;
        state.expansion = 0.0;
    }
    // Pressed or focused by keyboard.
    w.active.bg_fill = p.inset;
    w.active.weak_bg_fill = p.inset;
    w.active.bg_stroke = Stroke::new(2.0, p.focus);
    w.active.fg_stroke = Stroke::new(2.0, p.text);
    w.active.corner_radius = r;
    w.active.expansion = 0.0;
    s.visuals = v;
    s.spacing.menu_margin = Margin::same(8);
    // Dialogs.
    s.spacing.window_margin = Margin::same(24);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WCAG relative luminance contrast.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let lum = |c: Color32| {
            let ch = |v: u8| {
                let s = v as f32 / 255.0;
                if s <= 0.039_28 {
                    s / 12.92
                } else {
                    ((s + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    #[test]
    fn text_is_readable_on_every_surface() {
        for p in [&LIGHT, &DARK] {
            for bg in [p.canvas, p.card, p.inset] {
                for fg in [
                    p.text, p.text2, p.muted, p.primary, p.success, p.warning, p.danger,
                ] {
                    assert!(contrast(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
                }
                assert!(contrast(p.outline, bg) >= 3.0);
                assert!(contrast(p.focus, bg) >= 3.0);
            }
            assert!(contrast(p.on_primary, p.primary) >= 4.5);
            assert!(contrast(p.on_primary, p.danger) >= 4.5);
        }
    }
}
