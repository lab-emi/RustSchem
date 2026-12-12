// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Generational-arena schematic database (`SchematicDb`) with deterministic canonical export,
//! SHA-256 revision hashing, and the coordinate-invariant electrical revision (`elec_rev`).
//!
//! Two hashes describe a sheet:
//!
//! * [`SchematicDb::revision_sha256`] covers the complete canonical `rustschem.sheet.v1` JSON
//!   (geometry, notes, label offsets) and guards optimistic-concurrency edits (`base_rev`).
//! * [`SchematicDb::electrical_revision_sha256`] covers only electrical truth (devices,
//!   parameters, effective per-pin connectivity, ports, analyses, subsheets). Moving a symbol,
//!   re-routing a wire without changing what it connects, or editing a text note leaves it
//!   bit-identical, so downstream tools (`RustLayout`, `RustROAD`, `rusteda sync`) never raise
//!   false "schematic updated" alarms.

use std::collections::{BTreeMap, BTreeSet};

use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

use crate::arena::{AnnotationId, Arena, InstId, JunctionId, LabelId, PortId, SimConfigId, WireId};
use crate::connectivity::{ExtractedNet, PinRef, ResolvedPin, extract_connectivity};
use crate::error::{SchemError, SchemResult};
use crate::geom::{GRID_STEP_MGU, PointI64};
use crate::limits::ResourceLimits;
use crate::param_expr::parse_si_number;
use crate::schema::{
    AnalysisRec, AnnotationRec, EmBlockSpec, InstanceRec, JunctionRec, NetLabelRec, PortRec,
    SHEET_SCHEMA_V1, SheetDoc, WireRec,
};

/// Domain-separation tag of the electrical revision hash stream (`elec_rev`).
pub const ELEC_REV_SCHEMA_V1: &str = "rustschem.elec.v1";

/// Effective `refdes -> pin -> net` connectivity of one sheet.
pub type PinNetMap = BTreeMap<String, BTreeMap<String, String>>;

/// World-space pin resolver used by [`SchematicDb::electrical_revision_sha256_with`].
///
/// Called once per (sub)sheet with that sheet's database; returns the symbol-resolved world pins
/// of its instances (`rustschem_layout::resolve_sheet_pins`), or `None` when symbol geometry is
/// unavailable, in which case that sheet's connectivity falls back to semantic `pin_nets`.
pub type PinResolver<'a> = dyn Fn(&SchematicDb) -> Option<Vec<ResolvedPin>> + 'a;

/// In-memory arena-backed schematic sheet database.
#[derive(Debug, Clone)]
pub struct SchematicDb {
    pub name: String,
    pub pdk: Option<String>,
    pub description: Option<String>,
    pub grid_mgu: i64,
    pub params: BTreeMap<String, String>,
    pub instances: Arena<crate::arena::InstTag, InstanceRec>,
    pub wires: Arena<crate::arena::WireTag, WireRec>,
    pub junctions: Arena<crate::arena::JunctionTag, JunctionRec>,
    pub labels: Arena<crate::arena::LabelTag, NetLabelRec>,
    pub ports: Arena<crate::arena::PortTag, PortRec>,
    pub analyses: Arena<crate::arena::SimConfigTag, AnalysisRec>,
    pub annotations: Arena<crate::arena::AnnotationTag, AnnotationRec>,
    pub subsheets: BTreeMap<String, SchematicDb>,
    refdes_index: FxHashMap<String, InstId>,
}

impl SchematicDb {
    /// Construct a blank schematic database.
    #[must_use]
    pub fn new(name: impl Into<String>, pdk: Option<String>) -> Self {
        Self {
            name: name.into(),
            pdk,
            description: None,
            grid_mgu: GRID_STEP_MGU,
            params: BTreeMap::new(),
            instances: Arena::new(),
            wires: Arena::new(),
            junctions: Arena::new(),
            labels: Arena::new(),
            ports: Arena::new(),
            analyses: Arena::new(),
            annotations: Arena::new(),
            subsheets: BTreeMap::new(),
            refdes_index: FxHashMap::default(),
        }
    }

    /// Build a validated `SchematicDb` from a canonical [`SheetDoc`], enforcing [`ResourceLimits`].
    pub fn from_doc(doc: &SheetDoc, limits: &ResourceLimits) -> SchemResult<Self> {
        let mut sheet_count = 0usize;
        let mut visiting = BTreeSet::new();
        Self::from_doc_inner(doc, limits, 0, &mut sheet_count, &mut visiting)
    }

    fn from_doc_inner(
        doc: &SheetDoc,
        limits: &ResourceLimits,
        depth: usize,
        sheet_count: &mut usize,
        visiting: &mut BTreeSet<String>,
    ) -> SchemResult<Self> {
        if doc.schema != SHEET_SCHEMA_V1 {
            return Err(SchemError::UnsupportedSchema {
                expected: SHEET_SCHEMA_V1.to_owned(),
                found: doc.schema.clone(),
            });
        }
        if doc.name.trim().is_empty() {
            return Err(SchemError::InvalidOp(
                "sheet name must not be empty".to_owned(),
            ));
        }
        if doc.grid_mgu <= 0 {
            return Err(SchemError::InvalidOp(format!(
                "sheet `{}` has non-positive grid_mgu {}",
                doc.name, doc.grid_mgu
            )));
        }
        *sheet_count += 1;
        limits.check_usize("sheets", *sheet_count, limits.max_sheets)?;
        limits.check_usize("hierarchy_depth", depth, limits.max_hierarchy_depth)?;
        limits.check_usize("instances", doc.instances.len(), limits.max_instances)?;
        limits.check_usize("wires", doc.wires.len(), limits.max_wires)?;
        limits.check_usize("junctions", doc.junctions.len(), limits.max_junctions)?;
        limits.check_usize("labels", doc.labels.len(), limits.max_labels)?;
        limits.check_usize("ports", doc.ports.len(), limits.max_ports)?;
        limits.check_usize("analyses", doc.analyses.len(), limits.max_analyses)?;
        limits.check_usize("annotations", doc.annotations.len(), limits.max_annotations)?;

        if !visiting.insert(doc.name.clone()) {
            return Err(SchemError::CyclicHierarchy(doc.name.clone()));
        }

        let mut db = Self::new(doc.name.clone(), doc.pdk.clone());
        db.description = doc.description.clone();
        db.grid_mgu = doc.grid_mgu;
        db.params = doc.params.clone();

        for inst in &doc.instances {
            check_point_bounds(inst.origin, limits)?;
            if let Some(off) = inst.label_offset {
                check_point_bounds(off, limits)?;
            }
            db.add_instance(inst.clone())?;
        }

        for wire in &doc.wires {
            check_point_bounds(wire.p0, limits)?;
            check_point_bounds(wire.p1, limits)?;
            db.add_wire(wire.clone());
        }

        for j in &doc.junctions {
            check_point_bounds(j.pos, limits)?;
            db.junctions.insert(j.clone());
        }

        for label in &doc.labels {
            check_point_bounds(label.pos, limits)?;
            db.labels.insert(label.clone());
        }

        for port in &doc.ports {
            check_point_bounds(port.pos, limits)?;
            db.ports.insert(port.clone());
        }

        // An analysis ID is the key for both edits and canonical ordering.
        let mut analysis_ids = BTreeSet::new();
        for analysis in &doc.analyses {
            if analysis.id.trim().is_empty() || !analysis_ids.insert(&analysis.id) {
                return Err(SchemError::InvalidOp(format!(
                    "empty or duplicate analysis id `{}`",
                    analysis.id
                )));
            }
            db.analyses.insert(analysis.clone());
        }

        for ann in &doc.annotations {
            check_point_bounds(ann.pos, limits)?;
            db.annotations.insert(ann.clone());
        }

        for (sub_name, sub_doc) in &doc.subsheets {
            if sub_name != &sub_doc.name {
                return Err(SchemError::InvalidOp(format!(
                    "subsheet key `{sub_name}` does not match inner sheet name `{}`",
                    sub_doc.name
                )));
            }
            let child = Self::from_doc_inner(sub_doc, limits, depth + 1, sheet_count, visiting)?;
            db.subsheets.insert(sub_name.clone(), child);
        }

        visiting.remove(&doc.name);
        Ok(db)
    }

    /// Insert a new instance, enforcing unique `refdes` within the sheet.
    pub fn add_instance(&mut self, inst: InstanceRec) -> SchemResult<InstId> {
        if inst.refdes.trim().is_empty() || inst.symbol.trim().is_empty() {
            return Err(SchemError::InvalidOp(
                "instance requires non-empty refdes and symbol".to_owned(),
            ));
        }
        if self.find_instance(&inst.refdes).is_some() {
            return Err(SchemError::DuplicateRefdes(inst.refdes));
        }
        if let Some(em) = &inst.em_block {
            em.validate()?;
        }
        let key = inst.refdes.clone();
        let id = self.instances.insert(inst);
        self.refdes_index.insert(key, id);
        Ok(id)
    }

    /// Lookup an instance ID by reference designator.
    #[must_use]
    pub fn find_instance(&self, refdes: &str) -> Option<InstId> {
        let id = *self.refdes_index.get(refdes)?;
        (self.instances.get(id)?.refdes == refdes).then_some(id)
    }

    /// Remove an instance by reference designator.
    pub fn remove_instance_by_refdes(&mut self, refdes: &str) -> SchemResult<InstanceRec> {
        let Some(id) = self.find_instance(refdes) else {
            return Err(SchemError::NotFound {
                kind: "instance",
                name: refdes.to_owned(),
            });
        };
        self.refdes_index.remove(refdes);
        self.instances
            .remove(id)
            .ok_or_else(|| SchemError::NotFound {
                kind: "instance",
                name: refdes.to_owned(),
            })
    }

    /// Add a wire segment (canonicalizing endpoint order `p0 <= p1` for determinism).
    pub fn add_wire(&mut self, mut wire: WireRec) -> WireId {
        if wire.p1 < wire.p0 {
            std::mem::swap(&mut wire.p0, &mut wire.p1);
        }
        self.wires.insert(wire)
    }

    /// Add a junction point.
    pub fn add_junction(&mut self, junction: JunctionRec) -> JunctionId {
        self.junctions.insert(junction)
    }

    /// Add a net label.
    pub fn add_label(&mut self, label: NetLabelRec) -> LabelId {
        self.labels.insert(label)
    }

    /// Add a sheet port.
    pub fn add_port(&mut self, port: PortRec) -> PortId {
        self.ports.insert(port)
    }

    /// Upsert an analysis record by its `id`.
    pub fn upsert_analysis(&mut self, analysis: AnalysisRec) -> SimConfigId {
        let existing = self
            .analyses
            .iter()
            .find(|(_, a)| a.id == analysis.id)
            .map(|(id, _)| id);
        if let Some(id) = existing {
            if let Some(slot) = self.analyses.get_mut(id) {
                *slot = analysis;
            }
            id
        } else {
            self.analyses.insert(analysis)
        }
    }

    /// Remove an analysis record by `id`.
    pub fn remove_analysis_by_id(&mut self, id_str: &str) -> SchemResult<AnalysisRec> {
        let found = self
            .analyses
            .iter()
            .find(|(_, a)| a.id == id_str)
            .map(|(id, _)| id);
        let Some(slot_id) = found else {
            return Err(SchemError::NotFound {
                kind: "analysis",
                name: id_str.to_owned(),
            });
        };
        self.analyses
            .remove(slot_id)
            .ok_or_else(|| SchemError::NotFound {
                kind: "analysis",
                name: id_str.to_owned(),
            })
    }

    /// Add a freeform annotation.
    pub fn add_annotation(&mut self, annotation: AnnotationRec) -> AnnotationId {
        self.annotations.insert(annotation)
    }

    /// Export a canonically sorted [`SheetDoc`] guaranteed to serialize deterministically.
    #[must_use]
    pub fn to_canonical_doc(&self) -> SheetDoc {
        let mut instances: Vec<InstanceRec> =
            self.instances.iter().map(|(_, v)| v.clone()).collect();
        instances.sort_by(|a, b| a.refdes.cmp(&b.refdes));

        let mut wires: Vec<WireRec> = self
            .wires
            .iter()
            .map(|(_, w)| {
                let mut w = w.clone();
                if w.p1 < w.p0 {
                    std::mem::swap(&mut w.p0, &mut w.p1);
                }
                w
            })
            .collect();
        wires.sort();

        let mut junctions: Vec<JunctionRec> =
            self.junctions.iter().map(|(_, j)| j.clone()).collect();
        junctions.sort();
        junctions.dedup();

        let mut labels: Vec<NetLabelRec> = self.labels.iter().map(|(_, l)| l.clone()).collect();
        labels.sort();

        let mut ports: Vec<PortRec> = self.ports.iter().map(|(_, p)| p.clone()).collect();
        ports.sort();

        let mut analyses: Vec<AnalysisRec> = self.analyses.iter().map(|(_, a)| a.clone()).collect();
        analyses.sort_by(|a, b| a.id.cmp(&b.id));

        let mut annotations: Vec<AnnotationRec> =
            self.annotations.iter().map(|(_, a)| a.clone()).collect();
        annotations.sort();

        let mut subsheets = BTreeMap::new();
        for (name, sub) in &self.subsheets {
            subsheets.insert(name.clone(), sub.to_canonical_doc());
        }

        SheetDoc {
            schema: SHEET_SCHEMA_V1.to_owned(),
            name: self.name.clone(),
            pdk: self.pdk.clone(),
            description: self.description.clone(),
            grid_mgu: self.grid_mgu,
            params: self.params.clone(),
            instances,
            wires,
            junctions,
            labels,
            ports,
            analyses,
            annotations,
            subsheets,
        }
    }

    /// Serialize to canonical pretty-printed JSON with trailing newline.
    pub fn to_canonical_json(&self) -> SchemResult<String> {
        let doc = self.to_canonical_doc();
        let mut out = serde_json::to_string_pretty(&doc)
            .map_err(|e| SchemError::InvalidJson(e.to_string()))?;
        out.push('\n');
        Ok(out)
    }

    /// Parse a JSON string into a validated `SchematicDb`.
    pub fn from_json_str(json: &str, limits: &ResourceLimits) -> SchemResult<Self> {
        limits.check_usize("file_bytes", json.len(), limits.max_file_bytes)?;
        let doc: SheetDoc =
            serde_json::from_str(json).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
        Self::from_doc(&doc, limits)
    }

    /// Compute the deterministic `sha256:<hex>` revision hash of this schematic's canonical JSON.
    pub fn revision_sha256(&self) -> SchemResult<String> {
        let json = self.to_canonical_json()?;
        let digest = Sha256::digest(json.as_bytes());
        Ok(format!("sha256:{digest:x}"))
    }

    /// Coordinate-invariant electrical revision (`elec_rev`, `"sha256:<64 hex>"`) using only the
    /// symbol-independent data held by the sheet: connectivity comes from semantic `pin_nets`.
    ///
    /// Without symbol pin geometry, drawn wires cannot be attached to pins, so a sheet whose
    /// connectivity exists only as drawn wires (no `pin_nets`) hashes those pins as unconnected.
    /// Tools that hold a symbol library (the `rustschem` CLI and workbench) use
    /// [`Self::electrical_revision_sha256_with`], where drawn wires are the source of truth.
    #[must_use]
    pub fn electrical_revision_sha256(&self) -> String {
        self.electrical_revision_sha256_with(&|_| None)
    }

    /// Coordinate-invariant electrical revision (`elec_rev`) with symbol-aware connectivity.
    ///
    /// Hashes only electrical truth, in canonical sorted order: sheet `name`, `pdk`, and
    /// parameters; instances by `refdes` (`symbol`, `variant`, `subsheet`, `em_block`,
    /// `spice_ignore`, `lvs_ignore`, parameters, and effective per-pin nets from
    /// [`Self::effective_pin_nets`]); ports by name (`direction`, `bus_width`); analyses by `id`
    /// (`kind`, `enabled`, canonical config); and the `elec_rev` of every subsheet by name.
    ///
    /// Origins, transforms, label offsets, wire/label/junction/port coordinates, annotations,
    /// `description`, `grid_mgu`, and `locked` flags never contribute. Parameter values that
    /// parse as SI numbers hash by value (`10u` == `10e-6`). Unlike [`Self::revision_sha256`]
    /// this never fails: non-finite EM values hash by their exact bit pattern.
    #[must_use]
    pub fn electrical_revision_sha256_with(&self, resolve_pins: &PinResolver<'_>) -> String {
        let pins = resolve_pins(self);
        let nets = self.effective_pin_nets(pins.as_deref());
        let mut h = ElecHasher::default();
        h.str(ELEC_REV_SCHEMA_V1);
        h.str(&self.name);
        h.opt(self.pdk.as_deref());

        h.str("params");
        h.params(&self.params);

        let mut instances: Vec<&InstanceRec> = self.instances.iter().map(|(_, i)| i).collect();
        instances.sort_by(|a, b| a.refdes.cmp(&b.refdes));
        h.str("instances");
        h.len(instances.len());
        let no_nets = BTreeMap::new();
        for inst in instances {
            h.str(&inst.refdes);
            h.str(&inst.symbol);
            h.opt(inst.variant.as_deref());
            h.opt(inst.subsheet.as_deref());
            h.em_block(inst.em_block.as_ref());
            h.flag(inst.spice_ignore);
            h.flag(inst.lvs_ignore);
            h.params(&inst.params);
            let pin_nets = nets.get(&inst.refdes).unwrap_or(&no_nets);
            h.len(pin_nets.len());
            for (pin, net) in pin_nets {
                h.str(pin);
                h.str(net);
            }
        }

        let mut ports: Vec<(&str, String, u16)> = self
            .ports
            .iter()
            .map(|(_, p)| (p.name.as_str(), enum_tag(&p.direction), p.bus_width))
            .collect();
        ports.sort();
        h.str("ports");
        h.len(ports.len());
        for (name, direction, width) in ports {
            h.str(name);
            h.str(&direction);
            h.u64(u64::from(width));
        }

        let mut analyses: Vec<&AnalysisRec> = self.analyses.iter().map(|(_, a)| a).collect();
        analyses.sort_by(|a, b| a.id.cmp(&b.id));
        h.str("analyses");
        h.len(analyses.len());
        for a in analyses {
            h.str(&a.id);
            h.str(&enum_tag(&a.kind));
            h.flag(a.enabled);
            h.len(a.config.len());
            let mut keys: Vec<&String> = a.config.keys().collect();
            keys.sort();
            for key in keys {
                h.str(key);
                let mut text = String::new();
                canonical_json_value(&a.config[key], &mut text);
                h.str(&text);
            }
        }

        h.str("subsheets");
        h.len(self.subsheets.len());
        for (name, sub) in &self.subsheets {
            h.str(name);
            h.str(&sub.electrical_revision_sha256_with(resolve_pins));
        }
        h.finish()
    }

    /// Effective coordinate-invariant `refdes -> pin -> net` map of this sheet (no recursion).
    ///
    /// Semantic `pin_nets` seed the map. Unless the sheet is an unplaced coordinate-free import
    /// (no wires, no labels, every origin at zero), symbol-resolved `pins` are run through
    /// [`extract_connectivity`] and every pin that geometry ties to something non-trivial takes
    /// its extracted net, so a routed drawing is the source of truth while still-isolated pins
    /// keep their semantic net (exactly how the netlister resolves them).
    ///
    /// Net names never depend on coordinates or traversal order: explicitly named nets (labels,
    /// ports, wire hints) keep their name; an anonymous net adopts the smallest semantic
    /// `pin_nets` name among its pins when no other net claims it, else `net@<REFDES>.<PIN>` of its
    /// smallest pin.
    #[must_use]
    pub fn effective_pin_nets(&self, pins: Option<&[ResolvedPin]>) -> PinNetMap {
        let mut out: PinNetMap = BTreeMap::new();
        for (_, inst) in self.instances.iter() {
            let entry = out.entry(inst.refdes.clone()).or_default();
            for (pin, net) in &inst.pin_nets {
                let net = net.trim();
                if !net.is_empty() {
                    entry.insert(pin.clone(), net.to_owned());
                }
            }
        }
        let unplaced = self.wires.is_empty()
            && self.labels.is_empty()
            && self
                .instances
                .iter()
                .all(|(_, i)| i.origin == PointI64::default());
        let Some(pins) = pins.filter(|_| !unplaced) else {
            return out;
        };
        let Ok(graph) = extract_connectivity(self, pins) else {
            return out;
        };

        let mut claimed: BTreeSet<String> = BTreeSet::new();
        let mut names: BTreeMap<&str, String> = BTreeMap::new();
        let mut anonymous: Vec<(&PinRef, &str, &ExtractedNet)> = Vec::new();
        for (key, net) in &graph.nets {
            if is_trivial_net(net) {
                continue;
            }
            if net.explicit_names.contains(&net.name) {
                claimed.insert(net.name.clone());
                names.insert(key.as_str(), net.name.clone());
            } else if let Some(first) = net.pins.iter().min() {
                anonymous.push((first, key.as_str(), net));
            }
        }
        // Process anonymous nets in pin order so collisions resolve independently of the
        // extractor's traversal-order `net_NNNN` keys.
        anonymous.sort_by(|a, b| a.0.cmp(b.0));
        for (first, key, net) in anonymous {
            let hinted = net
                .pins
                .iter()
                .filter_map(|p| out.get(&p.refdes)?.get(&p.pin))
                .min()
                .filter(|n| !claimed.contains(*n))
                .cloned();
            let name = hinted.unwrap_or_else(|| format!("net@{}.{}", first.refdes, first.pin));
            claimed.insert(name.clone());
            names.insert(key, name);
        }
        for ((refdes, pin), key) in &graph.pin_to_net {
            if let Some(name) = names.get(key.as_str()) {
                out.entry(refdes.clone())
                    .or_default()
                    .insert(pin.clone(), name.clone());
            }
        }
        out
    }
}

/// A lone pin touching nothing drawn carries no geometric information.
fn is_trivial_net(net: &ExtractedNet) -> bool {
    net.pins.len() <= 1
        && net.wire_indices.is_empty()
        && net.explicit_names.is_empty()
        && net.port_names.is_empty()
        && net.label_kinds.is_empty()
}

/// `snake_case` serde tag of a unit enum (`"in_out"`, `"monte_carlo"`).
fn enum_tag<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

/// Canonical JSON text of `value` with object keys sorted at every depth (independent of
/// `serde_json`'s `preserve_order` feature).
fn canonical_json_value(value: &serde_json::Value, out: &mut String) {
    use serde_json::Value;
    match value {
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical_json_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical_json_value(&map[key], out);
            }
            out.push('}');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// Length-prefixed, type-tagged SHA-256 stream: no two distinct field sequences collide by
/// concatenation.
#[derive(Default)]
struct ElecHasher(Sha256);

impl ElecHasher {
    fn len(&mut self, n: usize) {
        self.u64(n as u64);
    }

    fn u64(&mut self, v: u64) {
        self.0.update(v.to_le_bytes());
    }

    fn flag(&mut self, b: bool) {
        self.0.update([u8::from(b)]);
    }

    fn str(&mut self, s: &str) {
        self.len(s.len());
        self.0.update(s.as_bytes());
    }

    fn opt(&mut self, s: Option<&str>) {
        match s {
            None => self.flag(false),
            Some(v) => {
                self.flag(true);
                self.str(v);
            }
        }
    }

    fn f64(&mut self, v: f64) {
        // `-0.0 == 0.0` electrically; every other value hashes by its exact bits.
        let v = if v == 0.0 { 0.0 } else { v };
        self.u64(v.to_bits());
    }

    /// Parameter value: SI-number literals by value, anything else (expressions, model names)
    /// by trimmed text.
    fn value(&mut self, raw: &str) {
        let text = raw.trim();
        match parse_si_number(text) {
            Ok(v) if v.is_finite() => {
                self.str("num");
                self.f64(v);
            }
            _ => {
                self.str("text");
                self.str(text);
            }
        }
    }

    fn params(&mut self, params: &BTreeMap<String, String>) {
        self.len(params.len());
        for (key, value) in params {
            self.str(key.trim());
            self.value(value);
        }
    }

    fn em_block(&mut self, em: Option<&EmBlockSpec>) {
        let Some(em) = em else {
            self.flag(false);
            return;
        };
        self.flag(true);
        self.str(&em.source);
        self.str(&em.stackup);
        self.opt(em.ports.as_deref());
        self.opt(em.tier.as_deref());
        self.len(em.params.len());
        for (key, value) in &em.params {
            self.str(key);
            self.f64(*value);
        }
        self.len(em.port_map.len());
        for (pin, port) in &em.port_map {
            self.str(pin);
            self.str(port);
        }
        for v in [em.f_start_ghz, em.f_stop_ghz] {
            self.flag(v.is_some());
            self.f64(v.unwrap_or(0.0));
        }
        self.flag(em.points.is_some());
        self.u64(em.points.unwrap_or(0) as u64);
    }

    fn finish(self) -> String {
        format!("sha256:{:x}", self.0.finalize())
    }
}

fn check_point_bounds(p: PointI64, limits: &ResourceLimits) -> SchemResult<()> {
    limits.check_coord(p.x)?;
    limits.check_coord(p.y)?;
    Ok(())
}
