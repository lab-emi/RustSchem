// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Headless-testable schematic workbench state machine: connectivity-aware editing,
//! auto-splice, rubber-band drag, smart wiring, 200+ step undo/redo, hierarchy drill-down,
//! live incremental ERC, OP/Adjoint overlays, keymaps, fuzzy symbol search, and cross-probing.

mod flow;
pub use flow::{EcoReview, FlowState, FlowStatus};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustschem_core::{
    AnalysisKind, ConnectivityGraph, Diagnostic, EDIT_SCHEMA_V1, EditBatch, EditOp, GRID_STEP_MGU,
    InstanceRec, LabelKind, PinDirection, PointI64, RectI64, ResourceLimits, SchemError,
    SchemResult, SchematicDb, Severity, TransactionLog, TransformD4, apply_single_op,
};
use rustschem_formats::{
    PdkKind, import_qucs_str, import_spice_str, import_xschem_str, write_rschem_file,
};
use rustschem_layout::{
    auto_layout_schematic, auto_splice_instance, extract_sheet_connectivity, resolve_sheet_pins,
    rubber_band_move, rubber_band_transform, run_sheet_erc,
};
use rustschem_render::{
    DeviceOpBadge, DisplayList, ErcOverlayMarker, OverlayData, RenderOptions, Viewport,
};
use rustschem_sim::{DcAdjointEntry, OpDeviceMetrics, SimDataset};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::cross_probe::{
    FOCUS_ORIGIN_RUSTSCHEM, FocusMessage, FocusPayload, FocusSession, FocusTarget, FocusTargetKind,
    FocusVerdict, find_instance, parse_focus_payload, schematic_focus_parts,
};
use crate::jobs::BackgroundJobs;
use crate::theme::UiThemePreset;
use crate::tuner::TunerSession;

/// Duration of the eased camera glide to an incoming cross-probe target.
pub const CAMERA_GLIDE: Duration = Duration::from_millis(220);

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
    ToolLabel,
    ToolPort,
    /// Copy the selected instance and paste it one grid step down-right.
    Duplicate,
}

/// Schema tag of the instance clipboard payload (system clipboard text).
pub const CLIPBOARD_SCHEMA_V1: &str = "rustschem.clipboard.v1";

/// Copied instances, serialised as JSON on the system clipboard so a copy in
/// one workbench window can be pasted into another. Net hints are stripped: a
/// pasted device starts unconnected instead of silently joining the source nets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchematicClipboard {
    pub schema: String,
    pub instances: Vec<InstanceRec>,
}

/// Paste offset when no cursor position is given: 2 grid steps right and down.
const PASTE_OFFSET: PointI64 = PointI64::new(2 * GRID_STEP_MGU, -2 * GRID_STEP_MGU);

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
    /// Place first-class net labels (`NetLabelRec`) named `name`.
    Label {
        name: String,
        kind: LabelKind,
    },
    /// Place first-class hierarchical ports (`PortRec`) named `name`.
    Port {
        name: String,
        direction: PinDirection,
    },
}

/// Built-in connector symbols that are converted into first-class labels/ports
/// when placed from the Symbols palette or Quick Place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorSymbol {
    Label(LabelKind),
    Port(PinDirection),
}

impl ConnectorSymbol {
    /// Classify a symbol id; `None` for ordinary devices.
    #[must_use]
    pub fn classify(symbol_id: &str) -> Option<Self> {
        Some(match symbol_id {
            "analog_basic:net_label" => Self::Label(LabelKind::Local),
            "analog_basic:port_in" => Self::Port(PinDirection::Input),
            "analog_basic:port_out" => Self::Port(PinDirection::Output),
            "analog_basic:port_inout" | "analog_basic:port_bidir" => {
                Self::Port(PinDirection::InOut)
            }
            _ => return None,
        })
    }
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

/// In-flight eased camera transition (cubic ease-out; zoom interpolates geometrically).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraGlide {
    pub from: CameraState,
    pub to: CameraState,
    pub started: Instant,
}

impl CameraGlide {
    /// Camera at `now`, and whether the glide has finished.
    #[must_use]
    pub fn sample(&self, now: Instant) -> (CameraState, bool) {
        let t =
            now.saturating_duration_since(self.started).as_secs_f64() / CAMERA_GLIDE.as_secs_f64();
        if t >= 1.0 {
            return (self.to, true);
        }
        let e = 1.0 - (1.0 - t).powi(3);
        let lerp = |a: f64, b: f64| a + (b - a) * e;
        let zoom = if self.from.px_per_mgu > 0.0 && self.to.px_per_mgu > 0.0 {
            self.from.px_per_mgu * (self.to.px_per_mgu / self.from.px_per_mgu).powf(e)
        } else {
            self.to.px_per_mgu
        };
        let cam = CameraState {
            center_x_mgu: lerp(self.from.center_x_mgu, self.to.center_x_mgu),
            center_y_mgu: lerp(self.from.center_y_mgu, self.to.center_y_mgu),
            px_per_mgu: zoom,
            vel_x_mgu: 0.0,
            vel_y_mgu: 0.0,
        };
        (cam, false)
    }
}

/// Result of [`WorkbenchState::apply_semantic_focus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticFocusOutcome {
    /// Dropped by echo suppression (our own message, or not newer than the last one applied).
    Ignored(FocusVerdict),
    /// Applied: what resolved on the schematic, and what did not.
    Applied {
        sheet: String,
        resolved: Vec<String>,
        missing: Vec<String>,
    },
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
    /// Further selected instances (Shift+click / Shift+drag box). Delete, copy
    /// and drag-move act on `selected_refdes` plus these; the Inspector shows
    /// only the primary `selected_refdes`.
    pub extra_selection: BTreeSet<String>,
    pub selected_net: Option<String>,
    /// Selected wire segment (exact endpoints) for wire-level deletion.
    pub selected_wire: Option<(PointI64, PointI64)>,
    pub hierarchy_stack: Vec<String>,
    pub erc_diagnostics: Vec<Diagnostic>,
    pub op_nodes: BTreeMap<String, f64>,
    pub op_devices: BTreeMap<String, OpDeviceMetrics>,
    pub adjoint_gradients: Vec<DcAdjointEntry>,
    pub show_op_overlay: bool,
    pub show_adjoint_overlay: bool,
    pub last_dataset: Option<SimDataset>,
    /// Native v2 source kept separately from its read-only display projection.
    pub mixed_sheet: Option<rustschem_core::v2::SheetDoc>,
    pub sim_config: String,
    /// Optional `rusteda flow rf-extract` output directory containing `rf_extracted_freq.sp` /
    /// `rf_extracted_tran.sp` for the GUI `rf_extracted` view toggle.
    pub rf_extract_dir: Option<PathBuf>,
    pub flow: FlowStatus,
    pub flow_checked: Option<Instant>,
    pub eco_review: Option<EcoReview>,
    // Proposal digest and resulting revision. Undo or replacement makes it reviewable again.
    applied_eco: Option<(String, String)>,
    pub ams_failed: bool,
    pub quick_place_open: bool,
    pub quick_place_query: String,
    pub show_credits_modal: bool,
    pub console_lines: Vec<String>,
    pub focus_state: Option<CrossProbeFocus>,
    /// Shared `rusteda.focus.v1` file (`--watch-focus`): incoming cross-probes are read from it
    /// and `Focus Layout` publishes to it, making the link bidirectional.
    pub focus_bus: Option<PathBuf>,
    /// Echo suppression and Lamport `seq` of this workbench on the focus file.
    pub focus_session: FocusSession,
    /// In-flight camera transition to an incoming cross-probe target.
    pub camera_glide: Option<CameraGlide>,
    pub status_banner: String,
    pub tuner: TunerSession,
    /// Last copied instances (also mirrored to the system clipboard as JSON).
    /// Origins advance with each cascading paste.
    pub clipboard: Option<SchematicClipboard>,
    /// JSON text of the last copy, to recognise our own system-clipboard payload.
    clipboard_text: Option<String>,
    /// Off-UI-thread LVS overlay and DC adjoint jobs.
    pub jobs: BackgroundJobs,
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
        let focus_bus = config.watch_focus.clone();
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
            extra_selection: BTreeSet::new(),
            selected_net: None,
            selected_wire: None,
            hierarchy_stack: Vec::new(),
            erc_diagnostics: Vec::new(),
            op_nodes: BTreeMap::new(),
            op_devices: BTreeMap::new(),
            adjoint_gradients: Vec::new(),
            show_op_overlay: true,
            show_adjoint_overlay: false,
            last_dataset: None,
            mixed_sheet: None,
            sim_config: "functional".into(),
            rf_extract_dir: None,
            flow: Default::default(),
            flow_checked: None,
            eco_review: None,
            applied_eco: None,
            ams_failed: false,
            quick_place_open: false,
            quick_place_query: String::new(),
            show_credits_modal: false,
            console_lines: Vec::new(),
            focus_state: None,
            focus_bus,
            focus_session: FocusSession::new(FOCUS_ORIGIN_RUSTSCHEM),
            camera_glide: None,
            status_banner: "Ready (Paper & Ink)".to_owned(),
            tuner: TunerSession::new(),
            clipboard: None,
            clipboard_text: None,
            jobs: BackgroundJobs::default(),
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
        let mut mixed_sheet = None;
        let mut symbols = None;
        let (db, diagnostics) = match ext.as_str() {
            "rschem" => {
                let text = read_text(path, &limits)?;
                #[derive(Deserialize)]
                struct Header {
                    schema: String,
                }
                if rustschem_core::v2::parse::<Header>(&text)?.schema
                    == rustschem_core::v2::SHEET_SCHEMA_V2
                {
                    let doc = rustschem_core::v2::SheetDoc::from_json_str(&text, &limits)?;
                    let (db, lib) = rustschem_symbols::mixed::for_render(&doc, &limits)?;
                    mixed_sheet = Some(doc);
                    symbols = Some(lib);
                    (db, vec![])
                } else {
                    (SchematicDb::from_json_str(&text, &limits)?, vec![])
                }
            }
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
        if self.mixed_sheet.is_some() || symbols.is_some() {
            self.symbols = symbols.unwrap_or_else(SymbolLibrary::builtin);
        }
        self.mixed_sheet = mixed_sheet;
        self.flow_checked = None;
        self.eco_review = None;
        self.applied_eco = None;
        self.ams_failed = false;
        self.db = db;
        self.tx_log = TransactionLog::new(HISTORY_DEPTH);
        self.hierarchy_stack.clear();
        // Keep the source deck/schematic intact on a subsequent Save.
        self.current_file = (ext == "rschem").then(|| path.to_owned());
        // Relative EM-block geometry paths (`../RustEMS/...`) resolve from the sheet directory.
        self.tuner.set_sheet_path(Some(path));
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

    fn require_editable(&self) -> SchemResult<()> {
        if self.mixed_sheet.is_some() {
            return Err(SchemError::InvalidOp(
                "v2 projections are read-only. Use an ECO or rustschem edit to change the source"
                    .into(),
            ));
        }
        Ok(())
    }
    pub fn save_file(&mut self, path: &Path) -> SchemResult<()> {
        self.require_editable()?;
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
        self.extra_selection.clear();
        self.selected_net = None;
        self.selected_wire = None;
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
        // Simulation always runs the root deck, so the tuner exposes (and
        // overrides) root-level parameters regardless of the visible sheet.
        self.tuner.populate_from_sheet(&self.db);
        self.last_dataset = None;
        self.op_nodes.clear();
        self.op_devices.clear();
        self.adjoint_gradients.clear();
    }

    fn after_edit(&mut self) {
        self.flow_checked = None;
        if let Some(name) = &self.selected_refdes
            && self.active_sheet().find_instance(name).is_none()
        {
            self.selected_refdes = None;
        }
        let sheet = self.active_sheet();
        let live: BTreeSet<String> = self
            .extra_selection
            .iter()
            .filter(|r| sheet.find_instance(r).is_some())
            .cloned()
            .collect();
        self.extra_selection = live;
        if self.selected_refdes.is_none() {
            self.selected_refdes = self.extra_selection.pop_first();
        }
        self.selected_net = None;
        if let Some((p0, p1)) = self.selected_wire
            && !self
                .active_sheet()
                .wires
                .iter()
                .any(|(_, w)| same_segment((w.p0, w.p1), (p0, p1)))
        {
            self.selected_wire = None;
        }
        self.invalidate_simulation();
        self.run_incremental_erc();
    }

    fn apply_ops(&mut self, ops: Vec<EditOp>) -> SchemResult<()> {
        self.require_editable()?;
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
        self.require_editable()?;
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
        // Connector "symbols" become real labels/ports so they drive
        // connectivity, netlisting and ERC exactly like the L/P tools.
        match ConnectorSymbol::classify(symbol_id) {
            Some(ConnectorSymbol::Label(kind)) => {
                let name = self.default_label_name();
                return self.place_label(&name, world_pos, kind);
            }
            Some(ConnectorSymbol::Port(direction)) => {
                let name = self.default_port_name(direction);
                return self.place_port(&name, direction, world_pos);
            }
            None => {}
        }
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

    /// Tool mode for placing `symbol_id`; connector symbols map to the
    /// first-class Label / Port tools with a fresh default name.
    #[must_use]
    pub fn tool_for_symbol(&self, symbol_id: &str) -> ToolMode {
        match ConnectorSymbol::classify(symbol_id) {
            Some(ConnectorSymbol::Label(kind)) => ToolMode::Label {
                name: self.default_label_name(),
                kind,
            },
            Some(ConnectorSymbol::Port(direction)) => ToolMode::Port {
                name: self.default_port_name(direction),
                direction,
            },
            None => ToolMode::Place {
                symbol_id: symbol_id.to_owned(),
                transform: TransformD4::R0,
            },
        }
    }

    /// Enter the net-label tool with a fresh default name.
    pub fn begin_label_tool(&mut self) {
        self.tool = ToolMode::Label {
            name: self.default_label_name(),
            kind: LabelKind::Local,
        };
        self.redraw_needed = true;
    }

    /// Enter the port tool with a fresh default name.
    pub fn begin_port_tool(&mut self) {
        let direction = PinDirection::Input;
        self.tool = ToolMode::Port {
            name: self.default_port_name(direction),
            direction,
        };
        self.redraw_needed = true;
    }

    /// First `net<N>` not used by any label, port, or wire hint on the active sheet.
    #[must_use]
    pub fn default_label_name(&self) -> String {
        free_name(self.active_sheet(), "net")
    }

    /// First free `in<N>` / `out<N>` / `io<N>` port name on the active sheet.
    #[must_use]
    pub fn default_port_name(&self, direction: PinDirection) -> String {
        let stem = match direction {
            PinDirection::Input => "in",
            PinDirection::Output => "out",
            _ => "io",
        };
        free_name(self.active_sheet(), stem)
    }

    /// Snap a click to the nearest pin / wire endpoint / port within one grid
    /// step, else to the grid, so labels and ports attach electrically.
    fn snap_connection_point(&self, p: PointI64) -> SchemResult<PointI64> {
        let sheet = self.active_sheet();
        let (pins, _) = resolve_sheet_pins(sheet, &self.symbols)?;
        let radius = GRID_STEP_MGU as u64;
        pins.iter()
            .map(|pin| pin.pos)
            .chain(sheet.wires.iter().flat_map(|(_, w)| [w.p0, w.p1]))
            .chain(sheet.ports.iter().map(|(_, port)| port.pos))
            .filter_map(|pos| {
                let dx = p.x.abs_diff(pos.x);
                let dy = p.y.abs_diff(pos.y);
                if dx > radius || dy > radius {
                    return None;
                }
                let d2 = dx * dx + dy * dy;
                (d2 <= radius * radius).then_some((d2, pos))
            })
            .min()
            .map_or_else(|| p.snap(GRID_STEP_MGU), |(_, pos)| Ok(pos))
    }

    /// Place a first-class net label (undoable `EditOp::AddLabel`). Returns the
    /// label name.
    pub fn place_label(
        &mut self,
        name: &str,
        world_pos: PointI64,
        kind: LabelKind,
    ) -> SchemResult<String> {
        let name = validate_net_name(name, "label")?;
        let pos = self.snap_connection_point(world_pos)?;
        self.apply_ops(vec![EditOp::AddLabel {
            name: name.clone(),
            pos,
            kind,
            bus_width: 1,
        }])?;
        self.status_banner = format!("Placed net label {name}");
        Ok(name)
    }

    /// Place a first-class hierarchical port (undoable `EditOp::AddPort`).
    /// Port names must be unique on a sheet.
    pub fn place_port(
        &mut self,
        name: &str,
        direction: PinDirection,
        world_pos: PointI64,
    ) -> SchemResult<String> {
        let name = validate_net_name(name, "port")?;
        if self
            .active_sheet()
            .ports
            .iter()
            .any(|(_, p)| p.name.trim() == name)
        {
            return Err(SchemError::InvalidOp(format!(
                "port `{name}` already exists on this sheet"
            )));
        }
        let pos = self.snap_connection_point(world_pos)?;
        self.apply_ops(vec![EditOp::AddPort {
            name: name.clone(),
            direction,
            pos,
            bus_width: 1,
        }])?;
        self.status_banner = format!("Placed {direction:?} port {name}");
        Ok(name)
    }

    /// After a successful Label/Port tool click, advance the pending name so
    /// the next click does not silently short (labels) or collide (ports).
    pub fn advance_connector_tool_name(&mut self) {
        let next = match &self.tool {
            ToolMode::Label { name, .. } => {
                let stem = name.trim_end_matches(|c: char| c.is_ascii_digit());
                // A hand-typed name without an index is kept: placing the
                // same label twice is the usual way to join two nets.
                (stem.len() != name.len()).then(|| free_name(self.active_sheet(), stem))
            }
            ToolMode::Port { name, .. } => {
                let stem = name.trim_end_matches(|c: char| c.is_ascii_digit());
                Some(free_name(
                    self.active_sheet(),
                    if stem.is_empty() { "p" } else { stem },
                ))
            }
            _ => None,
        };
        if let Some(next) = next {
            match &mut self.tool {
                ToolMode::Label { name, .. } | ToolMode::Port { name, .. } => *name = next,
                _ => {}
            }
        }
    }

    /// Set (insert or update) a sheet-level `.param` on the active sheet (undoable).
    pub fn set_sheet_param(&mut self, key: &str, value: &str) -> SchemResult<()> {
        let key = validate_param_key(key)?;
        let value = value.trim();
        if value.is_empty() {
            return Err(SchemError::InvalidOp(format!(
                "parameter `{key}` needs a value"
            )));
        }
        if self.active_sheet().params.get(&key).map(String::as_str) == Some(value) {
            return Ok(());
        }
        self.apply_ops(vec![EditOp::SetSheetParam {
            key,
            value: value.to_owned(),
        }])
    }

    /// Rename and/or re-value a sheet `.param` as one undoable step.
    pub fn rename_sheet_param(
        &mut self,
        old_key: &str,
        new_key: &str,
        value: &str,
    ) -> SchemResult<()> {
        let new_key = validate_param_key(new_key)?;
        if old_key == new_key {
            return self.set_sheet_param(&new_key, value);
        }
        let value = value.trim();
        if value.is_empty() {
            return Err(SchemError::InvalidOp(format!(
                "parameter `{new_key}` needs a value"
            )));
        }
        if self.active_sheet().params.contains_key(&new_key) {
            return Err(SchemError::InvalidOp(format!(
                "parameter `{new_key}` already exists"
            )));
        }
        let mut staged = self.active_sheet().clone();
        if staged.params.remove(old_key).is_none() {
            return Err(SchemError::NotFound {
                kind: "sheet parameter",
                name: old_key.into(),
            });
        }
        staged.params.insert(new_key, value.to_owned());
        self.commit_sheet(staged)
    }

    /// Remove a sheet-level `.param` from the active sheet (undoable).
    pub fn remove_sheet_param(&mut self, key: &str) -> SchemResult<()> {
        let mut staged = self.active_sheet().clone();
        if staged.params.remove(key).is_none() {
            return Err(SchemError::NotFound {
                kind: "sheet parameter",
                name: key.into(),
            });
        }
        self.commit_sheet(staged)
    }

    /// Write the tuner's current slider values back into the root sheet as one
    /// undoable transaction. Returns the number of parameters changed. The
    /// latest simulation results stay valid (they were computed at exactly
    /// these values) and are preserved.
    pub fn apply_tuner_to_sheet(&mut self) -> SchemResult<usize> {
        let ops = self.tuner.sheet_edit_ops(&self.db);
        if ops.is_empty() {
            self.status_banner = "Tuner values already match the sheet".into();
            self.redraw_needed = true;
            return Ok(0);
        }
        let count = ops.len();
        let fresh = self
            .tuner
            .latest
            .as_ref()
            .is_some_and(|l| l.generation == self.tuner.generation);
        let saved = fresh.then(|| {
            (
                std::mem::take(&mut self.op_nodes),
                std::mem::take(&mut self.op_devices),
                self.last_dataset.take(),
                self.tuner.latest.clone(),
            )
        });
        let result = self
            .tx_log
            .apply_batch(&mut self.db, &batch(ops), &ResourceLimits::default());
        if let Err(e) = result {
            if let Some((nodes, devices, dataset, _)) = saved {
                self.op_nodes = nodes;
                self.op_devices = devices;
                self.last_dataset = dataset;
            }
            return Err(e);
        }
        self.dirty = true;
        self.after_edit();
        if let Some((nodes, devices, dataset, latest)) = saved {
            self.op_nodes = nodes;
            self.op_devices = devices;
            self.last_dataset = dataset;
            self.tuner.latest = latest;
            self.scene_dirty = true;
        }
        self.status_banner = format!("Applied {count} tuned parameter(s) to the sheet (undoable)");
        Ok(count)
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

    /// Rubber-band move `refdes` by `delta`; when `refdes` is part of a
    /// multi-selection the whole selection moves together (one undo step).
    pub fn move_instance_rubber_band(&mut self, refdes: &str, delta: PointI64) -> SchemResult<()> {
        let delta = delta.snap(GRID_STEP_MGU)?;
        let selection = self.selection();
        let group = if selection.len() > 1 && selection.iter().any(|r| r == refdes) {
            selection
        } else {
            vec![refdes.to_owned()]
        };
        let limits = ResourceLimits::default();
        for name in &group {
            let origin = self.instance(name)?.origin.checked_add(delta)?;
            limits.check_coord(origin.x)?;
            limits.check_coord(origin.y)?;
        }
        if delta == PointI64::ZERO {
            return Ok(());
        }
        let original = self.active_sheet();
        let mut staged = original.clone();
        rubber_band_move(&mut staged, &self.symbols, &group, delta)?;
        // The router omits open pins from its routing targets. Check those
        // too, so a drag cannot silently short one onto another terminal.
        let before = extract_sheet_connectivity(original, &self.symbols)?;
        let after = extract_sheet_connectivity(&staged, &self.symbols)?;
        if let Some(pin) = broken_connection(&before, &after) {
            return Err(SchemError::InvalidOp(format!(
                "Moving {refdes} would change the connectivity of {}.{}",
                pin.0, pin.1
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
        let selection = self.selection();
        if !selection.is_empty() {
            let ops = selection
                .into_iter()
                .map(|refdes| EditOp::RemoveInstance { refdes })
                .collect();
            self.apply_ops(ops)?;
            self.extra_selection.clear();
        } else if let Some((p0, p1)) = self.selected_wire {
            self.delete_wire(p0, p1)?;
        }
        Ok(())
    }

    /// Delete one wire segment (exact endpoints, order-insensitive) as a single
    /// undoable step, dropping explicit junction dots it leaves orphaned.
    pub fn delete_wire(&mut self, p0: PointI64, p1: PointI64) -> SchemResult<()> {
        let sheet = self.active_sheet();
        if !sheet
            .wires
            .iter()
            .any(|(_, w)| same_segment((w.p0, w.p1), (p0, p1)))
        {
            return Err(SchemError::NotFound {
                kind: "wire",
                name: format!("({}, {}) -> ({}, {})", p0.x, p0.y, p1.x, p1.y),
            });
        }
        let (pins, _) = resolve_sheet_pins(sheet, &self.symbols)?;
        let mut staged = sheet.clone();
        apply_single_op(
            &mut staged,
            &EditOp::RemoveWire { p0, p1 },
            &ResourceLimits::default(),
        )?;
        let touches = |db: &SchematicDb, at: PointI64| {
            let ends = db
                .wires
                .iter()
                .map(|(_, w)| {
                    usize::from(w.p0 == at)
                        + usize::from(w.p1 == at)
                        + 2 * usize::from(on_interior(at, w.p0, w.p1))
                })
                .sum::<usize>();
            ends + pins.iter().filter(|pin| pin.pos == at).count()
        };
        let orphaned: Vec<_> = staged
            .junctions
            .iter()
            .filter(|(_, j)| (j.pos == p0 || j.pos == p1) && touches(&staged, j.pos) < 3)
            .map(|(id, _)| id)
            .collect();
        for id in orphaned {
            staged.junctions.remove(id);
        }
        self.selected_wire = None;
        self.commit_sheet(staged)?;
        self.status_banner = "Deleted wire segment".into();
        Ok(())
    }

    /// Re-orient the selected instance and rubber-band its wires onto the
    /// moved pins (one undoable step). Refuses, leaving the sheet untouched,
    /// if rerouting would split or merge any previously connected net.
    fn transform_selected(&mut self, transform: TransformD4, verb: &str) -> SchemResult<()> {
        let Some(refdes) = self.selected_refdes.clone() else {
            return Ok(());
        };
        let inst = self.instance(&refdes)?;
        if inst.locked {
            return Err(SchemError::InvalidOp(format!(
                "Instance {refdes} is locked"
            )));
        }
        let target = transform.compose(inst.transform);
        let original = self.active_sheet();
        let mut staged = original.clone();
        if !rubber_band_transform(&mut staged, &self.symbols, &refdes, target)? {
            return Ok(());
        }
        let before = extract_sheet_connectivity(original, &self.symbols)?;
        let after = extract_sheet_connectivity(&staged, &self.symbols)?;
        if let Some(pin) = broken_connection(&before, &after) {
            return Err(SchemError::InvalidOp(format!(
                "{verb} {refdes} would change the connectivity of {}.{}",
                pin.0, pin.1
            )));
        }
        self.commit_sheet(staged)
    }

    pub fn rotate_selected(&mut self) -> SchemResult<()> {
        self.transform_selected(TransformD4::R90, "Rotating")
    }

    pub fn flip_selected(&mut self) -> SchemResult<()> {
        self.transform_selected(TransformD4::My, "Flipping")
    }

    /// Copy the selected instance (parameters, variant, orientation and EM
    /// block, without net hints) and return the clipboard JSON text.
    pub fn copy_selection(&mut self) -> SchemResult<String> {
        let selection = self.selection();
        if selection.is_empty() {
            return Err(SchemError::InvalidOp(
                "Copy: select an instance first".into(),
            ));
        }
        let mut instances = Vec::with_capacity(selection.len());
        for refdes in &selection {
            let mut inst = self.instance(refdes)?.clone();
            inst.pin_nets.clear();
            inst.locked = false;
            instances.push(inst);
        }
        let clip = SchematicClipboard {
            schema: CLIPBOARD_SCHEMA_V1.into(),
            instances,
        };
        let text = serde_json::to_string(&clip)
            .map_err(|e| SchemError::InvalidOp(format!("clipboard: {e}")))?;
        self.clipboard = Some(clip);
        self.clipboard_text = Some(text.clone());
        self.status_banner = format!("Copied {}", selection.join(", "));
        Ok(text)
    }

    /// Primary selection first, then the extra selection (sorted).
    #[must_use]
    pub fn selection(&self) -> Vec<String> {
        self.selected_refdes
            .iter()
            .cloned()
            .chain(
                self.extra_selection
                    .iter()
                    .filter(|r| self.selected_refdes.as_ref() != Some(*r))
                    .cloned(),
            )
            .collect()
    }

    /// Shift+click: add `refdes` to, or remove it from, the selection.
    pub fn toggle_selection(&mut self, refdes: &str) {
        if self.selected_refdes.as_deref() == Some(refdes) {
            self.selected_refdes = self.extra_selection.pop_first();
        } else if self.selected_refdes.is_none() {
            self.selected_refdes = Some(refdes.to_owned());
        } else if !self.extra_selection.remove(refdes) {
            self.extra_selection.insert(refdes.to_owned());
        }
        self.selected_wire = None;
        self.scene_dirty = true;
        self.redraw_needed = true;
    }

    /// Box select: every instance whose body lies fully inside `rect`
    /// replaces the selection. Returns the number selected.
    pub fn select_in_rect(&mut self, rect: RectI64) -> usize {
        let sheet = self.active_sheet();
        let hits: BTreeSet<String> = sheet
            .instances
            .iter()
            .filter(|(_, inst)| {
                let bbox = self
                    .symbols
                    .instance_body_bbox_world(sheet, inst)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| RectI64::from_point(inst.origin));
                rect.contains_point(PointI64::new(bbox.min_x, bbox.min_y))
                    && rect.contains_point(PointI64::new(bbox.max_x, bbox.max_y))
            })
            .map(|(_, inst)| inst.refdes.clone())
            .collect();
        let count = hits.len();
        let mut hits = hits.into_iter();
        self.selected_refdes = hits.next();
        self.extra_selection = hits.collect();
        self.selected_wire = None;
        self.selected_net = None;
        self.scene_dirty = true;
        self.redraw_needed = true;
        self.status_banner = match count {
            0 => "Box select: nothing inside".to_owned(),
            1 => "1 instance selected".to_owned(),
            n => format!("{n} instances selected (Del, Cmd/Ctrl+C, drag to move)"),
        };
        count
    }

    /// Paste clipboard instances as one undoable step and select the first.
    /// `text` (system clipboard) wins when it holds a RustSchem payload that
    /// differs from the last copy; otherwise the in-app clipboard is used.
    /// With `at`, the first instance lands on that (grid-snapped) point;
    /// without it, pastes cascade 2 grid steps down-right per paste.
    pub fn paste_clipboard(
        &mut self,
        text: Option<&str>,
        at: Option<PointI64>,
    ) -> SchemResult<Vec<String>> {
        let own_text = text.is_some_and(|t| self.clipboard_text.as_deref() == Some(t));
        let external = text
            .filter(|_| !own_text)
            .and_then(|t| serde_json::from_str::<SchematicClipboard>(t.trim()).ok())
            .filter(|c| c.schema == CLIPBOARD_SCHEMA_V1 && !c.instances.is_empty());
        let adopted = external.is_some();
        let mut clip = match (external, &self.clipboard) {
            (Some(ext), _) => ext,
            (None, Some(own)) => own.clone(),
            (None, None) => {
                return Err(SchemError::InvalidOp(
                    "Paste: the clipboard holds no RustSchem instances (copy one with Cmd/Ctrl+C)"
                        .into(),
                ));
            }
        };
        let anchor = clip.instances[0].origin;
        let delta = match at {
            Some(p) => p.snap(GRID_STEP_MGU)?.checked_sub(anchor)?,
            None => PASTE_OFFSET,
        };
        let limits = ResourceLimits::default();
        let mut staged = self.active_sheet().clone();
        let mut placed = Vec::new();
        for inst in &mut clip.instances {
            inst.origin = inst.origin.checked_add(delta)?;
            limits.check_coord(inst.origin.x)?;
            limits.check_coord(inst.origin.y)?;
            let prefix = self.symbols.get(&inst.symbol).map_or_else(
                || {
                    inst.refdes
                        .trim_end_matches(|c: char| c.is_ascii_digit())
                        .to_owned()
                },
                |sym| sym.refdes_prefix.clone(),
            );
            let refdes = (1..=staged.instances.len() + 1)
                .map(|n| format!("{prefix}{n}"))
                .find(|name| staged.find_instance(name).is_none())
                .ok_or_else(|| SchemError::InvalidOp("no free reference designator".into()))?;
            let mut rec = inst.clone();
            rec.refdes.clone_from(&refdes);
            rec.pin_nets.clear();
            staged.add_instance(rec)?;
            placed.push(refdes);
        }
        self.commit_sheet(staged)?;
        if at.is_none() {
            // Cascade: the next paste of the same payload lands one step further.
            self.clipboard = Some(clip);
            if adopted {
                self.clipboard_text = text.map(str::to_owned);
            }
        }
        self.selected_refdes = placed.first().cloned();
        self.extra_selection = placed.iter().skip(1).cloned().collect();
        self.selected_wire = None;
        self.status_banner = format!("Pasted {}", placed.join(", "));
        Ok(placed)
    }

    /// Copy + paste the selection (Cmd/Ctrl+D).
    pub fn duplicate_selected(&mut self) -> SchemResult<Vec<String>> {
        let text = self.copy_selection()?;
        self.paste_clipboard(Some(&text), None)
    }

    /// Add an analysis of `kind` with editable starter settings (undoable).
    /// Returns its new id (`op1`, `ac1`, `tran2`, ...).
    pub fn add_analysis(&mut self, kind: AnalysisKind) -> SchemResult<String> {
        let sheet = self.active_sheet();
        let stem = analysis_stem(kind);
        let id = (1..)
            .map(|n| format!("{stem}{n}"))
            .find(|id| !sheet.analyses.iter().any(|(_, a)| a.id == *id))
            .unwrap_or_else(|| stem.to_owned());
        let source = first_refdes_with_prefix(sheet, 'V').unwrap_or_else(|| "V1".into());
        let output = sheet
            .ports
            .iter()
            .find(|(_, p)| p.direction == PinDirection::Output)
            .map_or_else(|| "out".to_owned(), |(_, p)| p.name.clone());
        let text = |v: &str| serde_json::Value::String(v.to_owned());
        let config: BTreeMap<String, serde_json::Value> = match kind {
            AnalysisKind::Dc => [
                ("source", text(&source)),
                ("start", text("0")),
                ("stop", text("1.8")),
                ("step", text("0.01")),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
            AnalysisKind::Ac => [
                ("sweep", text("dec")),
                ("points", 20.into()),
                ("f_start", text("1")),
                ("f_stop", text("10G")),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
            AnalysisKind::Tran => [("t_step", text("1n")), ("t_stop", text("1u"))]
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
            AnalysisKind::Noise => [
                ("output", text(&format!("v({output})"))),
                ("input_source", text(&source)),
                ("sweep", text("dec")),
                ("points", 20.into()),
                ("f_start", text("1k")),
                ("f_stop", text("10G")),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
            AnalysisKind::Sp => [
                ("sweep", text("lin")),
                ("points", 101.into()),
                ("f_start", text("1G")),
                ("f_stop", text("40G")),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
            _ => BTreeMap::new(),
        };
        self.apply_ops(vec![EditOp::UpsertAnalysis {
            id: id.clone(),
            kind,
            enabled: true,
            config,
        }])?;
        Ok(id)
    }

    fn analysis(&self, id: &str) -> SchemResult<rustschem_core::AnalysisRec> {
        self.active_sheet()
            .analyses
            .iter()
            .find(|(_, a)| a.id == id)
            .map(|(_, a)| a.clone())
            .ok_or_else(|| SchemError::NotFound {
                kind: "analysis",
                name: id.into(),
            })
    }

    /// Enable or disable an analysis (undoable).
    pub fn set_analysis_enabled(&mut self, id: &str, enabled: bool) -> SchemResult<()> {
        let a = self.analysis(id)?;
        if a.enabled == enabled {
            return Ok(());
        }
        self.apply_ops(vec![EditOp::UpsertAnalysis {
            id: a.id,
            kind: a.kind,
            enabled,
            config: a.config,
        }])
    }

    /// Set one analysis setting from text (undoable). The JSON type of an
    /// existing number/boolean setting is kept when the text parses as one;
    /// an empty value removes the setting.
    pub fn set_analysis_config(&mut self, id: &str, key: &str, value: &str) -> SchemResult<()> {
        let key = validate_param_key(key)?;
        let mut a = self.analysis(id)?;
        let value = value.trim();
        let new = if value.is_empty() {
            None
        } else {
            Some(match a.config.get(&key) {
                Some(serde_json::Value::Number(_)) => value
                    .parse::<i64>()
                    .map(serde_json::Value::from)
                    .or_else(|_| value.parse::<f64>().map(serde_json::Value::from))
                    .unwrap_or_else(|_| serde_json::Value::String(value.to_owned())),
                Some(serde_json::Value::Bool(_)) => value.parse::<bool>().map_or_else(
                    |_| serde_json::Value::String(value.to_owned()),
                    serde_json::Value::Bool,
                ),
                Some(serde_json::Value::Object(_) | serde_json::Value::Array(_)) => {
                    serde_json::from_str(value).map_err(|e| {
                        SchemError::InvalidOp(format!("{id}.{key}: expected JSON ({e})"))
                    })?
                }
                _ => serde_json::Value::String(value.to_owned()),
            })
        };
        if a.config.get(&key) == new.as_ref() {
            return Ok(());
        }
        match new {
            Some(v) => {
                a.config.insert(key, v);
            }
            None => {
                a.config.remove(&key);
            }
        }
        self.apply_ops(vec![EditOp::UpsertAnalysis {
            id: a.id,
            kind: a.kind,
            enabled: a.enabled,
            config: a.config,
        }])
    }

    /// Remove an analysis (undoable).
    pub fn remove_analysis(&mut self, id: &str) -> SchemResult<()> {
        self.analysis(id)?;
        self.apply_ops(vec![EditOp::RemoveAnalysis { id: id.into() }])
    }

    /// Set (or clear with `None`) the sheet PDK, normalised to its canonical
    /// name (`ihp` -> `ihp-sg13g2`). Undoable.
    pub fn set_sheet_pdk(&mut self, pdk: Option<&str>) -> SchemResult<()> {
        let pdk = pdk
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| PdkKind::parse(p).map(|k| k.canonical_name().to_owned()))
            .transpose()?;
        if self.active_sheet().pdk == pdk {
            return Ok(());
        }
        let mut staged = self.active_sheet().clone();
        staged.pdk = pdk;
        self.commit_sheet(staged)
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
                selected_refdes: self.selection().into_iter().collect(),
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
            let sheet = self.active_sheet();
            // Pick one concise headline sensitivity per device on the canvas so adjacent mirrored
            // pairs (M1/M2, M3/M4, M5/M6) never collide; the Inspector lists every parameter.
            let mut best_per_device: BTreeMap<String, (u8, &DcAdjointEntry)> = BTreeMap::new();
            let param_rank = |p: &str| -> u8 {
                match p.to_ascii_lowercase().as_str() {
                    "w" | "r" | "dc" => 0,
                    "l" => 1,
                    "mult" | "m" | "area" => 2,
                    _ => 3,
                }
            };
            for entry in &self.adjoint_gradients {
                let target_refdes = sheet
                    .instances
                    .iter()
                    .find(|(_, inst)| adjoint_device_matches_refdes(&entry.device, &inst.refdes))
                    .map_or_else(|| entry.device.clone(), |(_, inst)| inst.refdes.clone());
                let rank = param_rank(&entry.param);
                best_per_device
                    .entry(target_refdes)
                    .and_modify(|cur| {
                        if rank < cur.0
                            || (rank == cur.0 && entry.gradient.abs() > cur.1.gradient.abs())
                        {
                            *cur = (rank, entry);
                        }
                    })
                    .or_insert((rank, entry));
            }
            for (refdes, (_, entry)) in best_per_device {
                data.adjoint_badges.insert(
                    refdes,
                    format!("∂V/∂{} = {:+.2e}", entry.param, entry.gradient),
                );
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
            (_, "l", false, false) => ToolLabel,
            (_, "p", false, false) => ToolPort,
            (_, "d", true, false) => Duplicate,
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

    /// Human-readable shortcut for `action` under the active keymap (e.g.
    /// `"0"` vs `"F"` for Fit, `"Shift+E"` for Up), derived from [`Self::map_key`]
    /// so labels can never drift from the real bindings.
    #[must_use]
    pub fn shortcut_hint(&self, action: KeymapAction) -> Option<String> {
        const KEYS: [&str; 19] = [
            "a", "d", "e", "f", "i", "l", "m", "p", "r", "u", "w", "z", "k", "0", "escape",
            "space", "delete", "f5", "f7",
        ];
        let cmd_label = if cfg!(target_os = "macos") {
            "Cmd"
        } else {
            "Ctrl"
        };
        for (cmd, shift) in [(false, false), (false, true), (true, false), (true, true)] {
            for key in KEYS {
                if self.map_key(key, cmd, shift) != Some(action) {
                    continue;
                }
                let mut text = String::new();
                if cmd {
                    text.push_str(cmd_label);
                    text.push('+');
                }
                if shift {
                    text.push_str("Shift+");
                }
                text.push_str(&match key {
                    "escape" => "Esc".to_owned(),
                    "space" => "Space".to_owned(),
                    "delete" => "Del".to_owned(),
                    other => other.to_ascii_uppercase(),
                });
                return Some(text);
            }
        }
        None
    }

    /// `"label (hint)"`, or just `label` when the action is unbound.
    #[must_use]
    pub fn with_hint(&self, label: &str, action: KeymapAction) -> String {
        self.shortcut_hint(action)
            .map_or_else(|| label.to_owned(), |hint| format!("{label} ({hint})"))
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

    /// Coordinate-invariant electrical revision (`elec_rev`) of the whole design, with drawn
    /// wires resolved through this workbench's symbol library.
    #[must_use]
    pub fn electrical_revision(&self) -> String {
        if let Some(doc) = &self.mixed_sheet
            && let Ok(graph) =
                rustschem_layout::mixed::resolve_bits(doc, &ResourceLimits::default())
            && let Ok(rev) = doc.electrical_revision_sha256_with(&graph)
        {
            return rev;
        }
        self.db
            .electrical_revision_sha256_with(&|sheet: &SchematicDb| {
                resolve_sheet_pins(sheet, &self.symbols)
                    .ok()
                    .map(|(pins, _)| pins)
            })
    }

    /// Start an eased camera glide that frames `rect` (schematic `mgu`).
    pub fn glide_camera_to(&mut self, rect: RectI64, width_px: f64, height_px: f64, margin: f64) {
        let from = self.camera;
        let mut to = from;
        to.fit_rect(rect, width_px, height_px, margin);
        self.camera_glide = Some(CameraGlide {
            from,
            to,
            started: Instant::now(),
        });
        self.redraw_needed = true;
    }

    /// Advance the camera glide to `now`; `true` while it is still in flight.
    pub fn advance_camera_glide(&mut self, now: Instant) -> bool {
        let Some(glide) = self.camera_glide else {
            return false;
        };
        let (camera, done) = glide.sample(now);
        self.camera = camera;
        self.redraw_needed = true;
        if done {
            self.camera_glide = None;
        }
        !done
    }

    /// Jump straight to the end of any camera glide.
    pub fn finish_camera_glide(&mut self) {
        if let Some(glide) = self.camera_glide.take() {
            self.camera = glide.to;
            self.redraw_needed = true;
        }
    }

    /// Apply an incoming `rusteda.focus.v1` cross-probe from another tool.
    ///
    /// Echoes of our own messages and replays (`seq` not newer than the last applied from that
    /// origin) are ignored. Otherwise the targets' `block` selects the sheet (top or any
    /// subsheet; unknown blocks resolve on the active sheet), instance paths (`/M1`, `/X1/MN`,
    /// pins `/M1/D`) and nets (`vout`, bus bit `d` + `bit 3` -> `d[3]`) are resolved, selected,
    /// and highlighted, and the camera glides to them. A `hint` is used only when it is in this
    /// sheet's own `schematic:` space — layout DBU never moves the schematic camera.
    pub fn apply_semantic_focus(
        &mut self,
        msg: &FocusMessage,
        width_px: f64,
        height_px: f64,
    ) -> SemanticFocusOutcome {
        match self.focus_session.observe(msg) {
            FocusVerdict::Accept => {}
            other => return SemanticFocusOutcome::Ignored(other),
        }
        let origin = format!("{} #{}", msg.origin, msg.seq);

        // Sheet: the first target block that names a sheet of this design.
        let stack = msg
            .targets
            .iter()
            .find_map(|t| self.sheet_stack_for(t.block.trim()))
            .unwrap_or_else(|| self.hierarchy_stack.clone());

        let mut stack_after = stack.clone();
        let mut device: Option<String> = None;
        let mut net: Option<String> = None;
        let mut missing = Vec::new();
        for target in &msg.targets {
            let wants_instance = matches!(
                target.kind,
                FocusTargetKind::Instance
                    | FocusTargetKind::Pin
                    | FocusTargetKind::LvsMismatch
                    | FocusTargetKind::DrcMarker
                    | FocusTargetKind::TimingPath
            );
            if wants_instance
                && (target.uid.is_some() || !target.path_components().is_empty())
                && device.is_none()
            {
                match self.resolve_focus_instance(&stack, target) {
                    Some((sheet_stack, refdes)) => {
                        stack_after = sheet_stack;
                        device = Some(refdes);
                    }
                    None => missing.push(target.describe()),
                }
            }
            if let Some(name) = target.net_name().filter(|_| net.is_none()) {
                let sheet = sheet_at(&self.db, &stack_after);
                let candidates: Vec<String> = match target.bit {
                    Some(bit) => vec![format!("{name}[{bit}]"), name.to_owned()],
                    None => vec![name.to_owned()],
                };
                let found = candidates
                    .iter()
                    .find_map(|n| schematic_focus_parts(sheet, &self.symbols, None, Some(n)).net);
                match found {
                    Some(display) => net = Some(display),
                    None => missing.push(format!("net `{name}`")),
                }
            }
        }

        // Nothing resolved: report it, but keep the user's sheet, selection, and highlights.
        let found = device.is_some() || net.is_some();
        if found && stack_after != self.hierarchy_stack {
            self.hierarchy_stack = stack_after;
            self.change_sheet();
        }
        let sheet_name = self.active_sheet().name.clone();
        let parts = schematic_focus_parts(
            self.active_sheet(),
            &self.symbols,
            device.as_deref(),
            net.as_deref(),
        );
        let mut resolved = Vec::new();
        if let Some(d) = &parts.device {
            resolved.push(format!("instance {d}"));
        }
        if let Some(n) = &parts.net {
            resolved.push(format!("net {n}"));
        }
        if found {
            self.selected_refdes.clone_from(&parts.device);
            self.extra_selection.clear();
            self.selected_wire = None;
            self.selected_net.clone_from(&parts.net);
        }

        let rect = |[x0, y0, x1, y1]: [i64; 4]| {
            RectI64::from_corners(PointI64::new(x0, y0), PointI64::new(x1, y1))
        };
        let own_hint = msg
            .hint
            .as_ref()
            .filter(|h| h.schematic_sheet() == Some(sheet_name.as_str()))
            .and_then(|h| h.bbox_units);
        let target_box = if found {
            parts.overlay.bbox_dbu.or(own_hint)
        } else {
            own_hint
        };
        if let Some(bbox) = target_box {
            self.glide_camera_to(rect(bbox), width_px, height_px, 0.15);
        }
        self.status_banner = if resolved.is_empty() && msg.targets.is_empty() {
            format!("\u{2190} {origin}: no semantic targets")
        } else if resolved.is_empty() {
            format!(
                "\u{2190} {origin}: {} not found on sheet `{sheet_name}`",
                msg.describe_targets()
            )
        } else if missing.is_empty() {
            format!("\u{2190} {origin}: {}", resolved.join(" + "))
        } else {
            format!(
                "\u{2190} {origin}: {} ({} not on sheet `{sheet_name}`)",
                resolved.join(" + "),
                missing.join(", ")
            )
        };
        if found {
            self.focus_state = (!parts.overlay.highlights.is_empty()).then_some(parts.overlay);
        }
        self.redraw_needed = true;
        SemanticFocusOutcome::Applied {
            sheet: sheet_name,
            resolved,
            missing,
        }
    }

    /// Hierarchy stack of the sheet named `block`: the active sheet, the top sheet, or the
    /// shallowest matching subsheet.
    fn sheet_stack_for(&self, block: &str) -> Option<Vec<String>> {
        if block.is_empty() {
            return None;
        }
        if self.active_sheet().name == block {
            return Some(self.hierarchy_stack.clone());
        }
        if self.db.name == block {
            return Some(Vec::new());
        }
        let mut queue: std::collections::VecDeque<(Vec<String>, &SchematicDb)> =
            std::collections::VecDeque::from([(Vec::new(), &self.db)]);
        while let Some((path, sheet)) = queue.pop_front() {
            for (name, sub) in &sheet.subsheets {
                let mut child = path.clone();
                child.push(name.clone());
                if name == block || sub.name == block {
                    return Some(child);
                }
                queue.push_back((child, sub));
            }
        }
        None
    }

    /// Resolve a target instance path starting at sheet `stack`: walks `/X1/MN` through sheet
    /// instances, treats a trailing unknown component of a pin target as the pin name, and falls
    /// back to the lenient name lookup (`MM1` -> `M1`, `x1.m2` -> `X1`).
    fn resolve_focus_instance(
        &self,
        stack: &[String],
        target: &FocusTarget,
    ) -> Option<(Vec<String>, String)> {
        if let Some(uid) = target.uid.as_deref().and_then(|u| u.rsplit('/').next())
            && let Some(inst) = self
                .mixed_sheet
                .as_ref()
                .and_then(|s| s.instances.iter().find(|i| i.uid == uid))
        {
            return Some((Vec::new(), inst.refdes.clone()));
        }
        let mut components = target.path_components();
        if components.first() == Some(&target.block.as_str()) && components.len() > 1 {
            components.remove(0);
        }
        let walk = |parts: &[&str]| -> Option<(Vec<String>, String)> {
            let (leaf, parents) = parts.split_last()?;
            let mut path = stack.to_vec();
            for parent in parents {
                let sheet = sheet_at(&self.db, &path);
                let inst = find_instance(sheet, parent)?;
                let sub = inst
                    .subsheet
                    .as_deref()
                    .or_else(|| inst.symbol.strip_prefix("sheet:"))?;
                if !sheet.subsheets.contains_key(sub) {
                    return None;
                }
                path.push(sub.to_owned());
            }
            let sheet = sheet_at(&self.db, &path);
            let inst = find_instance(sheet, leaf)?;
            Some((path, inst.refdes.clone()))
        };
        if let Some(hit) = walk(&components) {
            return Some(hit);
        }
        if components.len() > 1 && target.kind == FocusTargetKind::Pin {
            if let Some(hit) = walk(&components[..components.len() - 1]) {
                return Some(hit);
            }
        }
        let joined = components.join("/");
        let sheet = sheet_at(&self.db, stack);
        find_instance(sheet, &joined).map(|inst| (stack.to_vec(), inst.refdes.clone()))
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

const fn analysis_stem(kind: AnalysisKind) -> &'static str {
    match kind {
        AnalysisKind::Op => "op",
        AnalysisKind::Dc => "dc",
        AnalysisKind::Ac => "ac",
        AnalysisKind::Tran => "tran",
        AnalysisKind::Noise => "noise",
        AnalysisKind::Sp => "sp",
        AnalysisKind::Hb => "hb",
        AnalysisKind::Pss => "pss",
        AnalysisKind::Sweep => "sweep",
        AnalysisKind::MonteCarlo => "mc",
    }
}

/// Lowest-numbered instance whose refdes starts with `prefix` (e.g. the first
/// voltage source), used to seed DC / noise analysis settings.
fn first_refdes_with_prefix(sheet: &SchematicDb, prefix: char) -> Option<String> {
    sheet
        .instances
        .iter()
        .map(|(_, i)| i.refdes.as_str())
        .filter(|r| r.starts_with(prefix) || r.starts_with(prefix.to_ascii_lowercase()))
        .min()
        .map(str::to_owned)
}

fn same_segment(a: (PointI64, PointI64), b: (PointI64, PointI64)) -> bool {
    a == b || (a.0 == b.1 && a.1 == b.0)
}

/// First `<stem><N>` (N >= 1) unused by any label, port, wire hint, or
/// sheet parameter name on `sheet`.
fn free_name(sheet: &SchematicDb, stem: &str) -> String {
    let used: BTreeSet<String> = sheet
        .labels
        .iter()
        .map(|(_, l)| l.name.trim().to_ascii_lowercase())
        .chain(
            sheet
                .ports
                .iter()
                .map(|(_, p)| p.name.trim().to_ascii_lowercase()),
        )
        .chain(
            sheet
                .wires
                .iter()
                .filter_map(|(_, w)| w.net_hint.as_deref())
                .map(|h| h.trim().to_ascii_lowercase()),
        )
        .collect();
    (1..)
        .map(|n| format!("{stem}{n}"))
        .find(|name| !used.contains(&name.to_ascii_lowercase()))
        .unwrap_or_else(|| stem.to_owned())
}

fn validate_net_name(name: &str, what: &str) -> SchemResult<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(SchemError::InvalidOp(format!(
            "{what} name must not be empty"
        )));
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(SchemError::InvalidOp(format!(
            "{what} name `{name}` must not contain whitespace"
        )));
    }
    Ok(name.to_owned())
}

fn validate_param_key(key: &str) -> SchemResult<String> {
    let key = key.trim();
    let mut chars = key.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(SchemError::InvalidOp(format!(
            "`{key}` is not a valid parameter name (letters, digits, `_`)"
        )));
    }
    Ok(key.to_owned())
}

/// Previously connected pins must keep their exact grouping; previously open
/// pins (alone on a net with no wire, label, or port) may join any net.
/// Returns the first pin whose connectivity a move would break.
fn broken_connection(
    before: &ConnectivityGraph,
    after: &ConnectivityGraph,
) -> Option<(String, String)> {
    let connected = |net: &str| {
        before.nets.get(net).is_some_and(|n| {
            n.pins.len() >= 2
                || !n.wire_indices.is_empty()
                || !n.port_names.is_empty()
                || !n.label_kinds.is_empty()
        })
    };
    // before-net -> after-net, and its inverse, over connected pins only.
    let mut forward: BTreeMap<&str, &str> = BTreeMap::new();
    let mut backward: BTreeMap<&str, &str> = BTreeMap::new();
    for (pin, before_net) in &before.pin_to_net {
        if !connected(before_net) {
            continue;
        }
        let Some(after_net) = after.pin_to_net.get(pin) else {
            return Some(pin.clone());
        };
        let split = *forward.entry(before_net).or_insert(after_net) != after_net;
        let merged = *backward.entry(after_net).or_insert(before_net) != before_net;
        if split || merged {
            return Some(pin.clone());
        }
    }
    None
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

/// Whether a RustSpice adjoint device identifier (`R1`, `I_bias`, dot-scoped `xm1.m1`, or
/// flattened subcircuit `<inner>_XM1` such as `Nsg13_lv_nmos_XM1`) corresponds to schematic
/// `refdes`.
#[must_use]
pub fn adjoint_device_matches_refdes(device: &str, refdes: &str) -> bool {
    if device.eq_ignore_ascii_case(refdes) {
        return true;
    }
    let head = device.split('.').next().unwrap_or(device);
    if head.eq_ignore_ascii_case(refdes) {
        return true;
    }
    if head
        .strip_prefix(['x', 'X'])
        .is_some_and(|rest| rest.eq_ignore_ascii_case(refdes))
    {
        return true;
    }
    let dev_lower = device.to_ascii_lowercase();
    let ref_lower = refdes.to_ascii_lowercase();
    dev_lower.ends_with(&format!("_x{ref_lower}")) || dev_lower.ends_with(&format!("_{ref_lower}"))
}

/// Read a legacy (coordinate) cross-probe payload, as consumed by RustLayout's `--watch-focus`.
///
/// A `rusteda.focus.v1` message is rejected here instead of silently parsing as an empty legacy
/// payload; read those with [`crate::cross_probe::read_focus_payload`].
pub fn load_cross_probe_focus(path: &Path) -> SchemResult<CrossProbeFocus> {
    let text = read_text(path, &ResourceLimits::default())?;
    match parse_focus_payload(&text) {
        Ok(FocusPayload::Legacy(focus)) => Ok(focus),
        Ok(FocusPayload::Semantic(msg)) => Err(SchemError::InvalidJson(format!(
            "{}: `{}` semantic message (seq {} from `{}`), not a legacy coordinate payload",
            path.display(),
            msg.schema,
            msg.seq,
            msg.origin
        ))),
        Err(e) => Err(SchemError::InvalidJson(format!("{}: {e}", path.display()))),
    }
}

/// Atomically publish focus for a live RustLayout viewer.
pub fn save_cross_probe_focus(path: &Path, focus: &CrossProbeFocus) -> SchemResult<()> {
    let json =
        serde_json::to_string_pretty(focus).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    atomic_write(path, |tmp| {
        fs::write(tmp, json).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))
    })
}
