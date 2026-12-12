// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Mixed-signal documents. The v1 codecs and their unknown-field checks stay independent.
pub use crate::bits::{
    BitEndpoint, BitGraph, BusTap, SignalRef, bit_connectivity, escape_spice, unescape_spice,
};
use crate::{
    AnalysisRec, AnnotationRec, Diagnostic, EmBlockSpec, JunctionRec, NetLabelRec, PointI64,
    ResourceLimits, SchemError, SchemResult, SchematicDb, SymbolVariant, TransformD4, WireRec,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const SHEET_SCHEMA_V2: &str = "rustschem.sheet.v2";
pub const SYMBOL_SCHEMA_V2: &str = "rustschem.symbol.v2";
pub const EDIT_SCHEMA_V2: &str = "rustschem.edit.v2";
pub const CELL_SCHEMA_V1: &str = "rustschem.cell.v1";
pub const VIEW_CONFIG_SCHEMA_V1: &str = "rustschem.view-config.v1";
pub const RIPPER: &str = "analog_basic:bus_ripper";

pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
pub fn canonical<T: Serialize>(v: &T) -> SchemResult<String> {
    serde_json::to_string_pretty(v)
        .map(|s| s + "\n")
        .map_err(|e| SchemError::InvalidJson(e.to_string()))
}
pub fn parse<T: serde::de::DeserializeOwned>(s: &str) -> SchemResult<T> {
    serde_json::from_str(s).map_err(|e| SchemError::InvalidJson(e.to_string()))
}
pub fn invalid(msg: impl Into<String>) -> SchemError {
    SchemError::InvalidOp(msg.into())
}
pub fn check_schema(actual: &str, expected: &str) -> SchemResult<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(SchemError::UnsupportedSchema {
            expected: expected.into(),
            found: actual.into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PortShape {
    Scalar,
    Packed { left: i64, right: i64 },
}
impl PortShape {
    pub fn width(self) -> SchemResult<u16> {
        match self {
            Self::Scalar => Ok(1),
            Self::Packed { left, right } => u16::try_from(left.abs_diff(right).saturating_add(1))
                .map_err(|_| invalid("packed range exceeds 65535 bits")),
        }
    }
    pub fn indices(self) -> SchemResult<Vec<Option<i64>>> {
        let width = self.width()?;
        Ok(match self {
            Self::Scalar => vec![None],
            Self::Packed { left, right } => (0..width)
                .map(|n| {
                    Some(if left > right {
                        left - i64::from(n)
                    } else {
                        left + i64::from(n)
                    })
                })
                .collect(),
        })
    }
    pub fn range(self) -> String {
        match self {
            Self::Scalar => String::new(),
            Self::Packed { left, right } => format!("[{left}:{right}]"),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Discipline {
    Electrical,
    Logic,
    Supply,
    Ground,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortDirection {
    Input,
    Output,
    Inout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolPinDef {
    pub port_id: String,
    pub name: String,
    pub direction: PortDirection,
    pub discipline: Discipline,
    pub shape: PortShape,
    #[serde(default)]
    pub signed: bool,
    pub domain_id: Option<String>,
    #[serde(default)]
    pub pos: PointI64,
    pub orientation: Option<TransformD4>,
}
pub type PortRec = SymbolPinDef;
impl SymbolPinDef {
    pub fn electrical(&self) -> serde_json::Value {
        serde_json::json!({"port_id":self.port_id,"name":self.name,"direction":self.direction,"discipline":self.discipline,"shape":self.shape,"signed":self.signed,"domain_id":self.domain_id})
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolDoc {
    pub schema: String,
    pub id: String,
    pub pins: Vec<SymbolPinDef>,
    pub body: SymbolVariant,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ParamValue {
    Integer(i64),
    Real(f64),
    Bool(bool),
    Text(String),
}
impl std::fmt::Display for ParamValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integer(v) => v.fmt(f),
            Self::Real(v) => v.fmt(f),
            Self::Bool(v) => v.fmt(f),
            Self::Text(v) => v.fmt(f),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    pub name: String,
    pub kind: String,
    pub default: ParamValue,
    pub range: Option<String>,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RtlSource {
    pub files: Vec<String>,
    pub includes: Vec<String>,
    pub defines: Vec<String>,
    pub params: Vec<String>,
    pub rtl_sources_sha256: String,
    pub interface_elaborated: bool,
    /// None means no applicable probe was available.
    pub rtl_sim_supported: Option<bool>,
    pub synthesis_supported: Option<bool>,
    pub parameters: Vec<serde_json::Value>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellKind {
    Analog,
    DigitalRtl,
    VerilogA,
    HardMacro,
    Mixed,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaSource {
    pub includes: Vec<String>,
    pub defines: Vec<String>,
    pub sources_sha256: String,
    pub osdi_sha256: String,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cell {
    pub schema: String,
    pub id: String,
    pub name: String,
    pub kind: CellKind,
    pub views: BTreeMap<String, String>,
    pub symbol: SymbolDoc,
    pub symbol_file: Option<String>,
    pub symbol_file_sha256: Option<String>,
    pub generated: Option<SymbolDoc>,
    pub rtl: Option<RtlSource>,
    pub va: Option<VaSource>,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    #[serde(default)]
    pub requires_transient_qualification: bool,
    #[serde(default)]
    pub dangling: Vec<Diagnostic>,
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceRec {
    #[serde(default)]
    pub uid: String,
    pub refdes: String,
    pub symbol: String,
    pub cell_id: Option<String>,
    pub view_override: Option<String>,
    pub domain_id: Option<String>,
    #[serde(default)]
    pub testbench_only: bool,
    #[serde(default)]
    pub params: BTreeMap<String, ParamValue>,
    #[serde(default)]
    pub pin_nets: BTreeMap<String, String>,
    #[serde(default)]
    pub origin: PointI64,
    #[serde(default)]
    pub transform: TransformD4,
    pub variant: Option<String>,
    pub subsheet: Option<String>,
    pub label_offset: Option<PointI64>,
    pub em_block: Option<EmBlockSpec>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub spice_ignore: bool,
    #[serde(default)]
    pub lvs_ignore: bool,
}
impl InstanceRec {
    pub fn new(sheet: &str, refdes: &str, symbol: &str) -> Self {
        Self {
            uid: digest(format!("rustschem.uid.v1\0{sheet}\0{refdes}\0{symbol}")),
            refdes: refdes.into(),
            symbol: symbol.into(),
            ..Self::default()
        }
    }
    pub fn cell(&self) -> &str {
        self.cell_id.as_deref().unwrap_or(&self.symbol)
    }
    pub fn hier_path(&self, top: &str) -> String {
        format!("{top}/{}", self.refdes)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerDomain {
    pub supply_net: String,
    pub ground_net: String,
    pub nominal_v: f64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeKind {
    A2d,
    D2a,
    Bidir,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgePolicy {
    pub bridge_id: String,
    pub kind: BridgeKind,
    pub analog_net: String,
    pub digital_signal: String,
    pub domain_id: String,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewConfig {
    pub schema: String,
    pub analog: String,
    pub digital: String,
    #[serde(default)]
    pub instances: BTreeMap<String, String>,
    #[serde(default)]
    pub cells: BTreeMap<String, String>,
    #[serde(default)]
    pub domains: BTreeMap<String, String>,
}
impl ViewConfig {
    pub fn preset(name: &str) -> SchemResult<Self> {
        let (analog, digital) = match name {
            "functional" => ("verilog_a", "rtl"),
            "transistor" => ("spice", "rtl"),
            "timed" => ("spice", "mapped"),
            "extracted" => ("pex", "mapped"),
            _ => return Err(invalid(format!("unknown view config {name}"))),
        };
        Ok(Self {
            schema: VIEW_CONFIG_SCHEMA_V1.into(),
            analog: analog.into(),
            digital: digital.into(),
            instances: BTreeMap::new(),
            cells: BTreeMap::new(),
            domains: BTreeMap::new(),
        })
    }
    pub fn resolve<'a>(&'a self, path: &str, i: &'a InstanceRec, c: &Cell) -> &'a str {
        self.instances
            .get(path)
            .or(i.view_override.as_ref())
            .or_else(|| self.cells.get(&c.id))
            .or_else(|| i.domain_id.as_ref().and_then(|d| self.domains.get(d)))
            .unwrap_or(if c.kind == CellKind::DigitalRtl {
                &self.digital
            } else {
                &self.analog
            })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SheetDoc {
    pub schema: String,
    pub name: String,
    pub pdk: Option<String>,
    pub corner: Option<String>,
    pub description: Option<String>,
    #[serde(default = "grid")]
    pub grid_mgu: i64,
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    #[serde(default)]
    pub instances: Vec<InstanceRec>,
    #[serde(default)]
    pub cells: BTreeMap<String, Cell>,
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
    #[serde(default)]
    pub power_domains: BTreeMap<String, PowerDomain>,
    #[serde(default)]
    pub bridge_policies: Vec<BridgePolicy>,
    #[serde(default)]
    pub bus_taps: Vec<BusTap>,
    #[serde(default)]
    pub view_configs: BTreeMap<String, ViewConfig>,
    #[serde(default)]
    pub testbench_only: bool,
}
fn grid() -> i64 {
    crate::GRID_STEP_MGU
}
fn validate_ports(pins: &[PortRec], limits: &ResourceLimits) -> SchemResult<()> {
    limits.check_usize("ports", pins.len(), limits.max_ports)?;
    let (mut ids, mut names) = (BTreeSet::new(), BTreeSet::new());
    let mut bits = 0usize;
    for p in pins {
        bits += usize::from(p.shape.width()?);
        limits.check_usize("bits per interface", bits, 1_048_576)?;
        limits.check_usize("port identifier", p.name.len().max(p.port_id.len()), 1024)?;
        limits.check_coord(p.pos.x)?;
        limits.check_coord(p.pos.y)?;
        if p.name.trim().is_empty()
            || p.name.trim() != p.name
            || p.port_id.is_empty()
            || !ids.insert(&p.port_id)
            || !names.insert(&p.name)
        {
            return Err(invalid(format!("duplicate or empty port {}", p.name)));
        }
    }
    Ok(())
}
impl SheetDoc {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema: SHEET_SCHEMA_V2.into(),
            name: name.into(),
            grid_mgu: grid(),
            ..Self::default()
        }
    }
    /// A reused reference designator must not alias an earlier renamed device.
    pub fn new_instance(&self, refdes: &str, symbol: &str) -> InstanceRec {
        let mut i = InstanceRec::new(&self.name, refdes, symbol);
        let used: BTreeSet<_> = self.instances.iter().map(|i| i.uid.as_str()).collect();
        while used.contains(i.uid.as_str()) {
            i.uid = digest(i.uid.as_bytes())
        }
        i
    }
    pub fn revision_sha256(&self) -> SchemResult<String> {
        Ok(digest(canonical(self)?))
    }
    pub fn check_rev(&self, base: Option<&str>) -> SchemResult<()> {
        if let Some(expected) = base {
            let actual = self.revision_sha256()?;
            if expected != actual {
                return Err(SchemError::RevisionConflict {
                    expected: expected.into(),
                    actual,
                });
            }
        }
        Ok(())
    }
    pub fn from_json_str(text: &str, limits: &ResourceLimits) -> SchemResult<Self> {
        limits.check_usize("file_bytes", text.len(), limits.max_file_bytes)?;
        let doc: Self = parse(text)?;
        doc.validate(limits)?;
        Ok(doc)
    }
    pub fn validate(&self, limits: &ResourceLimits) -> SchemResult<()> {
        check_schema(&self.schema, SHEET_SCHEMA_V2)?;
        validate_ports(&self.ports, limits)?;
        for (id, c) in &self.cells {
            check_schema(&c.schema, CELL_SCHEMA_V1)?;
            if id != &c.id || c.symbol.id != *id {
                return Err(invalid("inconsistent cell id"));
            }
            for symbol in std::iter::once(&c.symbol).chain(&c.generated) {
                check_schema(&symbol.schema, SYMBOL_SCHEMA_V2)?;
                validate_ports(&symbol.pins, limits)?;
                let b = symbol.body.body_bbox;
                for v in [b.min_x, b.max_x, b.min_y, b.max_y] {
                    limits.check_coord(v)?;
                }
                if !symbol.body.extra_pins.is_empty() {
                    return Err(invalid("use v2 typed pins"));
                }
            }
        }
        for cfg in self.view_configs.values() {
            check_schema(&cfg.schema, VIEW_CONFIG_SCHEMA_V1)?;
        }
        let (mut ids, mut names) = (BTreeSet::new(), BTreeSet::new());
        limits.check_usize("instances", self.instances.len(), limits.max_instances)?;
        limits.check_usize("bus_taps", self.bus_taps.len(), limits.max_wires)?;
        for i in &self.instances {
            limits.check_usize("instance identifier", i.refdes.len().max(i.uid.len()), 1024)?;
            if i.uid.is_empty() || !ids.insert(&i.uid) {
                return Err(invalid("empty or duplicate uid"));
            }
            if i.refdes.trim().is_empty() || !names.insert(&i.refdes) {
                return Err(SchemError::DuplicateRefdes(i.refdes.clone()));
            }
            if i.symbol != RIPPER && !self.cells.contains_key(i.cell()) {
                return Err(invalid(format!("unresolved cell {}", i.cell())));
            }
            limits.check_coord(i.origin.x)?;
            limits.check_coord(i.origin.y)?;
        }
        self.geometry(limits)?;
        Ok(())
    }
    /// Project only physical contacts. The exact v1 sweep is shared between versions.
    pub fn geometry(&self, limits: &ResourceLimits) -> SchemResult<SchematicDb> {
        let mut d = crate::SheetDoc::new(&self.name, self.pdk.clone());
        d.grid_mgu = self.grid_mgu;
        d.wires = self.wires.clone();
        d.junctions = self.junctions.clone();
        d.labels = self.labels.clone();
        d.annotations = self.annotations.clone();
        d.analyses = self.analyses.clone();
        for p in &self.ports {
            d.ports.push(crate::PortRec {
                name: p.name.clone(),
                pos: p.pos,
                bus_width: p.shape.width()?,
                direction: crate::PinDirection::Passive,
                orientation: p.orientation,
            });
        }
        SchematicDb::from_doc(&d, limits)
    }
    pub fn electrical_revision_sha256_with(&self, graph: &BitGraph) -> SchemResult<String> {
        let mut devices = BTreeMap::new();
        for i in &self.instances {
            devices.insert(
                &i.uid,
                (
                    &i.refdes,
                    &i.symbol,
                    &i.cell_id,
                    &i.view_override,
                    &i.domain_id,
                    i.testbench_only,
                    &i.params,
                    &i.variant,
                    &i.em_block,
                    i.spice_ignore,
                    i.lvs_ignore,
                ),
            );
        }
        let ports = |pins: &[PortRec]| {
            pins.iter()
                .map(|p| (p.port_id.clone(), p.electrical()))
                .collect::<BTreeMap<_, _>>()
        };
        let cells = self
            .cells
            .iter()
            .map(|(id, c)| (id, (&c.kind, ports(&c.symbol.pins), &c.parameters)))
            .collect::<BTreeMap<_, _>>();
        Ok(digest(canonical(&(
            "rustschem.elec-rev.v2",
            &self.name,
            &self.pdk,
            &self.corner,
            &self.params,
            devices,
            cells,
            ports(&self.ports),
            &self.power_domains,
            &self.bridge_policies,
            &self.bus_taps,
            &self.analyses,
            self.testbench_only,
            &graph.nets,
            &graph.bundle_widths,
        ))?))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditOp {
    PutCell {
        cell: Box<Cell>,
    },
    AddInstance {
        instance: Box<InstanceRec>,
    },
    Rename {
        uid: String,
        refdes: String,
    },
    AddWire {
        wire: WireRec,
    },
    AddTap {
        tap: BusTap,
    },
    AddPort {
        port: PortRec,
    },
    BindView {
        cell_id: String,
        view: String,
        artifact: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditBatch {
    pub schema: String,
    pub base_rev: Option<String>,
    pub ops: Vec<EditOp>,
}
impl EditBatch {
    pub fn apply(&self, sheet: &mut SheetDoc, limits: &ResourceLimits) -> SchemResult<()> {
        check_schema(&self.schema, EDIT_SCHEMA_V2)?;
        sheet.check_rev(self.base_rev.as_deref())?;
        limits.check_usize("edit_ops", self.ops.len(), limits.max_edit_ops)?;
        let mut next = sheet.clone();
        for op in &self.ops {
            match op {
                EditOp::PutCell { cell } => {
                    next.cells.insert(cell.id.clone(), *cell.clone());
                }
                EditOp::AddInstance { instance } => {
                    let mut i = *instance.clone();
                    limits.check_usize(
                        "instance identifier",
                        i.refdes.len().max(i.uid.len()),
                        1024,
                    )?;
                    if i.uid.is_empty() {
                        i.uid = next.new_instance(&i.refdes, &i.symbol).uid;
                    }
                    next.instances.push(i)
                }
                EditOp::Rename { uid, refdes } => {
                    next.instances
                        .iter_mut()
                        .find(|i| &i.uid == uid)
                        .ok_or_else(|| invalid("unknown uid"))?
                        .refdes = refdes.clone()
                }
                EditOp::AddWire { wire } => next.wires.push(wire.clone()),
                EditOp::AddTap { tap } => next.bus_taps.push(tap.clone()),
                EditOp::AddPort { port } => next.ports.push(port.clone()),
                EditOp::BindView {
                    cell_id,
                    view,
                    artifact,
                } => {
                    next.cells
                        .get_mut(cell_id)
                        .ok_or_else(|| invalid("unknown cell"))?
                        .views
                        .insert(view.clone(), artifact.clone());
                }
            }
        }
        next.validate(limits)?;
        *sheet = next;
        Ok(())
    }
}
