// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Atomic `EditOp` transaction log powering GUI Undo/Redo, Agent `rustschem edit --ops`,
//! and `--base-rev` optimistic concurrency control.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::db::SchematicDb;
use crate::error::{SchemError, SchemResult};
use crate::geom::{PointI64, TransformD4};
use crate::limits::ResourceLimits;
use crate::schema::{
    AnalysisKind, AnalysisRec, AnnotationRec, EDIT_SCHEMA_V1, EmBlockSpec, InstanceRec,
    JunctionRec, LabelKind, NetLabelRec, PinDirection, PortRec, WireRec,
};

fn default_bus_width() -> u16 {
    1
}

fn default_true() -> bool {
    true
}

/// Atomic semantic or geometric schematic edit operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Place a new device or subcircuit instance.
    Place {
        refdes: String,
        symbol: String,
        #[serde(default)]
        variant: Option<String>,
        #[serde(default)]
        origin: PointI64,
        #[serde(default)]
        transform: TransformD4,
        #[serde(default)]
        params: BTreeMap<String, String>,
        #[serde(default)]
        em_block: Option<EmBlockSpec>,
    },
    /// Remove an existing instance by `refdes`.
    RemoveInstance { refdes: String },
    /// Move and/or re-orient an existing instance.
    MoveInstance {
        refdes: String,
        origin: PointI64,
        #[serde(default)]
        transform: Option<TransformD4>,
    },
    /// Set or update an instance parameter.
    SetParam {
        refdes: String,
        key: String,
        value: String,
    },
    /// Remove an instance parameter.
    RemoveParam { refdes: String, key: String },
    /// Set or update a sheet-level `.param`.
    SetSheetParam { key: String, value: String },
    /// Attach or replace an `EmBlockSpec` on an instance.
    SetEmBlock {
        refdes: String,
        em_block: Option<EmBlockSpec>,
    },
    /// Semantically connect a list of `REFDES.PIN` endpoints (or port names) to a named net.
    Connect { net: String, pins: Vec<String> },
    /// Rename a net across labels, ports, wire hints, and semantic `pin_nets`.
    RenameNet { old_name: String, new_name: String },
    /// Add an explicit wire segment.
    AddWire {
        p0: PointI64,
        p1: PointI64,
        #[serde(default)]
        net_hint: Option<String>,
        #[serde(default = "default_bus_width")]
        bus_width: u16,
    },
    /// Remove wires matching exact endpoints (order-insensitive).
    RemoveWire { p0: PointI64, p1: PointI64 },
    /// Add an explicit junction dot.
    AddJunction { pos: PointI64 },
    /// Add a net label.
    AddLabel {
        name: String,
        pos: PointI64,
        #[serde(default)]
        kind: LabelKind,
        #[serde(default = "default_bus_width")]
        bus_width: u16,
    },
    /// Add a hierarchical port.
    AddPort {
        name: String,
        #[serde(default)]
        direction: PinDirection,
        pos: PointI64,
        #[serde(default = "default_bus_width")]
        bus_width: u16,
    },
    /// Create or update a simulation analysis configuration.
    UpsertAnalysis {
        id: String,
        kind: AnalysisKind,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default)]
        config: BTreeMap<String, serde_json::Value>,
    },
    /// Remove an analysis configuration by ID.
    RemoveAnalysis { id: String },
    /// Add a freeform annotation.
    AddAnnotation {
        id: String,
        pos: PointI64,
        text: String,
        #[serde(default)]
        style: String,
    },
}

/// Batch edit payload (`rustschem.edit.v1`) submitted via CLI or Agent workflows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditBatch {
    pub schema: String,
    #[serde(default)]
    pub base_rev: Option<String>,
    #[serde(default)]
    pub auto_layout: Option<String>,
    pub ops: Vec<EditOp>,
}

/// Receipt returned after an atomic batch commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitReceipt {
    pub prev_rev: String,
    pub new_rev: String,
    pub ops_applied: usize,
}

/// Snapshot-backed Undo/Redo transaction log guaranteeing atomic all-or-nothing commits.
#[derive(Debug, Clone)]
pub struct TransactionLog {
    undo_stack: Vec<SchematicDb>,
    redo_stack: Vec<SchematicDb>,
    max_history: usize,
}

impl Default for TransactionLog {
    fn default() -> Self {
        Self::new(1)
    }
}

impl TransactionLog {
    #[must_use]
    pub fn new(max_history: usize) -> Self {
        Self {
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            max_history: max_history.max(1),
        }
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo_stack.len()
    }

    /// Apply a batch atomically. If `base_rev` mismatches or any operation fails, `db` is untouched.
    pub fn apply_batch(
        &mut self,
        db: &mut SchematicDb,
        batch: &EditBatch,
        limits: &ResourceLimits,
    ) -> SchemResult<CommitReceipt> {
        if batch.schema != EDIT_SCHEMA_V1 {
            return Err(SchemError::UnsupportedSchema {
                expected: EDIT_SCHEMA_V1.to_owned(),
                found: batch.schema.clone(),
            });
        }
        limits.check_usize("edit_ops", batch.ops.len(), limits.max_edit_ops)?;

        let prev_rev = db.revision_sha256()?;
        if let Some(expected) = &batch.base_rev {
            if expected != &prev_rev {
                return Err(SchemError::RevisionConflict {
                    expected: expected.clone(),
                    actual: prev_rev,
                });
            }
        }

        // Stage mutations on a clone so any error at op `k` rolls back cleanly with zero side effects.
        let mut staged = db.clone();
        for op in &batch.ops {
            apply_single_op(&mut staged, op, limits)?;
        }

        // Validate resulting database resource bounds.
        limits.check_usize("instances", staged.instances.len(), limits.max_instances)?;
        limits.check_usize("wires", staged.wires.len(), limits.max_wires)?;
        limits.check_usize("junctions", staged.junctions.len(), limits.max_junctions)?;
        limits.check_usize("labels", staged.labels.len(), limits.max_labels)?;
        limits.check_usize("ports", staged.ports.len(), limits.max_ports)?;
        limits.check_usize("analyses", staged.analyses.len(), limits.max_analyses)?;
        limits.check_usize(
            "annotations",
            staged.annotations.len(),
            limits.max_annotations,
        )?;

        let new_rev = staged.revision_sha256()?;
        let prev_snapshot = std::mem::replace(db, staged);
        self.undo_stack.push(prev_snapshot);
        if self.undo_stack.len() > self.max_history {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();

        Ok(CommitReceipt {
            prev_rev,
            new_rev,
            ops_applied: batch.ops.len(),
        })
    }

    /// Undo the most recent committed batch.
    pub fn undo(&mut self, db: &mut SchematicDb) -> bool {
        if let Some(prev) = self.undo_stack.pop() {
            let current = std::mem::replace(db, prev);
            self.redo_stack.push(current);
            true
        } else {
            false
        }
    }

    /// Redo the most recently undone batch.
    pub fn redo(&mut self, db: &mut SchematicDb) -> bool {
        if let Some(next) = self.redo_stack.pop() {
            let current = std::mem::replace(db, next);
            self.undo_stack.push(current);
            true
        } else {
            false
        }
    }
}

/// Apply one [`EditOp`] directly onto `db`.
pub fn apply_single_op(
    db: &mut SchematicDb,
    op: &EditOp,
    limits: &ResourceLimits,
) -> SchemResult<()> {
    match op {
        EditOp::Place {
            refdes,
            symbol,
            variant,
            origin,
            transform,
            params,
            em_block,
        } => {
            limits.check_usize("instances", db.instances.len() + 1, limits.max_instances)?;
            limits.check_coord(origin.x)?;
            limits.check_coord(origin.y)?;
            db.add_instance(InstanceRec {
                refdes: refdes.clone(),
                symbol: symbol.clone(),
                subsheet: None,
                variant: variant.clone(),
                origin: *origin,
                transform: *transform,
                params: params.clone(),
                pin_nets: BTreeMap::new(),
                label_offset: None,
                em_block: em_block.clone(),
                spice_ignore: false,
                lvs_ignore: false,
                locked: false,
            })?;
        }
        EditOp::RemoveInstance { refdes } => {
            db.remove_instance_by_refdes(refdes)?;
        }
        EditOp::MoveInstance {
            refdes,
            origin,
            transform,
        } => {
            limits.check_coord(origin.x)?;
            limits.check_coord(origin.y)?;
            let id = db
                .find_instance(refdes)
                .ok_or_else(|| SchemError::NotFound {
                    kind: "instance",
                    name: refdes.clone(),
                })?;
            if let Some(inst) = db.instances.get_mut(id) {
                inst.origin = *origin;
                if let Some(t) = transform {
                    inst.transform = *t;
                }
            }
        }
        EditOp::SetParam { refdes, key, value } => {
            if key.trim().is_empty() {
                return Err(SchemError::InvalidOp(
                    "set_param requires non-empty key".to_owned(),
                ));
            }
            let id = db
                .find_instance(refdes)
                .ok_or_else(|| SchemError::NotFound {
                    kind: "instance",
                    name: refdes.clone(),
                })?;
            if let Some(inst) = db.instances.get_mut(id) {
                inst.params.insert(key.clone(), value.clone());
            }
        }
        EditOp::RemoveParam { refdes, key } => {
            let id = db
                .find_instance(refdes)
                .ok_or_else(|| SchemError::NotFound {
                    kind: "instance",
                    name: refdes.clone(),
                })?;
            if let Some(inst) = db.instances.get_mut(id) {
                inst.params.remove(key);
            }
        }
        EditOp::SetSheetParam { key, value } => {
            if key.trim().is_empty() {
                return Err(SchemError::InvalidOp(
                    "set_sheet_param requires non-empty key".to_owned(),
                ));
            }
            db.params.insert(key.clone(), value.clone());
        }
        EditOp::SetEmBlock { refdes, em_block } => {
            if let Some(em) = em_block {
                em.validate()?;
            }
            let id = db
                .find_instance(refdes)
                .ok_or_else(|| SchemError::NotFound {
                    kind: "instance",
                    name: refdes.clone(),
                })?;
            if let Some(inst) = db.instances.get_mut(id) {
                inst.em_block = em_block.clone();
            }
        }
        EditOp::Connect { net, pins } => {
            if net.trim().is_empty() || pins.is_empty() {
                return Err(SchemError::InvalidOp(
                    "connect requires a non-empty net name and at least one pin".to_owned(),
                ));
            }
            // Validate every endpoint before changing even the first pin.
            let mut targets = Vec::with_capacity(pins.len());
            for spec in pins {
                let Some((refdes, pin)) = spec.split_once('.') else {
                    return Err(SchemError::InvalidOp(format!(
                        "connect pin `{spec}` must use `REFDES.PIN` format"
                    )));
                };
                if pin.trim().is_empty() {
                    return Err(SchemError::InvalidOp(format!(
                        "connect pin `{spec}` has empty pin name"
                    )));
                }
                let id = db
                    .find_instance(refdes)
                    .ok_or_else(|| SchemError::NotFound {
                        kind: "instance",
                        name: refdes.to_owned(),
                    })?;
                targets.push((id, pin));
            }
            for (id, pin) in targets {
                if let Some(inst) = db.instances.get_mut(id) {
                    inst.pin_nets.insert(pin.to_owned(), net.clone());
                }
            }
        }
        EditOp::RenameNet { old_name, new_name } => {
            if old_name.trim().is_empty() || new_name.trim().is_empty() {
                return Err(SchemError::InvalidOp(
                    "rename_net requires non-empty old_name and new_name".to_owned(),
                ));
            }
            for (_, label) in db.labels.iter_mut() {
                if label.name == *old_name {
                    label.name = new_name.clone();
                }
            }
            for (_, port) in db.ports.iter_mut() {
                if port.name == *old_name {
                    port.name = new_name.clone();
                }
            }
            for (_, wire) in db.wires.iter_mut() {
                if wire.net_hint.as_deref() == Some(old_name.as_str()) {
                    wire.net_hint = Some(new_name.clone());
                }
            }
            for (_, inst) in db.instances.iter_mut() {
                for net in inst.pin_nets.values_mut() {
                    if net == old_name {
                        *net = new_name.clone();
                    }
                }
            }
        }
        EditOp::AddWire {
            p0,
            p1,
            net_hint,
            bus_width,
        } => {
            limits.check_coord(p0.x)?;
            limits.check_coord(p0.y)?;
            limits.check_coord(p1.x)?;
            limits.check_coord(p1.y)?;
            if p0 == p1 {
                return Err(SchemError::InvalidOp(
                    "add_wire requires distinct endpoints".to_owned(),
                ));
            }
            limits.check_usize("wires", db.wires.len() + 1, limits.max_wires)?;
            db.add_wire(WireRec {
                p0: *p0,
                p1: *p1,
                net_hint: net_hint.clone(),
                bus_width: (*bus_width).max(1),
                locked: false,
            });
        }
        EditOp::RemoveWire { p0, p1 } => {
            let (a, b) = if p0 <= p1 { (*p0, *p1) } else { (*p1, *p0) };
            let target = db
                .wires
                .iter()
                .filter(|(_, w)| {
                    let (wa, wb) = if w.p0 <= w.p1 {
                        (w.p0, w.p1)
                    } else {
                        (w.p1, w.p0)
                    };
                    wa == a && wb == b
                })
                // Coincident wires can have distinct hints, widths or lock flags.
                .min_by_key(|(_, w)| *w)
                .map(|(id, _)| id);
            let Some(id) = target else {
                return Err(SchemError::NotFound {
                    kind: "wire",
                    name: format!("({},{})->({},{})", a.x, a.y, b.x, b.y),
                });
            };
            db.wires.remove(id);
        }
        EditOp::AddJunction { pos } => {
            limits.check_coord(pos.x)?;
            limits.check_coord(pos.y)?;
            limits.check_usize("junctions", db.junctions.len() + 1, limits.max_junctions)?;
            db.add_junction(JunctionRec {
                pos: *pos,
                explicit: true,
            });
        }
        EditOp::AddLabel {
            name,
            pos,
            kind,
            bus_width,
        } => {
            if name.trim().is_empty() {
                return Err(SchemError::InvalidOp(
                    "add_label requires a non-empty name".to_owned(),
                ));
            }
            limits.check_coord(pos.x)?;
            limits.check_coord(pos.y)?;
            limits.check_usize("labels", db.labels.len() + 1, limits.max_labels)?;
            db.add_label(NetLabelRec {
                name: name.clone(),
                pos: *pos,
                kind: *kind,
                bus_width: (*bus_width).max(1),
                orientation: None,
            });
        }
        EditOp::AddPort {
            name,
            direction,
            pos,
            bus_width,
        } => {
            if name.trim().is_empty() {
                return Err(SchemError::InvalidOp(
                    "add_port requires a non-empty name".to_owned(),
                ));
            }
            limits.check_coord(pos.x)?;
            limits.check_coord(pos.y)?;
            limits.check_usize("ports", db.ports.len() + 1, limits.max_ports)?;
            db.add_port(PortRec {
                name: name.clone(),
                direction: *direction,
                pos: *pos,
                bus_width: (*bus_width).max(1),
                orientation: None,
            });
        }
        EditOp::UpsertAnalysis {
            id,
            kind,
            enabled,
            config,
        } => {
            if id.trim().is_empty() {
                return Err(SchemError::InvalidOp(
                    "upsert_analysis requires a non-empty id".to_owned(),
                ));
            }
            if db.analyses.len() >= limits.max_analyses
                && !db.analyses.iter().any(|(_, a)| a.id == *id)
            {
                limits.check_usize("analyses", db.analyses.len() + 1, limits.max_analyses)?;
            }
            db.upsert_analysis(AnalysisRec {
                id: id.clone(),
                kind: *kind,
                enabled: *enabled,
                config: config.clone(),
            });
        }
        EditOp::RemoveAnalysis { id } => {
            db.remove_analysis_by_id(id)?;
        }
        EditOp::AddAnnotation {
            id,
            pos,
            text,
            style,
        } => {
            limits.check_coord(pos.x)?;
            limits.check_coord(pos.y)?;
            limits.check_usize(
                "annotations",
                db.annotations.len() + 1,
                limits.max_annotations,
            )?;
            db.add_annotation(AnnotationRec {
                id: id.clone(),
                pos: *pos,
                text: text.clone(),
                style: style.clone(),
            });
        }
    }
    Ok(())
}
