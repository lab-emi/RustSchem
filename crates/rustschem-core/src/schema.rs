// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Canonical deterministic JSON schemas for `.rschem` sheets, `.rsym` symbols,
//! `.edit.json` batches, and `rustschem.simulator.v1` manifests.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{SchemError, SchemResult};
use crate::geom::{GRID_STEP_MGU, PointI64, RectI64, TransformD4};

/// Canonical schema version string for schematic sheet files (`.rschem`).
pub const SHEET_SCHEMA_V1: &str = "rustschem.sheet.v1";
/// Canonical schema version string for vector symbol definitions (`.rsym`).
pub const SYMBOL_SCHEMA_V1: &str = "rustschem.symbol.v1";
/// Canonical schema version string for atomic edit operation batches.
pub const EDIT_SCHEMA_V1: &str = "rustschem.edit.v1";
/// Canonical schema version string for simulator plugin TOML manifests.
pub const SIMULATOR_SCHEMA_V1: &str = "rustschem.simulator.v1";

fn default_grid_mgu() -> i64 {
    GRID_STEP_MGU
}

fn default_bus_width() -> u16 {
    1
}

fn default_true() -> bool {
    true
}

/// Electrical direction of a symbol pin or hierarchical sheet port.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PinDirection {
    Input,
    Output,
    InOut,
    Power,
    #[default]
    Passive,
}

/// Kind of net label on a schematic sheet.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum LabelKind {
    #[default]
    Local,
    Global,
    Supply,
    Ground,
    Bus,
}

/// Supported simulation analysis types attached to a schematic sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisKind {
    Op,
    Dc,
    Ac,
    Tran,
    Noise,
    Sp,
    Hb,
    Pss,
    Sweep,
    MonteCarlo,
}

/// Specification binding a schematic RF/passive instance to a `RustEMS` (or external EM) geometry block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmBlockSpec {
    /// Relative path or identifier of the layout/scene source (`.gds`, `.kicad_pcb`, `rustems.scene.v1`).
    pub source: String,
    /// Stackup preset (`ihp-sg13g2`, `sky130A`, `gf180mcuD`, `ro4350b-4l`, etc.) or custom JSON path.
    pub stackup: String,
    /// Optional port mapping file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<String>,
    /// Solver tier preference (`auto`, `peec`, `full_wave`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// Optional parametric EM geometry values (e.g. `outer_radius_um`, `width_um`, `turns`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, f64>,
    /// Optional schematic-pin-name → EM-port-name mapping.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub port_map: BTreeMap<String, String>,
    /// Optional frequency sweep start (GHz).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f_start_ghz: Option<f64>,
    /// Optional frequency sweep stop (GHz).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub f_stop_ghz: Option<f64>,
    /// Optional frequency point count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub points: Option<usize>,
    /// Optional explicit CDL/LVS master (subcircuit) name for this EM block (e.g. `em_L_d`).
    /// When absent the CDL netlister derives a deterministic unique master from the EM source
    /// identity, so distinct GDS blocks never collapse onto one LVS master.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdl_master: Option<String>,
}

impl EmBlockSpec {
    pub(crate) fn validate(&self) -> SchemResult<()> {
        if self.params.values().any(|v| !v.is_finite())
            || self.f_start_ghz.is_some_and(|v| !v.is_finite())
            || self.f_stop_ghz.is_some_and(|v| !v.is_finite())
        {
            return Err(SchemError::InvalidOp(
                "EM parameters and frequencies must be finite".to_owned(),
            ));
        }
        Ok(())
    }
}

// Public arena mutations can bypass import and edit checks. Prevent serde_json
// from silently replacing a non-finite value with null in the revision hash.
fn serialize_em_block<S: serde::Serializer>(
    block: &Option<EmBlockSpec>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if let Some(em) = block {
        em.validate().map_err(serde::ser::Error::custom)?;
    }
    block.serialize(serializer)
}

/// Device or subcircuit instance record on a sheet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceRec {
    pub refdes: String,
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsheet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default)]
    pub origin: PointI64,
    #[serde(default)]
    pub transform: TransformD4,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    /// Optional semantic pin → net hints (used before routing or for semantic auto-layout).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pin_nets: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_offset: Option<PointI64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_em_block"
    )]
    pub em_block: Option<EmBlockSpec>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub spice_ignore: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lvs_ignore: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Orthogonal (or general 2-point) wire segment on a sheet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireRec {
    pub p0: PointI64,
    pub p1: PointI64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net_hint: Option<String>,
    #[serde(default = "default_bus_width")]
    pub bus_width: u16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
}

/// Explicit or derived wire junction point.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JunctionRec {
    pub pos: PointI64,
    #[serde(default = "default_true")]
    pub explicit: bool,
}

/// Net label attached to a coordinate on a sheet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetLabelRec {
    pub name: String,
    pub pos: PointI64,
    #[serde(default)]
    pub kind: LabelKind,
    #[serde(default = "default_bus_width")]
    pub bus_width: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<TransformD4>,
}

/// Hierarchical schematic sheet port.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortRec {
    pub name: String,
    #[serde(default)]
    pub direction: PinDirection,
    pub pos: PointI64,
    #[serde(default = "default_bus_width")]
    pub bus_width: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<TransformD4>,
}

/// Simulation analysis configuration card attached to a sheet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalysisRec {
    pub id: String,
    pub kind: AnalysisKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config: BTreeMap<String, serde_json::Value>,
}

/// Freeform schematic annotation or title-block text note.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnnotationRec {
    pub id: String,
    pub pos: PointI64,
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style: String,
}

/// Canonical on-disk `.rschem` schematic sheet document (`rustschem.sheet.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SheetDoc {
    pub schema: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdk: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_grid_mgu")]
    pub grid_mgu: i64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, String>,
    #[serde(default)]
    pub instances: Vec<InstanceRec>,
    #[serde(default)]
    pub wires: Vec<WireRec>,
    #[serde(default)]
    pub junctions: Vec<JunctionRec>,
    #[serde(default)]
    pub labels: Vec<NetLabelRec>,
    #[serde(default)]
    pub ports: Vec<PortRec>,
    #[serde(default)]
    pub analyses: Vec<AnalysisRec>,
    #[serde(default)]
    pub annotations: Vec<AnnotationRec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subsheets: BTreeMap<String, SheetDoc>,
}

impl SheetDoc {
    /// Create a minimal valid blank sheet document.
    #[must_use]
    pub fn new(name: impl Into<String>, pdk: Option<String>) -> Self {
        Self {
            schema: SHEET_SCHEMA_V1.to_owned(),
            name: name.into(),
            pdk,
            description: None,
            grid_mgu: GRID_STEP_MGU,
            params: BTreeMap::new(),
            instances: Vec::new(),
            wires: Vec::new(),
            junctions: Vec::new(),
            labels: Vec::new(),
            ports: Vec::new(),
            analyses: Vec::new(),
            annotations: Vec::new(),
            subsheets: BTreeMap::new(),
        }
    }
}

/// Stroke role for symbol vector primitives (maps onto Paper & Ink / Publication B&W / Dark tokens).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StrokeRole {
    #[default]
    Device,
    ChannelHeavy,
    Auxiliary,
    EmAccent,
    Wire,
    Bus,
    TextPrimary,
    TextParam,
}

/// Vector graphic primitive inside a `.rsym` symbol definition (coordinates in local `mgu`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SymbolPrimitive {
    Line {
        p0: PointI64,
        p1: PointI64,
        #[serde(default)]
        role: StrokeRole,
        #[serde(default, skip_serializing_if = "is_false")]
        dashed: bool,
    },
    Polyline {
        points: Vec<PointI64>,
        #[serde(default, skip_serializing_if = "is_false")]
        closed: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        filled: bool,
        #[serde(default)]
        role: StrokeRole,
        #[serde(default, skip_serializing_if = "is_false")]
        dashed: bool,
    },
    Circle {
        center: PointI64,
        radius_mgu: i64,
        #[serde(default, skip_serializing_if = "is_false")]
        filled: bool,
        #[serde(default)]
        role: StrokeRole,
    },
    Arc {
        center: PointI64,
        radius_mgu: i64,
        start_deg: f64,
        sweep_deg: f64,
        #[serde(default)]
        role: StrokeRole,
    },
    Rect {
        rect: RectI64,
        #[serde(default, skip_serializing_if = "is_false")]
        filled: bool,
        #[serde(default)]
        role: StrokeRole,
        #[serde(default, skip_serializing_if = "is_false")]
        dashed: bool,
    },
    Text {
        pos: PointI64,
        text: String,
        #[serde(default = "default_font_pt")]
        size_pt: f64,
        #[serde(default)]
        role: StrokeRole,
    },
}

fn default_font_pt() -> f64 {
    7.5
}

/// Pin definition inside a `.rsym` symbol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolPinDef {
    pub name: String,
    pub pos: PointI64,
    #[serde(default)]
    pub direction: PinDirection,
    /// Optional ordered netlist pin position (0-based).
    #[serde(default)]
    pub netlist_order: u16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional_bulk: bool,
}

/// Parameter schema entry for a symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamSchema {
    pub key: String,
    pub default_value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub show_on_schematic: bool,
}

/// Variant artwork & body bounding box (e.g., `3t`, `4t`, `bubble`, `iec`, `us`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolVariant {
    pub body_bbox: RectI64,
    pub primitives: Vec<SymbolPrimitive>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_pins: Vec<SymbolPinDef>,
}

/// Mandatory provenance/attribution metadata for any third-party symbol pack or asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributionMeta {
    pub source_repo: String,
    pub license_spdx: String,
    pub copyright: String,
    pub attribution_text: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_builtin_clean_room: bool,
}

/// Canonical `.rsym` vector symbol definition (`rustschem.symbol.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolDoc {
    pub schema: String,
    pub id: String,
    pub category: String,
    pub display_name: String,
    pub refdes_prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdk: Option<String>,
    pub default_variant: String,
    pub variants: BTreeMap<String, SymbolVariant>,
    pub pins: Vec<SymbolPinDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ParamSchema>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub netlist_templates: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<AttributionMeta>,
}

impl SymbolDoc {
    /// Validate attribution requirements: external (non-builtin) symbols must declare complete metadata.
    pub fn validate_attribution(&self, is_external: bool) -> SchemResult<()> {
        if !is_external {
            return Ok(());
        }
        let Some(meta) = &self.attribution else {
            return Err(SchemError::MissingAttribution(self.id.clone()));
        };
        if meta.source_repo.trim().is_empty()
            || meta.license_spdx.trim().is_empty()
            || meta.copyright.trim().is_empty()
            || meta.attribution_text.trim().is_empty()
        {
            return Err(SchemError::MissingAttribution(self.id.clone()));
        }
        Ok(())
    }
}
