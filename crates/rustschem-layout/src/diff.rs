// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Structural electrical topology & parameter diff between two schematic sheets.
//!
//! The diff is geometry-agnostic: moving, re-orienting, re-routing, or re-annotating a sheet
//! never produces a difference. Only electrical content is compared:
//! - instance set, symbol IDs, instance parameters, and netlist-relevant attributes
//!   (`variant`, `subsheet`, `em_block`, `spice_ignore`, `lvs_ignore`) as `@`-prefixed pseudo-params;
//! - per-pin net membership, using exact geometric connectivity extraction when the sheet carries
//!   wires or labels and falling back to semantic `pin_nets` for unrouted pins;
//! - the net set (pin-connected nets and hierarchical port names);
//! - sheet `.param`s, `@pdk`, and `@analysis.*` simulation settings;
//! - common subsheets recursively (`<subsheet>/` prefixed), added/removed subsheets as `@subsheet.*`.
//!
//! Every output list is sorted, so identical inputs yield byte-identical JSON.

use std::collections::{BTreeMap, BTreeSet};

use rustschem_core::{
    ConnectivityGraph, ExtractedNet, InstanceRec, SchemResult, SchematicDb, parse_si_number,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::extract_sheet_connectivity;

/// Parameter delta for a modified instance or sheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamChange {
    pub key: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Instance-level modification record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceDiff {
    pub refdes: String,
    pub symbol_before: String,
    pub symbol_after: String,
    pub param_changes: Vec<ParamChange>,
    /// `pin -> (net_before, net_after)` for every pin whose net membership changed.
    pub pin_net_changes: BTreeMap<String, (Option<String>, Option<String>)>,
}

/// Complete electrical topology diff report between two schematics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchematicDiff {
    pub identical: bool,
    pub rev_a: String,
    pub rev_b: String,
    pub added_instances: Vec<String>,
    pub removed_instances: Vec<String>,
    pub modified_instances: Vec<InstanceDiff>,
    pub added_nets: Vec<String>,
    pub removed_nets: Vec<String>,
    pub sheet_param_changes: Vec<ParamChange>,
}

impl SchematicDiff {
    /// Refdes of every added or modified instance (sorted, deduplicated).
    #[must_use]
    pub fn changed_refdes(&self) -> Vec<String> {
        let set: BTreeSet<&String> = self
            .added_instances
            .iter()
            .chain(self.modified_instances.iter().map(|m| &m.refdes))
            .collect();
        set.into_iter().cloned().collect()
    }
}

/// Compute a deterministic structural electrical diff between `a` and `b`.
pub fn diff_schematics(
    a: &SchematicDb,
    b: &SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<SchematicDiff> {
    let mut diff = SchematicDiff {
        rev_a: a.revision_sha256()?,
        rev_b: b.revision_sha256()?,
        ..SchematicDiff::default()
    };
    diff_sheet_into(a, b, symbols, "", &mut diff)?;

    diff.added_instances.sort();
    diff.removed_instances.sort();
    diff.modified_instances
        .sort_by(|x, y| x.refdes.cmp(&y.refdes));
    diff.added_nets.sort();
    diff.removed_nets.sort();
    diff.sheet_param_changes.sort_by(|x, y| x.key.cmp(&y.key));
    diff.identical = diff.added_instances.is_empty()
        && diff.removed_instances.is_empty()
        && diff.modified_instances.is_empty()
        && diff.added_nets.is_empty()
        && diff.removed_nets.is_empty()
        && diff.sheet_param_changes.is_empty();
    Ok(diff)
}

fn diff_sheet_into(
    a: &SchematicDb,
    b: &SchematicDb,
    symbols: &SymbolLibrary,
    prefix: &str,
    out: &mut SchematicDiff,
) -> SchemResult<()> {
    let view_a = ElectricalView::build(a, symbols)?;
    let view_b = ElectricalView::build(b, symbols)?;
    let scoped = |s: &str| format!("{prefix}{s}");

    for (refdes, inst_b) in &view_b.instances {
        match view_a.instances.get(refdes) {
            None => out.added_instances.push(scoped(refdes)),
            Some(inst_a) => {
                let param_changes = diff_string_maps(&inst_a.params, &inst_b.params);
                let pin_net_changes = diff_pin_nets(&inst_a.pin_nets, &inst_b.pin_nets);
                if inst_a.symbol != inst_b.symbol
                    || !param_changes.is_empty()
                    || !pin_net_changes.is_empty()
                {
                    out.modified_instances.push(InstanceDiff {
                        refdes: scoped(refdes),
                        symbol_before: inst_a.symbol.clone(),
                        symbol_after: inst_b.symbol.clone(),
                        param_changes,
                        pin_net_changes,
                    });
                }
            }
        }
    }
    out.removed_instances.extend(
        view_a
            .instances
            .keys()
            .filter(|r| !view_b.instances.contains_key(*r))
            .map(|r| scoped(r)),
    );
    out.added_nets
        .extend(view_b.nets.difference(&view_a.nets).map(|n| scoped(n)));
    out.removed_nets
        .extend(view_a.nets.difference(&view_b.nets).map(|n| scoped(n)));
    out.sheet_param_changes.extend(
        diff_string_maps(&view_a.sheet_params, &view_b.sheet_params)
            .into_iter()
            .map(|c| ParamChange {
                key: scoped(&c.key),
                ..c
            }),
    );

    for (name, sub_a) in &a.subsheets {
        let key = format!("{prefix}@subsheet.{name}");
        match b.subsheets.get(name) {
            Some(sub_b) => {
                diff_sheet_into(sub_a, sub_b, symbols, &format!("{prefix}{name}/"), out)?;
            }
            None => out.sheet_param_changes.push(ParamChange {
                key,
                before: Some(sub_a.revision_sha256()?),
                after: None,
            }),
        }
    }
    for (name, sub_b) in &b.subsheets {
        if !a.subsheets.contains_key(name) {
            out.sheet_param_changes.push(ParamChange {
                key: format!("{prefix}@subsheet.{name}"),
                before: None,
                after: Some(sub_b.revision_sha256()?),
            });
        }
    }
    Ok(())
}

/// Electrically relevant snapshot of a single instance.
#[derive(Debug)]
struct InstSnapshot {
    symbol: String,
    /// Instance params plus `@`-prefixed netlist-relevant pseudo-params.
    params: BTreeMap<String, String>,
    /// Effective `pin -> net` membership.
    pin_nets: BTreeMap<String, String>,
}

/// Geometry-free electrical view of one sheet (no recursion into subsheets).
#[derive(Debug)]
struct ElectricalView {
    instances: BTreeMap<String, InstSnapshot>,
    nets: BTreeSet<String>,
    sheet_params: BTreeMap<String, String>,
}

impl ElectricalView {
    fn build(db: &SchematicDb, symbols: &SymbolLibrary) -> SchemResult<Self> {
        let mut pin_nets = effective_pin_nets(db, symbols)?;
        let mut instances = BTreeMap::new();
        let mut nets: BTreeSet<String> = db.ports.iter().map(|(_, p)| p.name.clone()).collect();
        for (_, inst) in db.instances.iter() {
            let pins = pin_nets.remove(&inst.refdes).unwrap_or_default();
            nets.extend(pins.values().cloned());
            instances.insert(
                inst.refdes.clone(),
                InstSnapshot {
                    symbol: inst.symbol.clone(),
                    params: instance_params(inst),
                    pin_nets: pins,
                },
            );
        }

        let mut sheet_params = db.params.clone();
        if let Some(pdk) = &db.pdk {
            sheet_params.insert("@pdk".to_owned(), pdk.clone());
        }
        for (_, an) in db.analyses.iter() {
            let base = format!("@analysis.{}", an.id);
            sheet_params.insert(format!("{base}.kind"), format!("{:?}", an.kind));
            sheet_params.insert(format!("{base}.enabled"), an.enabled.to_string());
            for (k, v) in &an.config {
                sheet_params.insert(format!("{base}.{k}"), v.to_string());
            }
        }
        Ok(Self {
            instances,
            nets,
            sheet_params,
        })
    }
}

/// Instance params plus netlist-relevant attributes encoded as `@`-prefixed pseudo-params.
fn instance_params(inst: &InstanceRec) -> BTreeMap<String, String> {
    let mut p = inst.params.clone();
    if let Some(v) = &inst.variant {
        p.insert("@variant".to_owned(), v.clone());
    }
    if let Some(s) = &inst.subsheet {
        p.insert("@subsheet".to_owned(), s.clone());
    }
    if inst.spice_ignore {
        p.insert("@spice_ignore".to_owned(), "true".to_owned());
    }
    if inst.lvs_ignore {
        p.insert("@lvs_ignore".to_owned(), "true".to_owned());
    }
    if let Some(em) = &inst.em_block {
        p.insert("@em_block.source".to_owned(), em.source.clone());
        p.insert("@em_block.stackup".to_owned(), em.stackup.clone());
        let opt = [
            ("ports", em.ports.clone()),
            ("tier", em.tier.clone()),
            ("f_start_ghz", em.f_start_ghz.map(|v| v.to_string())),
            ("f_stop_ghz", em.f_stop_ghz.map(|v| v.to_string())),
            ("points", em.points.map(|v| v.to_string())),
        ];
        for (k, v) in opt {
            if let Some(v) = v {
                p.insert(format!("@em_block.{k}"), v);
            }
        }
        for (k, v) in &em.params {
            p.insert(format!("@em_block.params.{k}"), v.to_string());
        }
        for (k, v) in &em.port_map {
            p.insert(format!("@em_block.port_map.{k}"), v.clone());
        }
    }
    p
}

/// Effective `refdes -> pin -> net` map.
///
/// Semantic `pin_nets` seed the map. When the sheet carries drawn connectivity (wires or labels),
/// every pin that geometry ties to something non-trivial is overridden by its extracted net, so a
/// routed drawing is the source of truth while still-unrouted pins keep their semantic net.
fn effective_pin_nets(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<BTreeMap<String, BTreeMap<String, String>>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (_, inst) in db.instances.iter() {
        let pins = out.entry(inst.refdes.clone()).or_default();
        for (pin, net) in &inst.pin_nets {
            if !net.trim().is_empty() {
                pins.insert(pin.clone(), net.clone());
            }
        }
    }
    if db.wires.is_empty() && db.labels.is_empty() {
        return Ok(out);
    }

    let graph = extract_sheet_connectivity(db, symbols)?;
    let names = canonical_net_names(&graph, &out);
    for ((refdes, pin), net_key) in &graph.pin_to_net {
        let (Some(net), Some(name)) = (graph.nets.get(net_key), names.get(net_key)) else {
            continue;
        };
        if is_trivial_net(net) {
            continue;
        }
        out.entry(refdes.clone())
            .or_default()
            .insert(pin.clone(), name.clone());
    }
    Ok(out)
}

/// A lone pin touching nothing drawn carries no geometric information.
fn is_trivial_net(net: &ExtractedNet) -> bool {
    net.pins.len() <= 1
        && net.wire_indices.is_empty()
        && net.explicit_names.is_empty()
        && net.port_names.is_empty()
        && net.label_kinds.is_empty()
}

/// Geometry-independent names for extracted nets: explicitly named nets keep the extractor's
/// canonical name; anonymous nets adopt the smallest semantic `pin_nets` name of their pins, or
/// `net@<REFDES>.<PIN>` of their smallest pin, never a traversal-order-dependent auto name.
fn canonical_net_names(
    graph: &ConnectivityGraph,
    semantic: &BTreeMap<String, BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    graph
        .nets
        .iter()
        .map(|(key, net)| {
            let name = if !net.explicit_names.is_empty() || !net.port_names.is_empty() {
                net.name.clone()
            } else {
                net.pins
                    .iter()
                    .filter_map(|p| semantic.get(&p.refdes)?.get(&p.pin))
                    .min()
                    .cloned()
                    .or_else(|| {
                        net.pins
                            .iter()
                            .min()
                            .map(|p| format!("net@{}.{}", p.refdes, p.pin))
                    })
                    .unwrap_or_else(|| net.name.clone())
            };
            (key.clone(), name)
        })
        .collect()
}

/// Values are equal if textually identical or if both parse to the exact same SI number
/// (`10u` == `10e-6` == `0.00001`).
fn values_equivalent(a: &str, b: &str) -> bool {
    a == b
        || matches!(
            (parse_si_number(a), parse_si_number(b)),
            (Ok(x), Ok(y)) if x == y
        )
}

fn diff_string_maps(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Vec<ParamChange> {
    let keys: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter_map(|k| {
            let (x, y) = (before.get(k), after.get(k));
            let same = match (x, y) {
                (Some(x), Some(y)) => values_equivalent(x, y),
                (None, None) => true,
                _ => false,
            };
            (!same).then(|| ParamChange {
                key: k.clone(),
                before: x.cloned(),
                after: y.cloned(),
            })
        })
        .collect()
}

fn diff_pin_nets(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> BTreeMap<String, (Option<String>, Option<String>)> {
    let pins: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    pins.into_iter()
        .filter_map(|pin| {
            let (x, y) = (before.get(pin), after.get(pin));
            (x != y).then(|| (pin.clone(), (x.cloned(), y.cloned())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use rustschem_core::{
        EDIT_SCHEMA_V1, EditBatch, EditOp, PointI64, ResourceLimits, TransactionLog,
    };

    use super::*;

    fn semantic_amp() -> SchematicDb {
        let mut db = SchematicDb::new("amp", Some("ihp-sg13g2".to_owned()));
        let ops = vec![
            place("M1", "ihp:sg13_lv_nmos", &[("w", "10u"), ("l", "0.13u")]),
            place("M2", "ihp:sg13_lv_nmos", &[("w", "10u"), ("l", "0.13u")]),
            place("R1", "analog_basic:res", &[("r", "10k")]),
            connect("tail", &["M1.S", "M2.S"]),
            connect("vinp", &["M1.G"]),
            connect("vinn", &["M2.G"]),
            connect("vout", &["M1.D", "R1.N"]),
            connect("vdd", &["R1.P"]),
            connect("vss", &["M1.B", "M2.B"]),
        ];
        apply(&mut db, ops);
        db
    }

    fn place(refdes: &str, symbol: &str, params: &[(&str, &str)]) -> EditOp {
        EditOp::Place {
            refdes: refdes.to_owned(),
            symbol: symbol.to_owned(),
            variant: None,
            origin: PointI64::default(),
            transform: rustschem_core::TransformD4::R0,
            params: params
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            em_block: None,
        }
    }

    fn connect(net: &str, pins: &[&str]) -> EditOp {
        EditOp::Connect {
            net: net.to_owned(),
            pins: pins.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    fn apply(db: &mut SchematicDb, ops: Vec<EditOp>) {
        let batch = EditBatch {
            schema: EDIT_SCHEMA_V1.to_owned(),
            base_rev: None,
            auto_layout: None,
            ops,
        };
        TransactionLog::default()
            .apply_batch(db, &batch, &ResourceLimits::default())
            .expect("batch applies");
    }

    #[test]
    fn identical_sheets_and_geometry_only_moves_are_identical() {
        let lib = SymbolLibrary::builtin();
        let a = semantic_amp();
        let d = diff_schematics(&a, &a, &lib).expect("diff");
        assert!(d.identical);
        assert_eq!(d.rev_a, d.rev_b);

        let mut moved = a.clone();
        apply(
            &mut moved,
            vec![EditOp::MoveInstance {
                refdes: "M2".to_owned(),
                origin: PointI64::new(50_000, 0),
                transform: Some(rustschem_core::TransformD4::My),
            }],
        );
        let d = diff_schematics(&a, &moved, &lib).expect("diff");
        assert_ne!(d.rev_a, d.rev_b);
        assert!(
            d.identical,
            "pure geometry move must be electrically identical: {d:?}"
        );
    }

    #[test]
    fn reports_sorted_instance_param_pin_net_and_sheet_changes() {
        let lib = SymbolLibrary::builtin();
        let a = semantic_amp();
        let mut b = a.clone();
        apply(
            &mut b,
            vec![
                EditOp::SetParam {
                    refdes: "M1".to_owned(),
                    key: "w".to_owned(),
                    value: "16u".to_owned(),
                },
                // SI-equivalent rewrite is not a change.
                EditOp::SetParam {
                    refdes: "M2".to_owned(),
                    key: "w".to_owned(),
                    value: "10e-6".to_owned(),
                },
                EditOp::RemoveInstance {
                    refdes: "R1".to_owned(),
                },
                place("C1", "analog_basic:cap", &[("c", "1p")]),
                place("A0", "analog_basic:res", &[]),
                connect("vbias", &["M2.G"]),
                connect("vout", &["C1.P"]),
                EditOp::SetSheetParam {
                    key: "VDD".to_owned(),
                    value: "1.2".to_owned(),
                },
            ],
        );
        let d = diff_schematics(&a, &b, &lib).expect("diff");
        assert!(!d.identical);
        assert_eq!(d.added_instances, ["A0", "C1"]);
        assert_eq!(d.removed_instances, ["R1"]);
        assert_eq!(d.added_nets, ["vbias"]);
        assert_eq!(d.removed_nets, ["vdd", "vinn"]);
        assert_eq!(d.modified_instances.len(), 2);
        let m1 = &d.modified_instances[0];
        assert_eq!(m1.refdes, "M1");
        assert_eq!(
            m1.param_changes,
            [ParamChange {
                key: "w".to_owned(),
                before: Some("10u".to_owned()),
                after: Some("16u".to_owned()),
            }]
        );
        assert!(m1.pin_net_changes.is_empty());
        let m2 = &d.modified_instances[1];
        assert_eq!(m2.refdes, "M2");
        assert!(m2.param_changes.is_empty());
        assert_eq!(
            m2.pin_net_changes.get("G"),
            Some(&(Some("vinn".to_owned()), Some("vbias".to_owned())))
        );
        assert_eq!(d.sheet_param_changes.len(), 1);
        assert_eq!(d.sheet_param_changes[0].key, "VDD");
        assert_eq!(d.changed_refdes(), ["A0", "C1", "M1", "M2"]);

        // Determinism: identical inputs yield identical reports.
        assert_eq!(d, diff_schematics(&a, &b, &lib).expect("diff"));
    }

    #[test]
    fn symbol_swap_and_lvs_ignore_are_electrical_changes() {
        let lib = SymbolLibrary::builtin();
        let a = semantic_amp();
        let mut b = a.clone();
        let id = b.find_instance("M1").expect("M1");
        if let Some(inst) = b.instances.get_mut(id) {
            inst.symbol = "ihp:sg13_lv_pmos".to_owned();
            inst.lvs_ignore = true;
        }
        let d = diff_schematics(&a, &b, &lib).expect("diff");
        assert_eq!(d.modified_instances.len(), 1);
        let m = &d.modified_instances[0];
        assert_eq!(m.symbol_before, "ihp:sg13_lv_nmos");
        assert_eq!(m.symbol_after, "ihp:sg13_lv_pmos");
        assert_eq!(m.param_changes[0].key, "@lvs_ignore");
    }
}
