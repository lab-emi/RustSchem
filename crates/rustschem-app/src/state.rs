// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Headless-testable schematic workbench state machine: connectivity-aware editing,
//! auto-splice, rubber-band drag, smart wiring, 200+ step undo/redo, hierarchy drill-down,
//! live incremental ERC, OP/Adjoint overlays, keymaps, fuzzy symbol search, and cross-probing.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustschem_core::{
    Diagnostic, EDIT_SCHEMA_V1, EditBatch, EditOp, GRID_STEP_MGU, InstanceRec, PointI64, RectI64,
    ResourceLimits, SchemError, SchemResult, SchematicDb, Severity, TransactionLog, TransformD4,
    apply_single_op,
};
use rustschem_formats::{
    import_qucs_str, import_spice_str, import_xschem_str, read_rschem_file, write_rschem_file,
};
use rustschem_layout::{
    auto_layout_schematic, auto_splice_instance, extract_sheet_connectivity, resolve_sheet_pins,
    rubber_band_move, run_sheet_erc,
};
use rustschem_render::{
    DeviceOpBadge, DisplayList, ErcOverlayMarker, OverlayData, RenderOptions, Viewport,
};
use rustschem_sim::{DcAdjointEntry, OpDeviceMetrics, SimDataset};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::theme::UiThemePreset;
use crate::tuner::TunerSession;

/// Keyboard shortcut preset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeymapProfile {
    #[default]
    Modern,
    XschemVirtuoso,
}

impl KeymapProfile {
    pub fn parse(s: &str) -> SchemResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "modern" | "default" => Ok(Self::Modern),
            "xschem" | "virtuoso" | "xschem_virtuoso" => Ok(Self::XschemVirtuoso),
            other => Err(SchemError::NotFound {
                kind: "keymap",
                name: other.to_owned(),
            }),
        }
    }
}

/// High-level editor action mapped from keyboard shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeymapAction {
    ToolSelect,
    ToolWire,
    QuickPlace,
    ToolMove,
    RotateCcw,
    FlipHorizontal,
    FlipWireElbow,
    Undo,
    Redo,
    DrillDown,
    PopHierarchy,
    FitView,
    RunErc,
    RunSim,
    DeleteSelection,
}

/// Active interactive canvas tool.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolMode {
    #[default]
    Select,
    Wire {
        start: Option<PointI64>,
        elbow_flipped: bool,
    },
    Place {
        symbol_id: String,
        transform: TransformD4,
    },
    Move {
        refdes: String,
        anchor_world: PointI64,
    },
    Probe,
}

/// World-space 2D camera state in `CoordMgu` with cursor-anchored zoom & fit-to-sheet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraState {
    pub center_x_mgu: f64,
    pub center_y_mgu: f64,
    pub px_per_mgu: f64,
    pub vel_x_mgu: f64,
    pub vel_y_mgu: f64,
}

impl Default for CameraState {
    fn default() -> Self {
        Self {
            center_x_mgu: 0.0,
            center_y_mgu: 0.0,
            px_per_mgu: 0.0025,
            vel_x_mgu: 0.0,
            vel_y_mgu: 0.0,
        }
    }
}

impl CameraState {
    #[must_use]
    pub fn to_viewport(&self, width_px: u32, height_px: u32) -> Viewport {
        let mgu_per_px = if self.px_per_mgu > 0.0 {
            (1.0 / self.px_per_mgu).max(1.0)
        } else {
            400.0
        };
        Viewport {
            width_px: width_px.max(1),
            height_px: height_px.max(1),
            center_mgu: [self.center_x_mgu, self.center_y_mgu],
            mgu_per_px,
        }
    }

    pub fn pan_by_screen_px(&mut self, dx_px: f64, dy_px: f64) {
        if self.px_per_mgu > 0.0 {
            self.center_x_mgu -= dx_px / self.px_per_mgu;
            self.center_y_mgu += dy_px / self.px_per_mgu;
        }
    }

    pub fn zoom_at_screen_px(
        &mut self,
        factor: f64,
        cursor_x: f64,
        cursor_y: f64,
        width_px: f64,
        height_px: f64,
    ) {
        let new_scale = (self.px_per_mgu * factor).clamp(1e-5, 0.25);
        let old_scale = self.px_per_mgu;
        let wx = self.center_x_mgu + (cursor_x - width_px * 0.5) / old_scale;
        let wy = self.center_y_mgu - (cursor_y - height_px * 0.5) / old_scale;
        self.px_per_mgu = new_scale;
        self.center_x_mgu = wx - (cursor_x - width_px * 0.5) / new_scale;
        self.center_y_mgu = wy + (cursor_y - height_px * 0.5) / new_scale;
    }

    pub fn fit_rect(&mut self, rect: RectI64, width_px: f64, height_px: f64, margin: f64) {
        let w = rect.width_u128().max(40_000) as f64;
        let h = rect.height_u128().max(40_000) as f64;
        self.vel_x_mgu = 0.0;
        self.vel_y_mgu = 0.0;
        self.center_x_mgu = (rect.min_x as f64 + rect.max_x as f64) * 0.5;
        self.center_y_mgu = (rect.min_y as f64 + rect.max_y as f64) * 0.5;
        let sx = (width_px * (1.0 - margin * 2.0)).max(16.0) / w;
        let sy = (height_px * (1.0 - margin * 2.0)).max(16.0) / h;
        self.px_per_mgu = sx.min(sy).clamp(1e-5, 0.25);
    }

    #[must_use]
    pub fn screen_to_world(&self, sx: f64, sy: f64, width_px: f64, height_px: f64) -> PointI64 {
        let wx = self.center_x_mgu + (sx - width_px * 0.5) / self.px_per_mgu;
        let wy = self.center_y_mgu - (sy - height_px * 0.5) / self.px_per_mgu;
        PointI64::new(wx.round() as i64, wy.round() as i64)
    }
}

/// Ranked fuzzy symbol palette hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolSearchHit {
    pub id: String,
    pub display_name: String,
    pub category: String,
    pub score: i32,
}

/// Highlight box compatible 1:1 with `RustLayout --watch-focus <focus.json>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossProbeHighlight {
    pub bbox_dbu: [i64; 4],
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub color: Option<String>,
}

/// Bidirectional cross-probe JSON payload compatible 1:1 with `RustLayout --watch-focus`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossProbeFocus {
    #[serde(default)]
    pub bbox_dbu: Option<[i64; 4]>,
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default)]
    pub highlights: Vec<CrossProbeHighlight>,
    #[serde(default)]
    pub message: Option<String>,
}

/// Launch configuration for `rustschem view`.
#[derive(Debug, Clone)]
pub struct LaunchConfig {
    pub initial_file: Option<PathBuf>,
    pub theme: UiThemePreset,
    pub watch_focus: Option<PathBuf>,
    pub keymap: KeymapProfile,
}

impl Default for LaunchConfig {
    fn default() -> Self {
        Self {
            initial_file: None,
            theme: UiThemePreset::PaperLight,
            watch_focus: None,
            keymap: KeymapProfile::Modern,
        }
    }
}

const HISTORY_DEPTH: usize = 512;

/// Complete headless-testable schematic workbench state.
#[derive(Debug)]
pub struct WorkbenchState {
    pub db: SchematicDb,
    pub symbols: SymbolLibrary,
    pub tx_log: TransactionLog,
    pub current_file: Option<PathBuf>,
    pub dirty: bool,
    pub theme: UiThemePreset,
    pub keymap: KeymapProfile,
    pub tool: ToolMode,
    pub camera: CameraState,
    pub selected_refdes: Option<String>,
    pub selected_net: Option<String>,
    pub hierarchy_stack: Vec<String>,
    pub erc_diagnostics: Vec<Diagnostic>,
    pub op_nodes: BTreeMap<String, f64>,
    pub op_devices: BTreeMap<String, OpDeviceMetrics>,
    pub adjoint_gradients: Vec<DcAdjointEntry>,
    pub show_op_overlay: bool,
    pub show_adjoint_overlay: bool,
    pub last_dataset: Option<SimDataset>,
    pub quick_place_open: bool,
    pub quick_place_query: String,
    pub show_credits_modal: bool,
    pub console_lines: Vec<String>,
    pub focus_state: Option<CrossProbeFocus>,
    pub status_banner: String,
    pub tuner: TunerSession,
    pub scene_dirty: bool,
    pub redraw_needed: bool,
    pub cached_display_list: Option<DisplayList>,
    /// Revision at the last successful load or save, used when traversing history.
    pub clean_rev: Option<String>,
}

impl WorkbenchState {
    #[must_use]
    pub fn new(config: LaunchConfig) -> Self {
        let db = SchematicDb::new("untitled", None);
        Self {
            clean_rev: db.revision_sha256().ok(),
            db,
            symbols: SymbolLibrary::builtin(),
            tx_log: TransactionLog::new(HISTORY_DEPTH),
            current_file: config.initial_file,
            dirty: false,
            theme: config.theme,
            keymap: config.keymap,
            tool: ToolMode::Select,
            camera: CameraState::default(),
            selected_refdes: None,
            selected_net: None,
            hierarchy_stack: Vec::new(),
            erc_diagnostics: Vec::new(),
            op_nodes: BTreeMap::new(),
            op_devices: BTreeMap::new(),
            adjoint_gradients: Vec::new(),
            show_op_overlay: true,
            show_adjoint_overlay: false,
            last_dataset: None,
            quick_place_open: false,
            quick_place_query: String::new(),
            show_credits_modal: false,
            console_lines: Vec::new(),
            focus_state: None,
            status_banner: "Ready (Paper & Ink)".to_owned(),
            tuner: TunerSession::new(),
            scene_dirty: true,
            redraw_needed: true,
            cached_display_list: None,
        }
    }

    /// Parse and lay out the entire input before replacing the current document.
    pub fn load_file(&mut self, path: &Path) -> SchemResult<()> {
        let limits = ResourceLimits::default();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled");
        let (db, diagnostics) = match ext.as_str() {
            "rschem" => (read_rschem_file(path, &limits)?, Vec::new()),
            "sch" | "sp" | "cir" | "cdl" | "spice" => {
                let text = read_text(path, &limits)?;
                let text = text.trim_start_matches('\u{feff}').trim_start();
                let mut imported = if ext != "sch" {
                    import_spice_str(text, name, &limits)?
                } else if text.starts_with("<Qucs Schematic") {
                    import_qucs_str(text, name, &limits)?
                } else if text.starts_with("v {xschem") {
                    import_xschem_str(text, name, &limits)?
                } else {
                    return Err(SchemError::InvalidOp(format!(
                        "{}: unrecognized schematic header",
                        path.display()
                    )));
                };
                if ext != "sch" {
                    layout_unplaced(&mut imported.db, &self.symbols)?;
                }
                (imported.db, imported.diagnostics)
            }
            _ => {
                return Err(SchemError::InvalidOp(format!(
                    "unsupported schematic file: {}",
                    path.display()
                )));
            }
        };
        self.clean_rev = Some(db.revision_sha256()?);
        self.db = db;
        self.tx_log = TransactionLog::new(HISTORY_DEPTH);
        self.hierarchy_stack.clear();
        // Keep the source deck/schematic intact on a subsequent Save.
        self.current_file = (ext == "rschem").then(|| path.to_owned());
        self.dirty = false;
        self.focus_state = None;
        self.quick_place_open = false;
        self.quick_place_query.clear();
        self.console_lines.extend(
            diagnostics
                .into_iter()
                .map(|d| format!("{}: {}", d.code, d.message)),
        );
        self.status_banner = format!("Loaded {}", path.display());
        self.change_sheet();
        Ok(())
    }

    pub fn save_file(&mut self, path: &Path) -> SchemResult<()> {
        let rev = self.db.revision_sha256()?;
        atomic_write(path, |tmp| write_rschem_file(tmp, &self.db))?;
        self.current_file = Some(path.to_owned());
        self.clean_rev = Some(rev);
        self.dirty = false;
        self.status_banner = format!("Saved {}", path.display());
        self.redraw_needed = true;
        Ok(())
    }

    #[must_use]
    pub fn active_sheet(&self) -> &SchematicDb {
        sheet_at(&self.db, &self.hierarchy_stack)
    }

    pub fn active_sheet_mut(&mut self) -> &mut SchematicDb {
        let mut sheet = &mut self.db;
        for name in &self.hierarchy_stack {
            if !sheet.subsheets.contains_key(name) {
                break;
            }
            sheet = sheet.subsheets.get_mut(name).expect("checked subsheet");
        }
        sheet
    }

    #[must_use]
    pub fn breadcrumb_path(&self) -> Vec<String> {
        let mut p = vec![self.db.name.clone()];
        p.extend(self.hierarchy_stack.iter().cloned());
        p
    }

    fn instance(&self, refdes: &str) -> SchemResult<&InstanceRec> {
        let sheet = self.active_sheet();
        sheet
            .find_instance(refdes)
            .and_then(|id| sheet.instances.get(id))
            .ok_or_else(|| SchemError::NotFound {
                kind: "instance",
                name: refdes.into(),
            })
    }

    pub fn drill_down(&mut self, refdes: &str) -> SchemResult<()> {
        let inst = self.instance(refdes)?;
        let name = inst
            .subsheet
            .as_deref()
            .or_else(|| inst.symbol.strip_prefix("sheet:"))
            .ok_or_else(|| SchemError::InvalidOp(format!("{refdes} is not a sheet instance")))?;
        if !self.active_sheet().subsheets.contains_key(name) {
            return Err(SchemError::NotFound {
                kind: "subsheet",
                name: name.into(),
            });
        }
        self.hierarchy_stack.push(name.into());
        self.change_sheet();
        Ok(())
    }

    pub fn pop_hierarchy(&mut self) -> bool {
        if self.hierarchy_stack.pop().is_none() {
            return false;
        }
        self.change_sheet();
        true
    }

    fn change_sheet(&mut self) {
        self.selected_refdes = None;
        self.selected_net = None;
        self.tool = ToolMode::Select;
        self.cached_display_list = None;
        self.invalidate_simulation();
        self.run_incremental_erc();
        self.fit_view(1000.0, 700.0);
    }

    /// The canvas can refit with its measured size after the first frame.
    pub fn fit_view(&mut self, width_px: f64, height_px: f64) {
        let sheet = self.active_sheet();
        let mut bounds = sheet
            .wires
            .iter()
            .map(|(_, w)| RectI64::from_corners(w.p0, w.p1))
            .chain(sheet.labels.iter().map(|(_, l)| RectI64::from_point(l.pos)))
            .chain(sheet.ports.iter().map(|(_, p)| RectI64::from_point(p.pos)))
            .chain(
                sheet
                    .annotations
                    .iter()
                    .map(|(_, a)| RectI64::from_point(a.pos)),
            )
            .chain(
                sheet
                    .junctions
                    .iter()
                    .map(|(_, j)| RectI64::from_point(j.pos)),
            )
            .chain(sheet.instances.iter().map(|(_, inst)| {
                self.symbols
                    .instance_body_bbox_world(sheet, inst)
                    .ok()
                    .flatten()
                    .unwrap_or(RectI64::from_point(inst.origin))
            }))
            .reduce(RectI64::union);
        if let Ok((pins, _)) = resolve_sheet_pins(sheet, &self.symbols) {
            for pin in pins {
                let rect = RectI64::from_point(pin.pos);
                bounds = Some(bounds.map_or(rect, |b| b.union(rect)));
            }
        }
        if let Some(rect) = bounds {
            self.camera.fit_rect(rect, width_px, height_px, 0.1);
        } else {
            self.camera = CameraState::default();
        }
        self.redraw_needed = true;
    }

    fn invalidate_simulation(&mut self) {
        self.tuner
            .populate_from_sheet(sheet_at(&self.db, &self.hierarchy_stack));
        self.last_dataset = None;
        self.op_nodes.clear();
        self.op_devices.clear();
        self.adjoint_gradients.clear();
    }

    fn after_edit(&mut self) {
        if let Some(name) = &self.selected_refdes
            && self.active_sheet().find_instance(name).is_none()
        {
            self.selected_refdes = None;
        }
        self.selected_net = None;
        self.invalidate_simulation();
        self.run_incremental_erc();
    }

    fn apply_ops(&mut self, ops: Vec<EditOp>) -> SchemResult<()> {
        let limits = ResourceLimits::default();
        if self.hierarchy_stack.is_empty() {
            self.tx_log
                .apply_batch(&mut self.db, &batch(ops), &limits)?;
            self.dirty = true;
            self.after_edit();
            Ok(())
        } else {
            let mut staged = self.active_sheet().clone();
            limits.check_usize("edit_ops", ops.len(), limits.max_edit_ops)?;
            for op in &ops {
                apply_single_op(&mut staged, op, &limits)?;
            }
            self.commit_sheet(staged)
        }
    }

    // The core log snapshots the whole DB even for an empty batch. Use that
    // checkpoint for edits not expressible as root EditOps. Finish all fallible
    // work first, then swap in the staged sheet so redo captures it exactly.
    fn commit_sheet(&mut self, staged: SchematicDb) -> SchemResult<()> {
        let limits = ResourceLimits::default();
        SchematicDb::from_doc(&staged.to_canonical_doc(), &limits)?;
        self.tx_log
            .apply_batch(&mut self.db, &batch(Vec::new()), &limits)?;
        *self.active_sheet_mut() = staged;
        self.dirty = true;
        self.after_edit();
        Ok(())
    }

    pub fn place_symbol(
        &mut self,
        symbol_id: &str,
        world_pos: PointI64,
        transform: TransformD4,
    ) -> SchemResult<String> {
        let symbol = self
            .symbols
            .get(symbol_id)
            .ok_or_else(|| SchemError::NotFound {
                kind: "symbol",
                name: symbol_id.into(),
            })?;
        let sheet = self.active_sheet();
        let origin = world_pos.snap(GRID_STEP_MGU)?;
        let refdes = (1..=sheet.instances.len() + 1)
            .map(|n| format!("{}{n}", symbol.refdes_prefix))
            .find(|name| sheet.find_instance(name).is_none())
            .ok_or_else(|| SchemError::InvalidOp("no free reference designator".into()))?;
        let params = symbol
            .params
            .iter()
            .map(|p| (p.key.clone(), p.default_value.clone()))
            .collect();
        if symbol.pins.len() == 2 && !sheet.wires.is_empty() {
            let mut staged = sheet.clone();
            if auto_splice_instance(
                &mut staged,
                &self.symbols,
                &refdes,
                symbol_id,
                origin,
                transform,
            )? {
                let instance = staged
                    .find_instance(&refdes)
                    .and_then(|id| staged.instances.get_mut(id))
                    .ok_or_else(|| SchemError::NotFound {
                        kind: "spliced instance",
                        name: refdes.clone(),
                    })?;
                instance.params = params;
                self.commit_sheet(staged)?;
                return Ok(refdes);
            }
        }
        self.apply_ops(vec![EditOp::Place {
            refdes: refdes.clone(),
            symbol: symbol_id.into(),
            variant: None,
            origin,
            transform,
            params,
            em_block: None,
        }])?;
        Ok(refdes)
    }

    pub fn add_manhattan_wire(
        &mut self,
        start: PointI64,
        end: PointI64,
        elbow_flipped: bool,
    ) -> SchemResult<usize> {
        let sheet = self.active_sheet();
        let (pins, _) = resolve_sheet_pins(sheet, &self.symbols)?;
        let snap = |p: PointI64| {
            pins.iter()
                .map(|pin| pin.pos)
                .chain(sheet.ports.iter().map(|(_, port)| port.pos))
                .filter_map(|pos| {
                    let dx = p.x.abs_diff(pos.x);
                    let dy = p.y.abs_diff(pos.y);
                    let radius = GRID_STEP_MGU as u64;
                    if dx > radius || dy > radius {
                        return None;
                    }
                    let d2 = dx * dx + dy * dy;
                    (d2 <= radius * radius).then_some((d2, pos))
                })
                .min()
                .map_or_else(|| p.snap(GRID_STEP_MGU), |(_, pos)| Ok(pos))
        };
        let (a, b) = (snap(start)?, snap(end)?);
        if a == b {
            return Ok(0);
        }
        let knee = if elbow_flipped {
            PointI64::new(a.x, b.y)
        } else {
            PointI64::new(b.x, a.y)
        };
        let mut ops = Vec::new();
        let mut dots = BTreeSet::new();
        for (p0, p1) in [(a, knee), (knee, b)] {
            if p0 == p1 {
                continue;
            }
            ops.push(EditOp::AddWire {
                p0,
                p1,
                net_hint: None,
                bus_width: 1,
            });
            for (_, w) in sheet.wires.iter() {
                // Both drawing orders produce a connected T. A pure crossing
                // (neither wire ends here) deliberately remains unconnected.
                for p in [p0, p1] {
                    if on_interior(p, w.p0, w.p1) {
                        dots.insert(p);
                    }
                }
                for p in [w.p0, w.p1] {
                    if on_interior(p, p0, p1) {
                        dots.insert(p);
                    }
                }
            }
        }
        for (_, dot) in sheet.junctions.iter() {
            if dot.explicit {
                dots.remove(&dot.pos);
            }
        }
        let count = ops.len();
        ops.extend(dots.into_iter().map(|pos| EditOp::AddJunction { pos }));
        self.apply_ops(ops)?;
        Ok(count)
    }

    pub fn move_instance_rubber_band(&mut self, refdes: &str, delta: PointI64) -> SchemResult<()> {
        let delta = delta.snap(GRID_STEP_MGU)?;
        let origin = self.instance(refdes)?.origin.checked_add(delta)?;
        if delta == PointI64::ZERO {
            return Ok(());
        }
        let limits = ResourceLimits::default();
        limits.check_coord(origin.x)?;
        limits.check_coord(origin.y)?;
        let original = self.active_sheet();
        let mut staged = original.clone();
        rubber_band_move(&mut staged, &self.symbols, &[refdes.into()], delta)?;
        // The router omits open pins from its routing targets. Check those
        // too, so a drag cannot silently short one onto another terminal.
        let before = extract_sheet_connectivity(original, &self.symbols)?;
        let after = extract_sheet_connectivity(&staged, &self.symbols)?;
        if before.pin_to_net != after.pin_to_net {
            return Err(SchemError::InvalidOp(format!(
                "Moving {refdes} would change pin connectivity"
            )));
        }
        self.commit_sheet(staged)
    }

    pub fn edit_instance_param(&mut self, refdes: &str, key: &str, value: &str) -> SchemResult<()> {
        self.apply_ops(vec![EditOp::SetParam {
            refdes: refdes.into(),
            key: key.into(),
            value: value.into(),
        }])
    }

    pub fn delete_selected(&mut self) -> SchemResult<()> {
        if let Some(refdes) = self.selected_refdes.clone() {
            self.apply_ops(vec![EditOp::RemoveInstance { refdes }])?;
        }
        Ok(())
    }

    fn transform_selected(&mut self, transform: TransformD4) -> SchemResult<()> {
        let Some(refdes) = &self.selected_refdes else {
            return Ok(());
        };
        let inst = self.instance(refdes)?;
        if inst.locked {
            return Err(SchemError::InvalidOp(format!(
                "Instance {refdes} is locked"
            )));
        }
        self.apply_ops(vec![EditOp::MoveInstance {
            refdes: refdes.clone(),
            origin: inst.origin,
            transform: Some(transform.compose(inst.transform)),
        }])
    }

    pub fn rotate_selected(&mut self) -> SchemResult<()> {
        self.transform_selected(TransformD4::R90)
    }

    pub fn flip_selected(&mut self) -> SchemResult<()> {
        self.transform_selected(TransformD4::My)
    }

    pub fn run_auto_layout(&mut self) -> SchemResult<()> {
        let mut staged = self.active_sheet().clone();
        auto_layout_schematic(&mut staged, &self.symbols, &Default::default())?;
        self.commit_sheet(staged)?;
        self.fit_view(1000.0, 700.0);
        Ok(())
    }

    fn restore(&mut self, changed: bool) -> SchemResult<bool> {
        if changed {
            self.dirty = self.clean_rev.as_ref() != Some(&self.db.revision_sha256()?);
            self.after_edit();
        }
        Ok(changed)
    }

    pub fn undo(&mut self) -> SchemResult<bool> {
        let changed = self.tx_log.undo(&mut self.db);
        self.restore(changed)
    }

    pub fn redo(&mut self) -> SchemResult<bool> {
        let changed = self.tx_log.redo(&mut self.db);
        self.restore(changed)
    }

    pub fn run_incremental_erc(&mut self) -> usize {
        self.scene_dirty = true;
        self.redraw_needed = true;
        match run_sheet_erc(
            self.active_sheet(),
            &self.symbols,
            &ResourceLimits::default(),
            false,
        ) {
            Ok(report) => {
                self.erc_diagnostics = report.diagnostics;
                if report.truncated {
                    self.status_banner = format!(
                        "ERC truncated to {} diagnostics",
                        self.erc_diagnostics.len()
                    );
                }
                report.error_count
            }
            Err(error) => {
                self.erc_diagnostics = vec![error.to_diagnostic()];
                1
            }
        }
    }

    pub fn focus_diagnostic(&mut self, index: usize, width_px: f64, height_px: f64) {
        let Some(diag) = self.erc_diagnostics.get(index) else {
            return;
        };
        let pos = diag.location.or_else(|| {
            self.instance(diag.refdes.as_deref()?)
                .ok()
                .map(|inst| inst.origin)
        });
        self.selected_refdes.clone_from(&diag.refdes);
        self.selected_net.clone_from(&diag.net);
        if let Some(pos) = pos {
            let rect = RectI64::from_point(pos);
            self.camera.fit_rect(
                rect.expanded(6 * GRID_STEP_MGU).unwrap_or(rect),
                width_px,
                height_px,
                0.1,
            );
        }
        self.redraw_needed = true;
        self.scene_dirty = true;
    }

    pub fn rebuild_display_list_if_dirty(&mut self) -> SchemResult<&DisplayList> {
        if self.cached_display_list.is_none() || self.scene_dirty {
            let opts = RenderOptions {
                overlays: self.build_overlay_data(),
                selected_refdes: self.selected_refdes.iter().cloned().collect(),
                ..Default::default()
            };
            let dl = rustschem_render::build_display_list(
                self.active_sheet(),
                &self.symbols,
                &self.theme.render_theme(),
                &opts,
            )?;
            self.cached_display_list = Some(dl);
            self.scene_dirty = false;
        }
        Ok(self.cached_display_list.as_ref().expect("populated"))
    }

    #[must_use]
    pub fn build_overlay_data(&self) -> OverlayData {
        let mut data = OverlayData::default();
        for diag in &self.erc_diagnostics {
            if let Some(pos) = diag.location {
                data.erc_markers.push(ErcOverlayMarker {
                    pos,
                    code: diag.code.clone(),
                    is_error: diag.severity == Severity::Error,
                });
            }
        }
        if self.show_op_overlay {
            for (node, &value) in &self.op_nodes {
                data.node_voltages
                    .insert(node.clone(), engineering(value, " ", "V"));
            }
            // RustSpice normalizes nodes to lowercase. Preserve the spelling the
            // renderer uses when matching a schematic label or port.
            let sheet = self.active_sheet();
            for name in sheet
                .labels
                .iter()
                .map(|(_, l)| &l.name)
                .chain(sheet.ports.iter().map(|(_, p)| &p.name))
            {
                if let Some(&v) = self.op_nodes.get(&name.to_ascii_lowercase()) {
                    data.node_voltages
                        .entry(name.clone())
                        .or_insert_with(|| engineering(v, " ", "V"));
                }
            }
            for (refdes, op) in &self.op_devices {
                let mut fields = Vec::new();
                if let Some(vgs) = op.v_gs {
                    fields.push(format!("Vgs={vgs:.2}V"));
                }
                if let Some(id) = op.i_d {
                    fields.push(format!("Id={}", engineering(id, "", "A")));
                }
                let region = op
                    .region
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !region.is_empty() {
                    fields.push(match region.as_str() {
                        "saturation" => "SAT".into(),
                        "linear" => "LIN".into(),
                        _ => region.to_ascii_uppercase(),
                    });
                }
                if !fields.is_empty() {
                    data.device_ops.insert(
                        refdes.clone(),
                        DeviceOpBadge {
                            summary: fields.join(" "),
                            warning: region == "cutoff",
                        },
                    );
                }
            }
        }
        if self.show_adjoint_overlay {
            for entry in &self.adjoint_gradients {
                let text = data.adjoint_badges.entry(entry.device.clone()).or_default();
                if !text.is_empty() {
                    text.push_str("  ");
                }
                text.push_str(&format!("∂V/∂{} = {:+.2e}", entry.param, entry.gradient));
            }
        }
        data
    }

    #[must_use]
    pub fn fuzzy_search_symbols(&self, query: &str, limit: usize) -> Vec<SymbolSearchHit> {
        if limit == 0 {
            return Vec::new();
        }
        let query = query.to_lowercase();
        let mut hits = Vec::new();
        for id in self.symbols.list_ids() {
            let Some(symbol) = self.symbols.get(id) else {
                continue;
            };
            let fields = [
                id.to_lowercase(),
                symbol.display_name.to_lowercase(),
                symbol.category.to_lowercase(),
                symbol.pdk.as_deref().unwrap_or_default().to_lowercase(),
            ];
            let score = query.split_whitespace().try_fold(0i32, |total, token| {
                let best = fields
                    .iter()
                    .filter_map(|field| match_score(field, token))
                    .max()?;
                Some(total.saturating_add(best))
            });
            if let Some(score) = score {
                hits.push(SymbolSearchHit {
                    id: id.into(),
                    display_name: symbol.display_name.clone(),
                    category: symbol.category.clone(),
                    score,
                });
            }
        }
        hits.sort_unstable_by(|a, b| (Reverse(a.score), &a.id).cmp(&(Reverse(b.score), &b.id)));
        hits.truncate(limit);
        hits
    }

    #[must_use]
    pub fn map_key(&self, key_name: &str, cmd: bool, shift: bool) -> Option<KeymapAction> {
        use KeymapAction::*;
        use KeymapProfile::{Modern, XschemVirtuoso};
        let key = key_name.to_ascii_lowercase();
        Some(match (self.keymap, key.as_str(), cmd, shift) {
            (_, "escape" | "esc", _, _) => ToolSelect,
            (_, "w", false, false) => ToolWire,
            (_, "m", false, false) => ToolMove,
            (_, "space" | " ", false, _) => FlipWireElbow,
            (_, "delete" | "backspace", false, _) => DeleteSelection,
            (_, "e", false, false) => DrillDown,
            (_, "e", false, true) | (XschemVirtuoso, "e", true, _) => PopHierarchy,
            (_, "f5", false, false) => RunSim,
            (_, "f7", false, false) => RunErc,
            (Modern, "a", false, false)
            | (Modern, "k", true, false)
            | (XschemVirtuoso, "i", false, _) => QuickPlace,
            (Modern, "r", false, false) | (XschemVirtuoso, "r", false, true) => RotateCcw,
            (Modern, "f", false, false) | (XschemVirtuoso, "f", false, true) => FlipHorizontal,
            (Modern, "z", true, false) | (XschemVirtuoso, "u", false, false) => Undo,
            (Modern, "z", true, true) | (XschemVirtuoso, "u", false, true) => Redo,
            (Modern, "0" | "num0", _, false) | (XschemVirtuoso, "f", false, false) => FitView,
            _ => return None,
        })
    }

    pub fn apply_cross_probe_focus(
        &mut self,
        focus: CrossProbeFocus,
        width_px: f64,
        height_px: f64,
    ) {
        let rect = |[x0, y0, x1, y1]: [i64; 4]| {
            RectI64::from_corners(PointI64::new(x0, y0), PointI64::new(x1, y1))
        };
        if let Some(bounds) = focus.bbox_dbu.map(rect).or_else(|| {
            focus
                .highlights
                .iter()
                .map(|h| rect(h.bbox_dbu))
                .reduce(RectI64::union)
        }) {
            self.camera.fit_rect(bounds, width_px, height_px, 0.15);
        }
        if let Some(message) = &focus.message {
            self.status_banner.clone_from(message);
        }
        self.focus_state = Some(focus);
        self.redraw_needed = true;
    }

    #[must_use]
    pub fn needs_redraw(&self) -> bool {
        self.redraw_needed || self.scene_dirty
    }

    pub fn clear_redraw_flag(&mut self) {
        self.redraw_needed = false;
    }
}

fn sheet_at<'a>(mut sheet: &'a SchematicDb, path: &[String]) -> &'a SchematicDb {
    for name in path {
        let Some(child) = sheet.subsheets.get(name) else {
            break;
        };
        sheet = child;
    }
    sheet
}

fn batch(ops: Vec<EditOp>) -> EditBatch {
    EditBatch {
        schema: EDIT_SCHEMA_V1.into(),
        base_rev: None,
        auto_layout: None,
        ops,
    }
}

fn layout_unplaced(db: &mut SchematicDb, symbols: &SymbolLibrary) -> SchemResult<()> {
    for sub in db.subsheets.values_mut() {
        layout_unplaced(sub, symbols)?;
    }
    if !db.instances.is_empty()
        && db.wires.is_empty()
        && db.instances.iter().all(|(_, i)| i.origin == PointI64::ZERO)
    {
        auto_layout_schematic(db, symbols, &Default::default())?;
    }
    Ok(())
}

fn on_interior(p: PointI64, a: PointI64, b: PointI64) -> bool {
    if p == a || p == b || !RectI64::from_corners(a, b).contains_point(p) {
        return false;
    }
    let dx = |v: PointI64| i128::from(v.x) - i128::from(a.x);
    let dy = |v: PointI64| i128::from(v.y) - i128::from(a.y);
    dx(p) * dy(b) == dy(p) * dx(b)
}

fn match_score(field: &str, token: &str) -> Option<i32> {
    if field == token {
        return Some(120);
    }
    let mut words = field.split(|c: char| !c.is_alphanumeric());
    if words.clone().any(|w| w == token) {
        return Some(110);
    }
    if field.starts_with(token) {
        return Some(100);
    }
    if words.any(|w| w.starts_with(token)) {
        return Some(90);
    }
    if field.contains(token) {
        return Some(70);
    }
    let mut chars = field.chars();
    let mut gaps = 0usize;
    for c in token.chars() {
        gaps += chars.position(|f| f == c)?;
    }
    Some(50 - gaps.min(49) as i32)
}

fn engineering(value: f64, space: &str, unit: &str) -> String {
    let (scale, prefix) = if value == 0.0 {
        (1.0, "")
    } else {
        [
            (1e9, "G"),
            (1e6, "M"),
            (1e3, "k"),
            (1.0, ""),
            (1e-3, "m"),
            (1e-6, "µ"),
            (1e-9, "n"),
            (1e-12, "p"),
        ]
        .into_iter()
        .find(|(scale, _)| value.abs() >= *scale)
        .unwrap_or((1e-15, "f"))
    };
    let scaled = value / scale;
    let digits = if scaled.abs() >= 100.0 {
        0
    } else if scaled.abs() >= 10.0 {
        1
    } else {
        2
    };
    format!("{scaled:.digits$}{space}{prefix}{unit}")
}

fn read_text(path: &Path, limits: &ResourceLimits) -> SchemResult<String> {
    let io = |e| SchemError::Io(format!("{}: {e}", path.display()));
    let size = fs::metadata(path).map_err(io)?.len();
    limits.check_usize(
        "file_bytes",
        usize::try_from(size).unwrap_or(usize::MAX),
        limits.max_file_bytes,
    )?;
    fs::read_to_string(path).map_err(io)
}

/// Write beside the destination so even a file watcher only sees complete documents.
fn atomic_write(path: &Path, write: impl FnOnce(&Path) -> SchemResult<()>) -> SchemResult<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let io = |e| SchemError::Io(format!("{}: {e}", path.display()));
    fs::create_dir_all(dir).map_err(io)?;
    for _ in 0..128 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".rustschem-{}-{id}.tmp", std::process::id()));
        let file = match fs::File::create_new(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io(e)),
        };
        let result = write(&tmp)
            .and_then(|()| file.sync_all().map_err(io))
            .and_then(|()| fs::rename(&tmp, path).map_err(io));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return result;
    }
    Err(SchemError::Io(
        "could not reserve a sibling temporary file".into(),
    ))
}

/// Read the JSON consumed by RustLayout's `--watch-focus` listener.
pub fn load_cross_probe_focus(path: &Path) -> SchemResult<CrossProbeFocus> {
    let text = read_text(path, &ResourceLimits::default())?;
    serde_json::from_str(&text)
        .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", path.display())))
}

/// Atomically publish focus for a live RustLayout viewer.
pub fn save_cross_probe_focus(path: &Path, focus: &CrossProbeFocus) -> SchemResult<()> {
    let json =
        serde_json::to_string_pretty(focus).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    atomic_write(path, |tmp| {
        fs::write(tmp, json).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))
    })
}
