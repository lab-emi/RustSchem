// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Generational-arena schematic database (`SchematicDb`) with deterministic canonical export
//! and SHA-256 revision hashing.

use std::collections::{BTreeMap, BTreeSet};

use rustc_hash::FxHashMap;
use sha2::{Digest, Sha256};

use crate::arena::{AnnotationId, Arena, InstId, JunctionId, LabelId, PortId, SimConfigId, WireId};
use crate::error::{SchemError, SchemResult};
use crate::geom::{GRID_STEP_MGU, PointI64};
use crate::limits::ResourceLimits;
use crate::schema::{
    AnalysisRec, AnnotationRec, InstanceRec, JunctionRec, NetLabelRec, PortRec, SHEET_SCHEMA_V1,
    SheetDoc, WireRec,
};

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
}

fn check_point_bounds(p: PointI64, limits: &ResourceLimits) -> SchemResult<()> {
    limits.check_coord(p.x)?;
    limits.check_coord(p.y)?;
    Ok(())
}
