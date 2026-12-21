// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Interactive Paper & Ink Scientific Plotter dock panel supporting Waveform (O(1) mipmap +
//! dual cursors), Bode, RF Smith Chart, FFT, Eye Diagram, Sweep family, Monte Carlo Histogram,
//! click-to-probe (`v(net)` / `i(inst.pin)`), and `rustschem-expr` formula entry.
//!
//! The panel turns `rustschem-expr` formulas evaluated on the active [`SimDataset`] into a
//! [`PlotSpec`] (the exact payload `rustschem_render::write_plot_file` exports to SVG / PDF / PNG)
//! through the shared, egui-free [`build_plot_spec_from_dataset`] (also behind `rustschem plot`)
//! and paints it natively with an `egui::Painter`, so on-screen and exported figures agree.

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Shape, Stroke, StrokeKind,
    Ui, Vec2,
};
use rustschem_core::{SchemError, SchemResult, parse_si_number};
use rustschem_render::{
    PlotKind, PlotSpec, PlotSummary, compute_bode_metrics, compute_cursor_readout,
    smith_point_readout, write_plot_file,
};
use rustschem_sim::SimDataset;
use serde::{Deserialize, Serialize};

use crate::cross_probe::fmt_si;
pub use crate::cross_probe::{
    ENVELOPE_THRESHOLD, MAX_PLOT_TRACES, PlotBuild, PlotDomain, PlotRequest,
    build_plot_spec_from_dataset, default_expressions, estimate_unit_interval,
    evaluate_with_fallback, is_sparam_expr, kind_label, load_dataset_file, plot_domain,
    plot_domain_mismatch, resample_uniform, select_plot_index, to_complex_series, to_real_series,
    unit_for_expr,
};
use crate::state::WorkbenchState;
use crate::theme::UiPalette;

/// Every plot mode, in selector order.
pub const PLOT_KINDS: [PlotKind; 13] = [
    PlotKind::Mixed,
    PlotKind::Waveform,
    PlotKind::Bode,
    PlotKind::Smith,
    PlotKind::Fft,
    PlotKind::Eye,
    PlotKind::Sweep,
    PlotKind::Histogram,
    PlotKind::LoadPullSmith,
    PlotKind::StabilityCircles,
    PlotKind::DynamicLoadLine,
    PlotKind::PaPowerSweep,
    PlotKind::Polar,
];

/// Publication export size (pixels) used by `Export SVG... / PDF...`.
pub const EXPORT_SIZE_PX: (u32, u32) = (1200, 720);
/// Pixel radius for grabbing a dual cursor.
const CURSOR_GRAB_PX: f32 = 8.0;
/// Vertical gap between the Bode magnitude and phase panes (holds the "Phase" caption).
const BODE_GAP_PX: f32 = 18.0;

/// Requested scientific figure export format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlotExportFormat {
    Svg,
    Pdf,
    Png,
}

impl PlotExportFormat {
    /// File extension (without the dot).
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Pdf => "pdf",
            Self::Png => "png",
        }
    }
}

const fn default_bins() -> usize {
    24
}

/// User zoom / pan of a Cartesian plot, stored in axis space (`log10` units
/// for logarithmic axes). `None` on an axis means "auto-fit to the data".
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct PlotView {
    pub x: Option<(f64, f64)>,
    pub y: Option<(f64, f64)>,
    /// Whether `x` was captured on a logarithmic axis (guards stale views).
    pub log_x: bool,
}

impl PlotView {
    /// `true` when both axes auto-fit the data.
    #[must_use]
    pub fn is_reset(&self) -> bool {
        self.x.is_none() && self.y.is_none()
    }

    /// Return to the auto-fitted full range.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Zoom the axis-space range `(lo, hi)` by `factor` (> 1 zooms in) keeping
/// the point at normalized position `t` (0 = lo, 1 = hi) fixed under the cursor.
/// Degenerate or non-finite results leave the range unchanged.
#[must_use]
pub fn zoom_range(range: (f64, f64), t: f64, factor: f64) -> (f64, f64) {
    let (lo, hi) = range;
    if !(factor.is_finite() && factor > 0.0)
        || lo.partial_cmp(&hi) != Some(std::cmp::Ordering::Less)
    {
        return range;
    }
    let t = t.clamp(0.0, 1.0);
    let anchor = lo + t * (hi - lo);
    let span = (hi - lo) / factor;
    let scale = lo.abs().max(hi.abs()).max(1e-300);
    if !span.is_finite() || span <= 1e-12 * scale || span > 1e300 {
        return range;
    }
    (anchor - t * span, anchor + (1.0 - t) * span)
}

/// Pan the axis-space range by `frac` of its span (positive moves the
/// content toward higher screen coordinates, i.e. the window toward lower values).
#[must_use]
pub fn pan_range(range: (f64, f64), frac: f64) -> (f64, f64) {
    let (lo, hi) = range;
    let d = frac * (hi - lo);
    if !d.is_finite() {
        return range;
    }
    (lo - d, hi - d)
}

#[derive(Debug, Clone)]
struct SpecCache {
    key: u64,
    spec: PlotSpec,
    errors: Vec<String>,
}

/// Interactive plot panel state owned by the workbench UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlotPanelState {
    pub active_kind: PlotKind,
    #[serde(default)]
    pub bus_format: rustschem_render::BusFormat,
    #[serde(default)]
    pub expanded_buses: bool,
    #[serde(default)]
    pub hidden_logic: std::collections::BTreeSet<String>,
    pub expressions: Vec<String>,
    pub formula_input: String,
    pub cursor_x1: Option<f64>,
    pub cursor_x2: Option<f64>,
    pub show_admittance_grid: bool,
    pub last_error: Option<String>,
    /// Eye-diagram unit interval (seconds); estimated from crossings when `None`.
    #[serde(default)]
    pub eye_ui_s: Option<f64>,
    /// Histogram bin count.
    #[serde(default = "default_bins")]
    pub hist_bins: usize,
    /// Histogram lower specification limit (yield / Cpk).
    #[serde(default)]
    pub hist_spec_low: Option<f64>,
    /// Histogram upper specification limit (yield / Cpk).
    #[serde(default)]
    pub hist_spec_high: Option<f64>,
    /// Export queued by the panel for the window host (native file dialog).
    #[serde(skip)]
    pub pending_export: Option<PlotExportFormat>,
    /// "Load Dataset..." queued by the panel for the window host.
    #[serde(skip)]
    pub pending_load: bool,
    /// Live hover readout (Smith `Γ / Z / Y / RL / VSWR`, Cartesian `x, y`).
    #[serde(skip)]
    pub hover_readout: Option<String>,
    /// Plot (analysis) index of a multi-analysis dataset; `None` = automatic.
    #[serde(default)]
    pub selected_plot: Option<usize>,
    /// Interactive zoom / pan (scroll, drag, double-click or Reset View to undo).
    #[serde(default)]
    pub view: PlotView,
    /// Per-trace evaluation errors of the last drawn frame (`expr -> reason`), shown as a
    /// warning chip with the reason as tooltip instead of a silently missing curve.
    #[serde(skip)]
    pub trace_errors: BTreeMap<String, String>,
    /// The active mode cannot draw the selected analysis (empty-state message).
    #[serde(skip)]
    pub domain_error: Option<String>,
    #[serde(skip)]
    drag_cursor: Option<u8>,
    #[serde(skip)]
    eye_ui_text: String,
    #[serde(skip)]
    cache: Option<SpecCache>,
}

impl Default for PlotPanelState {
    fn default() -> Self {
        Self {
            active_kind: PlotKind::Waveform,
            bus_format: Default::default(),
            expanded_buses: false,
            hidden_logic: Default::default(),
            expressions: Vec::new(),
            formula_input: String::new(),
            cursor_x1: None,
            cursor_x2: None,
            show_admittance_grid: true,
            last_error: None,
            eye_ui_s: None,
            hist_bins: default_bins(),
            hist_spec_low: None,
            hist_spec_high: None,
            pending_export: None,
            pending_load: false,
            hover_readout: None,
            selected_plot: None,
            view: PlotView::default(),
            trace_errors: BTreeMap::new(),
            domain_error: None,
            drag_cursor: None,
            eye_ui_text: String::new(),
            cache: None,
        }
    }
}

impl PlotPanelState {
    /// A new dataset replaced the old one (e.g. `Run Sim` finished): re-fit
    /// the view and re-select the analysis automatically.
    pub fn on_dataset_replaced(&mut self) {
        self.view.reset();
        self.selected_plot = None;
        self.hover_readout = None;
        self.drag_cursor = None;
        self.cache = None;
        self.trace_errors.clear();
        self.domain_error = None;
    }

    /// Whether the active plot kind draws the X1 / X2 dual cursors.
    #[must_use]
    pub fn supports_cursors(&self) -> bool {
        matches!(
            self.active_kind,
            PlotKind::Mixed | PlotKind::Waveform | PlotKind::Sweep
        )
    }

    /// Whether the active plot kind supports scroll-zoom / drag-pan.
    #[must_use]
    pub fn supports_zoom(&self) -> bool {
        matches!(
            self.active_kind,
            PlotKind::Mixed | PlotKind::Waveform | PlotKind::Sweep | PlotKind::Bode | PlotKind::Fft
        )
    }

    pub fn add_voltage_probe(&mut self, net: &str) {
        let expr = format!("v({net})");
        if !self.expressions.contains(&expr) {
            self.expressions.push(expr);
        }
    }

    pub fn add_current_probe(&mut self, inst: &str, pin: &str) {
        let expr = format!("i({inst}.{pin})");
        if !self.expressions.contains(&expr) {
            self.expressions.push(expr);
        }
    }

    /// Append a `rustschem-expr` formula (trimmed, de-duplicated). Returns `true` when added.
    pub fn add_expression(&mut self, expr: &str) -> bool {
        let expr = expr.trim();
        if expr.is_empty()
            || self.expressions.iter().any(|e| e == expr)
            || self.expressions.len() >= MAX_PLOT_TRACES
        {
            return false;
        }
        self.expressions.push(expr.to_owned());
        true
    }

    /// Enable dual cursors at 25 % / 75 % of `[x0, x1]`, or disable them.
    pub fn set_cursors_enabled(&mut self, enabled: bool, x_range: Option<(f64, f64)>) {
        if enabled {
            let (a, b) = x_range.unwrap_or((0.0, 1.0));
            self.cursor_x1 = Some(a + 0.25 * (b - a));
            self.cursor_x2 = Some(a + 0.75 * (b - a));
        } else {
            self.cursor_x1 = None;
            self.cursor_x2 = None;
        }
    }

    #[must_use]
    pub fn build_plot_spec(
        &self,
        state: &WorkbenchState,
        width_px: u32,
        height_px: u32,
    ) -> PlotSpec {
        self.build_plot_spec_checked(state.last_dataset.as_ref(), width_px, height_px)
            .0
    }

    /// Build the plot specification from `dataset`, also returning per-formula errors.
    #[must_use]
    pub fn build_plot_spec_checked(
        &self,
        dataset: Option<&SimDataset>,
        width_px: u32,
        height_px: u32,
    ) -> (PlotSpec, Vec<String>) {
        let build = self.build_plot(dataset, width_px, height_px);
        (build.spec, build.errors)
    }

    /// Full build (spec, per-trace errors, selected analysis, domain mismatch) for `dataset`.
    #[must_use]
    pub fn build_plot(
        &self,
        dataset: Option<&SimDataset>,
        width_px: u32,
        height_px: u32,
    ) -> PlotBuild {
        let mut req = self.plot_request(width_px, height_px);
        if let Some(ds) = dataset {
            req.expressions = self.effective_expressions(ds);
        }
        let mut build = build_plot_spec_from_dataset(dataset, &req);
        build
            .spec
            .digital_series
            .retain(|d| !self.hidden_logic.contains(&d.name));
        for d in &mut build.spec.digital_series {
            d.format = self.bus_format;
            d.expanded = self.expanded_buses;
        }
        if self.active_kind == PlotKind::Mixed {
            build.spec.time_window = self.view.x;
        }
        build
    }

    /// Formulas the active mode evaluates: the user's traces, except that Smith / Bode on an
    /// S-parameter analysis show `s11` / `s21` / `s22` while no S-parameter trace was entered
    /// (time-domain probes such as `v(rfout)` do not exist on an `.sp` sweep).
    #[must_use]
    pub fn effective_expressions(&self, ds: &SimDataset) -> Vec<String> {
        if matches!(
            self.active_kind,
            PlotKind::Smith | PlotKind::Bode | PlotKind::StabilityCircles | PlotKind::Polar
        ) && !self.expressions.iter().any(|e| is_sparam_expr(e))
        {
            let index = self
                .selected_plot
                .filter(|i| *i < ds.plots.len())
                .or_else(|| select_plot_index(ds, self.active_kind));
            if index
                .and_then(|i| ds.plots.get(i))
                .is_some_and(|p| plot_domain(p) == PlotDomain::SParam)
            {
                // Empty -> `default_expressions` picks the S-parameters of that analysis.
                return Vec::new();
            }
        }
        self.expressions.clone()
    }

    /// Per-trace errors of `dataset` for the current traces (`expr -> reason`).
    #[must_use]
    pub fn trace_errors_for(&self, dataset: Option<&SimDataset>) -> BTreeMap<String, String> {
        let build = self.build_plot(dataset, 640, 360);
        trace_error_map(&build.expressions, &build.errors)
    }

    /// Shared dataset -> figure request for the current panel settings (the same builder backs
    /// `rustschem plot`, so on-screen, exported, and CLI figures agree).
    #[must_use]
    pub fn plot_request(&self, width_px: u32, height_px: u32) -> PlotRequest {
        PlotRequest {
            kind: self.active_kind,
            expressions: self.expressions.clone(),
            plot: self.selected_plot,
            width_px,
            height_px,
            title: None,
            cursors: self.cursor_x1.zip(self.cursor_x2),
            eye_ui_s: self.eye_ui_s,
            hist_bins: self.hist_bins,
            hist_spec_low: self.hist_spec_low,
            hist_spec_high: self.hist_spec_high,
            smith_show_admittance: self.show_admittance_grid,
        }
    }

    /// Export the current figure at [`EXPORT_SIZE_PX`] in the workbench theme to `.svg`, `.pdf`,
    /// or `.png` (chosen by extension) via `rustschem_render::write_plot_file`.
    pub fn export_plot_file(
        &self,
        state: &WorkbenchState,
        path: &Path,
    ) -> SchemResult<PlotSummary> {
        let (spec, errors) = self.build_plot_spec_checked(
            state.last_dataset.as_ref(),
            EXPORT_SIZE_PX.0,
            EXPORT_SIZE_PX.1,
        );
        if spec.real_series.is_empty() && spec.complex_series.is_empty() {
            return Err(SchemError::InvalidOp(
                errors.first().cloned().unwrap_or_else(|| {
                    "nothing to plot: load a dataset and add a trace first".to_owned()
                }),
            ));
        }
        write_plot_file(path, &spec, &state.theme.render_theme())
    }

    /// Spec for the current frame, rebuilt only when inputs change. Also refreshes
    /// [`Self::trace_errors`] and [`Self::domain_error`].
    fn cached_spec(
        &mut self,
        dataset: Option<&SimDataset>,
        width_px: u32,
        height_px: u32,
    ) -> (PlotSpec, Vec<String>) {
        let key = self.cache_key(dataset, width_px, height_px);
        if let Some(c) = self.cache.as_ref().filter(|c| c.key == key) {
            return (c.spec.clone(), c.errors.clone());
        }
        let build = self.build_plot(dataset, width_px, height_px);
        self.trace_errors = trace_error_map(&build.expressions, &build.errors);
        self.domain_error.clone_from(&build.domain_error);
        self.cache = Some(SpecCache {
            key,
            spec: build.spec.clone(),
            errors: build.errors.clone(),
        });
        (build.spec, build.errors)
    }

    fn cache_key(&self, dataset: Option<&SimDataset>, width_px: u32, height_px: u32) -> u64 {
        let mut h = DefaultHasher::new();
        self.active_kind.hash(&mut h);
        self.hidden_logic.hash(&mut h);
        self.expanded_buses.hash(&mut h);
        self.bus_format.hash(&mut h);
        if self.active_kind == PlotKind::Mixed {
            self.view
                .x
                .map(|(a, b)| (a.to_bits(), b.to_bits()))
                .hash(&mut h);
            dataset
                .and_then(|ds| ds.mixed.as_ref())
                .map(|m| &m.digest_sha256)
                .hash(&mut h);
        }
        self.expressions.hash(&mut h);
        self.selected_plot.hash(&mut h);
        self.show_admittance_grid.hash(&mut h);
        self.hist_bins.hash(&mut h);
        for v in [
            self.cursor_x1,
            self.cursor_x2,
            self.eye_ui_s,
            self.hist_spec_low,
            self.hist_spec_high,
        ] {
            v.map(f64::to_bits).hash(&mut h);
        }
        (width_px / 64, height_px / 64).hash(&mut h);
        if let Some(ds) = dataset {
            for p in &ds.plots {
                p.plot_name.hash(&mut h);
                p.num_points.hash(&mut h);
                p.variables.len().hash(&mut h);
                if let Some(v) = p.variables.last() {
                    v.name.hash(&mut h);
                    v.values.len().hash(&mut h);
                    if let Some(r) = v.values.as_real() {
                        r.first().map(|x| x.to_bits()).hash(&mut h);
                        r.last().map(|x| x.to_bits()).hash(&mut h);
                    }
                }
            }
            if let Some(t) = &ds.touchstone {
                t.num_ports.hash(&mut h);
                t.frequencies_hz.len().hash(&mut h);
                t.frequencies_hz.last().map(|x| x.to_bits()).hash(&mut h);
            }
        } else {
            0xDEAD_u32.hash(&mut h);
        }
        h.finish()
    }
}

/// Map `"<expr>: <reason>"` build errors back to their trace (`expr -> reason`).
#[must_use]
pub fn trace_error_map(expressions: &[String], errors: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for e in expressions {
        let prefix = format!("{e}: ");
        if let Some(reason) = errors.iter().find_map(|err| err.strip_prefix(&prefix)) {
            out.insert(e.clone(), reason.to_owned());
        }
    }
    out
}

/// Vertical pixels reserved per Y tick label.
pub const Y_TICK_SLOT_PX: f32 = 22.0;
/// Minimum distance between two painted Y tick labels (10 pt font + air).
pub const MIN_Y_LABEL_GAP_PX: f32 = 12.0;
/// Plot width from which the legend gets its own right margin instead of an inset card.
pub const LEGEND_MARGIN_MIN_WIDTH_PX: f32 = 480.0;

/// Y tick target for a pane `height_px` tall: `floor(h / 22)` clamped to `2..=6`, so a 150 px
/// bottom dock never stacks Bode magnitude / phase labels on top of each other.
#[must_use]
pub fn y_tick_target(height_px: f32) -> usize {
    (height_px / Y_TICK_SLOT_PX).floor().clamp(2.0, 6.0) as usize
}

fn x_tick_target(width_px: f32) -> usize {
    (width_px / 80.0).floor().clamp(2.0, 8.0) as usize
}

/// Y tick values of `(lo, hi)` (linear) for a pane `height_px` tall, thinned so consecutive
/// labels are at least [`MIN_Y_LABEL_GAP_PX`] apart.
#[must_use]
pub fn y_tick_values(lo: f64, hi: f64, height_px: f32) -> Vec<f64> {
    let axis = Axis { lo, hi, log: false };
    if hi.partial_cmp(&lo) != Some(std::cmp::Ordering::Greater) {
        return Vec::new();
    }
    let px = |v: f64| axis.t(v) as f32 * height_px;
    let mut out: Vec<f64> = Vec::new();
    for v in axis.ticks(y_tick_target(height_px)) {
        if !(0.0..=1.0 + 1e-9).contains(&axis.t(v)) {
            continue;
        }
        if out
            .last()
            .is_none_or(|&prev| (px(v) - px(prev)).abs() >= MIN_Y_LABEL_GAP_PX)
        {
            out.push(v);
        }
    }
    out
}

/// Where the legend goes for a plot of `rect` with `names`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LegendSlot {
    /// Dedicated column right of the plot frame (wide docks): traces never reach it.
    Margin(Rect),
    /// Opaque themed card inset in the frame's top-right corner (narrow docks).
    Card(Rect),
}

const LEGEND_FONT: f32 = 10.5;
const LEGEND_ROW: f32 = 15.0;
const LEGEND_SWATCH: f32 = 22.0;

fn legend_label(name: &str) -> String {
    if name.chars().count() > 28 {
        let cut: String = name.chars().take(27).collect();
        format!("{cut}\u{2026}")
    } else {
        name.to_owned()
    }
}

/// Split `outer` (already inset for tick labels) into the plot frame and the legend slot.
fn layout_with_legend(
    painter: &egui::Painter,
    outer: Rect,
    full_width: f32,
    names: &[&str],
) -> (Rect, Option<LegendSlot>) {
    if names.is_empty() {
        return (outer, None);
    }
    let text_w = names
        .iter()
        .take(8)
        .map(|n| {
            painter
                .layout_no_wrap(
                    legend_label(n),
                    FontId::proportional(LEGEND_FONT),
                    Color32::WHITE,
                )
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    let legend_w = text_w + LEGEND_SWATCH + 12.0;
    if full_width >= LEGEND_MARGIN_MIN_WIDTH_PX && outer.width() - legend_w - 10.0 >= 160.0 {
        let area = Rect::from_min_max(
            outer.min,
            Pos2::new(outer.right() - legend_w - 10.0, outer.bottom()),
        );
        let slot = Rect::from_min_max(Pos2::new(area.right() + 10.0, outer.top()), outer.max);
        (area, Some(LegendSlot::Margin(slot)))
    } else {
        let rows = names.len().min(8) as f32;
        let w = legend_w.min(outer.width() * 0.6);
        let h = (rows * LEGEND_ROW + 8.0)
            .min(outer.height() - 8.0)
            .max(LEGEND_ROW + 8.0);
        let card = Rect::from_min_size(
            Pos2::new(outer.right() - w - 6.0, outer.top() + 6.0),
            Vec2::new(w, h),
        );
        (outer, Some(LegendSlot::Card(card)))
    }
}

// ---------------------------------------------------------------------------------------------
// egui painting
// ---------------------------------------------------------------------------------------------

/// Paper & Ink trace colors (light themes) and their dark-theme counterparts.
const TRACE_LIGHT: [Color32; 6] = [
    Color32::from_rgb(0x15, 0x65, 0xC0),
    Color32::from_rgb(0xC6, 0x28, 0x28),
    Color32::from_rgb(0x2E, 0x7D, 0x32),
    Color32::from_rgb(0x6A, 0x1B, 0x9A),
    Color32::from_rgb(0xEF, 0x6C, 0x00),
    Color32::from_rgb(0x00, 0x83, 0x8F),
];
const TRACE_DARK: [Color32; 6] = [
    Color32::from_rgb(0x64, 0xB5, 0xF6),
    Color32::from_rgb(0xEF, 0x9A, 0x9A),
    Color32::from_rgb(0x81, 0xC7, 0x84),
    Color32::from_rgb(0xCE, 0x93, 0xD8),
    Color32::from_rgb(0xFF, 0xB7, 0x4D),
    Color32::from_rgb(0x4D, 0xD0, 0xE1),
];

#[derive(Clone, Copy)]
struct Ink {
    pal: UiPalette,
    traces: [Color32; 6],
}

impl Ink {
    fn trace(self, i: usize) -> Color32 {
        self.traces[i % self.traces.len()]
    }
}

#[derive(Debug, Clone, Copy)]
struct Axis {
    lo: f64,
    hi: f64,
    log: bool,
}

impl Axis {
    fn fit(values: impl Iterator<Item = f64>, log: bool, margin: f64) -> Option<Self> {
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for v in values {
            if v.is_finite() && (!log || v > 0.0) {
                let v = if log { v.log10() } else { v };
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
        if lo > hi {
            return None;
        }
        if hi - lo <= f64::EPSILON * hi.abs().max(1.0) {
            let pad = if lo == 0.0 { 1.0 } else { 0.05 * lo.abs() };
            lo -= pad;
            hi += pad;
        } else {
            let pad = (hi - lo) * margin;
            lo -= pad;
            hi += pad;
        }
        Some(Self { lo, hi, log })
    }

    fn t(self, v: f64) -> f64 {
        let v = if self.log { v.max(1e-300).log10() } else { v };
        (v - self.lo) / (self.hi - self.lo)
    }

    fn inv(self, t: f64) -> f64 {
        let v = self.lo + t * (self.hi - self.lo);
        if self.log { 10f64.powf(v) } else { v }
    }

    fn ticks(self, target: usize) -> Vec<f64> {
        if self.log {
            let (a, b) = (self.lo.ceil() as i32, self.hi.floor() as i32);
            let stride = (((b - a) as usize / target.max(1)) + 1).max(1);
            return (a..=b).step_by(stride).map(|e| 10f64.powi(e)).collect();
        }
        let span = self.hi - self.lo;
        let raw = span / target.max(1) as f64;
        let mag = 10f64.powf(raw.log10().floor());
        let step = [1.0, 2.0, 5.0, 10.0]
            .into_iter()
            .map(|m| m * mag)
            .find(|s| *s >= raw)
            .unwrap_or(10.0 * mag);
        let mut out = Vec::new();
        let mut v = (self.lo / step).ceil() * step;
        while v <= self.hi + step * 1e-9 && out.len() < 64 {
            out.push(if v.abs() < step * 1e-9 { 0.0 } else { v });
            v += step;
        }
        out
    }
}

#[derive(Debug, Clone, Copy)]
struct Cart {
    rect: Rect,
    x: Axis,
    y: Axis,
}

impl Cart {
    fn pos(&self, x: f64, y: f64) -> Pos2 {
        Pos2::new(
            self.rect.left() + (self.x.t(x) as f32) * self.rect.width(),
            self.rect.bottom() - (self.y.t(y) as f32) * self.rect.height(),
        )
    }

    fn x_at(&self, px: f32) -> f64 {
        self.x.inv(f64::from(
            (px - self.rect.left()) / self.rect.width().max(1.0),
        ))
    }

    fn y_at(&self, py: f32) -> f64 {
        self.y.inv(f64::from(
            (self.rect.bottom() - py) / self.rect.height().max(1.0),
        ))
    }
}

fn tick_text(v: f64, unit: &str) -> String {
    match unit {
        "dB" | "\u{b0}" | "\u{b0}C" => {
            if (v - v.round()).abs() < 1e-9 {
                format!("{v:.0}{unit}")
            } else {
                let t = format!("{v:.2}");
                format!("{}{unit}", t.trim_end_matches('0').trim_end_matches('.'))
            }
        }
        _ => fmt_si(v, unit).replace(".00 ", " ").replace(' ', ""),
    }
}

/// Unit-suffixed axis caption: `"Voltage (V)"`, `"Magnitude (dB)"`, `"Samples"`.
fn caption(label: &str, unit: &str) -> String {
    if unit.is_empty() || label.ends_with(')') {
        label.to_owned()
    } else {
        format!("{label} ({unit})")
    }
}

/// X caption and tick unit of a Cartesian spec label (`Time` -> s, `Temperature (°C)` -> °C).
fn x_caption(label: &str) -> (String, &'static str) {
    let l = label.to_ascii_lowercase();
    if l.starts_with("time") {
        (label.to_owned(), "s")
    } else if l.starts_with("freq") {
        (label.to_owned(), "Hz")
    } else if l.contains("temp") {
        ("Temperature".to_owned(), "\u{b0}C")
    } else {
        (label.to_owned(), "")
    }
}

/// Header caption of the Y quantity, painted beside the title strip (never on the traces).
#[must_use]
pub fn y_caption(spec: &PlotSpec) -> Option<String> {
    let first_unit = spec.real_series.first().map_or("", |s| s.unit_y.as_str());
    let same_unit = spec.real_series.iter().all(|s| s.unit_y == first_unit);
    match spec.kind {
        PlotKind::Mixed | PlotKind::Waveform | PlotKind::Sweep => Some(caption(
            &spec.y_label,
            if same_unit { first_unit } else { "" },
        )),
        PlotKind::Bode => Some("Magnitude (dB)".to_owned()),
        PlotKind::Fft => Some("Spectrum (dB)".to_owned()),
        PlotKind::Eye => Some(caption(&spec.y_label, first_unit)),
        PlotKind::Histogram => Some("Samples".to_owned()),
        PlotKind::Smith
        | PlotKind::LoadPullSmith
        | PlotKind::StabilityCircles
        | PlotKind::Polar => None,
        PlotKind::DynamicLoadLine => Some(caption(&spec.y_label, first_unit)),
        PlotKind::PaPowerSweep => Some("Pout / Gain / PAE".to_owned()),
    }
}

/// Grid, ticks, and frame of one Cartesian pane. The Y caption lives in the header strip (or
/// the gap above a stacked pane), never inside the frame; `show_x` paints the X tick labels and
/// caption (off for the upper pane of a shared-X Bode pair).
fn paint_frame(
    painter: &egui::Painter,
    cart: &Cart,
    ink: Ink,
    labels: (&str, &str, &str),
    show_x: bool,
) {
    let (x_label, x_unit, y_unit) = labels;
    let pal = ink.pal;
    let grid = Stroke::new(1.0, pal.hairline.gamma_multiply(0.7));
    let font = FontId::proportional(10.0);
    let mut last_x_label = f32::NEG_INFINITY;
    for xv in cart.x.ticks(x_tick_target(cart.rect.width())) {
        let p = cart.pos(xv, cart.y.inv(0.0));
        if p.x < cart.rect.left() - 0.5 || p.x > cart.rect.right() + 0.5 {
            continue;
        }
        painter.line_segment(
            [
                Pos2::new(p.x, cart.rect.top()),
                Pos2::new(p.x, cart.rect.bottom()),
            ],
            grid,
        );
        if show_x {
            let text = tick_text(xv, x_unit);
            let half = 3.2 * text.chars().count() as f32;
            if p.x - half >= last_x_label + 4.0 {
                painter.text(
                    Pos2::new(p.x, cart.rect.bottom() + 3.0),
                    Align2::CENTER_TOP,
                    text,
                    font.clone(),
                    pal.ink_muted,
                );
                last_x_label = p.x + half;
            }
        }
    }
    let y_ticks = if cart.y.log {
        cart.y.ticks(y_tick_target(cart.rect.height()))
    } else {
        y_tick_values(cart.y.lo, cart.y.hi, cart.rect.height())
    };
    for yv in y_ticks {
        let p = cart.pos(cart.x.inv(0.0), yv);
        if p.y < cart.rect.top() - 0.5 || p.y > cart.rect.bottom() + 0.5 {
            continue;
        }
        painter.line_segment(
            [
                Pos2::new(cart.rect.left(), p.y),
                Pos2::new(cart.rect.right(), p.y),
            ],
            grid,
        );
        painter.text(
            Pos2::new(cart.rect.left() - 4.0, p.y),
            Align2::RIGHT_CENTER,
            tick_text(yv, y_unit),
            font.clone(),
            pal.ink_muted,
        );
    }
    painter.rect_stroke(
        cart.rect,
        CornerRadius::ZERO,
        Stroke::new(1.0, pal.ink.gamma_multiply(0.8)),
        StrokeKind::Middle,
    );
    if show_x {
        painter.text(
            Pos2::new(cart.rect.center().x, cart.rect.bottom() + 16.0),
            Align2::CENTER_TOP,
            caption(x_label, x_unit),
            FontId::proportional(11.0),
            pal.ink,
        );
    }
}

/// Index range of `xs` that can be visible on `axis` (one sample of margin
/// on each side), assuming `xs` is ascending; the full range otherwise.
fn visible_slice(xs: &[f64], axis: Axis) -> (usize, usize) {
    let n = xs.len();
    if n < 3 {
        return (0, n);
    }
    // Cheap strided monotonicity probe (never a full O(n) scan per frame).
    let stride = (n / 256).max(1);
    let ascending = xs[0] <= xs[n - 1]
        && (0..n)
            .step_by(stride)
            .zip((0..n).step_by(stride).skip(1))
            .all(|(a, b)| xs[a].partial_cmp(&xs[b]) != Some(std::cmp::Ordering::Greater));
    if !ascending {
        return (0, n);
    }
    let (lo, hi) = (axis.inv(0.0), axis.inv(1.0));
    let start = xs.partition_point(|v| *v < lo).saturating_sub(1);
    let end = (xs.partition_point(|v| *v <= hi) + 1).min(n);
    if start >= end { (0, 0) } else { (start, end) }
}

/// Polyline with per-pixel-column min/max decimation for long traces. Only
/// the samples inside the current view are visited.
fn paint_trace(painter: &egui::Painter, cart: &Cart, xs: &[f64], ys: &[f64], color: Color32) {
    let n = xs.len().min(ys.len());
    if n == 0 {
        return;
    }
    let (start, end) = visible_slice(&xs[..n], cart.x);
    let (xs, ys) = (&xs[start..end], &ys[start..end]);
    let n = xs.len();
    if n == 0 {
        return;
    }
    let stroke = Stroke::new(1.6, color);
    let width = cart.rect.width().max(1.0) as usize;
    if n <= 4 * width {
        let pts: Vec<Pos2> = (0..n)
            .filter(|&i| xs[i].is_finite() && ys[i].is_finite() && (!cart.x.log || xs[i] > 0.0))
            .map(|i| cart.pos(xs[i], ys[i]))
            .collect();
        if pts.len() == 1 {
            painter.circle_filled(pts[0], 2.0, color);
        } else {
            painter.add(Shape::line(pts, stroke));
        }
        return;
    }
    let mut cols: Vec<Option<(f32, f32, f32, f32)>> = vec![None; width + 1];
    for i in 0..n {
        if !(xs[i].is_finite() && ys[i].is_finite()) {
            continue;
        }
        let p = cart.pos(xs[i], ys[i]);
        let offset = p.x - cart.rect.left();
        if !(-1.0..=cart.rect.width() + 1.0).contains(&offset) {
            continue;
        }
        let c = (offset.max(0.0) as usize).min(width);
        let e = cols[c].get_or_insert((p.y, p.y, p.y, p.y));
        e.0 = e.0.min(p.y);
        e.1 = e.1.max(p.y);
        e.3 = p.y;
    }
    let mut pts = Vec::with_capacity(2 * width);
    for (c, col) in cols.iter().enumerate() {
        if let Some((lo, hi, first, last)) = *col {
            let x = cart.rect.left() + c as f32;
            pts.push(Pos2::new(x, first));
            if hi - lo > 1.0 {
                painter.line_segment([Pos2::new(x, lo), Pos2::new(x, hi)], stroke);
            }
            pts.push(Pos2::new(x, last));
        }
    }
    painter.add(Shape::line(pts, stroke));
}

/// Apply the stored user view to freshly fitted axes.
fn apply_view(view: &PlotView, x: &mut Axis, y: Option<&mut Axis>) {
    if let Some((lo, hi)) = view.x
        && view.log_x == x.log
        && lo < hi
    {
        x.lo = lo;
        x.hi = hi;
    }
    if let (Some(y), Some((lo, hi))) = (y, view.y)
        && lo < hi
    {
        y.lo = lo;
        y.hi = hi;
    }
}

/// Scroll / pinch zoom about the cursor (Shift: X only, Cmd/Ctrl: Y only),
/// right- or middle-drag pan (primary drag too when `primary_pan`), and
/// double-click reset. Updates both `view` and the axes used this frame.
fn handle_view_input(
    resp: &egui::Response,
    area: Rect,
    view: &mut PlotView,
    x: &mut Axis,
    mut y: Option<&mut Axis>,
    primary_pan: bool,
) {
    if resp.double_clicked() {
        view.reset();
        return;
    }
    let mut changed = false;
    if let Some(p) = resp.hover_pos().filter(|p| area.contains(*p)) {
        let (scroll, zoom, mods) = resp
            .ctx
            .input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.modifiers));
        let wheel = if scroll.y.abs() >= scroll.x.abs() {
            scroll.y
        } else {
            scroll.x
        };
        let mut factor = f64::from(zoom);
        if (factor - 1.0).abs() < 1e-4 && wheel.abs() > 0.05 {
            factor = (f64::from(wheel) * 0.003).exp();
        }
        if (factor - 1.0).abs() > 1e-4 {
            let tx = f64::from((p.x - area.left()) / area.width().max(1.0));
            let ty = f64::from((area.bottom() - p.y) / area.height().max(1.0));
            if !mods.command {
                (x.lo, x.hi) = zoom_range((x.lo, x.hi), tx, factor);
            }
            if !mods.shift
                && let Some(y) = y.as_deref_mut()
            {
                (y.lo, y.hi) = zoom_range((y.lo, y.hi), ty, factor);
            }
            changed = true;
        }
    }
    let panning = resp.dragged_by(egui::PointerButton::Secondary)
        || resp.dragged_by(egui::PointerButton::Middle)
        || (primary_pan && resp.dragged_by(egui::PointerButton::Primary));
    if panning {
        let d = resp.drag_delta();
        if d != Vec2::ZERO {
            (x.lo, x.hi) = pan_range((x.lo, x.hi), f64::from(d.x / area.width().max(1.0)));
            if let Some(y) = y.as_deref_mut() {
                (y.lo, y.hi) = pan_range((y.lo, y.hi), f64::from(-d.y / area.height().max(1.0)));
            }
            changed = true;
        }
    }
    if changed {
        view.x = Some((x.lo, x.hi));
        view.log_x = x.log;
        if let Some(y) = y {
            view.y = Some((y.lo, y.hi));
        }
    }
}

fn paint_legend<'a>(
    painter: &egui::Painter,
    slot: Option<LegendSlot>,
    items: impl Iterator<Item = (&'a str, Color32)>,
    pal: &UiPalette,
) {
    let Some(slot) = slot else {
        return;
    };
    let items: Vec<(&str, Color32)> = items.collect();
    let area = match slot {
        LegendSlot::Margin(r) => r,
        LegendSlot::Card(r) => {
            // Opaque card: traces under it are hidden, never sliced through the text.
            painter.rect(
                r,
                CornerRadius::same(3),
                pal.paper,
                Stroke::new(1.0, pal.hairline),
                StrokeKind::Inside,
            );
            r.shrink2(Vec2::new(4.0, 4.0))
        }
    };
    let painter = painter.with_clip_rect(area.expand(1.0));
    let fit = ((area.height() / LEGEND_ROW).floor() as usize).max(1);
    let shown = if items.len() > fit {
        fit.saturating_sub(1).max(1)
    } else {
        items.len()
    };
    let mut y = area.top();
    for (name, color) in items.iter().take(shown.min(8)) {
        let galley = painter.layout_no_wrap(
            legend_label(name),
            FontId::proportional(LEGEND_FONT),
            pal.ink,
        );
        let x = area.left() + LEGEND_SWATCH;
        painter.line_segment(
            [
                Pos2::new(area.left() + 2.0, y + 6.5),
                Pos2::new(x - 4.0, y + 6.5),
            ],
            Stroke::new(2.0, *color),
        );
        painter.galley(Pos2::new(x, y), galley, pal.ink);
        y += LEGEND_ROW;
    }
    let hidden = items.len().saturating_sub(shown.min(8));
    if hidden > 0 {
        painter.text(
            Pos2::new(area.left() + LEGEND_SWATCH, y),
            Align2::LEFT_TOP,
            format!("+{hidden} more"),
            FontId::proportional(LEGEND_FONT - 1.0),
            pal.ink_muted,
        );
    }
}

fn inner_rect(rect: Rect) -> Rect {
    Rect::from_min_max(
        rect.min + Vec2::new(58.0, 22.0),
        rect.max - Vec2::new(14.0, 34.0),
    )
}

type Readout = Vec<(String, String)>;

fn draw_cartesian(
    painter: &egui::Painter,
    resp: &egui::Response,
    rect: Rect,
    spec: &PlotSpec,
    plot: &mut PlotPanelState,
    ink: Ink,
) -> Readout {
    let series = &spec.real_series;
    let names: Vec<&str> = series.iter().map(|s| s.name.as_str()).collect();
    let (area, legend) = layout_with_legend(painter, inner_rect(rect), rect.width(), &names);
    // Borrowing iterators: raw samples, or the envelope when present (no per-frame clones).
    fn raw(s: &rustschem_render::RealSeries, x: bool) -> &[f64] {
        match (s.envelope.is_empty(), x) {
            (true, true) => &s.x,
            (true, false) => &s.y,
            (false, _) => &[],
        }
    }
    let xs_iter = series.iter().flat_map(|s| {
        raw(s, true)
            .iter()
            .copied()
            .chain(s.envelope.iter().flat_map(|b| [b.x_min, b.x_max]))
    });
    let ys_iter = series.iter().flat_map(|s| {
        raw(s, false)
            .iter()
            .copied()
            .chain(s.envelope.iter().flat_map(|b| [b.y_min, b.y_max]))
    });
    let (Some(mut x), Some(mut y)) = (
        Axis::fit(xs_iter, spec.log_x, 0.0),
        Axis::fit(ys_iter, false, 0.08),
    ) else {
        return Vec::new();
    };
    apply_view(&plot.view, &mut x, Some(&mut y));
    // Decide whether a primary drag grabs a dual cursor before it can pan.
    let cursors_on = plot.cursor_x1.is_some() && plot.cursor_x2.is_some();
    if resp.drag_started() {
        plot.drag_cursor = None;
        if cursors_on && let Some(p) = resp.interact_pointer_pos() {
            let probe = Cart { rect: area, x, y };
            let px = |v: Option<f64>| v.map(|v| probe.pos(v, probe.y.inv(0.0)).x);
            let d1 = px(plot.cursor_x1).map_or(f32::MAX, |c| (c - p.x).abs());
            let d2 = px(plot.cursor_x2).map_or(f32::MAX, |c| (c - p.x).abs());
            if d1.min(d2) <= CURSOR_GRAB_PX {
                plot.drag_cursor = Some(if d1 <= d2 { 0 } else { 1 });
            }
        }
    }
    let primary_pan = plot.drag_cursor.is_none();
    handle_view_input(
        resp,
        area,
        &mut plot.view,
        &mut x,
        Some(&mut y),
        primary_pan,
    );
    let zoomed = !plot.view.is_reset();
    let cart = Cart { rect: area, x, y };
    let (x_label, x_unit) = x_caption(&spec.x_label);
    let y_unit = series.first().map_or("", |s| s.unit_y.as_str());
    paint_frame(painter, &cart, ink, (&x_label, x_unit, y_unit), true);
    let clip = painter.with_clip_rect(area.expand(1.0));
    for (i, s) in series.iter().enumerate() {
        let color = if spec.kind == PlotKind::Sweep {
            ink.trace(0)
                .gamma_multiply(0.35 + 0.65 * (i + 1) as f32 / series.len() as f32)
        } else {
            ink.trace(i)
        };
        // Zoomed in: the full-range envelope is too coarse, so draw the raw
        // samples (only the visible slice is visited).
        if s.envelope.is_empty() || (zoomed && !s.x.is_empty()) {
            paint_trace(&clip, &cart, &s.x, &s.y, color);
        } else {
            let stroke = Stroke::new(1.4, color);
            let mut pts = Vec::with_capacity(2 * s.envelope.len());
            for b in &s.envelope {
                let lo = cart.pos(b.x_min, b.y_min);
                let hi = cart.pos(b.x_max, b.y_max);
                clip.line_segment([Pos2::new(lo.x, lo.y), Pos2::new(lo.x, hi.y)], stroke);
                pts.push(cart.pos(b.x_min, b.y_first));
                pts.push(cart.pos(b.x_max, b.y_last));
            }
            clip.add(Shape::line(pts, stroke));
        }
    }
    paint_legend(
        painter,
        legend,
        series
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.as_str(), ink.trace(i))),
        &ink.pal,
    );

    // ---- dual cursors: grab, drag, click-to-place ----
    let mut readout = Vec::new();
    if cursors_on {
        let pointer = resp.interact_pointer_pos().or_else(|| resp.hover_pos());
        let cursor_px = |v: Option<f64>| v.map(|x| cart.pos(x, cart.y.inv(0.0)).x);
        if resp.dragged_by(egui::PointerButton::Primary) {
            if let (Some(which), Some(p)) = (plot.drag_cursor, pointer) {
                let x = cart.x_at(p.x.clamp(area.left(), area.right()));
                if which == 0 {
                    plot.cursor_x1 = Some(x);
                } else {
                    plot.cursor_x2 = Some(x);
                }
            }
        }
        if resp.drag_stopped() {
            plot.drag_cursor = None;
        }
        if resp.clicked() && !resp.double_clicked() {
            if let Some(p) = pointer.filter(|p| area.contains(*p)) {
                let x = cart.x_at(p.x);
                let d1 = cursor_px(plot.cursor_x1).map_or(f32::MAX, |c| (c - p.x).abs());
                let d2 = cursor_px(plot.cursor_x2).map_or(f32::MAX, |c| (c - p.x).abs());
                if d1 <= d2 {
                    plot.cursor_x1 = Some(x);
                } else {
                    plot.cursor_x2 = Some(x);
                }
            }
        }
        if let Some(c) = spec.cursors {
            for (j, (label, xv)) in [("X1", c.x1), ("X2", c.x2)].into_iter().enumerate() {
                let px = cart.pos(xv, cart.y.inv(0.0)).x;
                let color = ink.trace(1 + j);
                clip.extend(Shape::dashed_line(
                    &[Pos2::new(px, area.top()), Pos2::new(px, area.bottom())],
                    Stroke::new(1.3, color),
                    5.0,
                    3.0,
                ));
                painter.text(
                    Pos2::new(px + 3.0, area.top() + 2.0),
                    Align2::LEFT_TOP,
                    label,
                    FontId::proportional(10.5),
                    color,
                );
            }
            if let Some(s) = series.first() {
                match compute_cursor_readout(s, c) {
                    Ok(r) => {
                        let u = s.unit_y.as_str();
                        let inv_unit = if x_unit == "s" { "Hz" } else { "" };
                        readout.extend([
                            ("X1".to_owned(), fmt_si(r.x1, x_unit)),
                            ("X2".to_owned(), fmt_si(r.x2, x_unit)),
                            ("\u{394}X".to_owned(), fmt_si(r.dx, x_unit)),
                            (
                                "1/\u{394}X".to_owned(),
                                r.inv_dx
                                    .map_or_else(|| "-".to_owned(), |v| fmt_si(v, inv_unit)),
                            ),
                            ("Y1".to_owned(), fmt_si(r.y1, u)),
                            ("Y2".to_owned(), fmt_si(r.y2, u)),
                            ("\u{394}Y".to_owned(), fmt_si(r.dy, u)),
                            ("RMS".to_owned(), fmt_si(r.rms, u)),
                            ("Avg".to_owned(), fmt_si(r.avg, u)),
                            ("Min".to_owned(), fmt_si(r.min, u)),
                            ("Max".to_owned(), fmt_si(r.max, u)),
                        ]);
                    }
                    Err(e) => readout.push(("Cursors".to_owned(), e.to_string())),
                }
            }
        }
    }
    if let Some(p) = resp.hover_pos().filter(|p| area.contains(*p)) {
        clip.line_segment(
            [Pos2::new(p.x, area.top()), Pos2::new(p.x, area.bottom())],
            Stroke::new(0.8, ink.pal.ink_muted.gamma_multiply(0.5)),
        );
        plot.hover_readout = Some(format!(
            "x = {}, y = {}",
            fmt_si(cart.x_at(p.x), x_unit),
            fmt_si(cart.y_at(p.y), y_unit)
        ));
    }
    readout
}

fn unwrap_phase_deg(values: &[(f64, f64)]) -> Vec<f64> {
    let mut out = Vec::with_capacity(values.len());
    let mut offset = 0.0;
    let mut prev: Option<f64> = None;
    for &(re, im) in values {
        let raw = im.atan2(re).to_degrees();
        if let Some(p) = prev {
            let mut d = raw + offset - p;
            while d > 180.0 {
                offset -= 360.0;
                d -= 360.0;
            }
            while d < -180.0 {
                offset += 360.0;
                d += 360.0;
            }
        }
        let v = raw + offset;
        out.push(v);
        prev = Some(v);
    }
    out
}

fn draw_bode(
    painter: &egui::Painter,
    resp: &egui::Response,
    rect: Rect,
    spec: &PlotSpec,
    plot: &mut PlotPanelState,
    ink: Ink,
) -> Readout {
    let names: Vec<&str> = spec
        .complex_series
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let (inner, legend) = layout_with_legend(painter, inner_rect(rect), rect.width(), &names);
    // Shared frequency axis: only the phase pane carries X tick labels, so the gap between
    // the panes holds just the "Phase" caption.
    let split = inner.top() + inner.height() * 0.55;
    let top = Rect::from_min_max(
        inner.min,
        Pos2::new(inner.right(), split - BODE_GAP_PX * 0.5),
    );
    let bottom = Rect::from_min_max(
        Pos2::new(inner.left(), split + BODE_GAP_PX * 0.5),
        inner.max,
    );
    let mags: Vec<Vec<f64>> = spec
        .complex_series
        .iter()
        .map(|s| {
            s.values
                .iter()
                .map(|&(re, im)| 20.0 * re.hypot(im).max(1e-300).log10())
                .collect()
        })
        .collect();
    let phases: Vec<Vec<f64>> = spec
        .complex_series
        .iter()
        .map(|s| unwrap_phase_deg(&s.values))
        .collect();
    let f_axis = Axis::fit(
        spec.complex_series
            .iter()
            .flat_map(|s| s.freq_hz.iter().copied()),
        true,
        0.0,
    );
    let (Some(mut fx), Some(my), Some(py)) = (
        f_axis,
        Axis::fit(mags.iter().flatten().copied(), false, 0.08),
        Axis::fit(phases.iter().flatten().copied(), false, 0.08),
    ) else {
        return Vec::new();
    };
    // Frequency zoom / pan is shared by both panes; magnitude / phase auto-fit.
    apply_view(&plot.view, &mut fx, None);
    handle_view_input(resp, inner, &mut plot.view, &mut fx, None, true);
    let panes = [
        (
            Cart {
                rect: top,
                x: fx,
                y: my,
            },
            "Magnitude",
            "dB",
            &mags,
        ),
        (
            Cart {
                rect: bottom,
                x: fx,
                y: py,
            },
            "Phase",
            "\u{b0}",
            &phases,
        ),
    ];
    for (k, (cart, _, unit, data)) in panes.iter().enumerate() {
        paint_frame(painter, cart, ink, ("Frequency", "Hz", unit), k == 1);
        let clip = painter.with_clip_rect(cart.rect.expand(1.0));
        for (i, s) in spec.complex_series.iter().enumerate() {
            paint_trace(&clip, cart, &s.freq_hz, &data[i], ink.trace(i));
        }
    }
    // "Phase (°)" sits in the gap above its pane (the magnitude caption is in the header).
    painter.text(
        Pos2::new(bottom.left(), bottom.top() - 2.0),
        Align2::LEFT_BOTTOM,
        caption(panes[1].1, panes[1].2),
        FontId::proportional(10.5),
        ink.pal.ink,
    );
    paint_legend(
        painter,
        legend,
        spec.complex_series
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.as_str(), ink.trace(i))),
        &ink.pal,
    );
    let Some(first) = spec.complex_series.first() else {
        return Vec::new();
    };
    match compute_bode_metrics(first) {
        Ok(m) => {
            let mark = |f: Option<f64>, color: Color32| {
                if let Some(f) = f {
                    let x = panes[0].0.pos(f, 0.0).x;
                    if (top.left()..=top.right()).contains(&x) {
                        painter.extend(Shape::dashed_line(
                            &[Pos2::new(x, top.top()), Pos2::new(x, bottom.bottom())],
                            Stroke::new(1.0, color),
                            4.0,
                            3.0,
                        ));
                    }
                }
            };
            mark(m.bw_3db_hz, ink.trace(3));
            mark(m.ugbw_hz, ink.trace(2));
            let opt =
                |v: Option<f64>, unit: &str| v.map_or_else(|| "-".to_owned(), |v| fmt_si(v, unit));
            vec![
                ("DC Gain".to_owned(), format!("{:.2} dB", m.dc_gain_db)),
                ("BW (-3 dB)".to_owned(), opt(m.bw_3db_hz, "Hz")),
                ("UGBW".to_owned(), opt(m.ugbw_hz, "Hz")),
                (
                    "PM".to_owned(),
                    m.phase_margin_deg
                        .map_or_else(|| "-".to_owned(), |v| format!("{v:.1}\u{b0}")),
                ),
                (
                    "GM".to_owned(),
                    m.gain_margin_db
                        .map_or_else(|| "-".to_owned(), |v| format!("{v:.1} dB")),
                ),
            ]
        }
        Err(e) => vec![("Bode".to_owned(), e.to_string())],
    }
}

/// Smith-chart circle `(center Γ, radius)` sampled and clipped to `|Γ| <= 1`.
fn smith_arc(
    center: (f64, f64),
    radius: f64,
    to_screen: &dyn Fn(f64, f64) -> Pos2,
) -> Vec<Vec<Pos2>> {
    let mut runs = Vec::new();
    let mut run = Vec::new();
    for k in 0..=240 {
        let a = 2.0 * PI * f64::from(k) / 240.0;
        let (gr, gi) = (center.0 + radius * a.cos(), center.1 + radius * a.sin());
        if gr.hypot(gi) <= 1.0 + 1e-9 {
            run.push(to_screen(gr, gi));
        } else if run.len() > 1 {
            runs.push(std::mem::take(&mut run));
        } else {
            run.clear();
        }
    }
    if run.len() > 1 {
        runs.push(run);
    }
    runs
}

fn draw_smith(
    painter: &egui::Painter,
    resp: &egui::Response,
    rect: Rect,
    spec: &PlotSpec,
    plot: &mut PlotPanelState,
    ink: Ink,
) -> Readout {
    let pal = ink.pal;
    let names: Vec<&str> = spec
        .complex_series
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let outer = Rect::from_min_max(
        rect.min + Vec2::new(18.0, 22.0),
        rect.max - Vec2::new(18.0, 18.0),
    );
    let (area, legend) = layout_with_legend(painter, outer, rect.width(), &names);
    let radius = 0.5 * area.width().min(area.height()) - 4.0;
    if radius < 10.0 {
        return Vec::new();
    }
    let c = area.center();
    let r = f64::from(radius);
    let to_screen = move |gr: f64, gi: f64| Pos2::new(c.x + (gr * r) as f32, c.y - (gi * r) as f32);
    let grid = Stroke::new(0.9, pal.hairline);
    let admittance = Stroke::new(0.8, ink.trace(1).gamma_multiply(0.35));
    let resistances = [0.2, 0.5, 1.0, 2.0, 5.0];
    let reactances = [0.2, 0.5, 1.0, 2.0, 5.0];
    for (sign, stroke, show) in [
        (1.0, grid, true),
        (-1.0, admittance, plot.show_admittance_grid),
    ] {
        if !show {
            continue;
        }
        let mirrored = |gr: f64, gi: f64| to_screen(sign * gr, sign * gi);
        for &rn in &resistances {
            for run in smith_arc((rn / (1.0 + rn), 0.0), 1.0 / (1.0 + rn), &mirrored) {
                painter.add(Shape::line(run, stroke));
            }
        }
        for &xn in &reactances {
            for s in [1.0, -1.0] {
                for run in smith_arc((1.0, s / xn), 1.0 / xn, &mirrored) {
                    painter.add(Shape::line(run, stroke));
                }
            }
        }
    }
    for &vswr in &spec.smith_vswr_circles {
        let g = (vswr - 1.0) / (vswr + 1.0);
        let pts: Vec<Pos2> = (0..=120)
            .map(|k| {
                let a = 2.0 * PI * f64::from(k) / 120.0;
                to_screen(g * a.cos(), g * a.sin())
            })
            .collect();
        painter.extend(Shape::dashed_line(
            &pts,
            Stroke::new(0.8, pal.ink_muted.gamma_multiply(0.6)),
            4.0,
            4.0,
        ));
    }
    painter.line_segment(
        [to_screen(-1.0, 0.0), to_screen(1.0, 0.0)],
        Stroke::new(1.0, pal.ink.gamma_multiply(0.7)),
    );
    painter.circle_stroke(c, radius, Stroke::new(1.4, pal.ink));
    for (label, gr) in [("0", -1.0), ("1", 0.0), ("\u{221e}", 1.0)] {
        painter.text(
            to_screen(gr, 0.0) + Vec2::new(0.0, 3.0),
            Align2::CENTER_TOP,
            label,
            FontId::proportional(10.0),
            pal.ink_muted,
        );
    }
    for (i, s) in spec.complex_series.iter().enumerate() {
        let color = ink.trace(i);
        let pts: Vec<Pos2> = s
            .values
            .iter()
            .filter(|v| v.0.is_finite() && v.1.is_finite())
            .map(|&(gr, gi)| to_screen(gr, gi))
            .collect();
        if let (Some(&a), Some(&b)) = (pts.first(), pts.last()) {
            painter.circle_stroke(a, 3.0, Stroke::new(1.2, color));
            painter.circle_filled(b, 3.0, color);
        }
        painter.add(Shape::line(pts, Stroke::new(1.8, color)));
    }
    paint_legend(
        painter,
        legend,
        spec.complex_series
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.as_str(), ink.trace(i))),
        &pal,
    );

    // Hover readout: snap to the nearest trace point, else the pointer's own Γ.
    let mut readout = Vec::new();
    if let Some(p) = resp.hover_pos() {
        let g = (f64::from(p.x - c.x) / r, -f64::from(p.y - c.y) / r);
        if g.0.hypot(g.1) <= 1.05 {
            let mut best: Option<(f32, (f64, f64), Option<f64>)> = None;
            for s in &spec.complex_series {
                for (k, &v) in s.values.iter().enumerate() {
                    let d = to_screen(v.0, v.1).distance(p);
                    if d <= 10.0 && best.is_none_or(|b| d < b.0) {
                        best = Some((d, v, s.freq_hz.get(k).copied()));
                    }
                }
            }
            let (gamma, freq) = best.map_or((g, None), |b| (b.1, b.2));
            let rd = smith_point_readout(gamma, spec.z0_ohm, freq);
            painter.circle_stroke(
                to_screen(gamma.0, gamma.1),
                5.0,
                Stroke::new(1.5, pal.accent),
            );
            if let Some(f) = rd.freq_hz {
                readout.push(("f".to_owned(), fmt_si(f, "Hz")));
            }
            readout.extend([
                (
                    "\u{393}".to_owned(),
                    format!("{:.3}\u{2220}{:.1}\u{b0}", rd.gamma_mag, rd.gamma_deg),
                ),
                (
                    "Z".to_owned(),
                    format!("{:.2}{:+.2}j \u{3a9}", rd.z_re, rd.z_im),
                ),
                (
                    "Y".to_owned(),
                    format!("{:.3}{:+.3}j mS", rd.y_re * 1e3, rd.y_im * 1e3),
                ),
                ("RL".to_owned(), format!("{:.2} dB", rd.return_loss_db)),
                ("VSWR".to_owned(), format!("{:.3}", rd.vswr)),
            ]);
            plot.hover_readout = Some(
                readout
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("  "),
            );
        }
    }
    readout
}

/// In-place iterative radix-2 FFT (`buf.len()` must be a power of two).
fn fft_in_place(buf: &mut [(f64, f64)]) {
    let n = buf.len();
    if n < 2 {
        return;
    }
    let bits = n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> (usize::BITS - bits);
        if j > i {
            buf.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * PI / len as f64;
        let (ws, wc) = ang.sin_cos();
        for start in (0..n).step_by(len) {
            let (mut wr, mut wi) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (ar, ai) = buf[start + k];
                let (br, bi) = buf[start + k + len / 2];
                let (tr, ti) = (br * wr - bi * wi, br * wi + bi * wr);
                buf[start + k] = (ar + tr, ai + ti);
                buf[start + k + len / 2] = (ar - tr, ai - ti);
                (wr, wi) = (wr * wc - wi * ws, wr * ws + wi * wc);
            }
        }
        len <<= 1;
    }
}

/// One-sided Hann-windowed amplitude spectrum (`dB` re 1 unit peak) of uniform samples.
fn amplitude_spectrum_db(x: &[f64], y: &[f64]) -> Option<(Vec<f64>, Vec<f64>)> {
    let len = x.len().min(y.len());
    if len < 8 {
        return None;
    }
    let dt = (x[len - 1] - x[0]) / (len - 1) as f64;
    if dt.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return None;
    }
    let n = len.next_power_of_two();
    let mean = y[..len].iter().sum::<f64>() / len as f64;
    let mut buf = vec![(0.0, 0.0); n];
    for (i, v) in y[..len].iter().enumerate() {
        let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / len as f64).cos();
        buf[i] = ((v - mean) * w, 0.0);
    }
    fft_in_place(&mut buf);
    let scale = 4.0 / len as f64;
    Some(
        (1..=n / 2)
            .map(|k| {
                let mag = buf[k].0.hypot(buf[k].1) * scale;
                (k as f64 / (n as f64 * dt), 20.0 * mag.max(1e-15).log10())
            })
            .unzip(),
    )
}

fn draw_fft(
    painter: &egui::Painter,
    resp: &egui::Response,
    rect: Rect,
    spec: &PlotSpec,
    plot: &mut PlotPanelState,
    ink: Ink,
) -> Readout {
    let direct = spec.x_label.eq_ignore_ascii_case("frequency");
    let spectra: Vec<(Vec<f64>, Vec<f64>)> = spec
        .real_series
        .iter()
        .filter_map(|s| {
            if direct {
                Some((
                    s.x.clone(),
                    s.y.iter()
                        .map(|v| 20.0 * v.abs().max(1e-15).log10())
                        .collect(),
                ))
            } else {
                amplitude_spectrum_db(&s.x, &s.y)
            }
        })
        .collect();
    let names: Vec<&str> = spec.real_series.iter().map(|s| s.name.as_str()).collect();
    let (area, legend) = layout_with_legend(painter, inner_rect(rect), rect.width(), &names);
    // Auto view: zoom onto ~10 harmonics when Nyquist is far above the fundamental.
    let x_max = spectra
        .first()
        .and_then(|(f, db)| rustschem_render::plot::fft_auto_x_max(f, db));
    let in_view = |f: f64| x_max.is_none_or(|m| f <= m);
    let (Some(mut x), Some(mut y)) = (
        Axis::fit(
            spectra
                .iter()
                .flat_map(|s| s.0.iter().copied())
                .filter(|f| in_view(*f))
                .chain(x_max),
            false,
            0.0,
        ),
        Axis::fit(
            spectra.iter().flat_map(|s| {
                s.0.iter()
                    .zip(&s.1)
                    .filter(|(f, _)| in_view(**f))
                    .map(|(_, d)| *d)
            }),
            false,
            0.06,
        ),
    ) else {
        return vec![("FFT".to_owned(), "needs >= 8 uniform samples".to_owned())];
    };
    apply_view(&plot.view, &mut x, Some(&mut y));
    handle_view_input(resp, area, &mut plot.view, &mut x, Some(&mut y), true);
    let cart = Cart { rect: area, x, y };
    paint_frame(painter, &cart, ink, ("Frequency", "Hz", "dB"), true);
    let clip = painter.with_clip_rect(area.expand(1.0));
    for (i, (f, db)) in spectra.iter().enumerate() {
        paint_trace(&clip, &cart, f, db, ink.trace(i));
    }
    paint_legend(
        painter,
        legend,
        spec.real_series
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.as_str(), ink.trace(i))),
        &ink.pal,
    );
    let Some((f, db)) = spectra.first() else {
        return Vec::new();
    };
    let Some(peak) = (0..db.len()).max_by(|&a, &b| db[a].total_cmp(&db[b])) else {
        return Vec::new();
    };
    painter.circle_filled(cart.pos(f[peak], db[peak]), 3.5, ink.trace(1));
    vec![
        ("Fundamental".to_owned(), fmt_si(f[peak], "Hz")),
        ("Level".to_owned(), format!("{:.2} dB", db[peak])),
        ("Bins".to_owned(), f.len().to_string()),
        (
            "RBW".to_owned(),
            fmt_si(if f.len() > 1 { f[1] - f[0] } else { 0.0 }, "Hz"),
        ),
    ]
}

fn draw_eye(painter: &egui::Painter, rect: Rect, spec: &PlotSpec, ink: Ink) -> Readout {
    let Some(s) = spec.real_series.first() else {
        return Vec::new();
    };
    let Some(ui) = spec.eye_unit_interval_s.filter(|u| *u > 0.0) else {
        return vec![(
            "Eye".to_owned(),
            "set the unit interval (UI) or provide a toggling signal".to_owned(),
        )];
    };
    let area = inner_rect(rect);
    let Some(y) = Axis::fit(s.y.iter().copied(), false, 0.1) else {
        return Vec::new();
    };
    let cart = Cart {
        rect: area,
        x: Axis {
            lo: 0.0,
            hi: 2.0,
            log: false,
        },
        y,
    };
    paint_frame(painter, &cart, ink, ("Time", "UI", &s.unit_y), true);
    let clip = painter.with_clip_rect(area.expand(1.0));
    let color = ink.trace(0).gamma_multiply(0.55);
    let x0 = s.x.first().copied().unwrap_or(0.0);
    let mut run: Vec<Pos2> = Vec::new();
    let mut prev_phase = f64::NEG_INFINITY;
    let mut traces = 0usize;
    let (mut upper, mut lower) = (f64::INFINITY, f64::NEG_INFINITY);
    let (lo, hi) =
        s.y.iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &v| {
                (a.min(v), b.max(v))
            });
    let mid = 0.5 * (lo + hi);
    for (&t, &v) in s.x.iter().zip(&s.y) {
        let phase = ((t - x0) / ui).rem_euclid(2.0);
        if phase < prev_phase {
            if run.len() > 1 {
                clip.add(Shape::line(
                    std::mem::take(&mut run),
                    Stroke::new(1.0, color),
                ));
                traces += 1;
            }
            run.clear();
        }
        let centered = (phase - 0.5).abs() < 0.02 || (phase - 1.5).abs() < 0.02;
        if centered {
            if v >= mid {
                upper = upper.min(v);
            } else {
                lower = lower.max(v);
            }
        }
        run.push(cart.pos(phase, v));
        prev_phase = phase;
    }
    if run.len() > 1 {
        clip.add(Shape::line(run, Stroke::new(1.0, color)));
        traces += 1;
    }
    let height = (upper.is_finite() && lower.is_finite()).then_some(upper - lower);
    let period = rustschem_render::plot::estimate_steady_period(&s.x, &s.y);
    let mut out = vec![("UI".to_owned(), fmt_si(ui, "s"))];
    if let Some(t) = period {
        out.push(("Period".to_owned(), fmt_si(t, "s")));
    }
    out.extend([
        ("Traces".to_owned(), traces.to_string()),
        (
            "Eye height".to_owned(),
            height.map_or_else(|| "-".to_owned(), |h| fmt_si(h, &s.unit_y)),
        ),
    ]);
    out
}

fn draw_histogram(painter: &egui::Painter, rect: Rect, spec: &PlotSpec, ink: Ink) -> Readout {
    let Some(s) = spec.real_series.first() else {
        return Vec::new();
    };
    let ys: Vec<f64> = s.y.iter().copied().filter(|v| v.is_finite()).collect();
    if ys.is_empty() {
        return Vec::new();
    }
    let bins = spec.hist_bins.clamp(2, 4_096);
    let n = ys.len() as f64;
    let mean = ys.iter().sum::<f64>() / n;
    let var = ys.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
    let sd = var.sqrt();
    let (lo, hi) = ys
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &v| {
            (a.min(v), b.max(v))
        });
    let span = if hi > lo { hi - lo } else { 1.0 };
    let mut counts = vec![0usize; bins];
    for v in &ys {
        let k = (((v - lo) / span) * bins as f64) as usize;
        counts[k.min(bins - 1)] += 1;
    }
    let peak = counts.iter().copied().max().unwrap_or(1) as f64;
    let area = inner_rect(rect);
    let x_lo = spec.hist_spec_low.map_or(lo, |l| l.min(lo));
    let x_hi = spec.hist_spec_high.map_or(hi, |h| h.max(hi));
    let (Some(x), Some(y)) = (
        Axis::fit([x_lo, x_hi].into_iter(), false, 0.04),
        Axis::fit([0.0, peak * 1.12].into_iter(), false, 0.0),
    ) else {
        return Vec::new();
    };
    let cart = Cart { rect: area, x, y };
    paint_frame(painter, &cart, ink, (&s.name, &s.unit_y, ""), true);
    let fill = ink.trace(0).gamma_multiply(0.45);
    for (k, &count) in counts.iter().enumerate() {
        let a = lo + span * k as f64 / bins as f64;
        let b = lo + span * (k + 1) as f64 / bins as f64;
        let r = Rect::from_two_pos(cart.pos(a, 0.0), cart.pos(b, count as f64))
            .shrink2(Vec2::new(0.6, 0.0));
        painter.rect_filled(r, CornerRadius::ZERO, fill);
    }
    let step = span / bins as f64;
    if sd > 0.0 {
        let pts: Vec<Pos2> = (0..=200)
            .map(|i| {
                let xv = cart.x.inv(f64::from(i) / 200.0);
                let pdf =
                    n * step / (sd * (2.0 * PI).sqrt()) * (-0.5 * ((xv - mean) / sd).powi(2)).exp();
                cart.pos(xv, pdf)
            })
            .collect();
        painter.add(Shape::line(pts, Stroke::new(1.8, ink.trace(1))));
    }
    let mut yield_text = None;
    for (label, limit) in [("LSL", spec.hist_spec_low), ("USL", spec.hist_spec_high)] {
        if let Some(l) = limit {
            let px = cart.pos(l, 0.0).x;
            painter.line_segment(
                [Pos2::new(px, area.top()), Pos2::new(px, area.bottom())],
                Stroke::new(1.4, ink.pal.ink),
            );
            painter.text(
                Pos2::new(px + 3.0, area.top() + 14.0),
                Align2::LEFT_TOP,
                label,
                FontId::proportional(10.0),
                ink.pal.ink,
            );
        }
    }
    if spec.hist_spec_low.is_some() || spec.hist_spec_high.is_some() {
        let pass = ys
            .iter()
            .filter(|&&v| {
                spec.hist_spec_low.is_none_or(|l| v >= l)
                    && spec.hist_spec_high.is_none_or(|h| v <= h)
            })
            .count();
        yield_text = Some(format!("{:.2} %", 100.0 * pass as f64 / n));
    }
    let u = s.unit_y.as_str();
    let mut out = vec![
        ("N".to_owned(), ys.len().to_string()),
        ("Mean".to_owned(), fmt_si(mean, u)),
        ("\u{3c3}".to_owned(), fmt_si(sd, u)),
        ("Min".to_owned(), fmt_si(lo, u)),
        ("Max".to_owned(), fmt_si(hi, u)),
    ];
    if let Some(y) = yield_text {
        out.push(("Yield".to_owned(), y));
    }
    out
}

fn draw_controls(ui: &mut Ui, plot: &mut PlotPanelState, state: &WorkbenchState, pal: &UiPalette) {
    ui.horizontal_wrapped(|ui| {
        let mut kind = plot.active_kind;
        egui::ComboBox::from_id_salt("rustschem-plot-kind")
            .selected_text(kind_label(kind))
            .width(104.0)
            .show_ui(ui, |ui| {
                for k in PLOT_KINDS {
                    ui.selectable_value(&mut kind, k, kind_label(k));
                }
            });
        if kind != plot.active_kind {
            plot.active_kind = kind;
            plot.hover_readout = None;
            plot.view.reset();
        }
        if let Some(ds) = state.last_dataset.as_ref().filter(|ds| ds.plots.len() > 1) {
            let label = |i: usize| {
                ds.plots.get(i).map_or_else(
                    || "Auto".to_owned(),
                    |p| format!("{} ({} pts)", p.plot_name, p.num_points),
                )
            };
            let mut selected = plot.selected_plot.filter(|i| *i < ds.plots.len());
            egui::ComboBox::from_id_salt("rustschem-plot-analysis")
                .selected_text(selected.map_or_else(|| "Auto analysis".to_owned(), label))
                .width(150.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut selected, None, "Auto analysis");
                    for i in 0..ds.plots.len() {
                        ui.selectable_value(&mut selected, Some(i), label(i));
                    }
                })
                .response
                .on_hover_text("Analysis (plot block) of a multi-analysis dataset");
            if selected != plot.selected_plot {
                plot.selected_plot = selected;
                plot.view.reset();
                plot.hover_readout = None;
            }
        }
        let edit = ui.add(
            egui::TextEdit::singleline(&mut plot.formula_input)
                .hint_text("v(out), db20(v(out)/v(in)), s21")
                .desired_width(190.0),
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ui
            .button("+ Add Trace")
            .on_hover_text("Evaluate a rustschem-expr formula on the active dataset")
            .clicked()
            || enter
        {
            let expr = std::mem::take(&mut plot.formula_input);
            if !plot.add_expression(&expr) && !expr.trim().is_empty() {
                plot.formula_input = expr;
            }
        }
        let mut cursors = plot.cursor_x1.is_some() && plot.cursor_x2.is_some();
        if plot.supports_cursors()
            && ui
                .toggle_value(&mut cursors, "Dual Cursor")
                .on_hover_text(
                    "X1 / X2 cursors with \u{394}X, 1/\u{394}X, \u{394}Y, RMS, Avg, Min, Max",
                )
                .changed()
        {
            let range = plot
                .cache
                .as_ref()
                .and_then(|c| x_range(&c.spec))
                .or_else(|| {
                    let (spec, _) =
                        plot.build_plot_spec_checked(state.last_dataset.as_ref(), 640, 360);
                    x_range(&spec)
                });
            plot.set_cursors_enabled(cursors, range);
        }
        if plot.supports_zoom()
            && ui
                .add_enabled(!plot.view.is_reset(), egui::Button::new("Reset View"))
                .on_hover_text(
                    "Scroll to zoom at the cursor (Shift: X only), right/middle-drag to pan, \
                     double-click to reset",
                )
                .clicked()
        {
            plot.view.reset();
        }
        if !plot.supports_cursors() {
            // X1 / X2 only exist for modes that draw them.
        } else if let (Some(x1), Some(x2)) = (plot.cursor_x1.as_mut(), plot.cursor_x2.as_mut()) {
            let speed = ((*x2 - *x1).abs() * 1e-3).max(1e-15);
            ui.label(RichText::new("X1").small().color(pal.ink_muted));
            ui.add(egui::DragValue::new(x1).speed(speed));
            ui.label(RichText::new("X2").small().color(pal.ink_muted));
            ui.add(egui::DragValue::new(x2).speed(speed));
        }
        match plot.active_kind {
            PlotKind::Smith | PlotKind::LoadPullSmith | PlotKind::StabilityCircles => {
                ui.toggle_value(&mut plot.show_admittance_grid, "Admittance grid");
            }
            PlotKind::Eye => {
                ui.label(RichText::new("UI").small().color(pal.ink_muted));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut plot.eye_ui_text)
                        .hint_text("auto (e.g. 5u)")
                        .desired_width(70.0),
                );
                if resp.lost_focus() {
                    let t = plot.eye_ui_text.trim();
                    plot.eye_ui_s = if t.is_empty() {
                        None
                    } else {
                        parse_si_number(t).ok().filter(|v| *v > 0.0)
                    };
                }
            }
            PlotKind::Histogram => {
                ui.label(RichText::new("Bins").small().color(pal.ink_muted));
                ui.add(egui::DragValue::new(&mut plot.hist_bins).range(2..=512));
            }
            PlotKind::Mixed => {
                use rustschem_render::BusFormat;
                egui::ComboBox::from_id_salt("mixed-format")
                    .selected_text(format!("{:?}", plot.bus_format))
                    .show_ui(ui, |ui| {
                        for f in [
                            BusFormat::Hex,
                            BusFormat::Signed,
                            BusFormat::Unsigned,
                            BusFormat::Binary,
                        ] {
                            ui.selectable_value(&mut plot.bus_format, f, format!("{f:?}"));
                        }
                    });
                ui.checkbox(&mut plot.expanded_buses, "Expand buses");
                if let Some(data) = state.last_dataset.as_ref().and_then(|ds| ds.mixed.as_ref()) {
                    ui.menu_button("Logic", |ui| {
                        for name in data.digital_signals.keys() {
                            let mut visible = !plot.hidden_logic.contains(name);
                            if ui.checkbox(&mut visible, name).changed() {
                                if visible {
                                    plot.hidden_logic.remove(name);
                                } else {
                                    plot.hidden_logic.insert(name.clone());
                                }
                            }
                        }
                    });
                }
            }
            PlotKind::Waveform
            | PlotKind::Bode
            | PlotKind::Fft
            | PlotKind::Sweep
            | PlotKind::DynamicLoadLine
            | PlotKind::PaPowerSweep
            | PlotKind::Polar => {}
        }
        ui.separator();
        if ui
            .button("Load Dataset...")
            .on_hover_text(".raw / .sNp / .csv")
            .clicked()
        {
            plot.pending_load = true;
        }
        if ui.button("Export SVG...").clicked() {
            plot.pending_export = Some(PlotExportFormat::Svg);
        }
        if ui.button("Export PDF...").clicked() {
            plot.pending_export = Some(PlotExportFormat::Pdf);
        }
        if ui.button("Export PNG...").clicked() {
            plot.pending_export = Some(PlotExportFormat::Png);
        }
    });
    if !plot.expressions.is_empty() {
        let mut remove = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Traces").small().color(pal.ink_muted));
            for (i, e) in plot.expressions.iter().enumerate() {
                let clicked = match plot.trace_errors.get(e) {
                    // A trace that cannot be evaluated is flagged, never silently dropped.
                    Some(reason) => ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("\u{26a0} {e}  \u{d7}"))
                                    .small()
                                    .color(pal.warning),
                            )
                            .stroke(Stroke::new(1.0, pal.warning))
                            .small(),
                        )
                        .on_hover_text(format!(
                            "{e} cannot be plotted: {reason}\nClick to remove the trace"
                        ))
                        .clicked(),
                    None => ui
                        .small_button(format!("{e}  \u{d7}"))
                        .on_hover_text("Remove trace")
                        .clicked(),
                };
                if clicked {
                    remove = Some(i);
                }
            }
            if ui.small_button("Clear").clicked() {
                remove = Some(usize::MAX);
            }
        });
        match remove {
            Some(usize::MAX) => plot.expressions.clear(),
            Some(i) => {
                plot.expressions.remove(i);
            }
            None => {}
        }
    }
}

/// Paper & Ink empty state: a centered message (wrapped to the dock) and a muted hint.
fn paint_empty_state(painter: &egui::Painter, rect: Rect, msg: &str, hint: &str, pal: &UiPalette) {
    let wrap = (rect.width() - 40.0).max(120.0);
    let title = painter.layout(msg.to_owned(), FontId::proportional(12.5), pal.ink, wrap);
    let sub = painter.layout(
        hint.to_owned(),
        FontId::proportional(11.0),
        pal.ink_muted,
        wrap,
    );
    let total = title.size().y + 4.0 + sub.size().y;
    let top = rect.center().y - 0.5 * total;
    let t_pos = Pos2::new(rect.center().x - 0.5 * title.size().x, top);
    let s_pos = Pos2::new(
        rect.center().x - 0.5 * sub.size().x,
        top + title.size().y + 4.0,
    );
    painter.galley(t_pos, title, pal.ink);
    painter.galley(s_pos, sub, pal.ink_muted);
}

fn x_range(spec: &PlotSpec) -> Option<(f64, f64)> {
    spec.real_series
        .iter()
        .filter_map(|s| Some((*s.x.first()?, *s.x.last()?)))
        .reduce(|(a, b), (c, d)| (a.min(c), b.max(d)))
}

fn draw_rf_scene(
    painter: &egui::Painter,
    rect: Rect,
    spec: &PlotSpec,
    plot: &mut PlotPanelState,
    state: &WorkbenchState,
) -> Readout {
    use rustschem_render::{MixedPrimitive as P, Rgba8, TextAlign, paint_rf_scene};
    let sx = rect.width() / spec.width_px as f32;
    let sy = rect.height() / spec.height_px as f32;
    let color = |Rgba8([r, g, b, a])| Color32::from_rgba_unmultiplied(r, g, b, a);
    if let Err(e) = paint_rf_scene(spec, &state.theme.render_theme(), |scale, clip, shape| {
        let scale = scale as f32;
        let pos = |[x, y]: [f64; 2]| rect.min + Vec2::new(x as f32 * sx, y as f32 * sy) * scale;
        let area = |[x, y, u, v]: [f64; 4]| Rect::from_min_max(pos([x, y]), pos([u, v]));
        let p = painter.with_clip_rect(clip.map_or(rect, area));
        let size = |n: f64| n as f32 * scale * sy;
        match shape {
            P::Path(points, ink, w, dash) => {
                let line: Vec<_> = points.iter().copied().map(pos).collect();
                let stroke = Stroke::new(size(w).max(0.7), color(ink));
                if dash.is_empty() {
                    p.add(Shape::line(line, stroke));
                } else {
                    p.extend(Shape::dashed_line(
                        &line,
                        stroke,
                        size(dash[0]),
                        size(dash[1]),
                    ));
                }
            }
            P::Rect(r, ink) => {
                p.rect_filled(area(r), 0., color(ink));
            }
            P::Text(xy, text, pt, ink, align) => {
                let anchor = match align {
                    TextAlign::Left => Align2::LEFT_CENTER,
                    TextAlign::Center => Align2::CENTER_CENTER,
                    TextAlign::Right => Align2::RIGHT_CENTER,
                };
                p.text(
                    pos(xy) - Vec2::new(0., size(pt) * 0.32),
                    anchor,
                    text,
                    FontId::proportional(size(pt)),
                    color(ink),
                );
            }
            P::Circle(xy, r, ink, w, filled) => {
                p.circle(
                    pos(xy),
                    size(r),
                    if filled {
                        color(ink)
                    } else {
                        Color32::TRANSPARENT
                    },
                    Stroke::new(size(w), color(ink)),
                );
            }
        }
    }) {
        plot.last_error = Some(e.to_string());
    }
    vec![("mode".to_owned(), spec.kind.as_str().to_owned())]
}

fn draw_mixed(
    painter: &egui::Painter,
    resp: &egui::Response,
    rect: Rect,
    spec: &PlotSpec,
    plot: &mut PlotPanelState,
    state: &WorkbenchState,
) -> Readout {
    use rustschem_render::{MixedPrimitive as P, Rgba8, TextAlign, paint_mixed_scene};
    let sx = rect.width() / spec.width_px as f32;
    let sy = rect.height() / spec.height_px as f32;
    let color = |Rgba8([r, g, b, a])| Color32::from_rgba_unmultiplied(r, g, b, a);
    let bounds = paint_mixed_scene(spec, &state.theme.render_theme(), |scale, clip, shape| {
        let scale = scale as f32;
        let pos = |[x, y]: [f64; 2]| rect.min + Vec2::new(x as f32 * sx, y as f32 * sy) * scale;
        let area = |[x, y, u, v]: [f64; 4]| Rect::from_min_max(pos([x, y]), pos([u, v]));
        let p = painter.with_clip_rect(clip.map_or(rect, area));
        let size = |n: f64| n as f32 * scale * sy;
        match shape {
            P::Path(points, ink, w, dash) => {
                let line: Vec<_> = points.iter().copied().map(pos).collect();
                let stroke = Stroke::new(size(w).max(0.7), color(ink));
                if dash.is_empty() {
                    p.add(Shape::line(line, stroke));
                } else {
                    p.extend(Shape::dashed_line(
                        &line,
                        stroke,
                        size(dash[0]),
                        size(dash[1]),
                    ));
                }
            }
            P::Rect(r, ink) => {
                p.rect_filled(area(r), 0., color(ink));
            }
            P::Text(xy, text, pt, ink, align) => {
                let anchor = match align {
                    TextAlign::Left => Align2::LEFT_CENTER,
                    TextAlign::Center => Align2::CENTER_CENTER,
                    TextAlign::Right => Align2::RIGHT_CENTER,
                };
                p.text(
                    pos(xy) - Vec2::new(0., size(pt) * 0.32),
                    anchor,
                    text,
                    FontId::proportional(size(pt)),
                    color(ink),
                );
            }
            P::Circle(xy, r, ink, w, filled) => {
                p.circle(
                    pos(xy),
                    size(r),
                    if filled {
                        color(ink)
                    } else {
                        Color32::TRANSPARENT
                    },
                    Stroke::new(size(w), color(ink)),
                );
            }
        }
    });
    let [l, t, r, b] = match bounds {
        Ok(b) => b,
        Err(e) => {
            plot.last_error = Some(e.to_string());
            return vec![];
        }
    };
    let area = Rect::from_min_max(
        rect.min + Vec2::new(l as f32 * sx, t as f32 * sy),
        rect.min + Vec2::new(r as f32 * sx, b as f32 * sy),
    );
    let Some((lo, hi)) = x_range(spec) else {
        return vec![];
    };
    let mut x = Axis { lo, hi, log: false };
    apply_view(&plot.view, &mut x, None);
    if let Some(p) = resp.interact_pointer_pos()
        && let Some(cur) = spec.cursors
    {
        let dist = |v| (p.x - area.left() - x.t(v) as f32 * area.width()).abs();
        let (a, b) = (dist(cur.x1), dist(cur.x2));
        if (resp.drag_started() && a.min(b) <= CURSOR_GRAB_PX)
            || (resp.clicked() && !resp.double_clicked() && area.contains(p))
        {
            plot.drag_cursor = Some(u8::from(a > b));
        }
        if let Some(which) = plot.drag_cursor {
            let time = x
                .inv(f64::from((p.x - area.left()) / area.width()))
                .clamp(lo, hi);
            if which == 0 {
                plot.cursor_x1 = Some(time)
            } else {
                plot.cursor_x2 = Some(time)
            }
        }
    }
    handle_view_input(
        resp,
        area,
        &mut plot.view,
        &mut x,
        None,
        plot.drag_cursor.is_none(),
    );
    if resp.drag_stopped() || resp.clicked() {
        plot.drag_cursor = None
    }
    if let Some(p) = resp.hover_pos().filter(|p| area.contains(*p)) {
        let time = x.inv(f64::from((p.x - area.left()) / area.width()));
        let mut text = fmt_si(time, "s");
        for d in spec.digital_series.iter().take(5) {
            text.push_str(&format!("  {} {}", d.name, d.formatted_at(time, d.format)));
        }
        if let Some(m) = spec
            .bridge_markers
            .iter()
            .find(|m| (m.time_s - time).abs() < (x.hi - x.lo) * 4. / f64::from(area.width()))
        {
            text.push_str(&format!("  {}", m.label));
        }
        plot.hover_readout = Some(text);
    }
    vec![]
}

/// Draw the interactive scientific plot panel inside a dock tab.
pub fn draw_plot_panel(ui: &mut Ui, plot: &mut PlotPanelState, state: &mut WorkbenchState) {
    let pal = state.theme.ui_palette();
    let ink = Ink {
        pal,
        traces: if state.theme.is_dark() {
            TRACE_DARK
        } else {
            TRACE_LIGHT
        },
    };
    draw_controls(ui, plot, state, &pal);
    ui.add_space(2.0);
    let strip_h = 34.0;
    let avail = ui.available_size();
    let size = Vec2::new(avail.x.max(160.0), (avail.y - strip_h).max(140.0));
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect(
        rect,
        CornerRadius::same(3),
        pal.paper,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    let ppp = ui.ctx().pixels_per_point().max(0.25);
    let w_px = (rect.width() * ppp).round().max(64.0) as u32;
    let h_px = (rect.height() * ppp).round().max(64.0) as u32;
    let flagged = plot.trace_errors.clone();
    let (spec, errors) = plot.cached_spec(state.last_dataset.as_ref(), w_px, h_px);
    if plot.trace_errors != flagged {
        // The trace chips above were drawn from last frame's errors: refresh them.
        ui.ctx().request_repaint();
    }
    plot.last_error = errors
        .iter()
        .find(|e| plot.domain_error.as_ref() != Some(*e))
        .cloned();
    if !resp.hovered() {
        plot.hover_readout = None;
    }
    let empty = spec.real_series.is_empty() && spec.complex_series.is_empty() && spec.rf.is_none();
    // Header strip: title plus the Y quantity, outside the frame so it never sits on a trace.
    let header = match y_caption(&spec).filter(|_| !empty) {
        Some(c) => format!("{}  \u{b7}  {c}", spec.title),
        None => spec.title.clone(),
    };
    if (spec.kind != PlotKind::Mixed && !spec.kind.is_rf_special()) || empty {
        painter.text(
            rect.left_top() + Vec2::new(8.0, 4.0),
            Align2::LEFT_TOP,
            header,
            FontId::proportional(12.0),
            pal.ink,
        );
    }
    let readout = if empty {
        let (msg, hint) = match (&plot.domain_error, state.last_dataset.is_none()) {
            (Some(domain), _) => (
                domain.clone(),
                "Add the analysis in Simulation setup and Run Sim, pick it under Analysis, or \
                 switch the plot mode"
                    .to_owned(),
            ),
            (None, true) => (
                "No dataset: Run Sim, or Load Dataset... (.raw / .sNp / .csv)".to_owned(),
                "Probe nets and pins with the Probe tool".to_owned(),
            ),
            (None, false) => (
                "No plottable traces for this mode".to_owned(),
                "Add a formula such as v(out) or s11".to_owned(),
            ),
        };
        paint_empty_state(&painter, rect, &msg, &hint, &pal);
        Vec::new()
    } else {
        match spec.kind {
            PlotKind::Mixed => draw_mixed(&painter, &resp, rect, &spec, plot, state),
            PlotKind::Waveform | PlotKind::Sweep => {
                draw_cartesian(&painter, &resp, rect, &spec, plot, ink)
            }
            PlotKind::Bode => draw_bode(&painter, &resp, rect, &spec, plot, ink),
            PlotKind::Smith => draw_smith(&painter, &resp, rect, &spec, plot, ink),
            PlotKind::Fft => draw_fft(&painter, &resp, rect, &spec, plot, ink),
            PlotKind::Eye => draw_eye(&painter, rect, &spec, ink),
            PlotKind::Histogram => draw_histogram(&painter, rect, &spec, ink),
            PlotKind::LoadPullSmith
            | PlotKind::StabilityCircles
            | PlotKind::DynamicLoadLine
            | PlotKind::PaPowerSweep
            | PlotKind::Polar => draw_rf_scene(&painter, rect, &spec, plot, state),
        }
    };

    // ---- status strip ----
    ui.horizontal_wrapped(|ui| {
        if let Some(err) = &plot.last_error {
            ui.label(RichText::new(err).small().color(pal.error));
        }
        for (k, v) in &readout {
            ui.label(RichText::new(k).small().strong().color(pal.ink_muted));
            ui.label(RichText::new(v).small().monospace().color(pal.ink));
        }
        if let Some(h) = &plot.hover_readout {
            ui.label(RichText::new(h).small().monospace().color(pal.accent));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_and_unit_interval() {
        let x: Vec<f64> = (0..101).map(|i| f64::from(i) * 0.1).collect();
        let y: Vec<f64> = x
            .iter()
            .map(|t| if (t / 2.0) as i64 % 2 == 0 { 0.0 } else { 1.0 })
            .collect();
        let (rx, ry) = resample_uniform(&x, &y, 11);
        assert_eq!(rx.len(), 11);
        assert!((rx[10] - 10.0).abs() < 1e-12 && (ry[0] - 0.0).abs() < 1e-12);
        let ui = estimate_unit_interval(&x, &y).unwrap();
        assert!((ui - 2.0).abs() < 0.11, "{ui}");
    }

    #[test]
    fn fft_finds_tone() {
        let n = 1024;
        let x: Vec<f64> = (0..n).map(|i| i as f64 * 1e-6).collect();
        let y: Vec<f64> = x.iter().map(|t| (2.0 * PI * 31_250.0 * t).sin()).collect();
        let (f, db) = amplitude_spectrum_db(&x, &y).unwrap();
        let k = (0..db.len())
            .max_by(|&a, &b| db[a].total_cmp(&db[b]))
            .unwrap();
        assert!((f[k] - 31_250.0).abs() < 1_000.0, "{}", f[k]);
        assert!(db[k].abs() < 0.5, "{}", db[k]);
    }

    #[test]
    fn probes_are_deduplicated() {
        let mut p = PlotPanelState::default();
        p.add_voltage_probe("out");
        p.add_voltage_probe("out");
        p.add_current_probe("M1", "D");
        assert_eq!(p.expressions, ["v(out)", "i(M1.D)"]);
        assert!(!p.add_expression("v(out)"));
        assert!(p.add_expression(" db20(v(out)) "));
    }

    #[test]
    fn zoom_and_pan_keep_the_anchor_fixed() {
        let r = zoom_range((0.0, 10.0), 0.25, 2.0);
        assert!(
            (r.0 - 1.25).abs() < 1e-12 && (r.1 - 6.25).abs() < 1e-12,
            "{r:?}"
        );
        let back = zoom_range(r, 0.25, 0.5);
        assert!((back.0 - 0.0).abs() < 1e-12 && (back.1 - 10.0).abs() < 1e-12);
        assert_eq!(zoom_range((0.0, 10.0), 0.5, f64::NAN), (0.0, 10.0));
        assert_eq!(zoom_range((1.0, 1.0 + 1e-9), 0.5, 1e9), (1.0, 1.0 + 1e-9));
        assert_eq!(pan_range((0.0, 10.0), 0.1), (-1.0, 9.0));
        let mut x = Axis::fit([1.0, 1e6].into_iter(), true, 0.0).unwrap();
        let view = PlotView {
            x: Some((2.0, 4.0)),
            y: None,
            log_x: true,
        };
        apply_view(&view, &mut x, None);
        assert!((x.inv(0.0) - 100.0).abs() < 1e-9 && (x.inv(1.0) - 1e4).abs() < 1e-6);
        let xs: Vec<f64> = (0..1000).map(f64::from).collect();
        let lin = Axis {
            lo: 100.0,
            hi: 200.0,
            log: false,
        };
        let (a, b) = visible_slice(&xs, lin);
        assert_eq!((a, b), (99, 202));
    }

    #[test]
    fn log_axis_ticks_are_decades() {
        let a = Axis::fit([1e3, 1e8].into_iter(), true, 0.0).unwrap();
        assert_eq!(a.ticks(8).first().copied(), Some(1e3));
        assert!((a.t(1e3)).abs() < 1e-12 && (a.t(1e8) - 1.0).abs() < 1e-12);
    }
}
