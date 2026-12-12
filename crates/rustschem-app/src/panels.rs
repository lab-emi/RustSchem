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

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Key, Layout, Modifiers, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, TextureId, Ui, Vec2,
};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};
use egui_extras::{Column, TableBuilder};
use rustschem_core::{
    GRID_STEP_MGU, InstanceRec, ParamSchema, PointI64, RectI64, SchemResult, SchematicDb, Severity,
    StrokeRole, SymbolDoc, SymbolPrimitive, TransformD4,
};
use rustschem_layout::extract_sheet_connectivity;
use rustschem_render::{
    DisplayList, OverlayData, RenderOptions, Rgba8, Viewport, build_display_list, write_pdf_file,
    write_svg_file,
};
use rustschem_symbols::SymbolLibrary;

use crate::cross_probe::{
    build_spef_overlay_with, focus_for_schematic_item_with, infer_sheet_pdk, parse_spef_str,
    run_rustlvs_and_back_annotate, spef_badge_text, write_focus_file,
};
use crate::plot_panel::{PlotExportFormat, PlotPanelState, draw_plot_panel, load_dataset_file};
use crate::state::{KeymapAction, KeymapProfile, SymbolSearchHit, ToolMode, WorkbenchState};
use crate::theme::{UiPalette, UiThemePreset, apply_theme, dock_style, rgba8_to_color32};
use crate::tuner::TunerStatus;

/// Maximum retained console lines (oldest lines are dropped first).
const CONSOLE_CAPACITY: usize = 4_000;
/// Instances farther than this (Chebyshev, `mgu`) from the cursor are skipped by hit tests.
const HIT_PREFILTER_MGU: i64 = 120_000;
/// Upper bound on primitives painted by the CPU fallback canvas (no GPU texture available).
const FALLBACK_PRIMITIVE_BUDGET: usize = 60_000;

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
                .inner_margin(egui::Margin::symmetric(8, 4)),
        )
        .show(ui, |ui| draw_toolbar(ui, &ctx, state, bridge, dock));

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
}

/// Apply a completed background tuner / simulation result to the workbench.
///
/// Returns `true` when new results arrived (the caller should redraw).
pub fn poll_background(state: &mut WorkbenchState) -> bool {
    let Some(snapshot) = state.tuner.poll_result() else {
        return false;
    };
    state.op_nodes = snapshot.op_nodes.clone();
    state.op_devices = snapshot.op_devices.clone();
    let foms = snapshot
        .foms
        .iter()
        .take(4)
        .map(|(k, v)| format!("{k}={}", fmt_eng(*v)))
        .collect::<Vec<_>>()
        .join(", ");
    log(
        state,
        format!(
            "[sim] RustSpice OP #{} done in {} ms: {} nodes, {} devices{}{}",
            snapshot.generation,
            snapshot.elapsed_ms,
            snapshot.op_nodes.len(),
            snapshot.op_devices.len(),
            if foms.is_empty() { "" } else { "; " },
            foms
        ),
    );
    state.status_banner = format!(
        "Operating point updated ({} ms, run #{})",
        snapshot.elapsed_ms, snapshot.generation
    );
    state.scene_dirty = true;
    state.redraw_needed = true;
    true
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
                .add_filter("RustSchem sheet", &["rschem"])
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
        HostAction::LoadDatasetDialog => {
            let picked = titled("Load Simulation Dataset")
                .add_filter(
                    "Simulation data",
                    &["raw", "s1p", "s2p", "s3p", "s4p", "csv"],
                )
                .add_filter("All files", &["*"])
                .pick_file();
            if let Some(path) = picked {
                load_dataset(state, bridge, &path);
            }
        }
        HostAction::LvsLayoutDialog => {
            let picked = titled("RustLVS: Layout SPICE Netlist")
                .add_filter("SPICE netlist", &["spice", "sp", "cir", "cdl", "net"])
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

/// Working directory for cross-probe artifacts: `<sheet dir>/.work/rustschem/<leaf>`.
fn cross_probe_dir(state: &WorkbenchState, leaf: &str) -> PathBuf {
    dialog_start_dir(state)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".work")
        .join("rustschem")
        .join(leaf)
}

/// Run `RustLVS` against `layout` and paint the crimson `LVS_*` back-annotation.
pub fn run_lvs_overlay(state: &mut WorkbenchState, bridge: &mut ViewportBridge, layout: &Path) {
    let pdk = infer_sheet_pdk(state.active_sheet());
    let work = cross_probe_dir(state, "lvs");
    let result = run_rustlvs_and_back_annotate(
        state.active_sheet(),
        &state.symbols,
        layout,
        pdk,
        None,
        &work,
    );
    match result {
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
            state.redraw_needed = true;
        }
        Err(e) => {
            state.status_banner = format!("LVS failed: {e}");
            log(state, format!("[lvs] failed: {e}"));
        }
    }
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

/// Output path of the RustLayout cross-probe focus file
/// (`$RUSTSCHEM_LAYOUT_FOCUS`, else `<sheet dir>/.work/rustschem/cross_probe/layout_focus.json`).
#[must_use]
pub fn layout_focus_path(state: &WorkbenchState) -> PathBuf {
    std::env::var_os("RUSTSCHEM_LAYOUT_FOCUS")
        .filter(|v| !v.is_empty())
        .map_or_else(
            || cross_probe_dir(state, "cross_probe").join("layout_focus.json"),
            PathBuf::from,
        )
}

/// Write a RustLayout-compatible focus payload for the selected device and/or net.
pub fn focus_layout(state: &mut WorkbenchState) {
    let refdes = state.selected_refdes.clone();
    let net = state.selected_net.clone();
    if refdes.is_none() && net.is_none() {
        state.status_banner = "Focus Layout: select a device or a net first".to_owned();
        return;
    }
    let focus = focus_for_schematic_item_with(
        state.active_sheet(),
        &state.symbols,
        refdes.as_deref(),
        net.as_deref(),
    );
    let path = layout_focus_path(state);
    match write_focus_file(&path, &focus) {
        Ok(()) => {
            log(
                state,
                format!(
                    "[xprobe] RustLayout focus -> {} ({} highlights, layers {})",
                    path.display(),
                    focus.highlights.len(),
                    focus.layers.join(" ")
                ),
            );
            state.status_banner = focus
                .message
                .clone()
                .unwrap_or_else(|| "Layout focus written".to_owned());
            state.focus_state = Some(focus);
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

fn draw_toolbar(
    ui: &mut Ui,
    ctx: &egui::Context,
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    dock: &mut DockState<DockTab>,
) {
    let pal = state.theme.ui_palette();
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("RustSchem").strong().color(pal.ink));
        ui.separator();
        if ui
            .button("Open...")
            .on_hover_text(format!("Open a .rschem sheet ({CMD}+O)"))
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
        if ui
            .button("Save As...")
            .on_hover_text(format!("Save as ({CMD}+Shift+S)"))
            .clicked()
        {
            bridge.push_action(HostAction::SaveAsDialog);
        }
        if ui
            .button("Export SVG/PDF")
            .on_hover_text(format!("Publication vector export ({CMD}+E)"))
            .clicked()
        {
            bridge.push_action(HostAction::ExportDialog);
        }
        ui.separator();

        let tool_kind = ToolKind::of(&state.tool);
        if ui
            .selectable_label(tool_kind == ToolKind::Select, "Select (Esc)")
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::ToolSelect);
        }
        if ui
            .selectable_label(tool_kind == ToolKind::Wire, "Wire (W)")
            .on_hover_text("Smart Manhattan wiring with pin snap; Space flips the elbow")
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::ToolWire);
        }
        if ui
            .selectable_label(
                tool_kind == ToolKind::Place || state.quick_place_open,
                "Quick-Place (A)",
            )
            .on_hover_text(format!("Fuzzy symbol search (A or {CMD}+K)"))
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::QuickPlace);
        }
        if ui
            .selectable_label(tool_kind == ToolKind::Move, "Move (M)")
            .on_hover_text("Rubber-band move of the selected instance")
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::ToolMove);
        }
        if ui
            .button("Auto-Layout")
            .on_hover_text("Symmetry-aware Razavi placement + Manhattan A* routing (undoable)")
            .clicked()
        {
            run_auto_layout(state, bridge);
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
            .button("Focus Layout")
            .on_hover_text("Write a RustLayout cross-probe focus for the selected device / net")
            .clicked()
        {
            focus_layout(state);
        }
        if ui
            .button("LVS Overlay")
            .on_hover_text("Run RustLVS against a layout netlist and mark mismatches in crimson")
            .clicked()
        {
            bridge.push_action(HostAction::LvsLayoutDialog);
        }
        if ui
            .button("SPEF Overlay")
            .on_hover_text("Annotate RustRCX SPEF parasitics (Cpar / Rpar) per net")
            .clicked()
        {
            bridge.push_action(HostAction::SpefDialog);
        }
        if (bridge.cross_probe_overlay.is_some() || state.focus_state.is_some())
            && ui
                .small_button("Clear Cross-probe")
                .on_hover_text("Remove LVS / SPEF / layout-focus annotations")
                .clicked()
        {
            bridge.cross_probe_overlay = None;
            state.focus_state = None;
            state.redraw_needed = true;
        }
        ui.separator();

        if ui
            .button("Run ERC")
            .on_hover_text("Live 12-rule electrical rule check")
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::RunErc);
        }
        let running = state.tuner.status == TunerStatus::Running;
        if ui
            .add_enabled(!running, egui::Button::new("Run Sim (RustSpice)"))
            .on_hover_text("Asynchronous RustSpice operating point; the UI never blocks")
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::RunSim);
        }
        if running {
            ui.spinner();
        }
        if ui
            .toggle_value(&mut state.show_op_overlay, "OP Badges")
            .changed()
        {
            state.scene_dirty = true;
            state.redraw_needed = true;
        }
        if ui
            .toggle_value(&mut state.show_adjoint_overlay, "Adjoint")
            .changed()
        {
            state.scene_dirty = true;
            state.redraw_needed = true;
        }
        ui.separator();

        let mut theme = state.theme;
        egui::ComboBox::from_id_salt("rustschem-theme")
            .selected_text(theme.display_name())
            .width(140.0)
            .show_ui(ui, |ui| {
                for preset in UiThemePreset::ALL {
                    ui.selectable_value(&mut theme, preset, preset.display_name());
                }
            });
        if theme != state.theme {
            set_theme(ctx, state, bridge, theme);
        }

        let mut keymap = state.keymap;
        egui::ComboBox::from_id_salt("rustschem-keymap")
            .selected_text(keymap_label(keymap))
            .width(120.0)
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
        if ui
            .small_button("Reset Layout")
            .on_hover_text("Restore the default dock layout")
            .clicked()
        {
            *dock = default_dock_state();
        }
    });

    ui.add_space(2.0);
    ui.horizontal(|ui| {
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
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .button("Credits")
                .on_hover_text("Clean-room statement and acknowledgments")
                .clicked()
            {
                state.show_credits_modal = true;
            }
        });
    });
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
    Move,
    Probe,
}

impl ToolKind {
    fn of(tool: &ToolMode) -> Self {
        match tool {
            ToolMode::Select => Self::Select,
            ToolMode::Wire { .. } => Self::Wire,
            ToolMode::Place { .. } => Self::Place,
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
    }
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
        badge(ui, &format!("{errors} E"), pal.error, pal.on_accent);
        badge(ui, &format!("{warnings} W"), pal.warning, pal.on_accent);
        ui.separator();
        ui.label(small(state.status_banner.clone(), pal.ink));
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
    let mut toggle_quick_place = false;
    ctx.input_mut(|i| {
        if i.consume_key(cmd_shift, Key::S) {
            bridge.push_action(HostAction::SaveAsDialog);
        } else if i.consume_key(cmd, Key::S) {
            bridge.push_action(HostAction::Save);
        } else if i.consume_key(cmd, Key::O) {
            bridge.push_action(HostAction::OpenDialog);
        } else if i.consume_key(cmd, Key::E) {
            bridge.push_action(HostAction::ExportDialog);
        } else if i.consume_key(cmd, Key::Q) {
            bridge.push_action(HostAction::Quit);
        } else if i.consume_key(cmd, Key::K) {
            toggle_quick_place = true;
        }
    });
    if toggle_quick_place {
        state.quick_place_open = !state.quick_place_open;
        state.quick_place_query.clear();
        bridge.quick_place_index = 0;
        state.redraw_needed = true;
    }

    if ctx.egui_wants_keyboard_input() {
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            state.quick_place_open = false;
            state.show_credits_modal = false;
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
            state.quick_place_query.clear();
            bridge.quick_place_index = 0;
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
    if state.tuner.params.is_empty() {
        state.tuner.populate_from_sheet(&state.db);
    }
    let wake = bridge.wakeup_callback();
    state
        .tuner
        .trigger_async_run(&state.db, &state.symbols, wake);
    state.status_banner = "RustSpice operating point running in the background...".to_owned();
    log(
        state,
        format!(
            "[sim] RustSpice OP run #{} queued ({} tunable params)",
            state.tuner.generation,
            state.tuner.params.len()
        ),
    );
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

/// Click-to-probe at world point `world_pt` (`mgu`, half-grid tolerance): a device pin adds the
/// current probe `i(inst.pin)`, a wire / net label / port adds the voltage probe `v(net)` to the
/// Plot dock traces. Returns the probe expression, or `None` when nothing probeable was hit.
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
    let wire_mode = matches!(state.tool, ToolMode::Wire { .. });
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
    if resp.drag_started_by(egui::PointerButton::Primary) {
        bridge.drag_move = None;
        if matches!(state.tool, ToolMode::Select) {
            let start = resp.interact_pointer_pos().map(|p| map.to_world(p));
            if let Some(w) = start {
                if let Some(refdes) = hit_instance(state, w, tol_mgu) {
                    let anchor = snap_point(w, step);
                    state.selected_refdes = Some(refdes.clone());
                    state.scene_dirty = true;
                    bridge.drag_move = Some(DragMove {
                        refdes,
                        anchor_world: anchor,
                        current_world: anchor,
                    });
                }
            }
        }
    }
    if resp.dragged_by(egui::PointerButton::Primary) {
        if let Some(drag) = bridge.drag_move.as_mut() {
            if let Some(s) = snapped {
                drag.current_world = s;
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
            handle_canvas_click(state, bridge, world, snap, tol_mgu);
        }
    } else if resp.clicked_by(egui::PointerButton::Secondary) {
        match &mut state.tool {
            ToolMode::Wire { start, .. } => *start = None,
            ToolMode::Place { .. } | ToolMode::Move { .. } => state.tool = ToolMode::Select,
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

    // HUD pill
    let hud = format!(
        "{}  |  {}",
        tool_label(&state.tool),
        snapped.map_or_else(String::new, |p| format!(
            "{:.1}G, {:.1}G",
            p.x as f64 / GRID_STEP_MGU as f64,
            p.y as f64 / GRID_STEP_MGU as f64
        ))
    );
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
            state.selected_net = if hit.is_none() {
                hit_wire_net(state.active_sheet(), world, tol as f64)
            } else {
                None
            };
            if hit != state.selected_refdes {
                state.selected_refdes = hit;
                state.scene_dirty = true;
            }
        }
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
                let expr = add_probe(&mut bridge.plot_panel, h);
                state.status_banner = format!("Probe {expr} added to the Plot dock");
                log(state, format!("[probe] + {expr} -> Plot"));
            }
            let device = match &hit {
                Some(ProbeHit::Net(net)) => {
                    let v = state.op_nodes.get(net).copied();
                    log(state, format!("[probe] net {net}: {}", opt_eng(v, "V")));
                    state.selected_net = Some(net.clone());
                    return;
                }
                Some(ProbeHit::Pin { refdes, .. }) => Some(refdes.clone()),
                None => hit_instance(state, world, tol),
            };
            if let Some(refdes) = device {
                let msg = state.op_devices.get(&refdes).map_or_else(
                    || format!("[probe] {refdes}: no operating point yet (Run Sim)"),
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
    } else if let (ToolMode::Wire { .. }, Some(cur)) = (&state.tool, snapped) {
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
        painter.text(
            Pos2::new(text_x, rect.min.y + 13.0),
            Align2::LEFT_CENTER,
            &hit.display_name,
            FontId::proportional(13.0),
            pal.ink,
        );
        painter.text(
            Pos2::new(text_x, rect.min.y + 31.0),
            Align2::LEFT_CENTER,
            format!("{}  ·  {}", hit.id, hit.category),
            FontId::monospace(10.5),
            pal.ink_muted,
        );
    }
    resp.on_hover_text(format!("Place {} (click, then click on canvas)", hit.id))
}

fn enter_place_mode(state: &mut WorkbenchState, symbol_id: &str) {
    state.tool = ToolMode::Place {
        symbol_id: symbol_id.to_owned(),
        transform: TransformD4::R0,
    };
    state.quick_place_open = false;
    state.quick_place_query.clear();
    state.redraw_needed = true;
    state.status_banner = format!("Place {symbol_id}: click to drop, R rotate, F flip, Esc done");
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
        enter_place_mode(state, &id);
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
            None => draw_sheet_inspector(ui, state, &pal),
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
    if is_hierarchical(inst) && ui.button("Drill down (Enter)").clicked() {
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
        .filter(|g| g.device.eq_ignore_ascii_case(&inst.refdes))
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

fn draw_sheet_inspector(ui: &mut Ui, state: &WorkbenchState, pal: &UiPalette) {
    let sheet = state.active_sheet();
    ui.heading(RichText::new(&sheet.name).color(pal.ink));
    if let Some(desc) = &sheet.description {
        ui.label(RichText::new(desc).color(pal.ink_muted));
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
    if sheet.params.is_empty() {
        ui.label(RichText::new("No .param definitions").color(pal.ink_muted));
        return;
    }
    TableBuilder::new(ui)
        .id_salt("inspector-sheet-params")
        .striped(true)
        .vscroll(false)
        .column(Column::auto().at_least(70.0))
        .column(Column::remainder())
        .header(20.0, |mut h| {
            h.col(|ui| {
                ui.label(RichText::new("Name").strong());
            });
            h.col(|ui| {
                ui.label(RichText::new("Value").strong());
            });
        })
        .body(|mut body| {
            for (k, v) in &sheet.params {
                body.row(18.0, |mut row| {
                    row.col(|ui| {
                        ui.label(RichText::new(k).monospace().color(pal.ink));
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(v).monospace().color(pal.ink));
                    });
                });
            }
        });
    ui.add_space(4.0);
    ui.label(
        RichText::new("Select a device on the canvas to edit its parameters.")
            .small()
            .color(pal.ink_muted),
    );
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
        if ui
            .add_enabled(
                !state.hierarchy_stack.is_empty(),
                egui::Button::new("Up (Esc)"),
            )
            .clicked()
        {
            dispatch_action(state, bridge, KeymapAction::PopHierarchy);
        }
        if ui.button("Fit (F)").clicked() {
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
        badge(ui, &format!("{errors} errors"), pal.error, pal.on_accent);
        badge(
            ui,
            &format!("{warnings} warnings"),
            pal.warning,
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
    ui.horizontal(|ui| {
        if ui
            .button("Populate from sheet")
            .on_hover_text("Create sliders for the sheet parameters and device sizes")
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
        ui.label(
            RichText::new(format!("run #{}", state.tuner.generation))
                .monospace()
                .color(pal.ink_muted),
        );
        if let Some(latest) = &state.tuner.latest {
            ui.label(
                RichText::new(format!("{} ms", latest.elapsed_ms))
                    .monospace()
                    .color(pal.ink),
            );
        }
    });
    if let Some(err) = &state.tuner.last_error {
        ui.label(RichText::new(err).color(pal.error));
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
            for spec in &specs {
                let mut v = spec.current;
                if spec.min.is_finite() && spec.max.is_finite() && spec.min < spec.max {
                    let resp = ui.add(
                        egui::Slider::new(&mut v, spec.min..=spec.max)
                            .logarithmic(spec.log_scale && spec.min > 0.0)
                            .text(format!("{} [{}]", spec.label, spec.unit)),
                    );
                    if resp.changed() {
                        changed.push((spec.key.clone(), v));
                    }
                } else {
                    ui.label(format!("{} = {}", spec.label, fmt_eng(spec.current)));
                }
            }
            if let Some(latest) = &state.tuner.latest {
                if !latest.foms.is_empty() {
                    ui.add_space(6.0);
                    ui.label(RichText::new("Figures of merit").strong().color(pal.ink));
                    for (k, v) in &latest.foms {
                        ui.label(
                            RichText::new(format!("{k} = {}", fmt_eng(*v)))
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
                let color = if line.contains("failed") || line.contains("error") {
                    pal.error
                } else if line.starts_with("[sim]") || line.starts_with("[tuner]") {
                    pal.success
                } else {
                    pal.ink
                };
                ui.label(RichText::new(line).monospace().color(color));
            }
        });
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
        enter_place_mode(state, &id);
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
