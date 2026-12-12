// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Theme palette loader (`rustschem.theme.v1`) for `Paper & Ink` (default light),
//! `Publication B&W`, `Signal Forge Dark`, and custom TOML overrides.

use std::collections::BTreeMap;

use rustschem_core::{SchemError, SchemResult, StrokeRole};
use serde::{Deserialize, Serialize};

pub const THEME_SCHEMA_V1: &str = "rustschem.theme.v1";

const PAPER_LIGHT_TOML: &str = include_str!("../../../assets/themes/paper_light.toml");
const PUBLICATION_BW_TOML: &str = include_str!("../../../assets/themes/publication_bw.toml");
const SIGNAL_FORGE_DARK_TOML: &str = include_str!("../../../assets/themes/signal_forge_dark.toml");

/// RGBA color in 8-bit sRGB channels `[r, g, b, a]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgba8(pub [u8; 4]);

impl Rgba8 {
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b, 255])
    }

    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self([r, g, b, a])
    }

    /// Parse `#RRGGBB` or `#RRGGBBAA`.
    pub fn from_hex(s: &str) -> SchemResult<Self> {
        let hex = s.trim().strip_prefix('#').ok_or_else(|| {
            SchemError::InvalidJson(format!("expected `#RRGGBB` or `#RRGGBBAA`, found `{s}`"))
        })?;
        if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(SchemError::InvalidJson(format!("invalid hex color `{s}`")));
        }
        let parse_u8 = |slice: &str| {
            u8::from_str_radix(slice, 16)
                .map_err(|_| SchemError::InvalidJson(format!("invalid hex color `{s}`")))
        };
        match hex.len() {
            6 => Ok(Self([
                parse_u8(&hex[0..2])?,
                parse_u8(&hex[2..4])?,
                parse_u8(&hex[4..6])?,
                255,
            ])),
            8 => Ok(Self([
                parse_u8(&hex[0..2])?,
                parse_u8(&hex[2..4])?,
                parse_u8(&hex[4..6])?,
                parse_u8(&hex[6..8])?,
            ])),
            _ => Err(SchemError::InvalidJson(format!(
                "invalid hex color length `{s}`"
            ))),
        }
    }

    /// Convert to normalized `[f32; 4]` for WGSL uniforms and GPU buffers.
    #[must_use]
    pub fn to_f32_array(self) -> [f32; 4] {
        [
            self.0[0] as f32 / 255.0,
            self.0[1] as f32 / 255.0,
            self.0[2] as f32 / 255.0,
            self.0[3] as f32 / 255.0,
        ]
    }

    /// Format as CSS/SVG `#RRGGBB` string.
    #[must_use]
    pub fn to_svg_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.0[0], self.0[1], self.0[2])
    }

    /// Opacity in `[0.0, 1.0]`.
    #[must_use]
    pub fn alpha_f32(self) -> f32 {
        self.0[3] as f32 / 255.0
    }
}

/// Wire crossing visualization style.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossingStyle {
    #[default]
    Straight,
    BridgeHop,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFileToml {
    schema: String,
    name: String,
    display_name: String,
    base: String,
    #[serde(default)]
    default: bool,
    colors: BTreeMap<String, String>,
    strokes: BTreeMap<String, f64>,
    stroke_style: StrokeStyleToml,
    roles: BTreeMap<String, RoleEntryToml>,
    typography: TypographyToml,
    grid: GridToml,
    #[serde(default)]
    #[allow(dead_code)]
    overlays: Option<BTreeMap<String, toml::Value>>,
    #[serde(default)]
    #[allow(dead_code)]
    provenance: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrokeStyleToml {
    #[allow(dead_code)]
    cap: String,
    #[allow(dead_code)]
    join: String,
    #[serde(default)]
    crossing: CrossingStyle,
    #[serde(default)]
    #[allow(dead_code)]
    selection_outline_dash_pt: Vec<f64>,
    #[serde(default)]
    #[allow(dead_code)]
    em_accent_dash_pt: Vec<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleEntryToml {
    color: String,
    stroke: String,
    #[serde(default)]
    dashed: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TypographyToml {
    ui_font: Vec<String>,
    math_font: Vec<String>,
    refdes_pt: f64,
    net_label_pt: f64,
    param_pt: f64,
    badge_pt: f64,
    title_pt: f64,
    #[serde(default = "default_true")]
    italic_refdes_letter: bool,
    #[serde(default = "default_true")]
    upright_text: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct GridToml {
    minor_step_mgu: i64,
    major_every: i64,
    show: bool,
    minor_dot_diameter_pt: f64,
    major_dot_diameter_pt: f64,
    fade_below_px: f64,
}

/// Resolved stroke visual properties for one [`StrokeRole`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResolvedStroke {
    pub color: Rgba8,
    pub width_pt: f64,
    pub dashed: bool,
}

/// Complete resolved theme palette used identically by GPU, CPU, SVG, PDF, and desktop UI.
#[derive(Debug, Clone)]
pub struct ThemePalette {
    pub name: String,
    pub display_name: String,
    pub is_dark: bool,
    pub is_default: bool,
    pub canvas_paper: Rgba8,
    pub grid_minor: Rgba8,
    pub grid_major: Rgba8,
    pub chrome_panel: Rgba8,
    pub chrome_toolbar: Rgba8,
    pub chrome_border: Rgba8,
    pub ink_device: Rgba8,
    pub ink_wire: Rgba8,
    pub ink_bus: Rgba8,
    pub ink_text_primary: Rgba8,
    pub ink_text_param: Rgba8,
    pub accent_copper: Rgba8,
    pub accent_teal: Rgba8,
    pub accent_em_indigo: Rgba8,
    pub status_error: Rgba8,
    pub status_warn: Rgba8,
    pub selection_wash: Rgba8,
    pub device_body_pt: f64,
    pub channel_heavy_pt: f64,
    pub wire_pt: f64,
    pub bus_pt: f64,
    pub auxiliary_pt: f64,
    pub junction_dot_diameter_pt: f64,
    pub selection_outline_pt: f64,
    pub crossing: CrossingStyle,
    pub em_accent_dashed: bool,
    pub em_accent_pt: f64,
    pub ui_font: Vec<String>,
    pub math_font: Vec<String>,
    pub refdes_pt: f64,
    pub net_label_pt: f64,
    pub param_pt: f64,
    pub badge_pt: f64,
    pub title_pt: f64,
    pub italic_refdes_letter: bool,
    pub upright_text: bool,
    pub grid_minor_step_mgu: i64,
    pub grid_major_every: i64,
    pub grid_show: bool,
    pub grid_minor_dot_pt: f64,
    pub grid_major_dot_pt: f64,
    pub grid_fade_below_px: f64,
}

impl ThemePalette {
    /// Load a built-in theme by name (`"paper-light"`, `"publication-bw"`, `"signal-forge-dark"` or aliases `"light"`, `"bw"`, `"dark"`).
    pub fn builtin(name: &str) -> SchemResult<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "paper-light" | "paper_light" | "light" => Self::from_toml_str(PAPER_LIGHT_TOML),
            "publication-bw" | "publication_bw" | "bw" | "print" => {
                Self::from_toml_str(PUBLICATION_BW_TOML)
            }
            "signal-forge-dark" | "signal_forge_dark" | "dark" => {
                Self::from_toml_str(SIGNAL_FORGE_DARK_TOML)
            }
            other => Err(SchemError::NotFound {
                kind: "theme",
                name: other.to_owned(),
            }),
        }
    }

    /// Default Paper & Ink light theme.
    #[must_use]
    pub fn paper_light() -> Self {
        Self::from_toml_str(PAPER_LIGHT_TOML).expect("embedded paper_light.toml is valid")
    }

    /// Publication monochrome export theme.
    #[must_use]
    pub fn publication_bw() -> Self {
        Self::from_toml_str(PUBLICATION_BW_TOML).expect("embedded publication_bw.toml is valid")
    }

    /// Signal Forge Dark theme matching `RustLayout`.
    #[must_use]
    pub fn signal_forge_dark() -> Self {
        Self::from_toml_str(SIGNAL_FORGE_DARK_TOML)
            .expect("embedded signal_forge_dark.toml is valid")
    }

    /// Parse and validate a `rustschem.theme.v1` TOML theme.
    pub fn from_toml_str(input: &str) -> SchemResult<Self> {
        let raw: ThemeFileToml = toml::from_str(input)
            .map_err(|e| SchemError::InvalidJson(format!("invalid theme TOML: {e}")))?;
        if raw.schema != THEME_SCHEMA_V1 {
            return Err(SchemError::UnsupportedSchema {
                expected: THEME_SCHEMA_V1.to_owned(),
                found: raw.schema,
            });
        }
        let typography = &raw.typography;
        if [
            typography.refdes_pt,
            typography.net_label_pt,
            typography.param_pt,
            typography.badge_pt,
            typography.title_pt,
            raw.grid.minor_dot_diameter_pt,
            raw.grid.major_dot_diameter_pt,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v <= 0.0)
            || !raw.grid.fade_below_px.is_finite()
            || raw.grid.fade_below_px < 0.0
        {
            return Err(SchemError::InvalidOp(
                "invalid theme typography or grid dimensions".into(),
            ));
        }
        let color = |k: &str| -> SchemResult<Rgba8> {
            let v = raw.colors.get(k).ok_or_else(|| SchemError::NotFound {
                kind: "theme_color",
                name: k.to_owned(),
            })?;
            Rgba8::from_hex(v)
        };
        let stroke = |k: &str| -> SchemResult<f64> {
            let v = raw
                .strokes
                .get(k)
                .copied()
                .ok_or_else(|| SchemError::NotFound {
                    kind: "theme_stroke",
                    name: k.to_owned(),
                })?;
            if !v.is_finite() || v <= 0.0 {
                return Err(SchemError::InvalidOp(format!(
                    "theme stroke `{k}` must be positive finite"
                )));
            }
            Ok(v)
        };
        let em_accent_dashed = raw.roles.get("em_accent").is_some_and(|entry| entry.dashed);

        // Validate role references exist.
        for (rname, entry) in &raw.roles {
            if !raw.colors.contains_key(&entry.color) {
                return Err(SchemError::InvalidOp(format!(
                    "theme role `{rname}` references unknown color `{}`",
                    entry.color
                )));
            }
            if !raw.strokes.contains_key(&entry.stroke) {
                return Err(SchemError::InvalidOp(format!(
                    "theme role `{rname}` references unknown stroke `{}`",
                    entry.stroke
                )));
            }
        }

        Ok(Self {
            name: raw.name,
            display_name: raw.display_name,
            is_dark: raw.base.eq_ignore_ascii_case("dark"),
            is_default: raw.default,
            canvas_paper: color("canvas_paper")?,
            grid_minor: color("grid_minor")?,
            grid_major: color("grid_major")?,
            chrome_panel: color("chrome_panel")?,
            chrome_toolbar: color("chrome_toolbar")?,
            chrome_border: color("chrome_border")?,
            ink_device: color("ink_device")?,
            ink_wire: color("ink_wire")?,
            ink_bus: color("ink_bus")?,
            ink_text_primary: color("ink_text_primary")?,
            ink_text_param: color("ink_text_param")?,
            accent_copper: color("accent_copper")?,
            accent_teal: color("accent_teal")?,
            accent_em_indigo: color("accent_em_indigo")?,
            status_error: color("status_error")?,
            status_warn: color("status_warn")?,
            selection_wash: color("selection_wash")?,
            device_body_pt: stroke("device_body_pt")?,
            channel_heavy_pt: stroke("channel_heavy_pt")?,
            wire_pt: stroke("wire_pt")?,
            bus_pt: stroke("bus_pt")?,
            auxiliary_pt: stroke("auxiliary_pt")?,
            junction_dot_diameter_pt: stroke("junction_dot_diameter_pt")?,
            selection_outline_pt: stroke("selection_outline_pt")?,
            crossing: raw.stroke_style.crossing,
            em_accent_dashed,
            em_accent_pt: stroke(
                raw.roles
                    .get("em_accent")
                    .map_or("device_body_pt", |entry| entry.stroke.as_str()),
            )?,
            ui_font: raw.typography.ui_font,
            math_font: raw.typography.math_font,
            refdes_pt: raw.typography.refdes_pt,
            net_label_pt: raw.typography.net_label_pt,
            param_pt: raw.typography.param_pt,
            badge_pt: raw.typography.badge_pt,
            title_pt: raw.typography.title_pt,
            italic_refdes_letter: raw.typography.italic_refdes_letter,
            upright_text: raw.typography.upright_text,
            grid_minor_step_mgu: raw.grid.minor_step_mgu.max(1_000),
            grid_major_every: raw.grid.major_every.max(1),
            grid_show: raw.grid.show,
            grid_minor_dot_pt: raw.grid.minor_dot_diameter_pt,
            grid_major_dot_pt: raw.grid.major_dot_diameter_pt,
            grid_fade_below_px: raw.grid.fade_below_px,
        })
    }

    /// Resolve a `StrokeRole` into color, point width, and dash hint.
    #[must_use]
    pub fn stroke_for(&self, role: StrokeRole, dashed_override: bool) -> ResolvedStroke {
        match role {
            StrokeRole::Device => ResolvedStroke {
                color: self.ink_device,
                width_pt: self.device_body_pt,
                dashed: dashed_override,
            },
            StrokeRole::ChannelHeavy => ResolvedStroke {
                color: self.ink_device,
                width_pt: self.channel_heavy_pt,
                dashed: dashed_override,
            },
            StrokeRole::Auxiliary => ResolvedStroke {
                color: self.ink_device,
                width_pt: self.auxiliary_pt,
                dashed: dashed_override,
            },
            StrokeRole::EmAccent => ResolvedStroke {
                color: self.accent_em_indigo,
                width_pt: self.em_accent_pt,
                dashed: dashed_override || self.em_accent_dashed,
            },
            StrokeRole::Wire => ResolvedStroke {
                color: self.ink_wire,
                width_pt: self.wire_pt,
                dashed: dashed_override,
            },
            StrokeRole::Bus => ResolvedStroke {
                color: self.ink_bus,
                width_pt: self.bus_pt,
                dashed: dashed_override,
            },
            StrokeRole::TextPrimary => ResolvedStroke {
                color: self.ink_text_primary,
                width_pt: self.auxiliary_pt,
                dashed: false,
            },
            StrokeRole::TextParam => ResolvedStroke {
                color: self.ink_text_param,
                width_pt: self.auxiliary_pt,
                dashed: false,
            },
        }
    }
}
