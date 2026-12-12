// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Paper & Ink light-first `egui` visuals plus Publication B&W and Signal Forge Dark presets.
//!
//! The schematic canvas itself is painted by `rustschem-render` from the
//! `rustschem.theme.v1` palettes in `assets/themes/*.toml` (see [`UiThemePreset::render_theme`]),
//! so canvas ink, wires, grid and accents always match SVG/PDF/PNG exports 1:1. This module
//! styles the surrounding desktop chrome (dock panels, toolbars, tables, modals) with a matching
//! flat, hairline-bordered palette whose text tokens all meet WCAG AAA (`>= 7:1`) against the
//! panel fill.

use egui::{Color32, CornerRadius, FontId, Margin, Shadow, Stroke, Style, TextStyle, Visuals};
use rustschem_core::{SchemError, SchemResult};
use rustschem_render::{Rgba8, ThemePalette};
use serde::{Deserialize, Serialize};

/// Interactive desktop UI theme presets synchronized 1:1 with [`rustschem_render::ThemePalette`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiThemePreset {
    /// Default warm-paper light theme (`paper-light`).
    #[default]
    PaperLight,
    /// Pure monochrome publication theme (`publication-bw`).
    PublicationBw,
    /// Optional dark theme matching the RustLayout family (`signal-forge-dark`).
    SignalForgeDark,
}

impl UiThemePreset {
    /// Every preset in toolbar order.
    pub const ALL: [Self; 3] = [Self::PaperLight, Self::PublicationBw, Self::SignalForgeDark];

    pub fn parse(s: &str) -> SchemResult<Self> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "paper_light" | "paper" | "light" => Ok(Self::PaperLight),
            "publication_bw" | "bw" | "print" => Ok(Self::PublicationBw),
            "signal_forge_dark" | "dark" => Ok(Self::SignalForgeDark),
            other => Err(SchemError::NotFound {
                kind: "theme",
                name: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PaperLight => "paper_light",
            Self::PublicationBw => "publication_bw",
            Self::SignalForgeDark => "signal_forge_dark",
        }
    }

    /// Human-readable toolbar label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::PaperLight => "Paper Light",
            Self::PublicationBw => "Publication B&W",
            Self::SignalForgeDark => "Signal Forge Dark",
        }
    }

    /// `true` only for the optional dark preset.
    #[must_use]
    pub const fn is_dark(self) -> bool {
        matches!(self, Self::SignalForgeDark)
    }

    #[must_use]
    pub fn render_theme(self) -> ThemePalette {
        match self {
            Self::PaperLight => ThemePalette::paper_light(),
            Self::PublicationBw => ThemePalette::publication_bw(),
            Self::SignalForgeDark => ThemePalette::signal_forge_dark(),
        }
    }

    /// Desktop chrome palette for this preset.
    #[must_use]
    pub const fn ui_palette(self) -> UiPalette {
        match self {
            Self::PaperLight => PAPER_LIGHT,
            Self::PublicationBw => PUBLICATION_BW,
            Self::SignalForgeDark => SIGNAL_FORGE_DARK,
        }
    }
}

/// Flat desktop chrome tokens for one [`UiThemePreset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiPalette {
    /// Window background, text-edit wells, and the canvas frame.
    pub paper: Color32,
    /// Dock panels, tab bodies, side bars.
    pub panel: Color32,
    /// Idle widget fill (buttons, combo boxes, cards).
    pub surface: Color32,
    /// Hovered widget fill.
    pub hover: Color32,
    /// Pressed / open widget fill.
    pub pressed: Color32,
    /// Crisp 1 px hairline borders and separators.
    pub hairline: Color32,
    /// Primary text (WCAG AAA against `panel`).
    pub ink: Color32,
    /// Secondary text (WCAG AAA against `panel`).
    pub ink_muted: Color32,
    /// Primary interactive accent (selection, active tool, focus).
    pub accent: Color32,
    /// Translucent selection tint.
    pub selection: Color32,
    /// `Error` severity badge fill.
    pub error: Color32,
    /// `Warning` severity badge fill.
    pub warning: Color32,
    /// `Info` severity badge fill.
    pub info: Color32,
    /// Verified / converged status (OP back-annotation, EM cache hit).
    pub success: Color32,
    /// Text drawn on top of severity badges and the accent fill.
    pub on_accent: Color32,
    /// Dark base (`egui::Theme::Dark`) when set.
    pub dark: bool,
}

/// `Error` badge crimson `#C62828` (white text: 5.6:1).
pub const SEVERITY_ERROR: Color32 = Color32::from_rgb(0xC6, 0x28, 0x28);
/// `Warning` badge amber `#B45309` (white text: 5.0:1).
pub const SEVERITY_WARNING: Color32 = Color32::from_rgb(0xB4, 0x53, 0x09);
/// `Info` badge cobalt `#0B57D0` (white text: 6.6:1).
pub const SEVERITY_INFO: Color32 = Color32::from_rgb(0x0B, 0x57, 0xD0);

/// Default Paper & Ink chrome: warm paper, soft warm panels, 1 px hairlines, deep ink, cobalt.
pub const PAPER_LIGHT: UiPalette = UiPalette {
    paper: Color32::from_rgb(0xFA, 0xFA, 0xF7),
    panel: Color32::from_rgb(0xF2, 0xF1, 0xEC),
    surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    hover: Color32::from_rgb(0xE8, 0xE6, 0xDF),
    pressed: Color32::from_rgb(0xDD, 0xDA, 0xD1),
    hairline: Color32::from_rgb(0xD8, 0xD5, 0xCC),
    ink: Color32::from_rgb(0x18, 0x1A, 0x1F),
    ink_muted: Color32::from_rgb(0x4A, 0x50, 0x5C),
    accent: Color32::from_rgb(0x0B, 0x57, 0xD0),
    selection: Color32::from_rgba_premultiplied(0x02, 0x14, 0x31, 0x3C),
    error: SEVERITY_ERROR,
    warning: SEVERITY_WARNING,
    info: SEVERITY_INFO,
    success: Color32::from_rgb(0x0E, 0x7A, 0x68),
    on_accent: Color32::WHITE,
    dark: false,
};

/// Publication B&W chrome: pure white paper, neutral grey chrome, black ink and rules.
pub const PUBLICATION_BW: UiPalette = UiPalette {
    paper: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    panel: Color32::from_rgb(0xF4, 0xF4, 0xF4),
    surface: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    hover: Color32::from_rgb(0xE6, 0xE6, 0xE6),
    pressed: Color32::from_rgb(0xD6, 0xD6, 0xD6),
    hairline: Color32::from_rgb(0xB0, 0xB0, 0xB0),
    ink: Color32::from_rgb(0x00, 0x00, 0x00),
    ink_muted: Color32::from_rgb(0x33, 0x33, 0x33),
    accent: Color32::from_rgb(0x00, 0x00, 0x00),
    selection: Color32::from_rgba_premultiplied(0x00, 0x00, 0x00, 0x26),
    error: SEVERITY_ERROR,
    warning: SEVERITY_WARNING,
    info: SEVERITY_INFO,
    success: Color32::from_rgb(0x1F, 0x1F, 0x1F),
    on_accent: Color32::WHITE,
    dark: false,
};

/// Signal Forge Dark chrome: deep slate canvas, raised slate panels, cool ink, cobalt accent.
pub const SIGNAL_FORGE_DARK: UiPalette = UiPalette {
    paper: Color32::from_rgb(0x0B, 0x0F, 0x14),
    panel: Color32::from_rgb(0x12, 0x18, 0x21),
    surface: Color32::from_rgb(0x18, 0x20, 0x2B),
    hover: Color32::from_rgb(0x1F, 0x2A, 0x38),
    pressed: Color32::from_rgb(0x28, 0x36, 0x48),
    hairline: Color32::from_rgb(0x24, 0x30, 0x41),
    ink: Color32::from_rgb(0xE5, 0xEC, 0xF4),
    ink_muted: Color32::from_rgb(0xA3, 0xB1, 0xC2),
    accent: Color32::from_rgb(0x4E, 0xA1, 0xFF),
    selection: Color32::from_rgba_premultiplied(0x17, 0x30, 0x4D, 0x4D),
    error: SEVERITY_ERROR,
    warning: SEVERITY_WARNING,
    info: SEVERITY_INFO,
    success: Color32::from_rgb(0x4A, 0xDB, 0xC0),
    on_accent: Color32::WHITE,
    dark: true,
};

/// Convert a render palette color into an `egui` color (unmultiplied RGBA8 input).
#[must_use]
pub fn rgba8_to_color32(c: Rgba8) -> Color32 {
    let [r, g, b, a] = c.0;
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

/// WCAG 2.x relative luminance of an opaque color.
#[must_use]
pub fn relative_luminance(c: Color32) -> f64 {
    let lin = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.040_45 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

/// WCAG 2.x contrast ratio between two opaque colors (`1.0 ..= 21.0`).
#[must_use]
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Build the complete `egui::Style` for a preset (spacing, typography, and visuals).
#[must_use]
pub fn build_style(preset: UiThemePreset) -> Style {
    let p = preset.ui_palette();
    let mut style = Style::default();

    style.spacing.item_spacing = egui::vec2(6.0, 5.0);
    style.spacing.button_padding = egui::vec2(8.0, 3.0);
    style.spacing.window_margin = Margin::same(10);
    style.spacing.menu_margin = Margin::same(6);
    style.spacing.indent = 14.0;
    style.spacing.interact_size = egui::vec2(36.0, 22.0);
    style.spacing.slider_width = 150.0;
    style.spacing.combo_width = 120.0;
    style.spacing.scroll.floating = true;

    style.text_styles = [
        (TextStyle::Heading, FontId::proportional(16.0)),
        (TextStyle::Body, FontId::proportional(13.0)),
        (TextStyle::Button, FontId::proportional(13.0)),
        (TextStyle::Small, FontId::proportional(10.5)),
        (TextStyle::Monospace, FontId::monospace(12.0)),
    ]
    .into();

    let mut v = if p.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    v.dark_mode = p.dark;
    v.override_text_color = Some(p.ink);
    v.weak_text_color = Some(p.ink_muted);
    v.hyperlink_color = p.accent;
    v.panel_fill = p.panel;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0, p.hairline);
    v.window_corner_radius = CornerRadius::same(6);
    v.menu_corner_radius = CornerRadius::same(4);
    v.window_shadow = Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: if p.dark {
            Color32::from_black_alpha(140)
        } else {
            Color32::from_black_alpha(28)
        },
    };
    v.popup_shadow = Shadow {
        offset: [0, 2],
        blur: 8,
        spread: 0,
        color: if p.dark {
            Color32::from_black_alpha(120)
        } else {
            Color32::from_black_alpha(22)
        },
    };
    v.faint_bg_color = p.paper;
    v.extreme_bg_color = p.paper;
    v.text_edit_bg_color = Some(p.surface);
    v.code_bg_color = p.paper;
    v.warn_fg_color = p.warning;
    v.error_fg_color = p.error;
    v.selection.bg_fill = p.selection;
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.striped = true;
    v.slider_trailing_fill = true;
    v.indent_has_left_vline = true;
    v.collapsing_header_frame = false;
    v.button_frame = true;

    let radius = CornerRadius::same(4);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.panel;
    w.noninteractive.weak_bg_fill = p.panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.hairline);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.ink);
    w.noninteractive.corner_radius = radius;

    w.inactive.bg_fill = p.surface;
    w.inactive.weak_bg_fill = p.surface;
    w.inactive.bg_stroke = Stroke::new(1.0, p.hairline);
    w.inactive.fg_stroke = Stroke::new(1.0, p.ink);
    w.inactive.corner_radius = radius;
    w.inactive.expansion = 0.0;

    w.hovered.bg_fill = p.hover;
    w.hovered.weak_bg_fill = p.hover;
    w.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    w.hovered.fg_stroke = Stroke::new(1.0, p.ink);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = p.pressed;
    w.active.weak_bg_fill = p.pressed;
    w.active.bg_stroke = Stroke::new(1.0, p.accent);
    w.active.fg_stroke = Stroke::new(1.0, p.ink);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;

    w.open.bg_fill = p.pressed;
    w.open.weak_bg_fill = p.pressed;
    w.open.bg_stroke = Stroke::new(1.0, p.accent);
    w.open.fg_stroke = Stroke::new(1.0, p.ink);
    w.open.corner_radius = radius;

    style.visuals = v;
    style
}

/// Apply the chosen theme preset to an `egui::Context`.
///
/// The style is installed for the preset's own base (`Light` / `Dark`) and the theme preference is
/// pinned to it, so an OS-level appearance switch never leaks dark-mode residue into the light
/// presets (or vice versa).
pub fn apply_theme(ctx: &egui::Context, preset: UiThemePreset) {
    let style = build_style(preset);
    let (theme, pref) = if preset.is_dark() {
        (egui::Theme::Dark, egui::ThemePreference::Dark)
    } else {
        (egui::Theme::Light, egui::ThemePreference::Light)
    };
    ctx.set_style_of(theme, style);
    ctx.set_theme(pref);
}

/// Build a matching `egui_dock::Style` for the preset from the context's active `egui` style.
#[must_use]
pub fn dock_style(ctx: &egui::Context, preset: UiThemePreset) -> egui_dock::Style {
    let p = preset.ui_palette();
    let base = ctx.global_style();
    let mut s = egui_dock::Style::from_egui(&base);
    s.dock_area_padding = Some(Margin::same(4));
    s.main_surface_border_stroke = Stroke::new(1.0, p.hairline);
    s.main_surface_border_rounding = CornerRadius::same(4);

    s.tab_bar.bg_fill = p.panel;
    s.tab_bar.hline_color = p.hairline;
    s.tab_bar.height = 26.0;
    s.tab_bar.corner_radius = CornerRadius {
        nw: 4,
        ne: 4,
        sw: 0,
        se: 0,
    };

    s.tab.active.bg_fill = p.paper;
    s.tab.active.text_color = p.ink;
    s.tab.active.outline_color = p.hairline;
    s.tab.focused.bg_fill = p.paper;
    s.tab.focused.text_color = p.accent;
    s.tab.focused.outline_color = p.accent;
    s.tab.hovered.bg_fill = p.hover;
    s.tab.hovered.text_color = p.ink;
    s.tab.hovered.outline_color = p.hairline;
    s.tab.inactive.bg_fill = p.panel;
    s.tab.inactive.text_color = p.ink_muted;
    s.tab.inactive.outline_color = p.panel;
    s.tab.tab_body.bg_fill = p.paper;
    s.tab.tab_body.stroke = Stroke::new(1.0, p.hairline);
    s.tab.tab_body.inner_margin = Margin::same(6);
    s.tab.hline_below_active_tab_name = true;

    s.buttons.close_tab_color = p.ink_muted;
    s.buttons.close_tab_active_color = p.ink;
    s.buttons.close_tab_bg_fill = p.hover;

    s.separator.width = 1.0;
    s.separator.color_idle = p.hairline;
    s.separator.color_hovered = p.accent;
    s.separator.color_dragged = p.accent;

    s.overlay.selection_color = p.selection;
    s.overlay.button_color = p.accent;
    s.overlay.button_border_stroke = Stroke::new(1.0, p.hairline);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_parse_and_roundtrip() {
        for preset in UiThemePreset::ALL {
            assert_eq!(UiThemePreset::parse(preset.as_str()).unwrap(), preset);
        }
        assert_eq!(
            UiThemePreset::parse("signal-forge-dark").unwrap(),
            UiThemePreset::SignalForgeDark
        );
        assert_eq!(
            UiThemePreset::parse("light").unwrap(),
            UiThemePreset::PaperLight
        );
        assert!(UiThemePreset::parse("neon").is_err());
    }

    #[test]
    fn chrome_text_meets_wcag_aaa() {
        for preset in UiThemePreset::ALL {
            let p = preset.ui_palette();
            for bg in [p.panel, p.paper, p.surface] {
                assert!(contrast_ratio(p.ink, bg) >= 7.0, "{preset:?} ink");
                assert!(contrast_ratio(p.ink_muted, bg) >= 7.0, "{preset:?} muted");
            }
            for badge in [p.error, p.warning, p.info] {
                assert!(
                    contrast_ratio(p.on_accent, badge) >= 4.5,
                    "{preset:?} badge"
                );
            }
        }
    }

    #[test]
    fn light_presets_have_no_dark_residue() {
        for preset in [UiThemePreset::PaperLight, UiThemePreset::PublicationBw] {
            let style = build_style(preset);
            assert!(!style.visuals.dark_mode);
            assert!(relative_luminance(style.visuals.panel_fill) > 0.8);
            assert!(relative_luminance(style.visuals.window_fill) > 0.8);
        }
        assert!(
            build_style(UiThemePreset::SignalForgeDark)
                .visuals
                .dark_mode
        );
    }

    #[test]
    fn render_and_ui_presets_share_base() {
        for preset in UiThemePreset::ALL {
            assert_eq!(preset.render_theme().is_dark, preset.is_dark());
        }
    }
}
