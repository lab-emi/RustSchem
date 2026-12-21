// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `egui_dock` Paper & Ink desktop workbench panels, top Simulation Bar, fuzzy symbol palette
//! with live vector thumbnails, live ERC/Inspector/Hierarchy/Tuner/Console/Plot docks, Credits,
//! click-to-probe (`v(net)` / `i(inst.pin)` into the Plot dock), and the RustLayout / RustLVS /
//! RustRCX (SPEF) cross-probe actions.
//!
//! Everything here is immediate-mode UI over [`WorkbenchState`]; it never blocks. Host-level
//! work that must run outside an `egui` pass (native `rfd` file dialogs, quitting) is queued on
//! [`ViewportBridge::pending_actions`] and executed by the window host through
//! [`execute_host_action`].

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Modifiers, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, TextureId, Ui, Vec2,
};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};
use egui_extras::{Column, TableBuilder};
use rustschem_core::{
    AnalysisKind, GRID_STEP_MGU, InstanceRec, LabelKind, ParamSchema, PinDirection, PointI64,
    RectI64, SchemResult, SchematicDb, Severity, StrokeRole, SymbolDoc, SymbolPrimitive,
    TransformD4,
};
use rustschem_formats::{PdkKind, ProcessCorner};
use rustschem_layout::extract_sheet_connectivity;
use rustschem_render::{
    DisplayList, OverlayData, RenderOptions, Rgba8, Viewport, build_display_list, write_pdf_file,
    write_svg_file,
};
use rustschem_sim::{
    AdjointRequest, ExprContext, ExprEvalLimits, ExprValue, SimDataset, SimulationBus,
};
use rustschem_symbols::SymbolLibrary;

use crate::cross_probe::{
    PlotDomain, build_spef_overlay_with, evaluate_with_fallback, infer_sheet_pdk, parse_spef_str,
    plot_domain, run_rustlvs_and_back_annotate, schematic_focus_message, select_plot_index,
    spef_badge_text,
};
use crate::jobs::{JobKind, JobOutcome};
use crate::plot_panel::{PlotExportFormat, PlotPanelState, draw_plot_panel, load_dataset_file};
use crate::state::{
    KeymapAction, KeymapProfile, SymbolSearchHit, ToolMode, WorkbenchState,
    adjoint_device_matches_refdes,
};
use crate::theme::{UiPalette, UiThemePreset, apply_theme, dock_style, rgba8_to_color32};
use crate::tuner::{
    TunerEvent, TunerStatus, em_block_count, format_si_unit, is_internal_node, is_sparam_plot,
    parse_si_input,
};

/// Maximum retained console lines (oldest lines are dropped first).
const CONSOLE_CAPACITY: usize = 4_000;
/// Instances farther than this (Chebyshev, `mgu`) from the cursor are skipped by hit tests.
const HIT_PREFILTER_MGU: i64 = 120_000;
/// Upper bound on primitives painted by the CPU fallback canvas (no GPU texture available).
const FALLBACK_PRIMITIVE_BUDGET: usize = 60_000;
/// Status-bar text while a background RustSpice run is in flight.
pub const SIM_RUNNING_BANNER: &str = "RustSpice simulation running in the background...";
/// Centered onboarding hint painted on an empty sheet.
pub const EMPTY_SHEET_HINT: &str = "Press A to place a symbol \u{b7} W to wire \u{b7} L to add a net label \u{b7} Drop a .rschem / .sch / .sp file";

/// Category filters offered by the Symbols palette (`label`, `pack/category prefix`).
pub const SYMBOL_CATEGORIES: [(&str, &str); 6] = [
    ("All", ""),
    ("analog_basic", "analog_basic"),
    ("rf_ems", "rf_ems"),
    ("ihp", "ihp"),
    ("sky130", "sky130"),
    ("gf180", "gf180"),
];

/// Credits & acknowledgments shown by the Credits modal (`title`, `body`).
pub const CREDITS: [(&str, &str); 9] = [
    (
        "Clean-room Apache-2.0",
        "RustSchem is original clean-room software released under the Apache License, \
         Version 2.0. Its symbols, themes, renderers and workbench were written from public \
         drafting conventions only; no third-party figure, symbol, icon, font or stylesheet \
         was copied.",
    ),
    (
        "analog-canvas",
        "Thanks to cascode-ai/analog-canvas for the inspiration on connectivity-aware analog \
         schematic editing and textbook-quality analog aesthetics. RustSchem is an independent \
         implementation and contains zero AGPL-3.0 code or assets from analog-canvas; its \
         source and assets were never cloned, read or copied.",
    ),
    (
        "Qucs-S",
        "Used only as a black-box format-interoperability target and benchmark baseline.",
    ),
    (
        "xschem",
        "Used only as a black-box format-interoperability target (no TCL evaluation) and \
         benchmark baseline.",
    ),
    (
        "Behzad Razavi",
        "Design of Analog CMOS Integrated Circuits: textbook drafting conventions for MOS \
         stacks, mirrors and differential pairs.",
    ),
    (
        "Allen & Holberg",
        "CMOS Analog Circuit Design: analog symbol and annotation conventions.",
    ),
    (
        "Gray-Hurst-Lewis-Meyer",
        "Analysis and Design of Analog Integrated Circuits: device and bias-network \
         conventions.",
    ),
    (
        "IEEE Std 315 / IEC 60617",
        "Graphic symbols for electrical and electronics diagrams: normative passive, source \
         and semiconductor symbol geometry.",
    ),
    (
        "RustEDA",
        "Workbench architecture shares the RustLayout winit + wgpu + egui_dock host pattern.",
    ),
];

/// Dockable workbench tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockTab {
    Canvas,
    Symbols,
    Inspector,
    Hierarchy,
    Erc,
    Tuner,
    Console,
    Plot,
}

impl DockTab {
    /// Every dock tab, in default layout order.
    pub const ALL: [Self; 8] = [
        Self::Canvas,
        Self::Symbols,
        Self::Hierarchy,
        Self::Inspector,
        Self::Tuner,
        Self::Erc,
        Self::Console,
        Self::Plot,
    ];

    /// Tab bar title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Canvas => "Canvas",
            Self::Symbols => "Symbols",
            Self::Inspector => "Inspector",
            Self::Hierarchy => "Hierarchy",
            Self::Erc => "ERC",
            Self::Tuner => "Tuner",
            Self::Console => "Console",
            Self::Plot => "Plot",
        }
    }
}

/// Host-level actions that must run outside the `egui` pass (native dialogs, quit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostAction {
    OpenDialog,
    Save,
    SaveAsDialog,
    ExportDialog,
    Quit,
    /// Export the Plot dock figure (`.svg` / `.pdf` / `.png`) through a native save dialog.
    PlotExportDialog(PlotExportFormat),
    /// Load a `.raw` / `.sNp` / `.csv` dataset into the Plot dock.
    LoadDatasetDialog,
    LoadEcoDialog,
    /// Pick a layout SPICE netlist, run `RustLVS`, and back-annotate mismatches.
    LvsLayoutDialog,
    /// Pick a `RustRCX` SPEF file and annotate per-net parasitic RC badges.
    SpefDialog,
}

/// An in-progress rubber-band drag of one instance on the canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragMove {
    pub refdes: String,
    pub anchor_world: PointI64,
    pub current_world: PointI64,
}

/// Wakeup callback invoked from background threads (tuner / simulation completion).
pub type WakeupFn = Arc<dyn Fn() + Send + Sync>;

/// Bridge connecting the zero-copy `wgpu` canvas offscreen texture to the `egui` central tab,
/// plus per-session UI scratch state owned by the panels.
#[derive(Clone, Default)]
pub struct ViewportBridge {
    /// Registered `egui` id of the offscreen `Rgba8Unorm` schematic texture (zero-copy).
    pub texture_id: Option<TextureId>,
    /// Physical pixel size requested by the Canvas tab this frame (drives texture resize).
    pub viewport_rect_px: Option<[u32; 2]>,
    /// Physical size of the texture currently registered under `texture_id`.
    pub texture_size_px: [u32; 2],
    /// Canvas rectangle in logical points (last frame).
    pub canvas_rect: Option<Rect>,
    /// `egui` pixels-per-point used for the canvas (last frame).
    pub pixels_per_point: f32,
    /// Cursor inside the canvas, in physical pixels relative to the canvas origin.
    pub last_cursor_px: Option<(f64, f64)>,
    /// Snapped world cursor (`mgu`) under the pointer.
    pub cursor_world: Option<PointI64>,
    /// Fit the camera to the sheet as soon as a display list and canvas size are known.
    pub fit_pending: bool,
    /// Host-level actions queued for the window host.
    pub pending_actions: Vec<HostAction>,
    /// Set when the user switched themes this frame.
    pub theme_changed: bool,
    /// GPU adapter description (`name (backend)`) for the status bar.
    pub gpu_info: String,
    /// Last GPU canvas frame time in milliseconds.
    pub last_gpu_frame_ms: f64,
    /// Symbols palette search text.
    pub symbol_query: String,
    /// Index into [`SYMBOL_CATEGORIES`].
    pub symbol_category: usize,
    /// Highlighted row in the Quick-Place modal.
    pub quick_place_index: usize,
    /// Inspector parameter edit buffers (`key -> text`) for `param_owner`.
    pub param_buffers: BTreeMap<String, String>,
    /// Instance whose parameters populate `param_buffers`.
    pub param_owner: Option<String>,
    /// Active rubber-band instance drag.
    pub drag_move: Option<DragMove>,
    /// Cached `(fingerprint, short revision)` for the status bar.
    pub rev_cache: Option<(u64, String)>,
    /// Background-thread wakeup installed by the window host.
    pub wakeup: Option<WakeupFn>,
    /// Interactive scientific plotter (Plot dock) state, fed by click-to-probe.
    pub plot_panel: PlotPanelState,
    /// LVS / SPEF cross-probe back-annotation painted over the canvas.
    pub cross_probe_overlay: Option<OverlayData>,
    /// Height (points) of the main toolbar row last frame (one row is ~22 pt).
    pub toolbar_row_height: f32,
    /// Focus (and select) the Label / Port name field on the next frame.
    pub focus_connector_name: bool,
    /// Inspector sheet `.param` edit buffers (`key -> value text`).
    pub sheet_param_buffers: BTreeMap<String, String>,
    /// Fingerprint of the sheet params that populated `sheet_param_buffers`.
    pub sheet_param_fp: Option<u64>,
    /// `+ Add parameter` row: pending name and value.
    pub new_param_key: String,
    pub new_param_value: String,
    /// Inspector analysis setting edit buffers (`"<id>\u{1f}<key>" -> text`).
    pub analysis_buffers: BTreeMap<String, String>,
    /// Fingerprint of the analyses that populated `analysis_buffers`.
    pub analysis_fp: Option<u64>,
    /// Per-analysis `+ setting` row: pending key and value.
    pub analysis_new_setting: BTreeMap<String, (String, String)>,
    /// Active Shift+drag box selection: `(anchor, current)` in world MGU.
    pub box_select: Option<(PointI64, PointI64)>,
}

impl fmt::Debug for ViewportBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewportBridge")
            .field("texture_id", &self.texture_id)
            .field("viewport_rect_px", &self.viewport_rect_px)
            .field("texture_size_px", &self.texture_size_px)
            .field("pixels_per_point", &self.pixels_per_point)
            .field("fit_pending", &self.fit_pending)
            .field("pending_actions", &self.pending_actions)
            .field("gpu_info", &self.gpu_info)
            .field("drag_move", &self.drag_move)
            .field("wakeup", &self.wakeup.is_some())
            .field("plot_kind", &self.plot_panel.active_kind)
            .field("plot_traces", &self.plot_panel.expressions)
            .field("cross_probe_overlay", &self.cross_probe_overlay.is_some())
            .finish_non_exhaustive()
    }
}

impl ViewportBridge {
    /// Queue a host-level action for execution outside the `egui` pass.
    pub fn push_action(&mut self, action: HostAction) {
        if !self.pending_actions.contains(&action) {
            self.pending_actions.push(action);
        }
    }

    /// Drain queued host-level actions in FIFO order.
    pub fn take_actions(&mut self) -> Vec<HostAction> {
        std::mem::take(&mut self.pending_actions)
    }

    fn wakeup_callback(&self) -> Option<Box<dyn Fn() + Send + 'static>> {
        self.wakeup.clone().map(|w| {
            let cb: Box<dyn Fn() + Send + 'static> = Box::new(move || w());
            cb
        })
    }

    fn canvas_size_px(&self) -> [u32; 2] {
        self.viewport_rect_px.unwrap_or([1600, 1000])
    }
}

/// Construct the default `Paper & Ink` multi-pane dock layout.
///
/// Left: `Symbols | Hierarchy`; center: `Canvas`; right: `Inspector | Tuner`;
/// bottom: `ERC | Console | Plot`.
#[must_use]
pub fn default_dock_state() -> DockState<DockTab> {
    let mut dock = DockState::new(vec![DockTab::Canvas]);
    let surface = dock.main_surface_mut();
    let [main, _bottom] = surface.split_below(
        NodeIndex::root(),
        0.70,
        vec![DockTab::Erc, DockTab::Console, DockTab::Plot],
    );
    let [main, _left] = surface.split_left(main, 0.19, vec![DockTab::Symbols, DockTab::Hierarchy]);
    let [_canvas, _right] =
        surface.split_right(main, 0.75, vec![DockTab::Inspector, DockTab::Tuner]);
    dock
}

/// A layout with every [`DockTab`] in its own leaf so all eight tabs render in one frame
/// (used for headless UI verification).
#[must_use]
pub fn all_tabs_dock_state() -> DockState<DockTab> {
    let mut dock = DockState::new(vec![DockTab::Canvas]);
    let surface = dock.main_surface_mut();
    let [main, bottom] = surface.split_below(NodeIndex::root(), 0.66, vec![DockTab::Erc]);
    let [_erc, console] = surface.split_right(bottom, 0.3, vec![DockTab::Console]);
    let [_console, _plot] = surface.split_right(console, 0.4, vec![DockTab::Plot]);
    let [main, left] = surface.split_left(main, 0.2, vec![DockTab::Symbols]);
    let [_symbols, _hier] = surface.split_below(left, 0.55, vec![DockTab::Hierarchy]);
    let [_canvas, right] = surface.split_right(main, 0.72, vec![DockTab::Inspector]);
    let [_inspector, _tuner] = surface.split_below(right, 0.55, vec![DockTab::Tuner]);
    dock
}

/// Render one complete `egui` frame of the `RustSchem` desktop workbench into the root `ui`
/// (`egui 0.37` panels are shown inside a `Ui`, see `egui::Context::run_ui`).
pub fn draw_workbench_ui(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
) {
    let ctx = ui.ctx().clone();
    handle_shortcuts(&ctx, state, bridge);
    let pal = state.theme.ui_palette();

    egui::Panel::top("rustschem-toolbar")
        .resizable(false)
        .frame(
            egui::Frame::NONE
                .fill(pal.paper)
                .inner_margin(egui::Margin::symmetric(8, 3)),
        )
        .show(ui, |ui| {
            draw_header(ui, &ctx, state, bridge, dock);
            ui.add_space(2.0);
            draw_toolbar(ui, state, bridge);
            draw_flow_ribbon(ui, state);
        });

    egui::Panel::bottom("rustschem-statusbar")
        .resizable(false)
        .exact_size(24.0)
        .frame(
            egui::Frame::NONE
                .fill(pal.panel)
                .inner_margin(egui::Margin::symmetric(8, 2)),
        )
        .show(ui, |ui| draw_status_bar(ui, state, bridge));

    let style = dock_style(&ctx, state.theme);
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(pal.panel))
        .show(ui, |ui| {
            let mut viewer = WorkbenchTabViewer {
                state: &mut *state,
                bridge: &mut *bridge,
            };
            DockArea::new(dock)
                .id(egui::Id::unique("rustschem-dock"))
                .style(style)
                .show_close_buttons(true)
                .show_leaf_close_all_buttons(false)
                .show_leaf_collapse_buttons(false)
                .show_inside(ui, &mut viewer);
        });

    draw_quick_place_modal(&ctx, state, bridge);
    draw_credits_modal(&ctx, state);
    draw_eco_review(&ctx, state, bridge);
}

/// The ribbon always occupies one row. Narrow windows scroll it horizontally.
pub fn draw_flow_ribbon(ui: &mut Ui, state: &mut WorkbenchState) {
    use crate::state::FlowState;
    let interval = std::time::Duration::from_secs(1);
    if state.flow_checked.is_none_or(|t| t.elapsed() >= interval) {
        state.refresh_flow_status();
    }
    if state.current_file.is_some() {
        ui.ctx().request_repaint_after(interval);
    }
    egui::ScrollArea::horizontal()
        .id_salt("flow-ribbon")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for (i, label) in state.flow.labels().into_iter().enumerate() {
                    let status = state.flow.states[i];
                    let bg = match status {
                        FlowState::Green => Color32::from_rgb(20, 113, 77),
                        FlowState::Amber => Color32::from_rgb(152, 85, 4),
                        FlowState::Crimson => Color32::from_rgb(180, 35, 24),
                        FlowState::Grey => Color32::from_rgb(92, 100, 112),
                    };
                    let response = ui.add(
                        egui::Button::new(RichText::new(label).small().color(Color32::WHITE))
                            .fill(bg)
                            .corner_radius(10.)
                            .sense(if status == FlowState::Amber {
                                Sense::click()
                            } else {
                                Sense::hover()
                            }),
                    );
                    let tip = match status {
                        FlowState::Amber => "Pending changes · Click to review",
                        FlowState::Green => "In sync",
                        FlowState::Crimson => "Verification failed or conflicted",
                        FlowState::Grey => "Not started",
                    };
                    if response
                        .on_hover_text(format!("{tip}\n{}", state.flow.changes.join("\n")))
                        .clicked()
                    {
                        state.review_eco(i);
                    }
                }
            });
        });
}

fn draw_eco_review(ctx: &egui::Context, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let Some(review) = state.eco_review.as_ref() else {
        return;
    };
    let (mut apply, mut dismiss) = (false, false);
    let response = egui::Modal::new(egui::Id::unique("eco-review")).show(ctx, |ui| {
        ui.set_width(490.);
        ui.heading("Interactive ECO Review");
        ui.label(&review.title);
        ui.separator();
        egui::ScrollArea::vertical()
            .max_height(310.)
            .show(ui, |ui| {
                for change in &review.changes {
                    ui.label(change);
                }
                if !review.details.is_empty() {
                    ui.monospace(&review.details);
                }
                if let Some(e) = &review.error {
                    ui.colored_label(state.theme.ui_palette().error, e);
                }
            });
        if !review.can_apply() {
            ui.label("Choose a schematic edit batch to preview changes.");
            ui.label("Layout and P&R status comes from rusteda sync.");
        } else if state.mixed_sheet.is_some() {
            ui.label("Apply writes the reviewed v2 sheet atomically.");
        } else {
            ui.label("Apply makes one undoable edit. Save to persist it.");
        }
        ui.horizontal(|ui| {
            if ui.button("Load edit batch…").clicked() {
                bridge.pending_actions.push(HostAction::LoadEcoDialog);
            }
            apply = ui
                .add_enabled(review.can_apply(), egui::Button::new("Apply"))
                .clicked();
            dismiss = ui.button("Dismiss").clicked();
        });
    });
    if dismiss || response.should_close() {
        state.eco_review = None;
    } else if apply
        && let Err(e) = state.apply_reviewed_eco()
        && let Some(review) = &mut state.eco_review
    {
        review.error = Some(e.to_string());
    }
}

/// Apply completed background work (tuner / `Run Sim`, LVS, adjoint) to the workbench.
///
/// Returns `true` when anything changed (the caller should redraw). Failures and
/// cancellations are surfaced in the status bar and Console; the status bar is
/// never left showing a stale "running" message.
pub fn poll_background(state: &mut WorkbenchState, bridge: &mut ViewportBridge) -> bool {
    let mut changed = false;
    if let Some(event) = state.tuner.poll_event() {
        apply_tuner_event(state, bridge, event);
        changed = true;
    }
    for outcome in state.jobs.poll() {
        apply_job_outcome(state, bridge, outcome);
        changed = true;
    }
    if state.status_banner == SIM_RUNNING_BANNER && state.tuner.status != TunerStatus::Running {
        state.status_banner = match state.tuner.status {
            TunerStatus::Error => "Simulation failed (see Console)".to_owned(),
            _ => {
                "Simulation cancelled (sheet or parameters changed); press Run Sim again".to_owned()
            }
        };
        log(state, "[sim] background run cancelled before completion");
        changed = true;
    }
    if changed {
        state.redraw_needed = true;
    }
    changed
}

/// First line of `message`, trimmed to at most `max` characters.
fn summarize_message(message: &str, max: usize) -> String {
    let line = message
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("unknown error");
    if line.chars().count() > max {
        let cut: String = line.chars().take(max.saturating_sub(1)).collect();
        format!("{cut}\u{2026}")
    } else {
        line.to_owned()
    }
}

/// Log a multi-line error message under `tag` (bounded).
fn log_error_lines(state: &mut WorkbenchState, tag: &str, headline: &str, message: &str) {
    log(state, format!("{tag} error: {headline}"));
    for line in message
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .take(40)
    {
        log(state, format!("{tag}   {line}"));
    }
}

/// Apply one tuner / `Run Sim` event: results feed the OP overlay, Inspector,
/// and the Plot dock (`last_dataset`); failures reach the status bar + Console.
pub fn apply_tuner_event(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    event: TunerEvent,
) {
    match event {
        TunerEvent::Completed(snapshot) => {
            let snapshot = *snapshot;
            let foms = snapshot
                .foms
                .iter()
                .take(4)
                .map(|(k, v)| format!("{k}={}", fmt_eng(*v)))
                .collect::<Vec<_>>()
                .join(", ");
            let plots = snapshot.dataset.as_ref().map_or_else(String::new, |ds| {
                ds.plots
                    .iter()
                    .map(|p| format!("{} ({} pts)", p.plot_name, p.num_points))
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            log(
                state,
                format!(
                    "[sim] RustSpice run #{} done in {} ms: {} nodes, {} devices{}{}",
                    snapshot.run_index,
                    snapshot.elapsed_ms,
                    snapshot.op_nodes.len(),
                    snapshot.op_devices.len(),
                    if foms.is_empty() { "" } else { "; " },
                    foms
                ),
            );
            if !plots.is_empty() {
                log(state, format!("[sim] dataset -> Plot dock: {plots}"));
            }
            if let Some(ds) = &snapshot.dataset {
                if let Some(blocks) = ds.metadata.get("em_blocks") {
                    let hits = ds.metadata.get("em_cache_hits").map_or("0", String::as_str);
                    log(
                        state,
                        format!("[sim] RustEMS: {blocks} EM block(s), {hits} cache hit(s)"),
                    );
                }
                if let Some(sp) = ds.plots.iter().find(|p| is_sparam_plot(p)) {
                    let traces: Vec<&str> = sp
                        .variables
                        .iter()
                        .map(|v| v.name.as_str())
                        .filter(|n| !n.eq_ignore_ascii_case("frequency"))
                        .collect();
                    log(
                        state,
                        format!(
                            "[sim] S-parameters ({} pts): {} -> Plot dock (Smith / Bode)",
                            sp.num_points,
                            traces.join(", ")
                        ),
                    );
                }
            }
            state.status_banner = format!(
                "Simulation finished ({} ms, run #{})",
                snapshot.elapsed_ms, snapshot.run_index
            );
            state.op_nodes = snapshot.op_nodes;
            state.op_devices = snapshot.op_devices;
            if let Some(dataset) = snapshot.dataset {
                state.last_dataset = Some(dataset);
                bridge.plot_panel.last_error = None;
                bridge.plot_panel.on_dataset_replaced();
            }
        }
        TunerEvent::Failed(message) => {
            let summary = summarize_message(&message, 160);
            state.status_banner = format!("Simulation failed: {summary}");
            log_error_lines(state, "[sim]", "RustSpice run failed", &message);
        }
        TunerEvent::Cancelled => {
            state.status_banner =
                "Simulation result discarded (parameters changed); a newer run is pending"
                    .to_owned();
            log(state, "[sim] stale result discarded");
        }
    }
    state.scene_dirty = true;
    state.redraw_needed = true;
}

/// Apply one finished background job (LVS overlay, DC adjoint).
pub fn apply_job_outcome(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    outcome: JobOutcome,
) {
    match outcome {
        JobOutcome::Ams {
            path,
            revision,
            result,
        } => {
            if state.current_file.as_ref() != Some(&path)
                || state
                    .mixed_sheet
                    .as_ref()
                    .and_then(|d| d.revision_sha256().ok())
                    .as_ref()
                    != Some(&revision)
            {
                log(state, "[sim] Discarded stale mixed result");
                return;
            }
            match result {
                Ok(ds) => {
                    state.ams_failed = false;
                    state.last_dataset = Some(*ds);
                    bridge.plot_panel.on_dataset_replaced();
                    bridge.plot_panel.expressions.clear();
                    bridge.plot_panel.active_kind = rustschem_render::PlotKind::Mixed;
                    state.status_banner = "rusteda-ams complete · Mixed plot ready".into();
                }
                Err(e) => {
                    state.ams_failed = true;
                    state.status_banner =
                        format!("rusteda-ams failed: {}", summarize_message(&e, 160));
                    log_error_lines(state, "[sim]", "rusteda-ams", &e);
                }
            }
        }
        JobOutcome::Lvs { layout, result } => match result {
            Ok(report) => {
                let verdict = if report.matched {
                    "CLEAN".to_owned()
                } else {
                    format!("{} mismatch(es)", report.mismatches.len())
                };
                log(
                    state,
                    format!(
                        "[lvs] RustLVS {} top `{}` vs {}: {verdict} (CDL {})",
                        report.pdk,
                        report.top,
                        layout.display(),
                        report.cdl_path.display()
                    ),
                );
                for m in &report.mismatches {
                    let at = m.location.map_or_else(String::new, |p| {
                        format!(
                            " @ ({:.1}G, {:.1}G)",
                            p.x as f64 / GRID_STEP_MGU as f64,
                            p.y as f64 / GRID_STEP_MGU as f64
                        )
                    });
                    log(state, format!("[lvs]   {}: {}{at}", m.kind, m.message));
                }
                if let Some(first) = report
                    .mismatches
                    .iter()
                    .find_map(|m| m.schematic_refdes.clone())
                {
                    state.selected_refdes = Some(first);
                }
                state.status_banner = format!("LVS {verdict}");
                bridge.cross_probe_overlay = Some(report.overlay);
                state.scene_dirty = true;
            }
            Err(e) => {
                state.status_banner = format!("LVS failed: {}", summarize_message(&e, 160));
                log_error_lines(state, "[lvs]", "RustLVS run failed", &e);
            }
        },
        JobOutcome::Adjoint {
            target,
            revision,
            result,
            elapsed_ms,
        } => {
            let current = state.db.revision_sha256().ok();
            match result {
                Ok(_) if revision != current => {
                    state.status_banner =
                        "Adjoint result discarded: the sheet changed while it ran".to_owned();
                    log(state, "[adjoint] stale result discarded (sheet edited)");
                }
                Ok(mut grads) => {
                    grads.sort_by(|a, b| b.gradient.abs().total_cmp(&a.gradient.abs()));
                    log(
                        state,
                        format!(
                            "[adjoint] {} DC sensitivities of v({target}) in {elapsed_ms} ms",
                            grads.len()
                        ),
                    );
                    for g in grads.iter().take(12) {
                        log(
                            state,
                            format!(
                                "[adjoint]   dV/d({}.{}) = {:+.3e}",
                                g.device, g.param, g.gradient
                            ),
                        );
                    }
                    state.status_banner = format!(
                        "Adjoint: {} sensitivities of v({target}) ({elapsed_ms} ms)",
                        grads.len()
                    );
                    state.adjoint_gradients = grads;
                    state.show_adjoint_overlay = true;
                    state.scene_dirty = true;
                }
                Err(e) => {
                    state.status_banner = format!("Adjoint failed: {}", summarize_message(&e, 160));
                    log_error_lines(state, "[adjoint]", "DC adjoint failed", &e);
                }
            }
        }
        JobOutcome::Lost { kind } => {
            state.status_banner = format!("{} worker stopped unexpectedly", kind.label());
            log(
                state,
                format!(
                    "[{}] error: worker stopped unexpectedly",
                    kind.label().to_ascii_lowercase()
                ),
            );
        }
    }
    state.redraw_needed = true;
}

/// Net the `Run Adjoint` button differentiates: the selected net, else the
/// first output port, else the first port or label of the root sheet.
#[must_use]
pub fn adjoint_target(state: &WorkbenchState) -> Option<String> {
    if let Some(net) = state.selected_net.clone().filter(|n| !n.trim().is_empty()) {
        return Some(net);
    }
    let root = &state.db;
    root.ports
        .iter()
        .find(|(_, p)| p.direction == PinDirection::Output)
        .or_else(|| root.ports.iter().next())
        .map(|(_, p)| p.name.trim().to_owned())
        .or_else(|| {
            root.labels
                .iter()
                .find(|(_, l)| matches!(l.kind, LabelKind::Local | LabelKind::Global))
                .map(|(_, l)| l.name.trim().to_owned())
        })
        .filter(|n| !n.is_empty())
}

/// Start a background DC adjoint (`rustspice adjoint`) for [`adjoint_target`];
/// results become the Adjoint Badges overlay and Inspector sensitivities.
pub fn run_adjoint(state: &mut WorkbenchState, bridge: &ViewportBridge) {
    let Some(target) = adjoint_target(state) else {
        state.status_banner =
            "Run Adjoint: select a net (or add an output port) to differentiate".to_owned();
        log(
            state,
            "[adjoint] no target net: select a wire/net or add an output port",
        );
        return;
    };
    let db = state.db.clone();
    let symbols = state.symbols.clone();
    let overrides = state.tuner.overrides();
    let corner = state.tuner.corner;
    let revision = state.db.revision_sha256().ok();
    let work_dir = cross_probe_dir(state, "adjoint");
    let job_target = target.clone();
    let spawned = state
        .jobs
        .spawn(JobKind::Adjoint, bridge.wakeup.clone(), move || {
            let start = Instant::now();
            let request = AdjointRequest {
                target: job_target.clone(),
                include_pdk_libs: db.pdk.is_some(),
                corner,
                device: "cpu".to_owned(),
                threads: 1,
                work_dir,
                param_overrides: overrides,
                ..AdjointRequest::default()
            };
            let result = SimulationBus::new()
                .run_adjoint(&db, &symbols, &request)
                .map(|report| report.dc_gradients)
                .map_err(|e| e.to_string());
            JobOutcome::Adjoint {
                target: job_target,
                revision,
                result,
                elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
            }
        });
    match spawned {
        Ok(()) => {
            state.status_banner = format!("DC adjoint of v({target}) running in the background...");
            log(
                state,
                format!("[adjoint] started: d v({target}) / d params"),
            );
        }
        Err(e) => {
            state.status_banner = format!("Run Adjoint: {e}");
            log(state, format!("[adjoint] not started: {e}"));
        }
    }
    state.redraw_needed = true;
}

/// Execute one queued [`HostAction`] (native `rfd` dialogs, save, export).
///
/// `new_dialog` builds a parented `rfd::FileDialog` with the given title. Returns `true` when the
/// host should quit.
pub fn execute_host_action(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    action: HostAction,
    new_dialog: &dyn Fn(&str) -> rfd::FileDialog,
) -> bool {
    let start_dir = dialog_start_dir(state);
    let titled = |title: &str| {
        let dlg = new_dialog(title);
        match &start_dir {
            Some(dir) => dlg.set_directory(dir),
            None => dlg,
        }
    };
    match action {
        HostAction::OpenDialog => {
            let picked = titled("Open Schematic")
                .add_filter(
                    "Schematics & netlists",
                    &["rschem", "sch", "sp", "cir", "cdl", "spice"],
                )
                .add_filter("RustSchem sheet", &["rschem"])
                .add_filter("xschem / Qucs-S schematic", &["sch"])
                .add_filter("SPICE netlist", &["sp", "cir", "cdl", "spice"])
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(path) = picked {
                open_file(state, bridge, &path);
            }
        }
        HostAction::Save => match state.current_file.clone() {
            Some(path) => save_file(state, &path),
            None => {
                return execute_host_action(state, bridge, HostAction::SaveAsDialog, new_dialog);
            }
        },
        HostAction::SaveAsDialog => {
            let picked = titled("Save Schematic As")
                .add_filter("RustSchem sheet", &["rschem"])
                .set_file_name(format!("{}.rschem", default_stem(state)))
                .save_file();
            if let Some(path) = picked {
                save_file(state, &path);
            }
        }
        HostAction::ExportDialog => {
            let picked = titled("Export Figure (SVG / PDF)")
                .add_filter("Vector SVG", &["svg"])
                .add_filter("Vector PDF", &["pdf"])
                .set_file_name(format!("{}.svg", default_stem(state)))
                .save_file();
            if let Some(path) = picked {
                export_figure(state, &path);
            }
        }
        HostAction::PlotExportDialog(format) => {
            let ext = format.extension();
            let picked = titled(&format!("Export Plot ({})", ext.to_ascii_uppercase()))
                .add_filter(format!("{} figure", ext.to_ascii_uppercase()), &[ext])
                .set_file_name(format!(
                    "{}_{}.{ext}",
                    default_stem(state),
                    bridge.plot_panel.active_kind.as_str()
                ))
                .save_file();
            if let Some(path) = picked {
                export_plot(state, bridge, &path);
            }
        }
        HostAction::LoadEcoDialog => {
            if let Some(path) = titled("Review schematic edit batch")
                .add_filter("RustSchem edit batch", &["json"])
                .pick_file()
            {
                state.preview_eco(&path);
            }
        }
        HostAction::LoadDatasetDialog => {
            let picked = titled("Load Simulation Dataset")
                .add_filter(
                    "Simulation data",
                    &["json", "raw", "s1p", "s2p", "s3p", "s4p", "csv"],
                )
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(path) = picked {
                load_dataset(state, bridge, &path);
            }
        }
        HostAction::LvsLayoutDialog => {
            let picked = titled("RustLVS: Layout SPICE Netlist")
                .add_filter(
                    "GDSII or extracted netlist",
                    &["gds", "gz", "spice", "sp", "cir", "cdl", "net"],
                )
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(path) = picked {
                run_lvs_overlay(state, bridge, &path);
            }
        }
        HostAction::SpefDialog => {
            let picked = titled("RustRCX: SPEF Parasitics")
                .add_filter("IEEE 1481 SPEF", &["spef"])
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(path) = picked {
                apply_spef_overlay(state, bridge, &path);
            }
        }
        HostAction::Quit => return true,
    }
    false
}

/// Export the Plot dock figure to `.svg` / `.pdf` / `.png` (publication size, active theme).
pub fn export_plot(state: &mut WorkbenchState, bridge: &ViewportBridge, path: &Path) {
    let result = bridge.plot_panel.export_plot_file(state, path);
    match result {
        Ok(summary) => {
            state.status_banner = format!("Exported plot {}", file_label(path));
            let bode = summary
                .bode
                .as_ref()
                .and_then(|b| b.bw_3db_hz)
                .map_or_else(String::new, |bw| format!(", BW {}", fmt_eng(bw)));
            log(
                state,
                format!(
                    "[plot] exported {} ({}{bode})",
                    path.display(),
                    bridge.plot_panel.active_kind.as_str()
                ),
            );
        }
        Err(e) => {
            state.status_banner = format!("Plot export failed: {e}");
            log(
                state,
                format!("[plot] export {} failed: {e}", path.display()),
            );
        }
    }
}

/// Load a `.raw` / `.sNp` / `.csv` dataset as the Plot dock data source.
pub fn load_dataset(state: &mut WorkbenchState, bridge: &mut ViewportBridge, path: &Path) {
    match load_dataset_file(path) {
        Ok(ds) => {
            let plots = ds
                .plots
                .iter()
                .map(|p| format!("{} ({} pts)", p.plot_name, p.num_points))
                .collect::<Vec<_>>()
                .join(", ");
            let touchstone = ds.touchstone.as_ref().map_or_else(String::new, |t| {
                format!(
                    "{}-port Touchstone, {} pts",
                    t.num_ports,
                    t.frequencies_hz.len()
                )
            });
            bridge.plot_panel.on_dataset_replaced();
            if ds.mixed.is_some() {
                bridge.plot_panel.active_kind = rustschem_render::PlotKind::Mixed;
                bridge.plot_panel.expressions.clear();
            } else if bridge.plot_panel.active_kind == rustschem_render::PlotKind::Mixed {
                bridge.plot_panel.active_kind = rustschem_render::PlotKind::Waveform;
            }
            state.last_dataset = Some(ds);
            bridge.plot_panel.last_error = None;
            state.status_banner = format!("Loaded dataset {}", file_label(path));
            log(
                state,
                format!("[plot] dataset {}: {plots}{touchstone}", path.display()),
            );
        }
        Err(e) => {
            state.status_banner = format!("Dataset load failed: {e}");
            log(state, format!("[plot] load {} failed: {e}", path.display()));
        }
    }
}

/// Scratch directory for GUI background jobs (`lvs`, `adjoint`) under the OS temp dir so opening
/// a sheet inside a read-only or version-controlled directory never pollutes it with `.work/`.
fn cross_probe_dir(_state: &WorkbenchState, leaf: &str) -> PathBuf {
    std::env::temp_dir()
        .join("rustschem-work")
        .join(format!("{}-{leaf}", std::process::id()))
}

/// Start `RustLVS` against `layout` on a worker thread; the crimson `LVS_*`
/// back-annotation is applied by [`poll_background`] when it finishes, so the
/// window never freezes on a long LVS run.
pub fn run_lvs_overlay(state: &mut WorkbenchState, bridge: &mut ViewportBridge, layout: &Path) {
    let pdk = infer_sheet_pdk(state.active_sheet());
    let work = cross_probe_dir(state, "lvs");
    let sheet = state.active_sheet().clone();
    let symbols = state.symbols.clone();
    let layout_path = layout.to_owned();
    let spawned = state
        .jobs
        .spawn(JobKind::Lvs, bridge.wakeup.clone(), move || {
            let result =
                run_rustlvs_and_back_annotate(&sheet, &symbols, &layout_path, pdk, None, &work)
                    .map(Box::new)
                    .map_err(|e| e.to_string());
            JobOutcome::Lvs {
                layout: layout_path,
                result,
            }
        });
    match spawned {
        Ok(()) => {
            state.status_banner = format!("RustLVS running against {}...", file_label(layout));
            log(state, format!("[lvs] started against {}", layout.display()));
        }
        Err(e) => {
            state.status_banner = format!("LVS: {e}");
            log(state, format!("[lvs] not started: {e}"));
        }
    }
    state.redraw_needed = true;
}

/// Parse a SPEF file and paint per-net `Cpar / Rpar` badges.
pub fn apply_spef_overlay(state: &mut WorkbenchState, bridge: &mut ViewportBridge, spef: &Path) {
    let parsed = std::fs::read_to_string(spef)
        .map_err(|e| format!("{}: {e}", spef.display()))
        .and_then(|text| parse_spef_str(&text).map_err(|e| e.to_string()));
    match parsed {
        Ok(ds) => {
            let overlay = build_spef_overlay_with(state.active_sheet(), &state.symbols, &ds);
            log(
                state,
                format!(
                    "[spef] {} `{}`: {} nets, {} annotated on the sheet",
                    spef.display(),
                    ds.design,
                    ds.nets.len(),
                    overlay.node_voltages.len()
                ),
            );
            for net in ds.nets.values().take(64) {
                log(
                    state,
                    format!("[spef]   {}: {}", net.net_name, spef_badge_text(net)),
                );
            }
            state.status_banner = format!(
                "SPEF: {} nets annotated from {}",
                overlay.node_voltages.len(),
                file_label(spef)
            );
            bridge.cross_probe_overlay = Some(overlay);
            state.redraw_needed = true;
        }
        Err(e) => {
            state.status_banner = format!("SPEF failed: {e}");
            log(state, format!("[spef] failed: {e}"));
        }
    }
}

/// Shared cross-probe focus file: the `--watch-focus` file when watching (bidirectional link),
/// else `$RUSTSCHEM_LAYOUT_FOCUS`, else `<temp dir>/rustschem-cross-probe/layout_focus.json`.
#[must_use]
pub fn layout_focus_path(state: &WorkbenchState) -> PathBuf {
    if let Some(bus) = &state.focus_bus {
        return bus.clone();
    }
    std::env::var_os("RUSTSCHEM_LAYOUT_FOCUS")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || {
                std::env::temp_dir()
                    .join("rustschem-cross-probe")
                    .join("layout_focus.json")
            },
            PathBuf::from,
        )
}

/// Publish a semantic `rusteda.focus.v1` cross-probe for the selected device and/or net.
///
/// The message names the instance path / net of the active sheet (never schematic coordinates
/// as layout DBU); its `hint` is tagged `schematic:<sheet>`. The schematic-space highlight is
/// shown locally, and our own message read back from a shared `--watch-focus` file is ignored.
pub fn focus_layout(state: &mut WorkbenchState) {
    let refdes = state.selected_refdes.clone();
    let net = state.selected_net.clone();
    if refdes.is_none() && net.is_none() {
        state.status_banner = "Focus Layout: select a device or a net first".to_owned();
        return;
    }
    let (mut msg, overlay) = schematic_focus_message(
        state.active_sheet(),
        &state.symbols,
        refdes.as_deref(),
        net.as_deref(),
    );
    if msg.targets.is_empty() {
        state.status_banner = overlay
            .message
            .unwrap_or_else(|| "Focus Layout: nothing to focus".to_owned());
        return;
    }
    let path = layout_focus_path(state);
    if let Some(sheet) = &state.mixed_sheet {
        for target in &mut msg.targets {
            if let Some(i) = sheet.instances.iter().find(|i| {
                target.path.as_deref().map(|p| p.trim_start_matches('/')) == Some(i.refdes.as_str())
            }) {
                target.uid = Some(i.uid.clone());
            }
        }
    }
    match state.focus_session.publish(&path, &mut msg) {
        Ok(()) => {
            log(
                state,
                format!(
                    "[xprobe] rusteda.focus.v1 #{} -> {} ({}; layers {})",
                    msg.seq,
                    path.display(),
                    msg.describe_targets(),
                    msg.layers.join(" ")
                ),
            );
            state.status_banner =
                format!("\u{2192} layout #{}: {}", msg.seq, msg.describe_targets());
            state.focus_state = Some(overlay);
            state.redraw_needed = true;
        }
        Err(e) => {
            state.status_banner = format!("Focus Layout failed: {e}");
            log(state, format!("[xprobe] focus failed: {e}"));
        }
    }
}

/// Load a schematic file into the workbench (menu, drag-and-drop, or CLI).
pub fn open_file(state: &mut WorkbenchState, bridge: &mut ViewportBridge, path: &Path) {
    match state.load_file(path) {
        Ok(()) => {
            state.scene_dirty = true;
            state.redraw_needed = true;
            bridge.fit_pending = true;
            bridge.param_owner = None;
            bridge.rev_cache = None;
            let (e, w) = erc_counts(state);
            state.status_banner = format!("Opened {}", file_label(path));
            log(
                state,
                format!(
                    "[file] opened {} ({} instances, {} wires; ERC {e} errors, {w} warnings)",
                    path.display(),
                    state.active_sheet().instances.len(),
                    state.active_sheet().wires.len()
                ),
            );
        }
        Err(e) => {
            state.status_banner = format!("Open failed: {e}");
            log(state, format!("[file] open {} failed: {e}", path.display()));
        }
    }
}

fn save_file(state: &mut WorkbenchState, path: &Path) {
    match state.save_file(path) {
        Ok(()) => {
            state.status_banner = format!("Saved {}", file_label(path));
            log(state, format!("[file] saved {}", path.display()));
        }
        Err(e) => {
            state.status_banner = format!("Save failed: {e}");
            log(state, format!("[file] save {} failed: {e}", path.display()));
        }
    }
}

fn export_figure(state: &mut WorkbenchState, path: &Path) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("svg")
        .to_ascii_lowercase();
    let palette = state.theme.render_theme();
    let result = build_display_list(
        state.active_sheet(),
        &state.symbols,
        &palette,
        &RenderOptions::default(),
    )
    .and_then(|dl| {
        let vp = Viewport::fit_bounds(dl.bounds_mgu, 2400, 1600, 0.08);
        if ext == "pdf" {
            write_pdf_file(path, &dl, &vp)
        } else {
            write_svg_file(path, &dl, &vp)
        }
    });
    match result {
        Ok(()) => {
            state.status_banner = format!("Exported {}", file_label(path));
            log(
                state,
                format!("[export] {} ({})", path.display(), palette.name),
            );
        }
        Err(e) => {
            state.status_banner = format!("Export failed: {e}");
            log(state, format!("[export] {} failed: {e}", path.display()));
        }
    }
}

fn dialog_start_dir(state: &WorkbenchState) -> Option<PathBuf> {
    state
        .current_file
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
}

fn default_stem(state: &WorkbenchState) -> String {
    state
        .current_file
        .as_deref()
        .and_then(Path::file_stem)
        .and_then(|s| s.to_str())
        .map_or_else(|| state.db.name.clone(), str::to_owned)
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

/// Append a line to the workbench console (bounded).
pub fn log(state: &mut WorkbenchState, line: impl Into<String>) {
    state.console_lines.push(line.into());
    let excess = state.console_lines.len().saturating_sub(CONSOLE_CAPACITY);
    if excess > 0 {
        state.console_lines.drain(..excess);
    }
}

// ---------------------------------------------------------------------------------------------
// Toolbar, simulation bar, breadcrumbs, status bar
// ---------------------------------------------------------------------------------------------

#[cfg(target_os = "macos")]
const CMD: &str = "Cmd";
#[cfg(not(target_os = "macos"))]
const CMD: &str = "Ctrl";

/// Slim header row: brand, hierarchy breadcrumbs, cross-probe actions, theme,
/// keymap, Reset Layout, and Credits.
fn draw_header(
    ui: &mut Ui,
    ctx: &egui::Context,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    dock: &mut DockState<DockTab>,
) {
    let pal = state.theme.ui_palette();
    ui.horizontal(|ui| {
        ui.label(RichText::new("RustSchem").strong().color(pal.ink));
        ui.separator();
        ui.label(RichText::new("Hierarchy").small().color(pal.ink_muted));
        let path = state.breadcrumb_path();
        let last = path.len().saturating_sub(1);
        let mut pop_to = None;
        for (i, name) in path.iter().enumerate() {
            if i > 0 {
                ui.label(RichText::new(">").color(pal.ink_muted));
            }
            let text = if i == last {
                RichText::new(name).strong().color(pal.accent)
            } else {
                RichText::new(name).color(pal.ink)
            };
            if ui
                .add(egui::Button::new(text).frame(false))
                .on_hover_text(if i == last {
                    "Current sheet".to_owned()
                } else {
                    format!("Pop up to `{name}`")
                })
                .clicked()
                && i < last
            {
                pop_to = Some(i);
            }
        }
        if let Some(i) = pop_to {
            for _ in i..last {
                state.pop_hierarchy();
            }
            state.scene_dirty = true;
            state.redraw_needed = true;
            bridge.fit_pending = true;
            log(state, format!("[hier] popped to {}", path[i]));
        }
        // Right-to-left: the first widget added is the rightmost one.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .small_button("Credits")
                .on_hover_text("Clean-room statement and acknowledgments")
                .clicked()
            {
                state.show_credits_modal = true;
                state.quick_place_open = false;
                state.redraw_needed = true;
            }
            if ui
                .small_button("Reset Layout")
                .on_hover_text("Restore the default dock layout")
                .clicked()
            {
                *dock = default_dock_state();
            }
            let mut keymap = state.keymap;
            egui::ComboBox::from_id_salt("rustschem-keymap")
                .selected_text(keymap_label(keymap))
                .width(112.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut keymap, KeymapProfile::Modern, "Modern");
                    ui.selectable_value(
                        &mut keymap,
                        KeymapProfile::XschemVirtuoso,
                        "xschem/Virtuoso",
                    );
                });
            if keymap != state.keymap {
                state.keymap = keymap;
                log(
                    state,
                    format!("[ui] keymap -> {}", keymap_label(state.keymap)),
                );
            }
            let mut theme = state.theme;
            egui::ComboBox::from_id_salt("rustschem-theme")
                .selected_text(theme.display_name())
                .width(128.0)
                .show_ui(ui, |ui| {
                    for preset in UiThemePreset::ALL {
                        ui.selectable_value(&mut theme, preset, preset.display_name());
                    }
                });
            if theme != state.theme {
                set_theme(ctx, state, bridge, theme);
            }
            ui.separator();
            if (bridge.cross_probe_overlay.is_some() || state.focus_state.is_some())
                && ui
                    .small_button("Clear")
                    .on_hover_text("Remove LVS / SPEF / layout-focus annotations")
                    .clicked()
            {
                bridge.cross_probe_overlay = None;
                state.focus_state = None;
                state.redraw_needed = true;
            }
            if ui
                .button("SPEF Overlay")
                .on_hover_text("Annotate RustRCX SPEF parasitics (Cpar / Rpar) per net")
                .clicked()
            {
                bridge.push_action(HostAction::SpefDialog);
            }
            let lvs_running = state.jobs.is_running(JobKind::Lvs);
            if lvs_running {
                ui.spinner();
            }
            if ui
                .add_enabled(!lvs_running, egui::Button::new("LVS Overlay"))
                .on_hover_text(
                    "Run RustLVS (in the background) against a layout netlist and mark \
                     mismatches in crimson",
                )
                .clicked()
            {
                bridge.push_action(HostAction::LvsLayoutDialog);
            }
            if ui
                .button("Focus Layout")
                .on_hover_text(
                    "Publish a semantic rusteda.focus.v1 cross-probe (instance path / net) for \
                     the selected device / net to RustLayout",
                )
                .clicked()
            {
                focus_layout(state);
            }
        });
    });
}

/// Main one-row toolbar: file, history, tools (with keymap-derived shortcut
/// hints), layout, and simulation actions.
fn draw_toolbar(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let row = ui.horizontal_wrapped(|ui| {
        if ui
            .button("Open...")
            .on_hover_text(format!(
                "Open a .rschem sheet, xschem/Qucs-S .sch, or SPICE .sp/.cir/.cdl netlist ({CMD}+O)"
            ))
            .clicked()
        {
            bridge.push_action(HostAction::OpenDialog);
        }
        if ui
            .button("Save")
            .on_hover_text(format!("Save ({CMD}+S)"))
            .clicked()
        {
            bridge.push_action(HostAction::Save);
        }
        let export_hint = match state.keymap {
            KeymapProfile::Modern => format!("{CMD}+E"),
            KeymapProfile::XschemVirtuoso => format!("{CMD}+Shift+E"),
        };
        ui.menu_button("File", |ui| {
            if ui.button(format!("Open...  ({CMD}+O)")).clicked() {
                bridge.push_action(HostAction::OpenDialog);
                ui.close();
            }
            if ui.button(format!("Save  ({CMD}+S)")).clicked() {
                bridge.push_action(HostAction::Save);
                ui.close();
            }
            if ui.button(format!("Save As...  ({CMD}+Shift+S)")).clicked() {
                bridge.push_action(HostAction::SaveAsDialog);
                ui.close();
            }
            if ui
                .button(format!("Export SVG/PDF...  ({export_hint})"))
                .clicked()
            {
                bridge.push_action(HostAction::ExportDialog);
                ui.close();
            }
            if ui.button("Load Dataset...").clicked() {
                bridge.push_action(HostAction::LoadDatasetDialog);
                ui.close();
            }
        });
        ui.separator();
        let undo_tip = state.with_hint("Undo the last edit", KeymapAction::Undo);
        if ui
            .add_enabled(state.tx_log.can_undo(), egui::Button::new("Undo"))
            .on_hover_text(undo_tip)
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::Undo);
        }
        let redo_tip = state.with_hint("Redo", KeymapAction::Redo);
        if ui
            .add_enabled(state.tx_log.can_redo(), egui::Button::new("Redo"))
            .on_hover_text(redo_tip)
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::Redo);
        }
        ui.separator();

        let tool_kind = ToolKind::of(&state.tool);
        let tools = [
            (
                ToolKind::Select,
                "Select",
                KeymapAction::ToolSelect,
                "Select devices or wires; drag a device to rubber-band move it",
            ),
            (
                ToolKind::Wire,
                "Wire",
                KeymapAction::ToolWire,
                "Smart Manhattan wiring with pin snap; Space flips the elbow",
            ),
            (
                ToolKind::Place,
                "Place",
                KeymapAction::QuickPlace,
                "Quick Place: fuzzy symbol search",
            ),
            (
                ToolKind::Label,
                "Label",
                KeymapAction::ToolLabel,
                "Name a net: click a pin or wire to attach a net label",
            ),
            (
                ToolKind::Port,
                "Port",
                KeymapAction::ToolPort,
                "Add a hierarchical port (Input / Output / InOut)",
            ),
            (
                ToolKind::Move,
                "Move",
                KeymapAction::ToolMove,
                "Rubber-band move of the selected instance",
            ),
        ];
        for (kind, label, action, tip) in tools {
            let active = tool_kind == kind || (kind == ToolKind::Place && state.quick_place_open);
            if ui
                .selectable_label(active, state.with_hint(label, action))
                .on_hover_text(tip)
                .clicked()
            {
                dispatch_action(state, bridge, action);
            }
        }
        if ui
            .selectable_label(tool_kind == ToolKind::Probe, "Probe")
            .on_hover_text(
                "Click a wire to plot v(net), a pin to plot i(inst.pin), a device for its OP",
            )
            .clicked()
        {
            state.tool = ToolMode::Probe;
            state.redraw_needed = true;
        }
        ui.separator();
        if ui
            .button("Auto-Layout")
            .on_hover_text("Symmetry-aware Razavi placement + Manhattan A* routing (undoable)")
            .clicked()
        {
            run_auto_layout(state, bridge);
        }
        ui.separator();

        if ui
            .button("Run ERC")
            .on_hover_text(
                state.with_hint("Live 12-rule electrical rule check", KeymapAction::RunErc),
            )
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::RunErc);
        }
        let running =
            state.tuner.status == TunerStatus::Running || state.jobs.is_running(JobKind::Ams);
        let mixed = state.mixed_sheet.is_some();
        let has_rf_view = state.rf_extract_dir.is_some()
            || em_block_count(&state.db) > 0
            || state.sim_config == "rf_extracted";
        if mixed {
            egui::ComboBox::from_id_salt("sim-config")
                .selected_text(&state.sim_config)
                .show_ui(ui, |ui| {
                    for name in [
                        "functional",
                        "transistor",
                        "timed",
                        "extracted",
                        "rf_extracted",
                    ] {
                        ui.selectable_value(&mut state.sim_config, name.into(), name);
                    }
                });
        } else if has_rf_view {
            let label = if state.sim_config == "rf_extracted" {
                "rf_extracted"
            } else {
                "schematic"
            };
            egui::ComboBox::from_id_salt("rf-sim-view")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut state.sim_config, "functional".into(), "schematic");
                    ui.selectable_value(
                        &mut state.sim_config,
                        "rf_extracted".into(),
                        "rf_extracted",
                    );
                });
        }
        if ui
            .add_enabled(
                !running,
                egui::Button::new(if mixed {
                    "Run Sim (rusteda-ams)"
                } else {
                    "Run Sim (RustSpice)"
                }),
            )
            .on_hover_text(state.with_hint(
                "Run every enabled analysis in the background; results feed the OP badges, \
                 Inspector, and Plot dock",
                KeymapAction::RunSim,
            ))
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::RunSim);
        }
        if running {
            ui.spinner();
        }
        let adjoint_running = state.jobs.is_running(JobKind::Adjoint);
        let adjoint_tip = adjoint_target(state).map_or_else(
            || "DC adjoint sensitivities: select a net (or add an output port) first".to_owned(),
            |t| format!("DC adjoint sensitivities dv({t})/dp in the background"),
        );
        if ui
            .add_enabled(!adjoint_running, egui::Button::new("Run Adjoint"))
            .on_hover_text(adjoint_tip)
            .clicked()
        {
            run_adjoint(state, bridge);
        }
        if adjoint_running {
            ui.spinner();
        }
        ui.separator();
        if ui
            .toggle_value(&mut state.show_op_overlay, "OP Badges")
            .on_hover_text("Show operating-point node voltages and device badges")
            .changed()
        {
            state.scene_dirty = true;
            state.redraw_needed = true;
        }
        if ui
            .toggle_value(&mut state.show_adjoint_overlay, "Adjoint Badges")
            .on_hover_text("Show the last Run Adjoint sensitivities on the devices")
            .changed()
        {
            state.scene_dirty = true;
            state.redraw_needed = true;
        }
    });
    bridge.toolbar_row_height = row.response.rect.height();
}

fn set_theme(
    ctx: &egui::Context,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    theme: UiThemePreset,
) {
    state.theme = theme;
    apply_theme(ctx, theme);
    state.scene_dirty = true;
    state.redraw_needed = true;
    bridge.theme_changed = true;
    log(state, format!("[ui] theme -> {}", theme.display_name()));
}

const fn keymap_label(k: KeymapProfile) -> &'static str {
    match k {
        KeymapProfile::Modern => "Modern",
        KeymapProfile::XschemVirtuoso => "xschem/Virtuoso",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    Select,
    Wire,
    Place,
    Label,
    Port,
    Move,
    Probe,
}

impl ToolKind {
    fn of(tool: &ToolMode) -> Self {
        match tool {
            ToolMode::Select => Self::Select,
            ToolMode::Wire { .. } => Self::Wire,
            ToolMode::Place { .. } => Self::Place,
            ToolMode::Label { .. } => Self::Label,
            ToolMode::Port { .. } => Self::Port,
            ToolMode::Move { .. } => Self::Move,
            ToolMode::Probe => Self::Probe,
        }
    }
}

fn tool_label(tool: &ToolMode) -> String {
    match tool {
        ToolMode::Select => "Select".to_owned(),
        ToolMode::Wire { start, .. } => {
            if start.is_some() {
                "Wire (drawing)".to_owned()
            } else {
                "Wire".to_owned()
            }
        }
        ToolMode::Place { symbol_id, .. } => format!("Place {symbol_id}"),
        ToolMode::Move { refdes, .. } => format!("Move {refdes}"),
        ToolMode::Probe => "Probe".to_owned(),
        ToolMode::Label { name, .. } => format!("Label `{name}`"),
        ToolMode::Port { name, direction } => format!("Port `{name}` ({direction:?})"),
    }
}

/// Status-bar / ERC badge fill: neutral emerald at zero, red / amber only when > 0.
#[must_use]
pub fn count_badge_fill(count: usize, alarm: Color32, pal: &UiPalette) -> Color32 {
    if count > 0 { alarm } else { pal.success }
}

fn draw_status_bar(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    let rev = short_revision(state, bridge);
    let (errors, warnings) = erc_counts(state);
    let small = |s: String, c: Color32| RichText::new(s).size(11.5).color(c);
    ui.horizontal_centered(|ui| {
        let file = state
            .current_file
            .as_deref()
            .map_or_else(|| "untitled".to_owned(), file_label);
        ui.label(small(file, pal.ink));
        ui.label(small(rev, pal.ink_muted).monospace());
        if state.dirty {
            ui.label(small("modified".to_owned(), pal.warning));
        }
        ui.separator();
        ui.label(small(format!("Tool: {}", tool_label(&state.tool)), pal.ink));
        ui.separator();
        let grid = grid_step(state.active_sheet());
        ui.label(small(
            format!("Grid {:.2}G", grid as f64 / GRID_STEP_MGU as f64),
            pal.ink_muted,
        ));
        ui.label(small(
            format!(
                "Zoom {:.1} px/G",
                state.camera.px_per_mgu * GRID_STEP_MGU as f64
            ),
            pal.ink_muted,
        ));
        ui.separator();
        badge(
            ui,
            &format!("{errors} E"),
            count_badge_fill(errors, pal.error, &pal),
            pal.on_accent,
        );
        badge(
            ui,
            &format!("{warnings} W"),
            count_badge_fill(warnings, pal.warning, &pal),
            pal.on_accent,
        );
        ui.separator();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !bridge.gpu_info.is_empty() {
                ui.label(small(
                    format!("{} | {:.2} ms", bridge.gpu_info, bridge.last_gpu_frame_ms),
                    pal.ink_muted,
                ));
            }
            if let Some(p) = bridge.cursor_world {
                ui.label(
                    small(
                        format!(
                            "({:.2}G, {:.2}G)",
                            p.x as f64 / GRID_STEP_MGU as f64,
                            p.y as f64 / GRID_STEP_MGU as f64
                        ),
                        pal.ink,
                    )
                    .monospace(),
                );
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let banner = state.status_banner.replace('\n', " ");
                let resp = ui.add(egui::Label::new(small(banner.clone(), pal.ink)).truncate());
                if !banner.is_empty() {
                    resp.on_hover_text(banner);
                }
            });
        });
    });
}

fn erc_counts(state: &WorkbenchState) -> (usize, usize) {
    state
        .erc_diagnostics
        .iter()
        .fold((0, 0), |(e, w), d| match d.severity {
            Severity::Error => (e + 1, w),
            Severity::Warning => (e, w + 1),
            Severity::Info => (e, w),
        })
}

fn short_revision(state: &WorkbenchState, bridge: &mut ViewportBridge) -> String {
    let sheet = state.active_sheet();
    let mut h = DefaultHasher::new();
    (
        sheet.name.as_str(),
        sheet.instances.len(),
        sheet.wires.len(),
        sheet.labels.len(),
        sheet.ports.len(),
        state.tx_log.undo_depth(),
        state.tx_log.redo_depth(),
        state.dirty,
        state.hierarchy_stack.len(),
    )
        .hash(&mut h);
    let fp = h.finish();
    if let Some((cached, rev)) = &bridge.rev_cache {
        if *cached == fp {
            return rev.clone();
        }
    }
    let rev = sheet.revision_sha256().map_or_else(
        |_| "rev ?".to_owned(),
        |r| {
            let hex = r.strip_prefix("sha256:").unwrap_or(&r);
            format!("rev {}", &hex[..hex.len().min(12)])
        },
    );
    bridge.rev_cache = Some((fp, rev.clone()));
    rev
}

fn badge(ui: &mut Ui, text: &str, fill: Color32, fg: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), FontId::proportional(10.5), fg);
    let size = galley.size() + Vec2::new(10.0, 4.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect_filled(rect, CornerRadius::same(8), fill);
        ui.painter()
            .galley(rect.center() - galley.size() * 0.5, galley, fg);
    }
}

// ---------------------------------------------------------------------------------------------
// Keyboard shortcuts and editor actions
// ---------------------------------------------------------------------------------------------

fn handle_shortcuts(ctx: &egui::Context, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let cmd = Modifiers::COMMAND;
    let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;
    // xschem / Virtuoso bind Cmd+E to "pop hierarchy"; Export moves to
    // Cmd+Shift+E there so the keymap's own binding is reachable.
    let export_mods = match state.keymap {
        KeymapProfile::Modern => cmd,
        KeymapProfile::XschemVirtuoso => cmd_shift,
    };
    let mut toggle_quick_place = false;
    ctx.input_mut(|i| {
        if i.consume_key(cmd_shift, Key::S) {
            bridge.push_action(HostAction::SaveAsDialog);
        } else if i.consume_key(cmd, Key::S) {
            bridge.push_action(HostAction::Save);
        } else if i.consume_key(cmd, Key::O) {
            bridge.push_action(HostAction::OpenDialog);
        } else if i.consume_key(export_mods, Key::E) {
            bridge.push_action(HostAction::ExportDialog);
        } else if i.consume_key(cmd, Key::Q) {
            bridge.push_action(HostAction::Quit);
        } else if i.consume_key(cmd, Key::K) {
            toggle_quick_place = true;
        }
    });
    if toggle_quick_place {
        state.quick_place_open = !state.quick_place_open;
        if state.quick_place_open {
            state.show_credits_modal = false;
        }
        state.quick_place_query.clear();
        bridge.quick_place_index = 0;
        state.redraw_needed = true;
    }

    if ctx.egui_wants_keyboard_input() {
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            state.quick_place_open = false;
            state.show_credits_modal = false;
            if matches!(state.tool, ToolMode::Label { .. } | ToolMode::Port { .. }) {
                state.tool = ToolMode::Select;
            }
            state.redraw_needed = true;
        }
        return;
    }

    let presses: Vec<(Key, Modifiers)> = ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } => Some((*key, *modifiers)),
                _ => None,
            })
            .collect()
    });
    for (key, mods) in presses {
        if let Some(action) = state.map_key(key.name(), mods.command, mods.shift) {
            dispatch_action(state, bridge, action);
        } else if key == Key::Escape {
            dispatch_action(state, bridge, KeymapAction::ToolSelect);
        }
    }

    // Cmd/Ctrl+C and Cmd/Ctrl+V arrive as clipboard events, not key presses.
    let clipboard_events: Vec<egui::Event> = ctx.input(|i| {
        i.events
            .iter()
            .filter(|e| matches!(e, egui::Event::Copy | egui::Event::Paste(_)))
            .cloned()
            .collect()
    });
    for event in clipboard_events {
        match event {
            egui::Event::Copy if state.selected_refdes.is_some() => match state.copy_selection() {
                Ok(text) => {
                    ctx.copy_text(text);
                    let line = state.status_banner.clone();
                    log(state, format!("[edit] {line}"));
                }
                Err(e) => state.status_banner = format!("Copy failed: {e}"),
            },
            egui::Event::Paste(text) => {
                let r = state.paste_clipboard(Some(&text), bridge.cursor_world);
                report_paste(state, bridge, r);
            }
            _ => {}
        }
        state.redraw_needed = true;
    }
}

fn report_paste(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    result: SchemResult<Vec<String>>,
) {
    match result {
        Ok(names) => {
            bridge.param_owner = None;
            bridge.rev_cache = None;
            log(state, format!("[edit] pasted {}", names.join(", ")));
        }
        Err(e) => {
            state.status_banner = format!("Paste failed: {e}");
            log(state, format!("[edit] paste failed: {e}"));
        }
    }
}

/// Execute one editor action (shared by keyboard shortcuts and toolbar buttons).
pub fn dispatch_action(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    action: KeymapAction,
) {
    state.redraw_needed = true;
    match action {
        KeymapAction::ToolSelect => {
            state.tool = ToolMode::Select;
            state.quick_place_open = false;
            state.show_credits_modal = false;
            bridge.drag_move = None;
        }
        KeymapAction::ToolWire => {
            state.tool = ToolMode::Wire {
                start: None,
                elbow_flipped: false,
            };
        }
        KeymapAction::QuickPlace => {
            state.quick_place_open = true;
            state.show_credits_modal = false;
            state.quick_place_query.clear();
            bridge.quick_place_index = 0;
        }
        KeymapAction::ToolLabel => {
            state.quick_place_open = false;
            state.begin_label_tool();
            bridge.focus_connector_name = true;
            state.status_banner =
                "Label: type a net name, then click a pin or wire to attach it (Esc done)"
                    .to_owned();
        }
        KeymapAction::ToolPort => {
            state.quick_place_open = false;
            state.begin_port_tool();
            bridge.focus_connector_name = true;
            state.status_banner =
                "Port: type a name and pick a direction, then click a pin or wire (Esc done)"
                    .to_owned();
        }
        KeymapAction::ToolMove => {
            let anchor = state.selected_refdes.as_deref().and_then(|r| {
                let sheet = state.active_sheet();
                sheet
                    .find_instance(r)
                    .and_then(|id| sheet.instances.get(id))
                    .map(|inst| (r.to_owned(), inst.origin))
            });
            match anchor {
                Some((refdes, origin)) => {
                    state.tool = ToolMode::Move {
                        refdes,
                        anchor_world: origin,
                    };
                }
                None => state.status_banner = "Move: select an instance first".to_owned(),
            }
        }
        KeymapAction::RotateCcw => {
            if let ToolMode::Place { transform, .. } = &mut state.tool {
                *transform = TransformD4::R90.compose(*transform);
            } else {
                let r = state.rotate_selected();
                report_edit(state, bridge, r, "rotate");
            }
        }
        KeymapAction::FlipHorizontal => {
            if let ToolMode::Place { transform, .. } = &mut state.tool {
                *transform = TransformD4::My.compose(*transform);
            } else {
                let r = state.flip_selected();
                report_edit(state, bridge, r, "flip");
            }
        }
        KeymapAction::Duplicate => {
            let r = state.duplicate_selected();
            report_paste(state, bridge, r);
        }
        KeymapAction::FlipWireElbow => {
            if let ToolMode::Wire { elbow_flipped, .. } = &mut state.tool {
                *elbow_flipped = !*elbow_flipped;
            }
        }
        KeymapAction::Undo => match state.undo() {
            Ok(true) => after_history_step(state, bridge, "undo"),
            Ok(false) => state.status_banner = "Nothing to undo".to_owned(),
            Err(e) => state.status_banner = format!("Undo failed: {e}"),
        },
        KeymapAction::Redo => match state.redo() {
            Ok(true) => after_history_step(state, bridge, "redo"),
            Ok(false) => state.status_banner = "Nothing to redo".to_owned(),
            Err(e) => state.status_banner = format!("Redo failed: {e}"),
        },
        KeymapAction::DrillDown => {
            if let Some(refdes) = state.selected_refdes.clone() {
                drill_down(state, bridge, &refdes);
            }
        }
        KeymapAction::PopHierarchy => {
            if state.pop_hierarchy() {
                bridge.fit_pending = true;
                bridge.param_owner = None;
                log(state, "[hier] popped up one level");
            }
        }
        KeymapAction::FitView => fit_view(state, bridge),
        KeymapAction::RunErc => {
            let _ = state.run_incremental_erc();
            let (e, w) = erc_counts(state);
            state.status_banner = format!("ERC: {e} errors, {w} warnings");
            log(
                state,
                format!(
                    "[erc] {} diagnostics ({e} errors, {w} warnings)",
                    state.erc_diagnostics.len()
                ),
            );
        }
        KeymapAction::RunSim => run_sim(state, bridge),
        KeymapAction::DeleteSelection => {
            if state.selected_refdes.is_some() {
                let r = state.delete_selected();
                report_edit(state, bridge, r, "delete");
            } else if state.selected_wire.is_some() {
                let r = state.delete_selected();
                report_edit(state, bridge, r, "delete wire");
            }
        }
    }
}

/// Log the outcome of a state-level edit (`what` names the selected instance in the log).
fn report_edit(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    result: SchemResult<()>,
    what: &str,
) {
    let target = state.selected_refdes.clone().unwrap_or_default();
    match result {
        Ok(()) => {
            bridge.param_owner = None;
            bridge.rev_cache = None;
            log(
                state,
                format!("[edit] {what} {target}").trim_end().to_owned(),
            );
        }
        Err(e) => {
            state.status_banner = format!("{what} failed: {e}");
            log(state, format!("[edit] {what} failed: {e}"));
        }
    }
}

fn after_history_step(state: &mut WorkbenchState, bridge: &mut ViewportBridge, what: &str) {
    bridge.param_owner = None;
    bridge.rev_cache = None;
    state.status_banner = format!("{what} ({} left)", state.tx_log.undo_depth());
    log(state, format!("[edit] {what}"));
}

fn drill_down(state: &mut WorkbenchState, bridge: &mut ViewportBridge, refdes: &str) {
    match state.drill_down(refdes) {
        Ok(()) => {
            bridge.fit_pending = true;
            bridge.param_owner = None;
            log(state, format!("[hier] drilled into {refdes}"));
        }
        Err(e) => state.status_banner = format!("Drill-down failed: {e}"),
    }
}

fn fit_view(state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    match bridge.viewport_rect_px {
        Some([w, h]) => {
            state.fit_view(f64::from(w), f64::from(h));
            bridge.fit_pending = false;
        }
        None => bridge.fit_pending = true,
    }
}

fn run_sim(state: &mut WorkbenchState, bridge: &ViewportBridge) {
    if state.sim_config == "rf_extracted" {
        let Some(dir) = state.rf_extract_dir.clone() else {
            state.status_banner =
                "RF Extracted view: run `rusteda flow rf-extract` or pass `--rf-extract-dir` first"
                    .to_owned();
            log(state, "[sim] rf_extracted selected without rf_extract_dir");
            return;
        };
        let deck = [
            dir.join("rf_extracted_freq.sp"),
            dir.join("rf_extracted_tran.sp"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let Some(deck_path) = deck else {
            state.status_banner = format!(
                "RF Extracted view: no rf_extracted_*.sp found in {}",
                dir.display()
            );
            return;
        };
        let work_dir = cross_probe_dir(state, "rf-extracted");
        let path = state
            .current_file
            .clone()
            .unwrap_or_else(|| deck_path.clone());
        let revision = state.db.revision_sha256().unwrap_or_default();
        let corner = state.tuner.corner;
        let include_pdk_libs = state.db.pdk.is_some();
        state.status_banner =
            match state
                .jobs
                .spawn(JobKind::Ams, bridge.wakeup.clone(), move || {
                    let result = rustschem_sim::RustSpiceAdapter::discover()
                        .and_then(|adapter| {
                            let opts = rustschem_sim::RustSpiceRunOptions {
                                corner,
                                include_pdk_libs,
                                ..Default::default()
                            };
                            adapter.run_deck(&deck_path, &work_dir, &opts, None)
                        })
                        .map(|res| Box::new(res.dataset))
                        .map_err(|e| e.to_string());
                    JobOutcome::Ams {
                        path,
                        revision,
                        result,
                    }
                }) {
                Ok(()) => "Running RustSpice (rf_extracted)…".into(),
                Err(e) => e,
            };
        return;
    }
    if let Some(sheet) = &state.mixed_sheet {
        let Some(path) = state.current_file.clone() else {
            return;
        };
        let Ok(revision) = sheet.revision_sha256() else {
            return;
        };
        let config = state.sim_config.clone();
        let req = rustschem_sim::SimRequest {
            backend: "auto".into(),
            work_dir: cross_probe_dir(state, "ams"),
            ..Default::default()
        };
        state.status_banner =
            match state
                .jobs
                .spawn(JobKind::Ams, bridge.wakeup.clone(), move || {
                    let result = SimulationBus::new()
                        .run_mixed(&path, &config, &req, &Default::default())
                        .map(|ds| Box::new(ds.analog))
                        .map_err(|e| e.to_string());
                    JobOutcome::Ams {
                        path,
                        revision,
                        result,
                    }
                }) {
                Ok(()) => "Running rusteda-ams…".into(),
                Err(e) => e,
            };
        return;
    }
    if state.tuner.params.is_empty() {
        state.tuner.populate_from_sheet(&state.db);
    }
    // Relative EM `source` / `ports` paths resolve against the sheet's own directory.
    if state.current_file.is_some() {
        state.tuner.set_sheet_path(state.current_file.as_deref());
    }
    let wake = bridge.wakeup_callback();
    state
        .tuner
        .trigger_async_run(&state.db, &state.symbols, wake);
    if state.tuner.status == TunerStatus::Running {
        state.status_banner = SIM_RUNNING_BANNER.to_owned();
        let em_blocks = em_block_count(&state.db);
        let em = if em_blocks == 0 {
            String::new()
        } else if state.tuner.with_em {
            format!(
                ", EM co-sim: {em_blocks} RustEMS block(s), cache {}",
                state.tuner.em_cache_dir().display()
            )
        } else {
            format!(", EM co-sim off: {em_blocks} EM block(s) use ideal models")
        };
        log(
            state,
            format!(
                "[sim] RustSpice run queued ({} tunable params{}{em})",
                state.tuner.params.len(),
                if state.db.pdk.is_some() {
                    ", PDK model libraries included"
                } else {
                    ""
                }
            ),
        );
    } else {
        let message = state
            .tuner
            .last_error
            .clone()
            .unwrap_or_else(|| "could not start the simulation worker".to_owned());
        state.status_banner = format!("Simulation failed: {}", summarize_message(&message, 160));
        log_error_lines(state, "[sim]", "RustSpice run not started", &message);
    }
}

fn run_auto_layout(state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let before = state.active_sheet().wires.len();
    match state.run_auto_layout() {
        Ok(()) => {
            bridge.fit_pending = true;
            bridge.rev_cache = None;
            let sheet = state.active_sheet();
            let msg = format!(
                "Auto-Layout: {} devices placed, {} wire segments (was {before})",
                sheet.instances.len(),
                sheet.wires.len()
            );
            state.status_banner.clone_from(&msg);
            log(state, format!("[layout] {msg}; undo with {CMD}+Z"));
        }
        Err(e) => {
            state.status_banner = format!("Auto-Layout failed: {e}");
            log(state, format!("[layout] failed: {e}"));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Dock tabs
// ---------------------------------------------------------------------------------------------

struct WorkbenchTabViewer<'a> {
    state: &'a mut WorkbenchState,
    bridge: &'a mut ViewportBridge,
}

impl TabViewer for WorkbenchTabViewer<'_> {
    type Tab = DockTab;

    fn id(&mut self, tab: &mut Self::Tab) -> egui::Id {
        egui::Id::unique(("rustschem-tab", *tab))
    }

    fn title(&mut self, tab: &mut Self::Tab) -> egui::WidgetText {
        match tab {
            DockTab::Erc => {
                let (e, w) = erc_counts(self.state);
                if e + w > 0 {
                    format!("ERC ({e}/{w})").into()
                } else {
                    "ERC".into()
                }
            }
            other => other.title().into(),
        }
    }

    fn is_closeable(&self, tab: &Self::Tab) -> bool {
        *tab != DockTab::Canvas
    }

    fn scroll_bars(&self, _tab: &Self::Tab) -> [bool; 2] {
        [false, false]
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut Self::Tab) {
        match tab {
            DockTab::Canvas => draw_canvas_tab(ui, self.state, self.bridge),
            DockTab::Symbols => draw_symbols_tab(ui, self.state, self.bridge),
            DockTab::Inspector => draw_inspector_tab(ui, self.state, self.bridge),
            DockTab::Hierarchy => draw_hierarchy_tab(ui, self.state, self.bridge),
            DockTab::Erc => draw_erc_tab(ui, self.state, self.bridge),
            DockTab::Tuner => draw_tuner_tab(ui, self.state, self.bridge),
            DockTab::Console => draw_console_tab(ui, self.state),
            DockTab::Plot => {
                let bridge = &mut *self.bridge;
                draw_plot_panel(ui, &mut bridge.plot_panel, self.state);
                if let Some(format) = bridge.plot_panel.pending_export.take() {
                    bridge.push_action(HostAction::PlotExportDialog(format));
                }
                if std::mem::take(&mut bridge.plot_panel.pending_load) {
                    bridge.push_action(HostAction::LoadDatasetDialog);
                }
            }
        }
    }
}

// ----- Canvas --------------------------------------------------------------------------------

fn grid_step(sheet: &SchematicDb) -> i64 {
    if sheet.grid_mgu > 0 {
        sheet.grid_mgu
    } else {
        GRID_STEP_MGU
    }
}

fn snap_coord(v: i64, step: i64) -> i64 {
    let r = v.rem_euclid(step);
    let base = v - r;
    if r.saturating_mul(2) >= step {
        base.saturating_add(step)
    } else {
        base
    }
}

fn snap_point(p: PointI64, step: i64) -> PointI64 {
    PointI64::new(snap_coord(p.x, step), snap_coord(p.y, step))
}

fn chebyshev(a: PointI64, b: PointI64) -> i64 {
    a.x.saturating_sub(b.x)
        .saturating_abs()
        .max(a.y.saturating_sub(b.y).saturating_abs())
}

fn hit_instance(state: &WorkbenchState, p: PointI64, tol: i64) -> Option<String> {
    let sheet = state.active_sheet();
    let mut best: Option<(u128, String)> = None;
    for (_, inst) in sheet.instances.iter() {
        if chebyshev(inst.origin, p) > HIT_PREFILTER_MGU {
            continue;
        }
        let Ok(Some(bbox)) = state.symbols.instance_body_bbox_world(sheet, inst) else {
            continue;
        };
        let Ok(hit_box) = bbox.expanded(tol) else {
            continue;
        };
        if hit_box.contains_point(p) {
            let area = bbox.width_u128().saturating_mul(bbox.height_u128());
            if best.as_ref().is_none_or(|(a, _)| area < *a) {
                best = Some((area, inst.refdes.clone()));
            }
        }
    }
    best.map(|(_, r)| r)
}

fn nearest_pin(state: &WorkbenchState, p: PointI64, radius: i64) -> Option<(String, PointI64)> {
    let sheet = state.active_sheet();
    let mut best: Option<(i64, String, PointI64)> = None;
    let mut consider = |d: i64, name: String, pos: PointI64| {
        if d <= radius && best.as_ref().is_none_or(|(bd, _, _)| d < *bd) {
            best = Some((d, name, pos));
        }
    };
    for (_, inst) in sheet.instances.iter() {
        if chebyshev(inst.origin, p) > HIT_PREFILTER_MGU.saturating_add(radius) {
            continue;
        }
        if let Ok(pins) = state.symbols.instance_pins_world(sheet, inst) {
            for (name, pos, _) in pins {
                consider(chebyshev(pos, p), format!("{}.{name}", inst.refdes), pos);
            }
        }
    }
    for (_, w) in sheet.wires.iter() {
        for end in [w.p0, w.p1] {
            if chebyshev(end, p) <= radius {
                let name = w.net_hint.clone().unwrap_or_else(|| "wire".to_owned());
                consider(chebyshev(end, p), name, end);
            }
        }
    }
    best.map(|(_, n, pos)| (n, pos))
}

fn segment_distance(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (cx, cy) = (a[0] + t * dx, a[1] + t * dy);
    ((p[0] - cx).powi(2) + (p[1] - cy).powi(2)).sqrt()
}

fn hit_wire_net(sheet: &SchematicDb, p: PointI64, tol: f64) -> Option<String> {
    let pf = [p.x as f64, p.y as f64];
    sheet
        .wires
        .iter()
        .filter(|(_, w)| {
            segment_distance(
                pf,
                [w.p0.x as f64, w.p0.y as f64],
                [w.p1.x as f64, w.p1.y as f64],
            ) <= tol
        })
        .find_map(|(_, w)| w.net_hint.clone())
}

/// Nearest wire segment (exact endpoints) within `tol` world units of `p`.
fn hit_wire_segment(sheet: &SchematicDb, p: PointI64, tol: f64) -> Option<(PointI64, PointI64)> {
    let pf = [p.x as f64, p.y as f64];
    sheet
        .wires
        .iter()
        .map(|(_, w)| {
            let d = segment_distance(
                pf,
                [w.p0.x as f64, w.p0.y as f64],
                [w.p1.x as f64, w.p1.y as f64],
            );
            (d, (w.p0, w.p1))
        })
        .filter(|(d, _)| *d <= tol)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, seg)| seg)
}

/// What a click-to-probe landed on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeHit {
    /// Device terminal -> current probe `i(refdes.pin)`.
    Pin { refdes: String, pin: String },
    /// Wire, net label, or port -> voltage probe `v(net)`.
    Net(String),
}

/// Probe hit test with Chebyshev / segment tolerance `tol` (`mgu`): device pins first, then
/// wires (the router's `net_hint`, else the connectivity-extracted net name), then labels and
/// ports.
fn probe_hit(state: &WorkbenchState, world: PointI64, tol: i64) -> Option<ProbeHit> {
    let sheet = state.active_sheet();
    let mut best_pin: Option<(i64, String, String)> = None;
    for (_, inst) in sheet.instances.iter() {
        if chebyshev(inst.origin, world) > HIT_PREFILTER_MGU.saturating_add(tol) {
            continue;
        }
        let Ok(pins) = state.symbols.instance_pins_world(sheet, inst) else {
            continue;
        };
        for (pin, pos, _) in pins {
            let d = chebyshev(pos, world);
            if d <= tol && best_pin.as_ref().is_none_or(|(bd, _, _)| d < *bd) {
                best_pin = Some((d, inst.refdes.clone(), pin));
            }
        }
    }
    if let Some((_, refdes, pin)) = best_pin {
        return Some(ProbeHit::Pin { refdes, pin });
    }

    let pf = [world.x as f64, world.y as f64];
    let wire = sheet
        .wires
        .iter()
        .enumerate()
        .map(|(idx, (_, w))| {
            let d = segment_distance(
                pf,
                [w.p0.x as f64, w.p0.y as f64],
                [w.p1.x as f64, w.p1.y as f64],
            );
            (idx, d, w.net_hint.clone())
        })
        .filter(|(_, d, _)| *d <= tol as f64)
        .min_by(|a, b| a.1.total_cmp(&b.1));
    if let Some((idx, _, hint)) = wire {
        if let Some(net) = hint.filter(|n| !n.is_empty()) {
            return Some(ProbeHit::Net(net));
        }
        if let Ok(graph) = extract_sheet_connectivity(sheet, &state.symbols) {
            if let Some(net) = graph.nets.values().find(|n| n.wire_indices.contains(&idx)) {
                let name = net
                    .explicit_names
                    .first()
                    .or_else(|| net.port_names.first())
                    .unwrap_or(&net.name);
                return Some(ProbeHit::Net(name.clone()));
            }
        }
    }

    sheet
        .labels
        .iter()
        .map(|(_, l)| (l.pos, &l.name))
        .chain(sheet.ports.iter().map(|(_, p)| (p.pos, &p.name)))
        .filter(|(pos, _)| chebyshev(*pos, world) <= tol)
        .min_by_key(|(pos, _)| chebyshev(*pos, world))
        .map(|(_, name)| ProbeHit::Net(name.clone()))
}

fn add_probe(plot: &mut PlotPanelState, hit: &ProbeHit) -> String {
    match hit {
        ProbeHit::Pin { refdes, pin } => {
            plot.add_current_probe(refdes, pin);
            format!("i({refdes}.{pin})")
        }
        ProbeHit::Net(net) => {
            plot.add_voltage_probe(net);
            format!("v({net})")
        }
    }
}

/// Result of a dataset-aware click-to-probe ([`probe_canvas_point_resolved`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeOutcome {
    /// Trace added to the Plot dock (`None` when nothing plottable could be probed).
    pub expr: Option<String>,
    /// Net the clicked wire / label / pin is on (when known).
    pub net: Option<String>,
    /// Console readout lines (`[probe] ...`): values, fallbacks, and why.
    pub notes: Vec<String>,
}

/// Pin names that denote the negative terminal of a two-terminal branch element.
fn is_negative_pin(pin: &str) -> bool {
    matches!(
        pin.to_ascii_lowercase().as_str(),
        "n" | "-" | "neg" | "minus" | "m" | "2" | "b"
    )
}

/// Voltage sources and inductors carry a simulator branch current `i(<refdes>)`.
fn is_branch_device(state: &WorkbenchState, refdes: &str) -> bool {
    if refdes.starts_with(['V', 'v', 'L', 'l']) {
        return true;
    }
    let sheet = state.active_sheet();
    sheet
        .find_instance(refdes)
        .and_then(|id| sheet.instances.get(id))
        .is_some_and(|inst| {
            let sym = inst.symbol.to_ascii_lowercase();
            ["vdc", "vsrc", "vsource", "vpulse", "vsin", "vac", "ind"]
                .iter()
                .any(|k| sym.contains(k))
        })
}

/// Schematic net of `refdes.pin` (connectivity graph, then the semantic `pin_nets` hint).
fn pin_net(state: &WorkbenchState, refdes: &str, pin: &str) -> Option<String> {
    let sheet = state.active_sheet();
    if let Ok(graph) = extract_sheet_connectivity(sheet, &state.symbols)
        && let Some(name) = graph.pin_to_net.get(&(refdes.to_owned(), pin.to_owned()))
    {
        let named = graph.nets.get(name).and_then(|n| {
            n.explicit_names
                .first()
                .or_else(|| n.port_names.first())
                .cloned()
        });
        return Some(named.unwrap_or_else(|| name.clone()));
    }
    let id = sheet.find_instance(refdes)?;
    sheet.instances.get(id)?.pin_nets.get(pin).cloned()
}

/// Operating-point voltage of `net` (case-insensitive node lookup).
fn op_node_voltage(state: &WorkbenchState, net: &str) -> Option<f64> {
    state.op_nodes.get(net).copied().or_else(|| {
        state
            .op_nodes
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(net))
            .map(|(_, v)| *v)
    })
}

/// Dataset plot block the Plot dock evaluates traces against.
fn probe_plot_index(ds: &SimDataset, plot: &PlotPanelState) -> Option<usize> {
    plot.selected_plot
        .filter(|i| *i < ds.plots.len())
        .or_else(|| select_plot_index(ds, plot.active_kind))
}

/// `true` when `expr` evaluates to a curve on block `index` of `ds`.
fn trace_available(ds: &SimDataset, index: Option<usize>, expr: &str) -> bool {
    let mut ctx = ExprContext::from_dataset(ds.clone());
    ctx.active_plot = index.unwrap_or(0);
    evaluate_with_fallback(expr, &ctx, &ExprEvalLimits::default()).is_ok()
}

/// DC value of `expr`: the operating-point block if there is one, else the first sample of
/// the transient (its `t = 0` operating point).
fn dc_value(ds: &SimDataset, expr: &str) -> Option<f64> {
    let order = [PlotDomain::Point, PlotDomain::Time, PlotDomain::Sweep];
    let mut ctx = ExprContext::from_dataset(ds.clone());
    let limits = ExprEvalLimits::default();
    for want in order {
        for (i, p) in ds.plots.iter().enumerate() {
            if plot_domain(p) != want {
                continue;
            }
            ctx.active_plot = i;
            match evaluate_with_fallback(expr, &ctx, &limits) {
                Ok(ExprValue::ScalarReal(v)) if v.is_finite() => return Some(v),
                Ok(ExprValue::VecReal { y, .. }) => {
                    if let Some(v) = y.first().filter(|v| v.is_finite()) {
                        return Some(*v);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Resolve a probe hit against the active dataset: branch currents of sources / inductors
/// become `i(V)` (pin `+`) or `-i(V)` (pin `-`), terminal currents the simulator did not save
/// fall back to the pin's net voltage `v(net)`, and every outcome is explained in `notes`.
fn resolve_probe(state: &WorkbenchState, plot: &PlotPanelState, hit: &ProbeHit) -> ProbeOutcome {
    let ds = state.last_dataset.as_ref();
    match hit {
        ProbeHit::Net(net) => {
            let mut notes = Vec::new();
            let v = op_node_voltage(state, net)
                .or_else(|| ds.and_then(|ds| dc_value(ds, &format!("v({net})"))));
            notes.push(format!("[probe] net {net}: {}", opt_eng(v, "V")));
            ProbeOutcome {
                expr: Some(format!("v({net})")),
                net: Some(net.clone()),
                notes,
            }
        }
        ProbeHit::Pin { refdes, pin } => {
            let net = pin_net(state, refdes, pin);
            let raw = format!("i({refdes}.{pin})");
            let Some(ds) = ds else {
                // Pre-simulation: keep the terminal-current probe; Run Sim makes it plottable.
                return ProbeOutcome {
                    expr: Some(raw),
                    net,
                    notes: Vec::new(),
                };
            };
            let index = probe_plot_index(ds, plot);
            let mut notes = Vec::new();
            let net_v = net.as_deref().and_then(|n| {
                op_node_voltage(state, n).or_else(|| dc_value(ds, &format!("v({n})")))
            });
            let net_note = net.as_deref().map_or_else(String::new, |n| {
                format!(", net {n} = {}", opt_eng(net_v, "V"))
            });
            if is_branch_device(state, refdes) {
                let branch = format!("i({refdes})");
                if trace_available(ds, index, &branch) {
                    let expr = if is_negative_pin(pin) {
                        format!("-{branch}")
                    } else {
                        branch
                    };
                    let i_dc = dc_value(ds, &expr);
                    notes.push(format!(
                        "[probe] {refdes}.{pin}: {expr} = {} (DC){net_note}",
                        opt_eng(i_dc, "A")
                    ));
                    return ProbeOutcome {
                        expr: Some(expr),
                        net,
                        notes,
                    };
                }
            } else if trace_available(ds, index, &raw) {
                let i_dc = dc_value(ds, &raw);
                notes.push(format!(
                    "[probe] {refdes}.{pin}: {raw} = {} (DC){net_note}",
                    opt_eng(i_dc, "A")
                ));
                return ProbeOutcome {
                    expr: Some(raw),
                    net,
                    notes,
                };
            }
            match &net {
                Some(n) => {
                    notes.push(format!(
                        "[probe] {raw} not saved by simulator; probing net voltage v({n}) = {}",
                        opt_eng(net_v, "V")
                    ));
                    ProbeOutcome {
                        expr: Some(format!("v({n})")),
                        net,
                        notes,
                    }
                }
                None => {
                    notes.push(format!(
                        "[probe] {raw} not saved by simulator and {refdes}.{pin} is unconnected"
                    ));
                    ProbeOutcome {
                        expr: None,
                        net,
                        notes,
                    }
                }
            }
        }
    }
}

/// Dataset-aware click-to-probe at `world_pt` (`mgu`, half-grid tolerance), as the Probe tool
/// does: a wire / label / port adds `v(net)`; a voltage-source or inductor pin adds its branch
/// current `i(V)` / `-i(V)`; a device terminal whose current the simulator did not save falls
/// back to the pin's net voltage. Before any simulation, pins keep `i(inst.pin)`. Returns
/// `None` when nothing probeable was hit.
pub fn probe_canvas_point_resolved(
    state: &WorkbenchState,
    plot: &mut PlotPanelState,
    world_pt: PointI64,
) -> Option<ProbeOutcome> {
    let hit = probe_hit(state, world_pt, GRID_STEP_MGU / 2)?;
    let outcome = resolve_probe(state, plot, &hit);
    if let Some(expr) = &outcome.expr {
        plot.add_expression(expr);
    }
    Some(outcome)
}

/// Click-to-probe at world point `world_pt` (`mgu`, half-grid tolerance): a device pin adds the
/// current probe `i(inst.pin)`, a wire / net label / port adds the voltage probe `v(net)` to the
/// Plot dock traces. Returns the probe expression, or `None` when nothing probeable was hit.
/// (Dataset-independent; the interactive Probe tool uses [`probe_canvas_point_resolved`].)
pub fn probe_canvas_point(
    state: &WorkbenchState,
    plot: &mut PlotPanelState,
    world_pt: PointI64,
) -> Option<String> {
    probe_canvas_point_with_tol(state, plot, world_pt, GRID_STEP_MGU / 2)
}

/// [`probe_canvas_point`] with an explicit hit tolerance (`mgu`).
pub fn probe_canvas_point_with_tol(
    state: &WorkbenchState,
    plot: &mut PlotPanelState,
    world_pt: PointI64,
    tol_mgu: i64,
) -> Option<String> {
    let hit = probe_hit(state, world_pt, tol_mgu.max(1))?;
    Some(add_probe(plot, &hit))
}

#[derive(Clone, Copy)]
struct CanvasMap {
    vp: Viewport,
    origin: Pos2,
    ppp: f32,
}

impl CanvasMap {
    fn to_screen(self, p: [f64; 2]) -> Pos2 {
        let q = self.vp.world_to_px(p);
        Pos2::new(
            self.origin.x + q[0] as f32 / self.ppp,
            self.origin.y + q[1] as f32 / self.ppp,
        )
    }

    fn pt(&self, p: PointI64) -> Pos2 {
        self.to_screen([p.x as f64, p.y as f64])
    }

    fn to_world(self, pos: Pos2) -> PointI64 {
        let w = self.vp.px_to_world([
            f64::from((pos.x - self.origin.x) * self.ppp),
            f64::from((pos.y - self.origin.y) * self.ppp),
        ]);
        PointI64::new(w[0].round() as i64, w[1].round() as i64)
    }

    /// Screen points per world `mgu`.
    fn scale(&self) -> f32 {
        (1.0 / (self.vp.mgu_per_px * f64::from(self.ppp))) as f32
    }

    fn rect(&self, r: RectI64) -> Rect {
        Rect::from_two_pos(
            self.pt(PointI64::new(r.min_x, r.min_y)),
            self.pt(PointI64::new(r.max_x, r.max_y)),
        )
    }
}

fn draw_canvas_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
    let ppp = ui.ctx().pixels_per_point().max(0.25);
    let w_px = ((rect.width() * ppp).round() as u32).max(1);
    let h_px = ((rect.height() * ppp).round() as u32).max(1);
    bridge.viewport_rect_px = Some([w_px, h_px]);
    bridge.canvas_rect = Some(rect);
    bridge.pixels_per_point = ppp;
    let (wf, hf) = (f64::from(w_px), f64::from(h_px));

    // Headless / no-GPU path: compile the display list here for the CPU vector fallback.
    if bridge.texture_id.is_none() {
        if let Err(e) = state.rebuild_display_list_if_dirty() {
            state.status_banner = format!("Render failed: {e}");
        }
    }
    if bridge.fit_pending {
        state.fit_view(wf, hf);
        bridge.fit_pending = false;
    }

    // ---- input: zoom / pan ----
    let hover = resp.hover_pos();
    if let Some(h) = hover {
        bridge.last_cursor_px = Some((
            f64::from((h.x - rect.min.x) * ppp),
            f64::from((h.y - rect.min.y) * ppp),
        ));
    }
    let cursor_px = bridge.last_cursor_px.unwrap_or((wf * 0.5, hf * 0.5));
    if resp.hovered() {
        let (scroll, zoom, mods) =
            ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.modifiers));
        if (zoom - 1.0).abs() > 1e-4 {
            state
                .camera
                .zoom_at_screen_px(f64::from(zoom), cursor_px.0, cursor_px.1, wf, hf);
            state.redraw_needed = true;
        } else if mods.shift && scroll != Vec2::ZERO {
            state
                .camera
                .pan_by_screen_px(f64::from(scroll.x * ppp), f64::from(scroll.y * ppp));
            state.redraw_needed = true;
        } else if scroll.y.abs() > 0.05 {
            let factor = (f64::from(scroll.y) * 0.003).exp();
            state
                .camera
                .zoom_at_screen_px(factor, cursor_px.0, cursor_px.1, wf, hf);
            state.redraw_needed = true;
        }
    }
    let pan_drag = resp.dragged_by(egui::PointerButton::Middle)
        || resp.dragged_by(egui::PointerButton::Secondary);
    if pan_drag {
        let d = resp.drag_delta();
        if d != Vec2::ZERO {
            state
                .camera
                .pan_by_screen_px(f64::from(d.x * ppp), f64::from(d.y * ppp));
            state.redraw_needed = true;
        }
    }

    let step = grid_step(state.active_sheet());
    let map_now = |state: &WorkbenchState| CanvasMap {
        vp: state.camera.to_viewport(w_px, h_px),
        origin: rect.min,
        ppp,
    };
    let map = map_now(state);
    let cursor_world = hover.map(|h| map.to_world(h));
    let tol_mgu = (6.0 * f64::from(ppp) * map.vp.mgu_per_px).round() as i64;
    let snap_radius = (14.0 * f64::from(ppp) * map.vp.mgu_per_px).round() as i64;
    let wire_mode = matches!(
        state.tool,
        ToolMode::Wire { .. } | ToolMode::Label { .. } | ToolMode::Port { .. }
    );
    let pin_snap = match (cursor_world, wire_mode) {
        (Some(c), true) => nearest_pin(state, c, snap_radius),
        _ => None,
    };
    let snapped = cursor_world.map(|c| {
        pin_snap
            .as_ref()
            .map_or_else(|| snap_point(c, step), |(_, p)| *p)
    });
    bridge.cursor_world = snapped;

    // ---- primary drag: rubber-band move (Select on an instance) or pan ----
    let shift_held = ui.input(|i| i.modifiers.shift);
    if resp.drag_started_by(egui::PointerButton::Primary) {
        bridge.drag_move = None;
        bridge.box_select = None;
        if matches!(state.tool, ToolMode::Select) {
            let start = resp.interact_pointer_pos().map(|p| map.to_world(p));
            if let Some(w) = start {
                if let Some(refdes) = hit_instance(state, w, tol_mgu) {
                    let anchor = snap_point(w, step);
                    // Dragging a member of a multi-selection moves the group.
                    if !state.selection().contains(&refdes) {
                        state.extra_selection.clear();
                        state.selected_refdes = Some(refdes.clone());
                    }
                    state.scene_dirty = true;
                    bridge.drag_move = Some(DragMove {
                        refdes,
                        anchor_world: anchor,
                        current_world: anchor,
                    });
                } else if shift_held {
                    bridge.box_select = Some((w, w));
                }
            }
        }
    }
    if resp.dragged_by(egui::PointerButton::Primary) {
        if let Some(drag) = bridge.drag_move.as_mut() {
            if let Some(s) = snapped {
                drag.current_world = s;
            }
        } else if let Some((_, current)) = bridge.box_select.as_mut() {
            if let Some(w) = cursor_world {
                *current = w;
            }
        } else if matches!(state.tool, ToolMode::Select | ToolMode::Probe) {
            let d = resp.drag_delta();
            state
                .camera
                .pan_by_screen_px(f64::from(d.x * ppp), f64::from(d.y * ppp));
        }
        state.redraw_needed = true;
    }
    if resp.drag_stopped_by(egui::PointerButton::Primary) {
        if let Some((a, b)) = bridge.box_select.take() {
            state.select_in_rect(RectI64::from_corners(a, b));
            bridge.param_owner = None;
        }
        if let Some(drag) = bridge.drag_move.take() {
            let delta = PointI64::new(
                drag.current_world.x.saturating_sub(drag.anchor_world.x),
                drag.current_world.y.saturating_sub(drag.anchor_world.y),
            );
            if delta != PointI64::ZERO {
                commit_move(state, bridge, &drag.refdes, delta);
            }
        }
    }

    // ---- clicks ----
    if resp.double_clicked() {
        match state.tool.clone() {
            ToolMode::Wire { .. } => {
                if let ToolMode::Wire { start, .. } = &mut state.tool {
                    *start = None;
                }
            }
            _ => {
                if let Some(refdes) = cursor_world.and_then(|w| hit_instance(state, w, tol_mgu)) {
                    let has_sub = {
                        let sheet = state.active_sheet();
                        sheet
                            .find_instance(&refdes)
                            .and_then(|id| sheet.instances.get(id))
                            .is_some_and(is_hierarchical)
                    };
                    if has_sub {
                        drill_down(state, bridge, &refdes);
                    }
                }
            }
        }
    } else if resp.clicked_by(egui::PointerButton::Primary) {
        if let (Some(world), Some(snap)) = (cursor_world, snapped) {
            if shift_held && matches!(state.tool, ToolMode::Select) {
                if let Some(refdes) = hit_instance(state, world, tol_mgu) {
                    state.toggle_selection(&refdes);
                    bridge.param_owner = None;
                    let n = state.selection().len();
                    state.status_banner = format!("{n} selected (Shift+click toggles)");
                }
            } else {
                handle_canvas_click(state, bridge, world, snap, tol_mgu);
            }
        }
    } else if resp.clicked_by(egui::PointerButton::Secondary) {
        match &mut state.tool {
            ToolMode::Wire { start, .. } => *start = None,
            ToolMode::Place { .. }
            | ToolMode::Move { .. }
            | ToolMode::Label { .. }
            | ToolMode::Port { .. } => state.tool = ToolMode::Select,
            _ => {}
        }
        state.redraw_needed = true;
    }
    if hover.is_some() && !matches!(state.tool, ToolMode::Select) {
        // Live previews follow the cursor.
        state.redraw_needed = true;
    }

    // ---- paint ----
    let map = map_now(state);
    let painter = ui.painter_at(rect);
    let bg = state
        .cached_display_list
        .as_ref()
        .map_or(pal.paper, |dl| rgba8_to_color32(dl.background));
    painter.rect_filled(rect, CornerRadius::ZERO, bg);
    match bridge.texture_id {
        Some(tex) => {
            painter.image(
                tex,
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            if let Some(dl) = state.cached_display_list.as_ref() {
                paint_display_list_fallback(&painter, dl, &map);
            }
        }
    }
    paint_canvas_overlays(
        &painter,
        state,
        bridge,
        &map,
        pin_snap.as_ref(),
        snapped,
        &pal,
    );

    // Empty-sheet onboarding hint (pure paint: never requests a redraw).
    if sheet_is_empty(state.active_sheet()) {
        let center = rect.center();
        painter.text(
            center - Vec2::new(0.0, 12.0),
            Align2::CENTER_CENTER,
            "Empty sheet",
            FontId::proportional(18.0),
            pal.ink_muted,
        );
        let mut job = egui::text::LayoutJob::simple_singleline(
            EMPTY_SHEET_HINT.to_owned(),
            FontId::proportional(13.0),
            pal.ink_muted,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - 32.0).max(40.0));
        let galley = painter.layout_job(job);
        painter.galley(
            Pos2::new(center.x - galley.size().x * 0.5, center.y + 6.0),
            galley,
            pal.ink_muted,
        );
    }

    // HUD pill (the coordinate part only when the cursor is over the canvas).
    let hud = match snapped {
        Some(p) => format!(
            "{}  |  {:.1}G, {:.1}G",
            tool_label(&state.tool),
            p.x as f64 / GRID_STEP_MGU as f64,
            p.y as f64 / GRID_STEP_MGU as f64
        ),
        None => tool_label(&state.tool),
    };
    let galley = painter.layout_no_wrap(hud, FontId::proportional(11.0), pal.ink);
    let hud_rect = Rect::from_min_size(
        rect.min + Vec2::new(8.0, 8.0),
        galley.size() + Vec2::new(12.0, 6.0),
    );
    painter.rect(
        hud_rect,
        CornerRadius::same(4),
        pal.surface.gamma_multiply(0.92),
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    painter.galley(hud_rect.min + Vec2::new(6.0, 3.0), galley, pal.ink);

    draw_connector_popover(
        ui,
        state,
        bridge,
        hud_rect.left_bottom() + Vec2::new(0.0, 6.0),
        &pal,
    );
}

fn sheet_is_empty(sheet: &SchematicDb) -> bool {
    sheet.instances.is_empty()
        && sheet.wires.is_empty()
        && sheet.labels.is_empty()
        && sheet.ports.is_empty()
        && sheet.annotations.is_empty()
}

const LABEL_KINDS: [(LabelKind, &str); 4] = [
    (LabelKind::Local, "Local"),
    (LabelKind::Global, "Global"),
    (LabelKind::Supply, "Supply"),
    (LabelKind::Ground, "Ground"),
];

const PORT_DIRECTIONS: [(PinDirection, &str); 3] = [
    (PinDirection::Input, "Input"),
    (PinDirection::Output, "Output"),
    (PinDirection::InOut, "InOut"),
];

/// Floating name editor for the Label / Port tools, anchored under the HUD.
fn draw_connector_popover(
    ui: &Ui,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    anchor: Pos2,
    pal: &UiPalette,
) {
    if !matches!(state.tool, ToolMode::Label { .. } | ToolMode::Port { .. }) {
        return;
    }
    let ctx = ui.ctx().clone();
    let focus = std::mem::take(&mut bridge.focus_connector_name);
    egui::Area::new(egui::Id::unique("rustschem-connector-popover"))
        .order(egui::Order::Foreground)
        .fixed_pos(anchor)
        .show(&ctx, |ui| {
            egui::Frame::popup(ui.style())
                .fill(pal.surface)
                .show(ui, |ui| {
                    ui.horizontal(|ui| match &mut state.tool {
                        ToolMode::Label { name, kind } => {
                            ui.label(RichText::new("Net label").strong().color(pal.ink));
                            name_field(ui, name, focus);
                            egui::ComboBox::from_id_salt("rustschem-label-kind")
                                .selected_text(
                                    LABEL_KINDS
                                        .iter()
                                        .find(|(k, _)| k == kind)
                                        .map_or("Local", |(_, t)| t),
                                )
                                .width(72.0)
                                .show_ui(ui, |ui| {
                                    for (k, text) in LABEL_KINDS {
                                        ui.selectable_value(kind, k, text);
                                    }
                                });
                        }
                        ToolMode::Port { name, direction } => {
                            ui.label(RichText::new("Port").strong().color(pal.ink));
                            name_field(ui, name, focus);
                            egui::ComboBox::from_id_salt("rustschem-port-direction")
                                .selected_text(
                                    PORT_DIRECTIONS
                                        .iter()
                                        .find(|(d, _)| d == direction)
                                        .map_or("InOut", |(_, t)| t),
                                )
                                .width(72.0)
                                .show_ui(ui, |ui| {
                                    for (d, text) in PORT_DIRECTIONS {
                                        ui.selectable_value(direction, d, text);
                                    }
                                });
                        }
                        _ => {}
                    });
                    ui.label(
                        RichText::new("Click a pin or wire to attach \u{b7} Esc done")
                            .small()
                            .color(pal.ink_muted),
                    );
                });
        });
}

fn name_field(ui: &mut Ui, name: &mut String, focus: bool) {
    let mut output = egui::TextEdit::singleline(name)
        .id_salt("rustschem-connector-name")
        .desired_width(110.0)
        .char_limit(64)
        .show(ui);
    if focus {
        output.response.request_focus();
        let all = egui::text::CCursorRange::two(
            egui::text::CCursor::new(0),
            egui::text::CCursor::new(name.chars().count()),
        );
        output.state.cursor.set_char_range(Some(all));
        output.state.store(ui.ctx(), output.response.id);
    }
}

fn is_hierarchical(inst: &InstanceRec) -> bool {
    inst.subsheet.is_some() || inst.symbol.starts_with("sheet:")
}

fn commit_move(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    refdes: &str,
    delta: PointI64,
) {
    match state.move_instance_rubber_band(refdes, delta) {
        Ok(()) => {
            bridge.rev_cache = None;
            log(
                state,
                format!(
                    "[edit] moved {refdes} by ({:.1}G, {:.1}G) with rubber-band wires",
                    delta.x as f64 / GRID_STEP_MGU as f64,
                    delta.y as f64 / GRID_STEP_MGU as f64
                ),
            );
        }
        Err(e) => state.status_banner = format!("Move failed: {e}"),
    }
}

fn handle_canvas_click(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    world: PointI64,
    snapped: PointI64,
    tol: i64,
) {
    state.redraw_needed = true;
    match state.tool.clone() {
        ToolMode::Select => {
            let hit = hit_instance(state, world, tol);
            let wire = if hit.is_none() {
                hit_wire_segment(state.active_sheet(), world, tol as f64)
            } else {
                None
            };
            state.selected_net = if hit.is_none() {
                hit_wire_net(state.active_sheet(), world, tol as f64)
            } else {
                None
            };
            if wire.is_some() && wire != state.selected_wire {
                let delete = state
                    .shortcut_hint(KeymapAction::DeleteSelection)
                    .unwrap_or_else(|| "Del".to_owned());
                state.status_banner = format!("Wire selected: press {delete} to delete it");
            }
            state.selected_wire = wire;
            if !state.extra_selection.is_empty() {
                state.extra_selection.clear();
                state.scene_dirty = true;
            }
            if hit != state.selected_refdes {
                state.selected_refdes = hit;
                state.scene_dirty = true;
            }
            if state.focus_bus.is_some()
                && (state.selected_refdes.is_some() || state.selected_net.is_some())
            {
                focus_layout(state);
            }
        }
        ToolMode::Label { name, kind } => match state.place_label(&name, snapped, kind) {
            Ok(name) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] net label {name}"));
                state.advance_connector_tool_name();
            }
            Err(e) => {
                state.status_banner = format!("Label failed: {e}");
                log(state, format!("[edit] label rejected: {e}"));
            }
        },
        ToolMode::Port { name, direction } => match state.place_port(&name, direction, snapped) {
            Ok(name) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] {direction:?} port {name}"));
                state.advance_connector_tool_name();
            }
            Err(e) => {
                state.status_banner = format!("Port failed: {e}");
                log(state, format!("[edit] port rejected: {e}"));
            }
        },
        ToolMode::Wire {
            start,
            elbow_flipped,
        } => match start {
            None => {
                state.tool = ToolMode::Wire {
                    start: Some(snapped),
                    elbow_flipped,
                };
            }
            Some(s) if s != snapped => match state.add_manhattan_wire(s, snapped, elbow_flipped) {
                Ok(n) => {
                    bridge.rev_cache = None;
                    state.tool = ToolMode::Wire {
                        start: Some(snapped),
                        elbow_flipped,
                    };
                    log(state, format!("[edit] wire: {n} segment(s)"));
                }
                Err(e) => state.status_banner = format!("Wire failed: {e}"),
            },
            Some(_) => {}
        },
        ToolMode::Place {
            symbol_id,
            transform,
        } => match state.place_symbol(&symbol_id, snapped, transform) {
            Ok(refdes) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] placed {refdes} ({symbol_id})"));
                state.selected_refdes = Some(refdes);
                state.scene_dirty = true;
            }
            Err(e) => state.status_banner = format!("Place failed: {e}"),
        },
        ToolMode::Move {
            refdes,
            anchor_world,
        } => {
            let delta = PointI64::new(
                snapped.x.saturating_sub(anchor_world.x),
                snapped.y.saturating_sub(anchor_world.y),
            );
            if delta != PointI64::ZERO {
                commit_move(state, bridge, &refdes, delta);
            }
            state.tool = ToolMode::Select;
        }
        ToolMode::Probe => {
            let hit = probe_hit(state, world, tol);
            if let Some(h) = &hit {
                let outcome = resolve_probe(state, &bridge.plot_panel, h);
                if let Some(expr) = &outcome.expr {
                    bridge.plot_panel.add_expression(expr);
                    state.status_banner = format!("Probe {expr} added to the Plot dock");
                    log(state, format!("[probe] + {expr} -> Plot"));
                }
                for note in outcome.notes {
                    log(state, note);
                }
            }
            let device = match &hit {
                Some(ProbeHit::Net(net)) => {
                    state.selected_net = Some(net.clone());
                    return;
                }
                Some(ProbeHit::Pin { refdes, .. }) => Some(refdes.clone()),
                None => hit_instance(state, world, tol),
            };
            let simulated = state.last_dataset.is_some() || !state.op_nodes.is_empty();
            let pin_hit = matches!(hit, Some(ProbeHit::Pin { .. }));
            if let Some(refdes) = device {
                if !state.op_devices.contains_key(&refdes) && simulated && pin_hit {
                    // The pin readout above already reported its current / net voltage.
                    state.selected_refdes = Some(refdes);
                    state.scene_dirty = true;
                    return;
                }
                let msg = state.op_devices.get(&refdes).map_or_else(
                    || {
                        if simulated {
                            format!(
                                "[probe] {refdes}: no transistor operating point (click a pin \
                                 for its current / net voltage)"
                            )
                        } else {
                            format!("[probe] {refdes}: no operating point yet (Run Sim)")
                        }
                    },
                    |m| {
                        format!(
                            "[probe] {refdes}: Vgs={} Vds={} Id={} gm={} region={}",
                            opt_eng(m.v_gs, "V"),
                            opt_eng(m.v_ds, "V"),
                            opt_eng(m.i_d, "A"),
                            opt_eng(m.gm, "S"),
                            m.region.as_deref().unwrap_or("-")
                        )
                    },
                );
                state.selected_refdes = Some(refdes);
                state.scene_dirty = true;
                log(state, msg);
            }
        }
    }
}

fn paint_display_list_fallback(painter: &egui::Painter, dl: &DisplayList, map: &CanvasMap) {
    let [x0, y0, x1, y1] = map.vp.visible_world_rect();
    let pad = 40.0 * map.vp.mgu_per_px;
    let visible =
        |p: [f64; 2]| p[0] >= x0 - pad && p[0] <= x1 + pad && p[1] >= y0 - pad && p[1] <= y1 + pad;
    let s = map.scale();
    let mut budget = FALLBACK_PRIMITIVE_BUDGET;
    for t in &dl.triangles {
        if budget == 0 {
            return;
        }
        if visible(t.a) || visible(t.b) || visible(t.c) {
            painter.add(Shape::convex_polygon(
                vec![map.to_screen(t.a), map.to_screen(t.b), map.to_screen(t.c)],
                rgba8_to_color32(t.color),
                Stroke::NONE,
            ));
            budget -= 1;
        }
    }
    for c in &dl.capsules {
        if budget == 0 {
            return;
        }
        if visible(c.p0) || visible(c.p1) {
            let width = (c.width_mgu as f32 * s).max(0.5);
            painter.line_segment(
                [map.to_screen(c.p0), map.to_screen(c.p1)],
                Stroke::new(width, rgba8_to_color32(c.color)),
            );
            budget -= 1;
        }
    }
    for c in &dl.circles {
        if budget == 0 {
            return;
        }
        if visible(c.center) {
            let r = (c.radius_mgu as f32 * s).max(0.5);
            let color = rgba8_to_color32(c.color);
            if c.filled {
                painter.circle_filled(map.to_screen(c.center), r, color);
            } else {
                painter.circle_stroke(
                    map.to_screen(c.center),
                    r,
                    Stroke::new((c.stroke_width_mgu as f32 * s).max(0.5), color),
                );
            }
            budget -= 1;
        }
    }
}

fn parse_hex_color(s: Option<&str>, fallback: Color32) -> Color32 {
    s.and_then(|s| Rgba8::from_hex(s).ok())
        .map_or(fallback, rgba8_to_color32)
}

fn paint_canvas_overlays(
    painter: &egui::Painter,
    state: &WorkbenchState,
    bridge: &ViewportBridge,
    map: &CanvasMap,
    pin_snap: Option<&(String, PointI64)>,
    snapped: Option<PointI64>,
    pal: &UiPalette,
) {
    let sheet = state.active_sheet();
    let accent = pal.accent;

    // Cross-probe highlights (`--watch-focus`, RustLayout-compatible payload).
    if let Some(focus) = &state.focus_state {
        if let Some([x0, y0, x1, y1]) = focus.bbox_dbu {
            let r = map.rect(RectI64::from_corners(
                PointI64::new(x0, y0),
                PointI64::new(x1, y1),
            ));
            painter.extend(Shape::dashed_line(
                &[
                    r.left_top(),
                    r.right_top(),
                    r.right_bottom(),
                    r.left_bottom(),
                    r.left_top(),
                ],
                Stroke::new(1.0, accent),
                6.0,
                4.0,
            ));
        }
        for h in &focus.highlights {
            let [x0, y0, x1, y1] = h.bbox_dbu;
            let r = map.rect(RectI64::from_corners(
                PointI64::new(x0, y0),
                PointI64::new(x1, y1),
            ));
            let c = parse_hex_color(h.color.as_deref(), pal.warning);
            painter.rect(
                r.expand(2.0),
                CornerRadius::same(3),
                c.gamma_multiply(0.12),
                Stroke::new(2.0, c),
                StrokeKind::Outside,
            );
            if !h.label.is_empty() {
                painter.text(
                    r.left_top() - Vec2::new(0.0, 3.0),
                    Align2::LEFT_BOTTOM,
                    &h.label,
                    FontId::proportional(11.0),
                    c,
                );
            }
        }
        if let Some(msg) = &focus.message {
            painter.text(
                painter.clip_rect().left_bottom() + Vec2::new(10.0, -10.0),
                Align2::LEFT_BOTTOM,
                msg,
                FontId::proportional(12.0),
                accent,
            );
        }
    }

    // LVS / SPEF cross-probe back-annotation.
    if let Some(overlay) = &bridge.cross_probe_overlay {
        paint_cross_probe_overlay(painter, state, overlay, map, pal);
    }

    // Selected net wires.
    if let Some(net) = &state.selected_net {
        for (_, w) in sheet.wires.iter() {
            if w.net_hint.as_deref() == Some(net.as_str()) {
                painter.line_segment(
                    [map.pt(w.p0), map.pt(w.p1)],
                    Stroke::new(4.0, accent.gamma_multiply(0.45)),
                );
            }
        }
    }

    // Selected wire segment.
    if let Some((p0, p1)) = state.selected_wire {
        painter.line_segment(
            [map.pt(p0), map.pt(p1)],
            Stroke::new(5.0, accent.gamma_multiply(0.55)),
        );
        for p in [p0, p1] {
            painter.rect_filled(
                Rect::from_center_size(map.pt(p), Vec2::splat(6.0)),
                CornerRadius::same(1),
                accent,
            );
        }
    }

    // Selection outline with corner handles.
    if let Some(refdes) = &state.selected_refdes {
        let inst = sheet
            .find_instance(refdes)
            .and_then(|id| sheet.instances.get(id));
        if let Some(inst) = inst {
            if let Ok(Some(bbox)) = state.symbols.instance_body_bbox_world(sheet, inst) {
                let r = map.rect(bbox).expand(4.0);
                painter.rect(
                    r,
                    CornerRadius::same(3),
                    pal.selection,
                    Stroke::new(1.5, accent),
                    StrokeKind::Outside,
                );
                for c in [
                    r.left_top(),
                    r.right_top(),
                    r.left_bottom(),
                    r.right_bottom(),
                ] {
                    painter.rect_filled(
                        Rect::from_center_size(c, Vec2::splat(5.0)),
                        CornerRadius::same(1),
                        accent,
                    );
                }
                painter.text(
                    r.right_top() + Vec2::new(4.0, 0.0),
                    Align2::LEFT_TOP,
                    refdes,
                    FontId::proportional(11.0),
                    accent,
                );
            }
        }
    }

    // Further members of a multi-selection: outline only.
    for refdes in &state.extra_selection {
        let inst = sheet
            .find_instance(refdes)
            .and_then(|id| sheet.instances.get(id));
        if let Some(Ok(Some(bbox))) = inst.map(|i| state.symbols.instance_body_bbox_world(sheet, i))
        {
            painter.rect(
                map.rect(bbox).expand(4.0),
                CornerRadius::same(3),
                pal.selection,
                Stroke::new(1.5, accent),
                StrokeKind::Outside,
            );
        }
    }
    // Shift+drag selection box.
    if let Some((a, b)) = bridge.box_select {
        let r = Rect::from_two_pos(map.pt(a), map.pt(b));
        painter.rect_filled(r, CornerRadius::ZERO, pal.selection);
        painter.extend(Shape::dashed_line(
            &[
                r.left_top(),
                r.right_top(),
                r.right_bottom(),
                r.left_bottom(),
                r.left_top(),
            ],
            Stroke::new(1.0, accent),
            4.0,
            3.0,
        ));
    }
    // Ghosts of the other group members while dragging a multi-selection.
    if let Some(drag) = bridge.drag_move.as_ref() {
        let offset = map.pt(drag.current_world) - map.pt(drag.anchor_world);
        for refdes in state.selection().iter().filter(|r| **r != drag.refdes) {
            let inst = sheet
                .find_instance(refdes)
                .and_then(|id| sheet.instances.get(id));
            if let Some(Ok(Some(bbox))) =
                inst.map(|i| state.symbols.instance_body_bbox_world(sheet, i))
            {
                let r = map.rect(bbox).translate(offset).expand(3.0);
                painter.extend(Shape::dashed_line(
                    &[
                        r.left_top(),
                        r.right_top(),
                        r.right_bottom(),
                        r.left_bottom(),
                        r.left_top(),
                    ],
                    Stroke::new(1.5, accent),
                    5.0,
                    3.0,
                ));
            }
        }
    }

    // Rubber-band drag / Move tool ghost.
    let ghost_move = bridge
        .drag_move
        .as_ref()
        .map(|d| (d.refdes.clone(), d.anchor_world, d.current_world))
        .or_else(|| match (&state.tool, snapped) {
            (
                ToolMode::Move {
                    refdes,
                    anchor_world,
                },
                Some(s),
            ) => Some((refdes.clone(), *anchor_world, s)),
            _ => None,
        });
    if let Some((refdes, anchor, cur)) = ghost_move {
        let inst = sheet
            .find_instance(&refdes)
            .and_then(|id| sheet.instances.get(id));
        if let Some(inst) = inst {
            if let Ok(Some(bbox)) = state.symbols.instance_body_bbox_world(sheet, inst) {
                let offset = map.pt(cur) - map.pt(anchor);
                let r = map.rect(bbox).translate(offset).expand(3.0);
                painter.extend(Shape::dashed_line(
                    &[
                        r.left_top(),
                        r.right_top(),
                        r.right_bottom(),
                        r.left_bottom(),
                        r.left_top(),
                    ],
                    Stroke::new(1.5, accent),
                    5.0,
                    3.0,
                ));
                painter.line_segment(
                    [map.pt(anchor), map.pt(cur)],
                    Stroke::new(1.0, accent.gamma_multiply(0.6)),
                );
            }
        }
    }

    // Tool previews.
    match (&state.tool, snapped) {
        (
            ToolMode::Wire {
                start: Some(s),
                elbow_flipped,
            },
            Some(cur),
        ) => {
            let elbow = if *elbow_flipped {
                PointI64::new(s.x, cur.y)
            } else {
                PointI64::new(cur.x, s.y)
            };
            painter.add(Shape::line(
                vec![map.pt(*s), map.pt(elbow), map.pt(cur)],
                Stroke::new(2.0, accent),
            ));
            painter.circle_filled(map.pt(*s), 3.0, accent);
        }
        (
            ToolMode::Place {
                symbol_id,
                transform,
            },
            Some(cur),
        ) => {
            if let Some(doc) = state.symbols.get(symbol_id) {
                let colors = GlyphColors {
                    ink: accent.gamma_multiply(0.85),
                    muted: accent.gamma_multiply(0.6),
                    accent,
                };
                paint_symbol_glyph(
                    painter,
                    doc,
                    None,
                    *transform,
                    cur,
                    &|p| map.to_screen(p),
                    map.scale(),
                    &colors,
                    true,
                );
            }
        }
        (ToolMode::Label { name, .. } | ToolMode::Port { name, .. }, Some(cur)) => {
            let c = map.pt(cur);
            painter.circle_filled(c, 3.0, accent);
            overlay_pill(painter, c, name, accent, pal);
        }
        _ => {}
    }

    // Pin-snap ring.
    if let Some((name, pos)) = pin_snap {
        let c = map.pt(*pos);
        painter.circle_stroke(c, 7.0, Stroke::new(2.0, pal.success));
        painter.circle_filled(c, 2.5, pal.success);
        painter.text(
            c + Vec2::new(9.0, -9.0),
            Align2::LEFT_BOTTOM,
            name,
            FontId::proportional(10.5),
            pal.success,
        );
    } else if let (
        ToolMode::Wire { .. } | ToolMode::Label { .. } | ToolMode::Port { .. },
        Some(cur),
    ) = (&state.tool, snapped)
    {
        let c = map.pt(cur);
        painter.line_segment(
            [c - Vec2::X * 6.0, c + Vec2::X * 6.0],
            Stroke::new(1.0, accent),
        );
        painter.line_segment(
            [c - Vec2::Y * 6.0, c + Vec2::Y * 6.0],
            Stroke::new(1.0, accent),
        );
    }
}

fn overlay_pill(painter: &egui::Painter, anchor: Pos2, text: &str, fg: Color32, pal: &UiPalette) {
    let galley = painter.layout_no_wrap(text.to_owned(), FontId::proportional(10.5), fg);
    let r = Rect::from_min_size(
        anchor + Vec2::new(8.0, -galley.size().y - 10.0),
        galley.size() + Vec2::new(8.0, 4.0),
    );
    painter.rect(
        r,
        CornerRadius::same(3),
        pal.surface.gamma_multiply(0.94),
        Stroke::new(1.0, fg),
        StrokeKind::Inside,
    );
    painter.galley(r.min + Vec2::new(4.0, 2.0), galley, fg);
}

/// Paint crimson LVS markers / SPEF info markers, net badges at their labels and ports, and
/// device badges at instance origins.
fn paint_cross_probe_overlay(
    painter: &egui::Painter,
    state: &WorkbenchState,
    overlay: &OverlayData,
    map: &CanvasMap,
    pal: &UiPalette,
) {
    let sheet = state.active_sheet();
    let crimson = Color32::from_rgb(0xC6, 0x28, 0x28);
    for (net, text) in &overlay.node_voltages {
        let anchors = sheet
            .labels
            .iter()
            .filter(|(_, l)| l.name.eq_ignore_ascii_case(net))
            .map(|(_, l)| l.pos)
            .chain(
                sheet
                    .ports
                    .iter()
                    .filter(|(_, p)| p.name.eq_ignore_ascii_case(net))
                    .map(|(_, p)| p.pos),
            )
            .take(4);
        let fg = if text.starts_with("LVS") {
            crimson
        } else {
            pal.info
        };
        for pos in anchors {
            overlay_pill(painter, map.pt(pos), &format!("{net}: {text}"), fg, pal);
        }
    }
    for (refdes, badge) in &overlay.device_ops {
        let inst = sheet
            .find_instance(refdes)
            .and_then(|id| sheet.instances.get(id));
        if let Some(inst) = inst {
            let fg = if badge.warning { crimson } else { pal.ink };
            overlay_pill(painter, map.pt(inst.origin), &badge.summary, fg, pal);
        }
    }
    for m in &overlay.erc_markers {
        let c = map.pt(m.pos);
        if m.is_error {
            painter.circle_stroke(c, 10.0, Stroke::new(2.5, crimson));
            painter.line_segment(
                [c + Vec2::new(-6.0, -6.0), c + Vec2::new(6.0, 6.0)],
                Stroke::new(2.0, crimson),
            );
            painter.line_segment(
                [c + Vec2::new(-6.0, 6.0), c + Vec2::new(6.0, -6.0)],
                Stroke::new(2.0, crimson),
            );
        } else {
            painter.add(Shape::convex_polygon(
                vec![
                    c + Vec2::new(0.0, -7.0),
                    c + Vec2::new(7.0, 0.0),
                    c + Vec2::new(0.0, 7.0),
                    c + Vec2::new(-7.0, 0.0),
                ],
                pal.info.gamma_multiply(0.35),
                Stroke::new(1.5, pal.info),
            ));
        }
        painter.text(
            c + Vec2::new(12.0, 4.0),
            Align2::LEFT_TOP,
            &m.code,
            FontId::proportional(10.5),
            if m.is_error { crimson } else { pal.info },
        );
    }
}

// ----- Symbol glyphs (live vector thumbnails) -------------------------------------------------

struct GlyphColors {
    ink: Color32,
    muted: Color32,
    accent: Color32,
}

fn role_style(role: StrokeRole, colors: &GlyphColors) -> (Color32, f32) {
    match role {
        StrokeRole::Device => (colors.ink, 1.60),
        StrokeRole::ChannelHeavy => (colors.ink, 1.90),
        StrokeRole::Auxiliary => (colors.ink, 1.00),
        StrokeRole::EmAccent => (colors.accent, 1.60),
        StrokeRole::Wire => (colors.ink, 1.25),
        StrokeRole::Bus => (colors.ink, 2.30),
        StrokeRole::TextPrimary => (colors.ink, 1.0),
        StrokeRole::TextParam => (colors.muted, 1.0),
    }
}

/// Paint a symbol's vector primitives through `to_screen` (world `[x, y]` in `mgu`).
fn paint_symbol_glyph(
    painter: &egui::Painter,
    doc: &SymbolDoc,
    variant: Option<&str>,
    transform: TransformD4,
    origin: PointI64,
    to_screen: &dyn Fn([f64; 2]) -> Pos2,
    pts_per_mgu: f32,
    colors: &GlyphColors,
    show_text: bool,
) {
    let Some(var) = SymbolLibrary::resolve_variant(doc, variant) else {
        return;
    };
    let tp = |p: PointI64| -> Pos2 {
        let q = transform.apply_point(p).unwrap_or(p);
        to_screen([q.x as f64 + origin.x as f64, q.y as f64 + origin.y as f64])
    };
    let width = |pt: f32| (pt * 1_000.0 * pts_per_mgu).clamp(0.7, 3.2);
    for prim in &var.primitives {
        match prim {
            SymbolPrimitive::Line {
                p0,
                p1,
                role,
                dashed,
            } => {
                let (c, w) = role_style(*role, colors);
                let stroke = Stroke::new(width(w), c);
                if *dashed {
                    painter.extend(Shape::dashed_line(&[tp(*p0), tp(*p1)], stroke, 3.0, 2.0));
                } else {
                    painter.line_segment([tp(*p0), tp(*p1)], stroke);
                }
            }
            SymbolPrimitive::Polyline {
                points,
                closed,
                filled,
                role,
                dashed,
            } => {
                if points.len() < 2 {
                    continue;
                }
                let (c, w) = role_style(*role, colors);
                let pts: Vec<Pos2> = points.iter().map(|p| tp(*p)).collect();
                let stroke = Stroke::new(width(w), c);
                if *filled {
                    painter.add(Shape::convex_polygon(pts, c, stroke));
                } else if *dashed {
                    let mut line = pts;
                    if *closed {
                        line.push(line[0]);
                    }
                    painter.extend(Shape::dashed_line(&line, stroke, 3.0, 2.0));
                } else if *closed {
                    painter.add(Shape::closed_line(pts, stroke));
                } else {
                    painter.add(Shape::line(pts, stroke));
                }
            }
            SymbolPrimitive::Circle {
                center,
                radius_mgu,
                filled,
                role,
            } => {
                let (c, w) = role_style(*role, colors);
                let r = (*radius_mgu as f32 * pts_per_mgu).max(0.8);
                if *filled {
                    painter.circle_filled(tp(*center), r, c);
                } else {
                    painter.circle_stroke(tp(*center), r, Stroke::new(width(w), c));
                }
            }
            SymbolPrimitive::Arc {
                center,
                radius_mgu,
                start_deg,
                sweep_deg,
                role,
            } => {
                let (c, w) = role_style(*role, colors);
                let segs = ((sweep_deg.abs() / 10.0).ceil() as usize).clamp(4, 72);
                let pts: Vec<Pos2> = (0..=segs)
                    .map(|i| {
                        let a = (start_deg + sweep_deg * i as f64 / segs as f64).to_radians();
                        tp(PointI64::new(
                            center.x + (*radius_mgu as f64 * a.cos()).round() as i64,
                            center.y + (*radius_mgu as f64 * a.sin()).round() as i64,
                        ))
                    })
                    .collect();
                painter.add(Shape::line(pts, Stroke::new(width(w), c)));
            }
            SymbolPrimitive::Rect {
                rect,
                filled,
                role,
                dashed,
            } => {
                let (c, w) = role_style(*role, colors);
                let corners = [
                    tp(PointI64::new(rect.min_x, rect.min_y)),
                    tp(PointI64::new(rect.max_x, rect.min_y)),
                    tp(PointI64::new(rect.max_x, rect.max_y)),
                    tp(PointI64::new(rect.min_x, rect.max_y)),
                ];
                let stroke = Stroke::new(width(w), c);
                if *filled {
                    painter.add(Shape::convex_polygon(corners.to_vec(), c, stroke));
                } else if *dashed {
                    let mut line = corners.to_vec();
                    line.push(corners[0]);
                    painter.extend(Shape::dashed_line(&line, stroke, 3.0, 2.0));
                } else {
                    painter.add(Shape::closed_line(corners.to_vec(), stroke));
                }
            }
            SymbolPrimitive::Text {
                pos,
                text,
                size_pt,
                role,
            } => {
                let px = (*size_pt as f32 * 1_000.0 * pts_per_mgu).clamp(0.0, 18.0);
                if show_text && px >= 6.0 {
                    let (c, _) = role_style(*role, colors);
                    painter.text(
                        tp(*pos),
                        Align2::CENTER_CENTER,
                        text,
                        FontId::proportional(px),
                        c,
                    );
                }
            }
        }
    }
    for pin in doc.pins.iter().chain(&var.extra_pins) {
        painter.circle_filled(tp(pin.pos), 1.6, colors.accent);
    }
}

fn symbol_extent(doc: &SymbolDoc) -> RectI64 {
    let var = SymbolLibrary::resolve_variant(doc, None);
    let mut r = var.map_or_else(|| RectI64::from_point(PointI64::ZERO), |v| v.body_bbox);
    for pin in doc
        .pins
        .iter()
        .chain(var.iter().flat_map(|v| v.extra_pins.iter()))
    {
        r = r.union(RectI64::from_point(pin.pos));
    }
    r
}

fn paint_symbol_thumbnail(painter: &egui::Painter, rect: Rect, doc: &SymbolDoc, pal: &UiPalette) {
    painter.rect(
        rect,
        CornerRadius::same(4),
        pal.paper,
        Stroke::new(1.0, pal.hairline),
        StrokeKind::Inside,
    );
    let ext = symbol_extent(doc);
    let (w, h) = (
        (ext.width_u128().max(1) as f64),
        (ext.height_u128().max(1) as f64),
    );
    let inner = rect.shrink(5.0);
    let s = (f64::from(inner.width()) / w).min(f64::from(inner.height()) / h);
    let cx = (ext.min_x as f64 + ext.max_x as f64) * 0.5;
    let cy = (ext.min_y as f64 + ext.max_y as f64) * 0.5;
    let center = inner.center();
    let to_screen = move |p: [f64; 2]| {
        Pos2::new(
            center.x + ((p[0] - cx) * s) as f32,
            center.y - ((p[1] - cy) * s) as f32,
        )
    };
    let colors = GlyphColors {
        ink: pal.ink,
        muted: pal.ink_muted,
        accent: pal.accent,
    };
    paint_symbol_glyph(
        &painter.with_clip_rect(rect),
        doc,
        None,
        TransformD4::R0,
        PointI64::ZERO,
        &to_screen,
        s as f32,
        &colors,
        false,
    );
}

fn symbol_in_category(doc: &SymbolDoc, filter: &str) -> bool {
    filter.is_empty() || doc.id.split(':').next() == Some(filter) || doc.category.contains(filter)
}

/// Symbol palette search: ranked fuzzy hits (or the full catalog for an empty query) within a
/// [`SYMBOL_CATEGORIES`] filter.
#[must_use]
pub fn search_symbols(
    state: &WorkbenchState,
    query: &str,
    category: &str,
    limit: usize,
) -> Vec<SymbolSearchHit> {
    let in_cat = |id: &str| {
        state
            .symbols
            .get(id)
            .is_some_and(|d| symbol_in_category(d, category))
    };
    let hit = |d: &SymbolDoc, score: i32| SymbolSearchHit {
        id: d.id.clone(),
        display_name: d.display_name.clone(),
        category: d.category.clone(),
        score,
    };
    let q = query.trim();
    if q.is_empty() {
        return state
            .symbols
            .list_ids()
            .into_iter()
            .filter_map(|id| state.symbols.get(id))
            .filter(|d| symbol_in_category(d, category))
            .take(limit)
            .map(|d| hit(d, 0))
            .collect();
    }
    let mut hits: Vec<SymbolSearchHit> = state
        .fuzzy_search_symbols(q, limit.saturating_mul(4).max(limit))
        .into_iter()
        .filter(|h| in_cat(&h.id))
        .take(limit)
        .collect();
    if hits.is_empty() {
        let ql = q.to_ascii_lowercase();
        hits = state
            .symbols
            .list_ids()
            .into_iter()
            .filter_map(|id| state.symbols.get(id))
            .filter(|d| symbol_in_category(d, category))
            .filter(|d| {
                d.id.to_ascii_lowercase().contains(&ql)
                    || d.display_name.to_ascii_lowercase().contains(&ql)
            })
            .take(limit)
            .map(|d| hit(d, 1))
            .collect();
    }
    hits
}

fn symbol_row(
    ui: &mut Ui,
    symbols: &SymbolLibrary,
    hit: &SymbolSearchHit,
    pal: &UiPalette,
    highlighted: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(120.0), 46.0),
        Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if highlighted || resp.hovered() {
            painter.rect_filled(
                rect,
                CornerRadius::same(4),
                if highlighted {
                    pal.selection
                } else {
                    pal.hover
                },
            );
        }
        let thumb = Rect::from_min_size(rect.min + Vec2::new(3.0, 3.0), Vec2::splat(40.0));
        if let Some(doc) = symbols.get(&hit.id) {
            paint_symbol_thumbnail(painter, thumb, doc, pal);
        }
        let text_x = thumb.max.x + 8.0;
        let max_w = (rect.max.x - text_x - 4.0).max(8.0);
        // Elide with `\u{2026}` inside the row instead of clipping at the panel edge.
        let line = |text: String, font: FontId, color: Color32, center_y: f32| {
            let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
            let galley = painter.layout_job(job);
            let pos = Pos2::new(text_x, center_y - galley.size().y * 0.5);
            painter.galley(pos, galley, color);
        };
        line(
            hit.display_name.clone(),
            FontId::proportional(13.0),
            pal.ink,
            rect.min.y + 13.0,
        );
        line(
            format!("{}  \u{b7}  {}", hit.id, hit.category),
            FontId::monospace(10.5),
            pal.ink_muted,
            rect.min.y + 31.0,
        );
    }
    resp.on_hover_text(format!("Place {} (click, then click on canvas)", hit.id))
}

fn enter_place_mode(state: &mut WorkbenchState, bridge: &mut ViewportBridge, symbol_id: &str) {
    state.tool = state.tool_for_symbol(symbol_id);
    state.quick_place_open = false;
    state.quick_place_query.clear();
    state.redraw_needed = true;
    state.status_banner = match &state.tool {
        ToolMode::Label { name, .. } => {
            bridge.focus_connector_name = true;
            format!("Net label `{name}`: type a name, then click a pin or wire (Esc done)")
        }
        ToolMode::Port { name, .. } => {
            bridge.focus_connector_name = true;
            format!("Port `{name}`: type a name, then click a pin or wire (Esc done)")
        }
        _ => format!("Place {symbol_id}: click to drop, R rotate, F flip, Esc done"),
    };
}

// ----- Symbols tab ---------------------------------------------------------------------------

fn draw_symbols_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    ui.add(
        egui::TextEdit::singleline(&mut bridge.symbol_query)
            .hint_text("Search: nmos, pmos, r, c, vdc, ihp:npn, ems:ind")
            .desired_width(f32::INFINITY),
    );
    ui.horizontal_wrapped(|ui| {
        for (i, (label, _)) in SYMBOL_CATEGORIES.iter().enumerate() {
            if ui
                .selectable_label(bridge.symbol_category == i, *label)
                .clicked()
            {
                bridge.symbol_category = i;
            }
        }
    });
    ui.separator();
    let category = SYMBOL_CATEGORIES
        .get(bridge.symbol_category)
        .map_or("", |c| c.1);
    let hits = search_symbols(state, &bridge.symbol_query, category, 400);
    ui.label(
        RichText::new(format!("{} symbols", hits.len()))
            .small()
            .color(pal.ink_muted),
    );
    let mut chosen = None;
    let placing = match &state.tool {
        ToolMode::Place { symbol_id, .. } => Some(symbol_id.clone()),
        _ => None,
    };
    egui::ScrollArea::vertical()
        .id_salt("rustschem-symbols-scroll")
        .auto_shrink([false, false])
        .show_rows(ui, 48.0, hits.len(), |ui, range| {
            for hit in &hits[range] {
                let active = placing.as_deref() == Some(hit.id.as_str());
                if symbol_row(ui, &state.symbols, hit, &pal, active).clicked() {
                    chosen = Some(hit.id.clone());
                }
                ui.add_space(2.0);
            }
        });
    if let Some(id) = chosen {
        enter_place_mode(state, bridge, &id);
        log(state, format!("[ui] place mode: {id}"));
    }
}

// ----- Inspector tab -------------------------------------------------------------------------

struct ParamRow {
    key: String,
    value: Option<String>,
    schema: Option<ParamSchema>,
}

fn draw_inspector_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    let selected = state.selected_refdes.clone().and_then(|r| {
        let sheet = state.active_sheet();
        let inst = sheet
            .find_instance(&r)
            .and_then(|id| sheet.instances.get(id))
            .cloned()?;
        let doc = state.symbols.resolve_instance(sheet, &inst);
        Some((inst, doc))
    });
    egui::ScrollArea::vertical()
        .id_salt("rustschem-inspector-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| match selected {
            Some((inst, doc)) => {
                draw_instance_inspector(ui, state, bridge, &inst, doc.as_ref(), &pal)
            }
            None => draw_sheet_inspector(ui, state, bridge, &pal),
        });
}

fn kv_grid(ui: &mut Ui, id: &str, rows: &[(&str, String)], pal: &UiPalette) {
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([12.0, 3.0])
        .striped(true)
        .show(ui, |ui| {
            for (k, v) in rows {
                ui.label(RichText::new(*k).color(pal.ink_muted));
                ui.label(RichText::new(v).color(pal.ink));
                ui.end_row();
            }
        });
}

fn draw_instance_inspector(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    inst: &InstanceRec,
    doc: Option<&SymbolDoc>,
    pal: &UiPalette,
) {
    ui.horizontal(|ui| {
        ui.heading(RichText::new(&inst.refdes).color(pal.ink));
        if let Some(doc) = doc {
            ui.label(RichText::new(&doc.display_name).color(pal.ink_muted));
        }
    });
    let mut rows = vec![
        ("Symbol", inst.symbol.clone()),
        (
            "Variant",
            inst.variant
                .clone()
                .or_else(|| doc.map(|d| d.default_variant.clone()))
                .unwrap_or_else(|| "-".to_owned()),
        ),
        (
            "Origin",
            format!(
                "({:.2}G, {:.2}G)",
                inst.origin.x as f64 / GRID_STEP_MGU as f64,
                inst.origin.y as f64 / GRID_STEP_MGU as f64
            ),
        ),
        ("Transform", format!("{:?}", inst.transform)),
    ];
    if let Some(sub) = inst
        .subsheet
        .as_deref()
        .or_else(|| inst.symbol.strip_prefix("sheet:"))
    {
        rows.push(("Subsheet", sub.to_owned()));
    }
    if !inst.pin_nets.is_empty() {
        rows.push((
            "Pin nets",
            inst.pin_nets
                .iter()
                .map(|(p, n)| format!("{p}={n}"))
                .collect::<Vec<_>>()
                .join("  "),
        ));
    }
    kv_grid(ui, "inspector-instance", &rows, pal);
    if is_hierarchical(inst)
        && ui
            .button(state.with_hint("Drill down", KeymapAction::DrillDown))
            .clicked()
    {
        let refdes = inst.refdes.clone();
        drill_down(state, bridge, &refdes);
        return;
    }

    if let Some(em) = &inst.em_block {
        ui.add_space(6.0);
        ui.label(
            RichText::new("EM block (RustEMS)")
                .strong()
                .color(pal.accent),
        );
        let mut em_rows = vec![
            ("Source", em.source.clone()),
            ("Stackup", em.stackup.clone()),
            ("Tier", em.tier.clone().unwrap_or_else(|| "auto".to_owned())),
        ];
        if let (Some(a), Some(b)) = (em.f_start_ghz, em.f_stop_ghz) {
            em_rows.push((
                "Sweep",
                format!("{a} - {b} GHz ({} pts)", em.points.unwrap_or(0)),
            ));
        }
        for (k, v) in &em.params {
            em_rows.push(("Geometry", format!("{k} = {v}")));
        }
        kv_grid(ui, "inspector-em", &em_rows, pal);
    }

    // ---- editable parameter table ----
    if bridge.param_owner.as_deref() != Some(inst.refdes.as_str()) {
        bridge.param_buffers = inst.params.clone();
        bridge.param_owner = Some(inst.refdes.clone());
    }
    let mut params: Vec<ParamRow> = doc
        .map(|d| {
            d.params
                .iter()
                .map(|s| ParamRow {
                    key: s.key.clone(),
                    value: inst.params.get(&s.key).cloned(),
                    schema: Some(s.clone()),
                })
                .collect()
        })
        .unwrap_or_default();
    for (k, v) in &inst.params {
        if !params.iter().any(|p| &p.key == k) {
            params.push(ParamRow {
                key: k.clone(),
                value: Some(v.clone()),
                schema: None,
            });
        }
    }
    ui.add_space(6.0);
    ui.label(RichText::new("Parameters").strong().color(pal.ink));
    let mut commits: Vec<(String, String)> = Vec::new();
    let buffers = &mut bridge.param_buffers;
    TableBuilder::new(ui)
        .id_salt("inspector-params")
        .striped(true)
        .resizable(false)
        .vscroll(false)
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::auto().at_least(56.0))
        .column(Column::remainder().at_least(90.0))
        .column(Column::auto().at_least(48.0))
        .header(20.0, |mut header| {
            header.col(|ui| {
                ui.label(RichText::new("Param").strong());
            });
            header.col(|ui| {
                ui.label(RichText::new("Value").strong());
            });
            header.col(|ui| {
                ui.label(RichText::new("Unit / default").strong());
            });
        })
        .body(|mut body| {
            for p in &params {
                body.row(24.0, |mut row| {
                    row.col(|ui| {
                        let label = ui.label(RichText::new(&p.key).monospace().color(pal.ink));
                        if let Some(desc) = p.schema.as_ref().and_then(|s| s.description.as_ref()) {
                            label.on_hover_text(desc);
                        }
                    });
                    row.col(|ui| {
                        let buf = buffers
                            .entry(p.key.clone())
                            .or_insert_with(|| p.value.clone().unwrap_or_default());
                        let hint = p
                            .schema
                            .as_ref()
                            .map(|s| s.default_value.clone())
                            .unwrap_or_default();
                        let resp = ui.add(
                            egui::TextEdit::singleline(buf)
                                .hint_text(hint)
                                .desired_width(f32::INFINITY),
                        );
                        let committed = resp.lost_focus()
                            || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
                        let current = p.value.clone().unwrap_or_default();
                        if committed && buf.trim() != current && !buf.trim().is_empty() {
                            commits.push((p.key.clone(), buf.trim().to_owned()));
                        }
                    });
                    row.col(|ui| {
                        let unit = p
                            .schema
                            .as_ref()
                            .map(|s| {
                                format!(
                                    "{} ({})",
                                    s.unit.clone().unwrap_or_default(),
                                    s.default_value
                                )
                            })
                            .unwrap_or_default();
                        ui.label(RichText::new(unit).small().color(pal.ink_muted));
                    });
                });
            }
        });
    for (key, value) in commits {
        let refdes = inst.refdes.clone();
        match state.edit_instance_param(&refdes, &key, &value) {
            Ok(()) => {
                bridge.param_owner = None;
                bridge.rev_cache = None;
                log(state, format!("[edit] {refdes}.{key} = {value}"));
            }
            Err(e) => {
                state.status_banner = format!("{refdes}.{key}: {e}");
                log(state, format!("[edit] {refdes}.{key} rejected: {e}"));
            }
        }
    }

    // ---- operating point ----
    let op = state.op_devices.get(&inst.refdes).cloned();
    ui.add_space(6.0);
    ui.label(RichText::new("Operating point").strong().color(pal.ink));
    match op {
        Some(m) => {
            let rows = [
                ("Vgs", opt_eng(m.v_gs, "V")),
                ("Vds", opt_eng(m.v_ds, "V")),
                ("Id", opt_eng(m.i_d, "A")),
                ("gm", opt_eng(m.gm, "S")),
                (
                    "gm/Id",
                    m.gm_over_id
                        .map_or_else(|| "-".to_owned(), |v| format!("{v:.2} /V")),
                ),
                ("region", m.region.clone().unwrap_or_else(|| "-".to_owned())),
            ];
            TableBuilder::new(ui)
                .id_salt("inspector-op")
                .striped(true)
                .vscroll(false)
                .column(Column::exact(64.0))
                .column(Column::remainder())
                .body(|mut body| {
                    for (k, v) in &rows {
                        body.row(18.0, |mut row| {
                            row.col(|ui| {
                                ui.label(RichText::new(*k).color(pal.ink_muted));
                            });
                            row.col(|ui| {
                                let warn = *k == "region"
                                    && !v.to_ascii_lowercase().contains("sat")
                                    && v != "-";
                                ui.label(RichText::new(v).monospace().color(if warn {
                                    pal.warning
                                } else {
                                    pal.ink
                                }));
                            });
                        });
                    }
                });
        }
        None => {
            ui.label(
                RichText::new("No operating point yet: press Run Sim (RustSpice).")
                    .color(pal.ink_muted),
            );
        }
    }

    let grads: Vec<_> = state
        .adjoint_gradients
        .iter()
        .filter(|g| adjoint_device_matches_refdes(&g.device, &inst.refdes))
        .cloned()
        .collect();
    if !grads.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new("Adjoint sensitivity").strong().color(pal.ink));
        for g in grads {
            ui.label(
                RichText::new(format!("d/d{} = {}", g.param, fmt_eng(g.gradient)))
                    .monospace()
                    .color(if g.gradient >= 0.0 {
                        pal.success
                    } else {
                        pal.warning
                    }),
            );
        }
    }
}

fn draw_sheet_inspector(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    pal: &UiPalette,
) {
    let sheet = state.active_sheet();
    ui.heading(RichText::new(&sheet.name).color(pal.ink));
    if let Some(desc) = &sheet.description {
        // Long descriptions collapse so the parameter table stays in view.
        if desc.chars().count() > 160 {
            egui::CollapsingHeader::new(RichText::new("Description").color(pal.ink_muted))
                .id_salt("inspector-sheet-description")
                .default_open(false)
                .show(ui, |ui| {
                    ui.label(RichText::new(desc).color(pal.ink_muted));
                });
        } else {
            ui.label(RichText::new(desc).color(pal.ink_muted));
        }
    }
    let rows = [
        ("PDK", sheet.pdk.clone().unwrap_or_else(|| "-".to_owned())),
        ("Grid", format!("{} mgu", sheet.grid_mgu)),
        ("Instances", sheet.instances.len().to_string()),
        ("Wires", sheet.wires.len().to_string()),
        ("Junctions", sheet.junctions.len().to_string()),
        ("Labels", sheet.labels.len().to_string()),
        ("Ports", sheet.ports.len().to_string()),
        ("Analyses", sheet.analyses.len().to_string()),
        ("Subsheets", sheet.subsheets.len().to_string()),
    ];
    kv_grid(ui, "inspector-sheet", &rows, pal);
    ui.add_space(6.0);
    ui.label(RichText::new("Sheet parameters").strong().color(pal.ink));

    // Re-seed the edit buffers whenever the sheet's params change (edit, undo, sheet switch).
    let params: Vec<(String, String)> = sheet
        .params
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let fp = {
        let mut h = DefaultHasher::new();
        (&state.hierarchy_stack, &params).hash(&mut h);
        h.finish()
    };
    if bridge.sheet_param_fp != Some(fp) {
        bridge.sheet_param_buffers = params.iter().cloned().collect();
        bridge.sheet_param_fp = Some(fp);
    }
    let mut commits: Vec<(String, String)> = Vec::new();
    let mut removals: Vec<String> = Vec::new();
    let mut add = false;
    // A middle `Grid` column only ever grows to last frame's width (its first frame starts at
    // `min_cell_size`), so `desired_width` alone left values like `0.13u` clipped at ~35 px.
    // Size the value box explicitly from the space left beside the widest key and the `x`.
    let key_w = params
        .iter()
        .map(|(k, _)| {
            ui.painter()
                .layout_no_wrap(
                    k.clone(),
                    egui::TextStyle::Monospace.resolve(ui.style()),
                    pal.ink,
                )
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    let value_w = sheet_param_value_width(ui.available_width(), key_w);
    let row_h = ui.spacing().interact_size.y;
    egui::Grid::new("inspector-sheet-params")
        .num_columns(3)
        .spacing([8.0, 3.0])
        .striped(true)
        .show(ui, |ui| {
            for (key, value) in &params {
                ui.label(RichText::new(key).monospace().color(pal.ink));
                let buf = bridge
                    .sheet_param_buffers
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
                let resp = ui.add_sized(
                    [value_w, row_h],
                    egui::TextEdit::singleline(buf).desired_width(value_w),
                );
                let committed = resp.lost_focus()
                    || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
                if committed && buf.trim() != value && !buf.trim().is_empty() {
                    commits.push((key.clone(), buf.trim().to_owned()));
                }
                if ui
                    .small_button("\u{d7}")
                    .on_hover_text(format!("Remove .param {key} (undoable)"))
                    .clicked()
                {
                    removals.push(key.clone());
                }
                ui.end_row();
            }
        });
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut bridge.new_param_key)
                .hint_text("name")
                .desired_width(68.0),
        );
        let value_resp = ui.add(
            egui::TextEdit::singleline(&mut bridge.new_param_value)
                .hint_text("value (e.g. 20u)")
                .desired_width(96.0),
        );
        let enter = value_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        add = ui
            .small_button("+ Add parameter")
            .on_hover_text("Add a sheet-level .param (undoable)")
            .clicked()
            || enter;
    });
    if params.is_empty() {
        ui.label(
            RichText::new("No .param definitions yet")
                .small()
                .color(pal.ink_muted),
        );
    }
    for (key, value) in commits {
        match state.set_sheet_param(&key, &value) {
            Ok(()) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] .param {key} = {value}"));
            }
            Err(e) => {
                bridge.sheet_param_fp = None;
                state.status_banner = format!(".param {key}: {e}");
                log(state, format!("[edit] .param {key} rejected: {e}"));
            }
        }
    }
    for key in removals {
        match state.remove_sheet_param(&key) {
            Ok(()) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] removed .param {key}"));
            }
            Err(e) => state.status_banner = format!(".param {key}: {e}"),
        }
    }
    if add {
        let (key, value) = (
            bridge.new_param_key.trim().to_owned(),
            bridge.new_param_value.trim().to_owned(),
        );
        if state.active_sheet().params.contains_key(&key) {
            state.status_banner = format!(".param {key} already exists; edit its value above");
        } else {
            match state.set_sheet_param(&key, &value) {
                Ok(()) => {
                    bridge.new_param_key.clear();
                    bridge.new_param_value.clear();
                    bridge.rev_cache = None;
                    log(state, format!("[edit] added .param {key} = {value}"));
                }
                Err(e) => {
                    state.status_banner = format!("Add parameter: {e}");
                    log(state, format!("[edit] add .param rejected: {e}"));
                }
            }
        }
    }
    simulation_setup_section(ui, state, bridge, pal);
    ui.add_space(4.0);
    ui.label(
        RichText::new("Select a device on the canvas to edit its parameters.")
            .small()
            .color(pal.ink_muted),
    );
}

const PDK_CHOICES: [(&str, Option<&str>); 4] = [
    ("None (ideal models)", None),
    ("IHP SG13G2", Some("ihp-sg13g2")),
    ("SkyWater SKY130A", Some("sky130A")),
    ("GF180MCU-D", Some("gf180mcuD")),
];

const CORNER_CHOICES: [ProcessCorner; 5] = [
    ProcessCorner::Tt,
    ProcessCorner::Ss,
    ProcessCorner::Ff,
    ProcessCorner::Sf,
    ProcessCorner::Fs,
];

const ANALYSIS_CHOICES: [(AnalysisKind, &str); 6] = [
    (AnalysisKind::Op, "OP (operating point)"),
    (AnalysisKind::Dc, "DC sweep"),
    (AnalysisKind::Ac, "AC small-signal"),
    (AnalysisKind::Tran, "Transient"),
    (AnalysisKind::Noise, "Noise"),
    (AnalysisKind::Sp, "S-parameters"),
];

fn analysis_kind_label(kind: AnalysisKind) -> &'static str {
    match kind {
        AnalysisKind::Op => "OP",
        AnalysisKind::Dc => "DC",
        AnalysisKind::Ac => "AC",
        AnalysisKind::Tran => "TRAN",
        AnalysisKind::Noise => "NOISE",
        AnalysisKind::Sp => "SP",
        AnalysisKind::Hb => "HB",
        AnalysisKind::Pss => "PSS",
        AnalysisKind::Sweep => "SWEEP",
        AnalysisKind::MonteCarlo => "MC",
    }
}

fn config_value_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Width of an Inspector `Sheet parameters` value box: everything left beside the key column
/// and the remove button, never narrower than `SHEET_PARAM_MIN_VALUE_W` (so `0.13u`, `500f`,
/// `1.25meg` stay fully visible) and never wider than a comfortable 160 pt.
#[must_use]
pub fn sheet_param_value_width(available: f32, key_w: f32) -> f32 {
    // Key column + two grid gaps (8 pt) + the `x` button (~22 pt) + stripe padding.
    let left = available - key_w - 2.0 * 8.0 - 22.0 - 6.0;
    if left.is_finite() {
        left.clamp(SHEET_PARAM_MIN_VALUE_W, 160.0)
    } else {
        SHEET_PARAM_MIN_VALUE_W
    }
}

/// Minimum width (pt) of an Inspector `Sheet parameters` value box.
pub const SHEET_PARAM_MIN_VALUE_W: f32 = 72.0;

/// Inspector "Simulation setup": sheet PDK, process corner, and one card per
/// analysis (enable, edit settings, remove) plus `+ Add analysis`. Every
/// sheet change is a single undoable edit.
fn simulation_setup_section(
    ui: &mut Ui,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    pal: &UiPalette,
) {
    ui.add_space(6.0);
    ui.label(RichText::new("Simulation setup").strong().color(pal.ink));
    let sheet_pdk = state.active_sheet().pdk.clone();
    let canonical_pdk = sheet_pdk
        .as_deref()
        .and_then(|p| PdkKind::parse(p).ok())
        .map(PdkKind::canonical_name);
    let mut pdk_choice: Option<Option<&str>> = None;
    let mut corner_choice: Option<ProcessCorner> = None;
    let mut em_toggle_changed: Option<bool> = None;
    let corner = state.tuner.corner;
    egui::Grid::new("inspector-sim-setup")
        .num_columns(2)
        .spacing([8.0, 3.0])
        .show(ui, |ui| {
            ui.label(RichText::new("PDK").color(pal.ink_muted));
            let shown = PDK_CHOICES
                .iter()
                .find(|(_, id)| *id == canonical_pdk)
                .map_or_else(
                    || sheet_pdk.clone().unwrap_or_else(|| "None".into()),
                    |(label, _)| (*label).to_owned(),
                );
            egui::ComboBox::from_id_salt("inspector-pdk")
                .selected_text(shown)
                .show_ui(ui, |ui| {
                    for (label, id) in PDK_CHOICES {
                        let selected = id == canonical_pdk;
                        if ui.selectable_label(selected, label).clicked() && !selected {
                            pdk_choice = Some(id);
                        }
                    }
                });
            ui.end_row();
            ui.label(RichText::new("Corner").color(pal.ink_muted));
            egui::ComboBox::from_id_salt("inspector-corner")
                .selected_text(corner.as_str().to_ascii_uppercase())
                .show_ui(ui, |ui| {
                    for c in CORNER_CHOICES {
                        if ui
                            .selectable_label(c == corner, c.as_str().to_ascii_uppercase())
                            .clicked()
                            && c != corner
                        {
                            corner_choice = Some(c);
                        }
                    }
                })
                .response
                .on_hover_text("Process corner of the PDK model libraries for Run Sim / Adjoint");
            ui.end_row();
            let em_blocks = em_block_count(&state.db);
            if em_blocks > 0 {
                ui.label(RichText::new("EM").color(pal.ink_muted));
                let before = state.tuner.with_em;
                ui.checkbox(&mut state.tuner.with_em, "EM Co-Sim")
                    .on_hover_text(format!(
                        "Run Sim extracts the {em_blocks} EM-backed block(s) with RustEMS \
                         (cached; Touchstone for .sp/.ac, passive Vector-Fit for .tran). \
                         Off: simulate the symbols' ideal models."
                    ));
                if state.tuner.with_em != before {
                    em_toggle_changed = Some(state.tuner.with_em);
                }
                ui.end_row();
            }
        });
    if let Some(on) = em_toggle_changed {
        state.status_banner = format!(
            "EM co-simulation {} (next Run Sim)",
            if on { "on" } else { "off" }
        );
        log(
            state,
            format!(
                "[sim] EM co-sim {} ({} RustEMS block(s))",
                if on { "on" } else { "off: ideal models" },
                em_block_count(&state.db)
            ),
        );
    }
    if let Some(choice) = pdk_choice {
        match state.set_sheet_pdk(choice) {
            Ok(()) => {
                bridge.rev_cache = None;
                log(
                    state,
                    format!("[edit] sheet PDK = {}", choice.unwrap_or("none")),
                );
            }
            Err(e) => state.status_banner = format!("PDK: {e}"),
        }
    }
    if let Some(c) = corner_choice {
        state.tuner.corner = c;
        state.status_banner = format!(
            "Corner {} (next Run Sim / Adjoint)",
            c.as_str().to_ascii_uppercase()
        );
        log(
            state,
            format!("[sim] corner = {}", c.as_str().to_ascii_uppercase()),
        );
    }

    ui.add_space(4.0);
    ui.label(RichText::new("Analyses").strong().color(pal.ink));
    let analyses: Vec<_> = state
        .active_sheet()
        .analyses
        .iter()
        .map(|(_, a)| a.clone())
        .collect();
    let fp = {
        let mut h = DefaultHasher::new();
        state.hierarchy_stack.hash(&mut h);
        for a in &analyses {
            (&a.id, a.enabled, serde_json::to_string(&a.config).ok()).hash(&mut h);
        }
        h.finish()
    };
    if bridge.analysis_fp != Some(fp) {
        bridge.analysis_buffers = analyses
            .iter()
            .flat_map(|a| {
                a.config
                    .iter()
                    .map(|(k, v)| (format!("{}\u{1f}{k}", a.id), config_value_text(v)))
            })
            .collect();
        bridge.analysis_fp = Some(fp);
    }
    let mut toggles: Vec<(String, bool)> = Vec::new();
    let mut commits: Vec<(String, String, String)> = Vec::new();
    let mut removals: Vec<String> = Vec::new();
    for a in &analyses {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let mut enabled = a.enabled;
                let title = RichText::new(format!("{}  {}", analysis_kind_label(a.kind), a.id))
                    .strong()
                    .color(if a.enabled { pal.ink } else { pal.ink_muted });
                if ui
                    .checkbox(&mut enabled, title)
                    .on_hover_text("Include this analysis in Run Sim (undoable)")
                    .changed()
                {
                    toggles.push((a.id.clone(), enabled));
                }
                if ui
                    .small_button("\u{d7}")
                    .on_hover_text(format!("Remove analysis {} (undoable)", a.id))
                    .clicked()
                {
                    removals.push(a.id.clone());
                }
            });
            egui::Grid::new(("inspector-analysis", a.id.as_str()))
                .num_columns(2)
                .spacing([8.0, 2.0])
                .show(ui, |ui| {
                    for (key, value) in &a.config {
                        ui.label(RichText::new(key).monospace().color(pal.ink_muted));
                        let current = config_value_text(value);
                        let buf = bridge
                            .analysis_buffers
                            .entry(format!("{}\u{1f}{key}", a.id))
                            .or_insert_with(|| current.clone());
                        let resp = ui
                            .add(egui::TextEdit::singleline(buf).desired_width(120.0))
                            .on_hover_text("Enter to apply; clear the value to remove the setting");
                        let committed = resp.lost_focus()
                            || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
                        if committed && buf.trim() != current {
                            commits.push((a.id.clone(), key.clone(), buf.trim().to_owned()));
                        }
                        ui.end_row();
                    }
                    let (new_key, new_value) =
                        bridge.analysis_new_setting.entry(a.id.clone()).or_default();
                    ui.add(
                        egui::TextEdit::singleline(new_key)
                            .hint_text("setting")
                            .desired_width(64.0),
                    );
                    ui.horizontal(|ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(new_value)
                                .hint_text("value")
                                .desired_width(84.0),
                        );
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if (ui.small_button("+").on_hover_text("Add setting").clicked() || enter)
                            && !new_key.trim().is_empty()
                        {
                            commits.push((
                                a.id.clone(),
                                new_key.trim().to_owned(),
                                new_value.trim().to_owned(),
                            ));
                            new_key.clear();
                            new_value.clear();
                        }
                    });
                    ui.end_row();
                });
        });
    }
    if analyses.is_empty() {
        ui.label(
            RichText::new("No analyses yet: add one to simulate this sheet")
                .small()
                .color(pal.ink_muted),
        );
    }
    let mut add_kind: Option<AnalysisKind> = None;
    egui::ComboBox::from_id_salt("inspector-add-analysis")
        .selected_text("+ Add analysis")
        .show_ui(ui, |ui| {
            for (kind, label) in ANALYSIS_CHOICES {
                if ui.selectable_label(false, label).clicked() {
                    add_kind = Some(kind);
                }
            }
        });
    for (id, enabled) in toggles {
        match state.set_analysis_enabled(&id, enabled) {
            Ok(()) => {
                bridge.rev_cache = None;
                let verb = if enabled { "enabled" } else { "disabled" };
                log(state, format!("[edit] analysis {id} {verb}"));
            }
            Err(e) => state.status_banner = format!("Analysis {id}: {e}"),
        }
    }
    for (id, key, value) in commits {
        match state.set_analysis_config(&id, &key, &value) {
            Ok(()) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] {id}.{key} = {value}"));
            }
            Err(e) => {
                bridge.analysis_fp = None;
                state.status_banner = format!("{id}.{key}: {e}");
                log(state, format!("[edit] {id}.{key} rejected: {e}"));
            }
        }
    }
    for id in removals {
        match state.remove_analysis(&id) {
            Ok(()) => {
                bridge.rev_cache = None;
                bridge.analysis_new_setting.remove(&id);
                log(state, format!("[edit] removed analysis {id}"));
            }
            Err(e) => state.status_banner = format!("Analysis {id}: {e}"),
        }
    }
    if let Some(kind) = add_kind {
        match state.add_analysis(kind) {
            Ok(id) => {
                bridge.rev_cache = None;
                log(state, format!("[edit] added analysis {id}"));
            }
            Err(e) => state.status_banner = format!("Add analysis: {e}"),
        }
    }
}

// ----- Hierarchy tab -------------------------------------------------------------------------

fn collect_hierarchy(
    sheet: &SchematicDb,
    root: &SchematicDb,
    depth: usize,
    out: &mut Vec<(usize, String, String, usize)>,
) {
    if depth > 12 || out.len() > 2_000 {
        return;
    }
    for (_, inst) in sheet.instances.iter() {
        let Some(sub) = inst
            .subsheet
            .as_deref()
            .or_else(|| inst.symbol.strip_prefix("sheet:"))
        else {
            continue;
        };
        let child = sheet.subsheets.get(sub).or_else(|| root.subsheets.get(sub));
        out.push((
            depth,
            inst.refdes.clone(),
            sub.to_owned(),
            child.map_or(0, |c| c.instances.len()),
        ));
        if let Some(child) = child {
            collect_hierarchy(child, root, depth + 1, out);
        }
    }
}

fn draw_hierarchy_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    let path = state.breadcrumb_path();
    ui.horizontal_wrapped(|ui| {
        for (i, name) in path.iter().enumerate() {
            if i > 0 {
                ui.label(RichText::new(">").color(pal.ink_muted));
            }
            ui.label(RichText::new(name).color(if i + 1 == path.len() {
                pal.accent
            } else {
                pal.ink
            }));
        }
    });
    ui.horizontal(|ui| {
        let up = state.with_hint("Up", KeymapAction::PopHierarchy);
        if ui
            .add_enabled(!state.hierarchy_stack.is_empty(), egui::Button::new(up))
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::PopHierarchy);
        }
        if ui
            .button(state.with_hint("Fit", KeymapAction::FitView))
            .clicked()
        {
            fit_view(state, bridge);
        }
    });
    ui.separator();

    let mut rows = Vec::new();
    collect_hierarchy(state.active_sheet(), &state.db, 0, &mut rows);
    let sheet = state.active_sheet();
    ui.label(
        RichText::new(format!(
            "{}  ·  {} devices, {} wires",
            sheet.name,
            sheet.instances.len(),
            sheet.wires.len()
        ))
        .strong()
        .color(pal.ink),
    );
    let mut drill = None;
    egui::ScrollArea::vertical()
        .id_salt("rustschem-hier-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if rows.is_empty() {
                ui.label(RichText::new("Flat sheet (no hierarchical blocks)").color(pal.ink_muted));
            }
            for (depth, refdes, sub, count) in &rows {
                ui.horizontal(|ui| {
                    ui.add_space(*depth as f32 * 14.0 + 4.0);
                    let selected = state.selected_refdes.as_deref() == Some(refdes.as_str());
                    let resp = ui
                        .selectable_label(
                            selected,
                            RichText::new(format!("{refdes}  ({sub}, {count} devices)"))
                                .color(pal.ink),
                        )
                        .on_hover_text("Click to select, double-click to drill down");
                    if *depth == 0 {
                        if resp.double_clicked() {
                            drill = Some(refdes.clone());
                        } else if resp.clicked() {
                            state.selected_refdes = Some(refdes.clone());
                            state.scene_dirty = true;
                        }
                    }
                });
            }
            let defs: Vec<_> = state
                .db
                .subsheets
                .iter()
                .map(|(k, v)| (k.clone(), v.instances.len()))
                .collect();
            if !defs.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Subsheet definitions")
                        .strong()
                        .color(pal.ink),
                );
                for (name, n) in defs {
                    ui.label(RichText::new(format!("{name}: {n} devices")).color(pal.ink_muted));
                }
            }
        });
    if let Some(refdes) = drill {
        drill_down(state, bridge, &refdes);
    }
}

// ----- ERC tab -------------------------------------------------------------------------------

fn severity_style(sev: Severity, pal: &UiPalette) -> (&'static str, Color32) {
    match sev {
        Severity::Error => ("Error", pal.error),
        Severity::Warning => ("Warning", pal.warning),
        Severity::Info => ("Info", pal.info),
    }
}

fn draw_erc_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    let (errors, warnings) = erc_counts(state);
    ui.horizontal(|ui| {
        if ui.button("Run ERC").clicked() {
            dispatch_action(state, bridge, KeymapAction::RunErc);
        }
        badge(
            ui,
            &format!("{errors} errors"),
            count_badge_fill(errors, pal.error, &pal),
            pal.on_accent,
        );
        badge(
            ui,
            &format!("{warnings} warnings"),
            count_badge_fill(warnings, pal.warning, &pal),
            pal.on_accent,
        );
        ui.label(
            RichText::new("12-rule live ERC · click a row to focus")
                .small()
                .color(pal.ink_muted),
        );
    });
    ui.separator();
    if state.erc_diagnostics.is_empty() {
        ui.label(RichText::new("No diagnostics. Run ERC to check the sheet.").color(pal.ink_muted));
        return;
    }
    let diags = state.erc_diagnostics.clone();
    let mut focus = None;
    TableBuilder::new(ui)
        .id_salt("erc-table")
        .striped(true)
        .sense(Sense::click())
        .auto_shrink([false, false])
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::exact(72.0))
        .column(Column::auto().at_least(150.0))
        .column(Column::remainder().at_least(160.0))
        .column(Column::auto().at_least(60.0))
        .column(Column::auto().at_least(90.0))
        .header(20.0, |mut h| {
            for title in ["Severity", "Code", "Message", "Refdes", "Location"] {
                h.col(|ui| {
                    ui.label(RichText::new(title).strong());
                });
            }
        })
        .body(|body| {
            body.rows(22.0, diags.len(), |mut row| {
                let d = &diags[row.index()];
                let (label, color) = severity_style(d.severity, &pal);
                row.col(|ui| badge(ui, label, color, pal.on_accent));
                row.col(|ui| {
                    ui.label(RichText::new(&d.code).monospace().color(pal.ink));
                });
                row.col(|ui| {
                    ui.label(RichText::new(&d.message).color(pal.ink));
                });
                row.col(|ui| {
                    ui.label(
                        RichText::new(
                            d.refdes
                                .clone()
                                .or_else(|| d.net.clone())
                                .unwrap_or_default(),
                        )
                        .color(pal.ink),
                    );
                });
                row.col(|ui| {
                    let loc = d.location.map_or_else(String::new, |p| {
                        format!(
                            "{:.1}G, {:.1}G",
                            p.x as f64 / GRID_STEP_MGU as f64,
                            p.y as f64 / GRID_STEP_MGU as f64
                        )
                    });
                    ui.label(RichText::new(loc).monospace().color(pal.ink_muted));
                });
                if row.response().clicked() {
                    focus = Some(row.index());
                }
            });
        });
    if let Some(i) = focus {
        let [w, h] = bridge.canvas_size_px();
        state.focus_diagnostic(i, f64::from(w), f64::from(h));
        if let Some(r) = diags.get(i).and_then(|d| d.refdes.clone()) {
            state.selected_refdes = Some(r);
            state.scene_dirty = true;
        }
        state.redraw_needed = true;
        log(
            state,
            format!("[erc] focus {}: {}", diags[i].code, diags[i].message),
        );
    }
}

// ----- Tuner tab -----------------------------------------------------------------------------

fn draw_tuner_tab(ui: &mut Ui, state: &mut WorkbenchState, bridge: &mut ViewportBridge) {
    let pal = state.theme.ui_palette();
    ui.horizontal_wrapped(|ui| {
        if ui
            .button("Refresh")
            .on_hover_text("Populate sliders from the sheet parameters and device sizes")
            .clicked()
        {
            state.tuner.populate_from_sheet(&state.db);
            log(
                state,
                format!("[tuner] {} parameters", state.tuner.params.len()),
            );
        }
        if ui
            .add_enabled(
                !state.tuner.params.is_empty(),
                egui::Button::new("Apply to Sheet"),
            )
            .on_hover_text("Write the slider values back into the sheet as one undoable edit")
            .clicked()
        {
            match state.apply_tuner_to_sheet() {
                Ok(0) => log(state, "[tuner] sheet already matches the sliders"),
                Ok(n) => {
                    bridge.param_owner = None;
                    bridge.rev_cache = None;
                    let undo = state
                        .shortcut_hint(KeymapAction::Undo)
                        .map_or_else(String::new, |h| format!(" (undo with {h})"));
                    log(
                        state,
                        format!("[tuner] applied {n} parameter(s) to the sheet{undo}"),
                    );
                }
                Err(e) => {
                    state.status_banner = format!("Apply to Sheet failed: {e}");
                    log(state, format!("[tuner] apply to sheet failed: {e}"));
                }
            }
        }
        if ui
            .add_enabled(
                state.tuner.status == TunerStatus::Running,
                egui::Button::new("Cancel"),
            )
            .clicked()
        {
            state.tuner.cancel_inflight();
        }
    });
    let (status, color) = match state.tuner.status {
        TunerStatus::Idle => ("Idle", pal.ink_muted),
        TunerStatus::Running => ("Running", pal.accent),
        TunerStatus::Cancelled => ("Cancelled", pal.warning),
        TunerStatus::Error => ("Error", pal.error),
    };
    ui.horizontal(|ui| {
        badge(ui, status, color, pal.on_accent);
        if state.tuner.runs_completed > 0 {
            ui.label(
                RichText::new(format!("run #{}", state.tuner.runs_completed))
                    .monospace()
                    .color(pal.ink_muted),
            );
        }
        if let Some(latest) = &state.tuner.latest {
            ui.label(
                RichText::new(format!("{} ms", latest.elapsed_ms))
                    .monospace()
                    .color(pal.ink),
            );
        }
    });
    if let Some(err) = &state.tuner.last_error {
        ui.label(RichText::new(summarize_message(err, 200)).color(pal.error))
            .on_hover_text(err.as_str());
    }
    ui.separator();

    let specs = state.tuner.params.clone();
    let mut changed = Vec::new();
    egui::ScrollArea::vertical()
        .id_salt("rustschem-tuner-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if specs.is_empty() {
                ui.label(
                    RichText::new("No tunable parameters. Populate from the sheet to begin.")
                        .color(pal.ink_muted),
                );
            }
            // Leave room for the SI readout and the `name [unit]` caption.
            ui.spacing_mut().slider_width = (ui.available_width() - 190.0).clamp(60.0, 260.0);
            for spec in &specs {
                let mut v = spec.current;
                if spec.min.is_finite() && spec.max.is_finite() && spec.min < spec.max {
                    let unit = spec.unit.clone();
                    let caption = if spec.unit.is_empty() {
                        spec.label.clone()
                    } else {
                        format!("{} [{}]", spec.label, spec.unit)
                    };
                    let resp = ui
                        .add(
                            egui::Slider::new(&mut v, spec.min..=spec.max)
                                .logarithmic(spec.log_scale && spec.min > 0.0)
                                .custom_formatter(move |x, _| format_si_unit(x, &unit))
                                .custom_parser(parse_si_input)
                                .text(caption),
                        )
                        .on_hover_text(format!(
                            "{}: {} .. {}",
                            spec.key,
                            format_si_unit(spec.min, &spec.unit),
                            format_si_unit(spec.max, &spec.unit)
                        ));
                    if resp.changed() {
                        changed.push((spec.key.clone(), v));
                    }
                } else {
                    ui.label(format!(
                        "{} = {}",
                        spec.label,
                        format_si_unit(spec.current, &spec.unit)
                    ));
                }
            }
            if let Some(latest) = &state.tuner.latest {
                if !latest.foms.is_empty() {
                    ui.add_space(6.0);
                    ui.label(RichText::new("Figures of merit").strong().color(pal.ink));
                    for (k, v) in latest.foms.iter().filter(|(k, _)| !is_internal_node(k)) {
                        ui.label(
                            RichText::new(format!("{k} = {}", format_si_unit(*v, "V")))
                                .monospace()
                                .color(pal.ink),
                        );
                    }
                }
            }
        });
    let mut any = false;
    for (key, v) in changed {
        any |= state.tuner.set_param_value(&key, v);
    }
    if any {
        let wake = bridge.wakeup_callback();
        state
            .tuner
            .trigger_async_run(&state.db, &state.symbols, wake);
        state.redraw_needed = true;
    }
}

// ----- Console tab ---------------------------------------------------------------------------

fn draw_console_tab(ui: &mut Ui, state: &mut WorkbenchState) {
    let pal = state.theme.ui_palette();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{} lines", state.console_lines.len()))
                .small()
                .color(pal.ink_muted),
        );
        if ui.small_button("Clear").clicked() {
            state.console_lines.clear();
        }
    });
    ui.separator();
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
    let n = state.console_lines.len();
    egui::ScrollArea::vertical()
        .id_salt("rustschem-console-scroll")
        .stick_to_bottom(true)
        .auto_shrink([false, false])
        .show_rows(ui, row_h, n, |ui, range| {
            for line in &state.console_lines[range] {
                let color = match console_line_level(line) {
                    ConsoleLevel::Error => pal.error,
                    ConsoleLevel::Warning => pal.warning,
                    ConsoleLevel::Success => pal.success,
                    ConsoleLevel::Info => pal.ink,
                };
                ui.label(RichText::new(line).monospace().color(color));
            }
        });
}

/// Severity of one Console line, used for coloring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleLevel {
    Info,
    Success,
    Warning,
    Error,
}

/// `true` when `text` contains `<n> <word>` / `<n> <word>s` with `n > 0`.
fn nonzero_count(text: &str, word: &str) -> bool {
    let tokens: Vec<&str> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    tokens.windows(2).any(|w| {
        (w[1] == word
            || w[1].strip_suffix('s') == Some(word)
            || w[1].strip_suffix("es") == Some(word))
            && w[0].parse::<u64>().is_ok_and(|n| n > 0)
    })
}

/// Classify a Console line by explicit markers (`failed`, `rejected`,
/// `error:`, non-zero `N errors`). Summaries such as `0 errors, 0 warnings`
/// are never treated as failures.
#[must_use]
pub fn console_line_level(line: &str) -> ConsoleLevel {
    let lower = line.to_ascii_lowercase();
    let explicit_error = [
        "failed",
        "rejected",
        "error:",
        "panicked",
        "stopped unexpectedly",
    ]
    .iter()
    .any(|m| lower.contains(m));
    if explicit_error || nonzero_count(&lower, "error") {
        return ConsoleLevel::Error;
    }
    if lower.contains("warning:")
        || nonzero_count(&lower, "warning")
        || nonzero_count(&lower, "mismatch")
        || lower.contains("discarded")
        || lower.contains("cancelled")
    {
        return ConsoleLevel::Warning;
    }
    if ["[sim]", "[tuner]", "[adjoint]", "[lvs]"]
        .iter()
        .any(|tag| line.starts_with(tag))
    {
        return ConsoleLevel::Success;
    }
    ConsoleLevel::Info
}

// ---------------------------------------------------------------------------------------------
// Modals
// ---------------------------------------------------------------------------------------------

fn draw_quick_place_modal(
    ctx: &egui::Context,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
) {
    if !state.quick_place_open {
        return;
    }
    let pal = state.theme.ui_palette();
    let mut open = true;
    let mut chosen = None;
    egui::Window::new("Quick Place")
        .id(egui::Id::unique("rustschem-quick-place"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_TOP, Vec2::new(0.0, 72.0))
        .default_width(460.0)
        .show(ctx, |ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.quick_place_query)
                    .hint_text("nmos, pmos, r, c, vdc, ihp:npn, ems:ind ...")
                    .desired_width(f32::INFINITY),
            );
            if !edit.has_focus() {
                edit.request_focus();
            }
            let (down, up, enter) = ui.input(|i| {
                (
                    i.key_pressed(Key::ArrowDown),
                    i.key_pressed(Key::ArrowUp),
                    i.key_pressed(Key::Enter),
                )
            });
            let hits = search_symbols(state, &state.quick_place_query, "", 9);
            if hits.is_empty() {
                bridge.quick_place_index = 0;
            } else {
                if down {
                    bridge.quick_place_index = (bridge.quick_place_index + 1) % hits.len();
                }
                if up {
                    bridge.quick_place_index =
                        (bridge.quick_place_index + hits.len() - 1) % hits.len();
                }
                bridge.quick_place_index = bridge.quick_place_index.min(hits.len() - 1);
            }
            ui.add_space(4.0);
            for (i, hit) in hits.iter().enumerate() {
                if symbol_row(ui, &state.symbols, hit, &pal, i == bridge.quick_place_index)
                    .clicked()
                {
                    chosen = Some(hit.id.clone());
                }
            }
            if enter && chosen.is_none() {
                chosen = hits.get(bridge.quick_place_index).map(|h| h.id.clone());
            }
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "Enter place  ·  Up/Down select  ·  R rotate  ·  F flip  ·  Esc close",
                )
                .small()
                .color(pal.ink_muted),
            );
        });
    if let Some(id) = chosen {
        enter_place_mode(state, bridge, &id);
        bridge.quick_place_index = 0;
        log(state, format!("[ui] quick-place: {id}"));
    } else if !open {
        state.quick_place_open = false;
    }
}

fn draw_credits_modal(ctx: &egui::Context, state: &mut WorkbenchState) {
    if !state.show_credits_modal {
        return;
    }
    let pal = state.theme.ui_palette();
    let mut open = true;
    let mut close = false;
    egui::Window::new("Credits & Acknowledgments")
        .id(egui::Id::unique("rustschem-credits"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .default_width(600.0)
        .show(ctx, |ui| {
            ui.label(
                RichText::new(format!("RustSchem {}", env!("CARGO_PKG_VERSION")))
                    .heading()
                    .color(pal.ink),
            );
            ui.add_space(4.0);
            for (title, body) in CREDITS {
                ui.label(RichText::new(title).strong().color(pal.accent));
                ui.label(RichText::new(body).color(pal.ink));
                ui.add_space(4.0);
            }
            ui.separator();
            if ui.button("Close").clicked() {
                close = true;
            }
        });
    if !open || close {
        state.show_credits_modal = false;
    }
}

// ---------------------------------------------------------------------------------------------
// Number formatting
// ---------------------------------------------------------------------------------------------

/// Engineering notation with SI prefix (`1.234 m`, `20.0 µ`).
#[must_use]
pub fn fmt_eng(v: f64) -> String {
    if !v.is_finite() {
        return format!("{v}");
    }
    let a = v.abs();
    let (scale, prefix) = if a < f64::MIN_POSITIVE {
        (1.0, "")
    } else if a >= 1e9 {
        (1e-9, "G")
    } else if a >= 1e6 {
        (1e-6, "M")
    } else if a >= 1e3 {
        (1e-3, "k")
    } else if a >= 1.0 {
        (1.0, "")
    } else if a >= 1e-3 {
        (1e3, "m")
    } else if a >= 1e-6 {
        (1e6, "\u{b5}")
    } else if a >= 1e-9 {
        (1e9, "n")
    } else if a >= 1e-12 {
        (1e12, "p")
    } else {
        (1e15, "f")
    };
    format!("{:.4} {prefix}", v * scale).trim_end().to_owned()
}

fn opt_eng(v: Option<f64>, unit: &str) -> String {
    v.map_or_else(|| "-".to_owned(), |v| format!("{}{unit}", fmt_eng(v)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapping_rounds_half_up_to_grid() {
        assert_eq!(snap_coord(14_999, 10_000), 10_000);
        assert_eq!(snap_coord(15_000, 10_000), 20_000);
        assert_eq!(snap_coord(-14_999, 10_000), -10_000);
        assert_eq!(snap_coord(-15_001, 10_000), -20_000);
    }

    #[test]
    fn engineering_format() {
        assert_eq!(fmt_eng(0.000_02), "20.0000 \u{b5}");
        assert_eq!(fmt_eng(1_500.0), "1.5000 k");
        assert_eq!(fmt_eng(0.0), "0.0000");
    }

    #[test]
    fn default_layout_contains_every_tab_once() {
        for dock in [default_dock_state(), all_tabs_dock_state()] {
            for tab in DockTab::ALL {
                assert_eq!(dock.iter_all_tabs().filter(|(_, t)| **t == tab).count(), 1);
            }
        }
    }
}
