// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Analog topology primitive recognizer and symmetric Razavi-style schematic auto-placer.

use std::collections::{BTreeMap, BTreeSet};

use rustschem_core::{
    GRID_STEP_MGU as G, LabelKind, PinDirection, PointI64, SchemError, SchemResult, SchematicDb,
    TransformD4, erc::rail_kind,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::extract_sheet_connectivity;

/// Recognized analog/RF circuit symmetry or structural primitive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnalogPrimitive {
    DiffPair {
        left: String,
        right: String,
        tail_net: String,
    },
    CurrentMirror {
        reference: String,
        mirrors: Vec<String>,
        gate_net: String,
    },
    CascodeStack {
        bottom: String,
        top: String,
        mid_net: String,
    },
    InverterPair {
        pmos: String,
        nmos: String,
        gate_net: String,
        drain_net: String,
    },
    SourceFollower {
        device: String,
        out_net: String,
    },
    RcBranch {
        res: String,
        cap: String,
        shared_net: String,
    },
    LcTank {
        ind: String,
        cap: String,
        shared_net: String,
    },
}

/// Configuration for `auto_layout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoLayoutConfig {
    pub style: String,
    pub symmetry: bool,
    pub route: bool,
    pub avoid_label_collisions: bool,
}

impl Default for AutoLayoutConfig {
    fn default() -> Self {
        Self {
            style: "razavi".to_owned(),
            symmetry: true,
            route: true,
            avoid_label_collisions: true,
        }
    }
}

/// Summary returned by `auto_layout` for CLI receipts and verification gates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoLayoutReport {
    pub primitives: Vec<AnalogPrimitive>,
    pub placed_instances: usize,
    pub routed_nets: usize,
    pub wire_segments: usize,
    pub junctions: usize,
    pub labels_placed: usize,
    pub body_crossings: usize,
}

pub(crate) type Topology = BTreeMap<String, BTreeMap<String, String>>;

/// Capture connectivity *before* moving any origins. Unplaced netlists often
/// put every device at (0,0), so coincident pins there must not add edges.
pub(crate) fn topology(db: &SchematicDb, symbols: &SymbolLibrary) -> SchemResult<Topology> {
    let mut result: Topology = db
        .instances
        .iter()
        .map(|(_, i)| (i.refdes.clone(), i.pin_nets.clone()))
        .collect();
    if result.len() != db.instances.len() {
        return Err(SchemError::InvalidOp("Duplicate instance in layout".into()));
    }
    let empty_drawing = db.wires.is_empty() && db.labels.is_empty() && db.ports.is_empty();
    if empty_drawing && result.values().any(|pins| !pins.is_empty()) {
        return Ok(result);
    }
    if result.values().any(BTreeMap::is_empty) {
        let graph = extract_sheet_connectivity(db, symbols)?;
        for (name, net) in graph.nets {
            if net.pins.len() == 1 && net.explicit_names.is_empty() && net.wire_indices.is_empty() {
                continue;
            }
            for pin in net.pins {
                result
                    .entry(pin.refdes)
                    .or_default()
                    .entry(pin.pin)
                    .or_insert_with(|| name.clone());
            }
        }
    }
    Ok(result)
}

#[derive(Clone, Copy)]
struct Transistor<'a> {
    id: &'a str,
    p_type: bool,
    bjt: bool,
    gate: &'a str,
    drain: &'a str,
    source: &'a str,
}

fn is_p_type(symbol: &str) -> bool {
    ["pmos", "pfet", "pnp"].iter().any(|p| symbol.contains(p))
}

fn recognize(db: &SchematicDb, symbols: &SymbolLibrary, nets: &Topology) -> Vec<AnalogPrimitive> {
    let mut output = Vec::new();
    let mut gates = BTreeMap::<_, Vec<Transistor>>::new();
    let mut sources = BTreeMap::<_, Vec<Transistor>>::new();
    let mut transistors = Vec::new();
    let mut counts = BTreeMap::new();
    let mut passive = BTreeMap::<_, Vec<_>>::new();
    let ports: BTreeSet<_> = db.ports.iter().map(|(_, p)| p.name.as_str()).collect();
    let rails: BTreeSet<_> = db
        .labels
        .iter()
        .filter(|(_, l)| matches!(l.kind, LabelKind::Ground | LabelKind::Supply))
        .map(|(_, l)| l.name.as_str())
        .collect();
    let rail = |name: &str| rail_kind(name).is_some() || rails.contains(name);

    for (id, pins) in nets {
        let Some(inst) = db.find_instance(id).and_then(|i| db.instances.get(i)) else {
            continue;
        };
        let prefix = symbols.get(&inst.symbol).map(|d| d.refdes_prefix.as_str());
        for net in pins.values() {
            *counts.entry(net.as_str()).or_insert(0usize) += 1;
            if !rail(net)
                && let Some(kind @ ("R" | "C" | "L")) = prefix
            {
                passive.entry(net.as_str()).or_default().push((kind, id));
            }
        }
        let bjt = prefix == Some("Q");
        if !bjt && prefix != Some("M") {
            continue;
        }
        let (g, d, s) = if bjt {
            ("B", "C", "E")
        } else {
            ("G", "D", "S")
        };
        let (Some(gate), Some(drain), Some(source)) = (pins.get(g), pins.get(d), pins.get(s))
        else {
            continue;
        };
        let t = Transistor {
            id,
            p_type: is_p_type(&inst.symbol),
            bjt,
            gate,
            drain,
            source,
        };
        gates.entry((t.p_type, bjt, t.gate)).or_default().push(t);
        sources
            .entry((t.p_type, bjt, t.source))
            .or_default()
            .push(t);
        transistors.push(t);
    }
    let mut paired = BTreeSet::new();
    for (&(_, _, source), members) in &sources {
        if let [a, b] = members.as_slice()
            && !rail(source)
            && a.gate != b.gate
        {
            output.push(AnalogPrimitive::DiffPair {
                left: a.id.into(),
                right: b.id.into(),
                tail_net: source.into(),
            });
            paired.extend([a.id, b.id]);
        }
    }
    for ((_, _, gate), members) in &gates {
        if let Some(reference) = members
            .iter()
            .find(|t| t.gate == t.drain && !paired.contains(t.id))
        {
            let mirrors: Vec<_> = members
                .iter()
                .filter(|t| t.id != reference.id && !paired.contains(t.id))
                .map(|t| t.id.to_owned())
                .collect();
            if !mirrors.is_empty() {
                output.push(AnalogPrimitive::CurrentMirror {
                    reference: reference.id.into(),
                    mirrors,
                    gate_net: (*gate).into(),
                });
            }
        }
    }
    for t in transistors {
        if !rail(t.drain)
            && counts[t.drain] == 2
            && !ports.contains(t.drain)
            && let Some(members) = sources.get(&(t.p_type, t.bjt, t.drain))
            && let [other] = members.as_slice()
            && other.id != t.id
        {
            let (bottom, top) = if t.p_type {
                (other.id, t.id)
            } else {
                (t.id, other.id)
            };
            output.push(AnalogPrimitive::CascodeStack {
                bottom: bottom.into(),
                top: top.into(),
                mid_net: t.drain.into(),
            });
        }
        if t.p_type
            && !t.bjt
            && let Some(nmos) = gates.get(&(false, false, t.gate))
        {
            for n in nmos.iter().filter(|n| n.drain == t.drain) {
                output.push(AnalogPrimitive::InverterPair {
                    pmos: t.id.into(),
                    nmos: n.id.into(),
                    gate_net: t.gate.into(),
                    drain_net: t.drain.into(),
                });
            }
        }
        if rail(t.drain) && !rail(t.source) && (counts[t.source] > 1 || ports.contains(t.source)) {
            output.push(AnalogPrimitive::SourceFollower {
                device: t.id.into(),
                out_net: t.source.into(),
            });
        }
    }
    for (net, members) in passive {
        for &(_, cap) in members.iter().filter(|(k, _)| *k == "C") {
            for &(kind, other) in &members {
                match kind {
                    "R" => output.push(AnalogPrimitive::RcBranch {
                        res: other.clone(),
                        cap: cap.clone(),
                        shared_net: net.into(),
                    }),
                    "L" => output.push(AnalogPrimitive::LcTank {
                        ind: other.clone(),
                        cap: cap.clone(),
                        shared_net: net.into(),
                    }),
                    _ => {}
                }
            }
        }
    }
    output
}

/// Detect analog/RF primitives in deterministic net and reference order.
pub fn recognize_analog_primitives(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<Vec<AnalogPrimitive>> {
    Ok(recognize(db, symbols, &topology(db, symbols)?))
}

#[derive(Default)]
struct Floorplan {
    // One slot holds the largest pin envelope plus a routing channel.
    pitch: i64,
    slots: BTreeMap<String, (i64, i64, TransformD4)>,
    occupied: BTreeSet<(i64, i64)>,
}

impl Floorplan {
    fn assign(&mut self, id: &str, x: i64, y: i64, transform: TransformD4) {
        self.occupied.insert((x, y));
        self.slots.insert(id.into(), (x, y, transform));
    }

    fn pair(&mut self, left: &str, right: &str, y: i64) {
        if self.slots.contains_key(left) || self.slots.contains_key(right) {
            return;
        }
        let mut x = 1;
        while self.occupied.contains(&(-x, y)) || self.occupied.contains(&(x, y)) {
            x += 2;
        }
        self.assign(left, -x, y, TransformD4::R0);
        self.assign(right, x, y, TransformD4::My);
    }

    fn column(&mut self, bottom: &str, top: &str, base: i64) {
        match (
            self.slots.get(bottom).copied(),
            self.slots.get(top).copied(),
        ) {
            (Some((x, y, t)), None) if !self.occupied.contains(&(x, y + 1)) => {
                self.assign(top, x, y + 1, t)
            }
            (None, Some((x, y, t))) if !self.occupied.contains(&(x, y - 1)) => {
                self.assign(bottom, x, y - 1, t)
            }
            (None, None) => {
                let mut x = -1;
                while self.occupied.contains(&(x, base)) || self.occupied.contains(&(x, base + 1)) {
                    x = next_column(x);
                }
                self.assign(bottom, x, base, TransformD4::R0);
                self.assign(top, x, base + 1, TransformD4::R0);
            }
            _ => {}
        }
    }
}

// Fill outwards from the symmetry axis, keeping half a pitch on both sides.
fn next_column(x: i64) -> i64 {
    if x < 0 { -x } else { -x - 2 }
}

/// Place matched pairs about a common vertical axis, reserve vertical
/// tracks for series devices, and keep sources outside the signal path.
pub fn place_analog_schematic(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    cfg: &AutoLayoutConfig,
) -> SchemResult<Vec<AnalogPrimitive>> {
    let nets = topology(db, symbols)?;
    let primitives = recognize(db, symbols, &nets);
    let mut plan = Floorplan {
        pitch: 12,
        ..Floorplan::default()
    };
    let tails: BTreeSet<_> = primitives
        .iter()
        .filter_map(|p| match p {
            AnalogPrimitive::DiffPair { tail_net, .. } => Some(tail_net),
            _ => None,
        })
        .collect();
    let mut tiers = BTreeMap::new();
    let mut sources = Vec::new();
    let mut locked = Vec::new();
    for id in nets.keys() {
        let inst = db
            .find_instance(id)
            .and_then(|i| db.instances.get(i))
            .ok_or_else(|| SchemError::NotFound {
                kind: "instance",
                name: id.clone(),
            })?;
        let doc = symbols
            .resolve_instance(db, inst)
            .ok_or_else(|| SchemError::NotFound {
                kind: "symbol",
                name: inst.symbol.clone(),
            })?;
        if let Some(var) = SymbolLibrary::resolve_variant(&doc, inst.variant.as_deref()) {
            let b = var.body_bbox;
            let radius = [b.min_x, b.max_x, b.min_y, b.max_y]
                .into_iter()
                .map(i64::unsigned_abs)
                .max()
                .unwrap_or_default();
            let half = radius.div_ceil(G as u64) as i64 + 3;
            plan.pitch = plan.pitch.max(2 * half);
            if inst.locked {
                locked.push(inst.transform.apply_rect_to_world(b, inst.origin)?);
            }
        }
        if inst.locked {
            continue;
        }
        let symbol = inst.symbol.rsplit(':').next().unwrap_or_default();
        if matches!(
            symbol,
            "vdc" | "idc" | "vsin" | "rf_port" | "vpulse" | "isin"
        ) {
            sources.push(id);
        } else {
            let tier = if is_p_type(symbol) {
                1
            } else if nets[id]
                .get("D")
                .or_else(|| nets[id].get("C"))
                .is_some_and(|drain| tails.contains(drain))
            {
                -1
            } else {
                0
            };
            tiers.insert(id.as_str(), tier);
        }
    }
    // Reserve fixed bodies first. No component of a matched pair is moved
    // onto an occupied slot, even if its partner could fit there.
    for b in &locked {
        let pitch = plan.pitch * G;
        let x = b.center().x.saturating_add(pitch / 2).div_euclid(pitch) * 2;
        let y = b.center().y.saturating_add(pitch / 2).div_euclid(pitch);
        for row in y - 1..=y + 1 {
            for col in [x - 1, x + 1] {
                plan.occupied.insert((col, row));
            }
        }
    }
    if cfg.symmetry {
        for primitive in &primitives {
            match primitive {
                AnalogPrimitive::DiffPair { left, right, .. }
                    if tiers.contains_key(left.as_str()) && tiers.contains_key(right.as_str()) =>
                {
                    plan.pair(left, right, tiers[left.as_str()]);
                }
                AnalogPrimitive::CurrentMirror {
                    reference, mirrors, ..
                } if tiers.contains_key(reference.as_str()) => {
                    let tier = if tiers[reference.as_str()] == 1 {
                        1
                    } else {
                        -1
                    };
                    let mut group = std::iter::once(reference)
                        .chain(mirrors)
                        .filter(|id| tiers.contains_key(id.as_str()))
                        .collect::<Vec<_>>()
                        .into_iter();
                    while let Some(left) = group.next() {
                        if let Some(right) = group.next() {
                            plan.pair(left, right, tier);
                        } else {
                            tiers.insert(left.as_str(), tier);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for primitive in &primitives {
        let (bottom, top) = match primitive {
            AnalogPrimitive::CascodeStack { bottom, top, .. } => (bottom, top),
            AnalogPrimitive::InverterPair { pmos, nmos, .. } => (nmos, pmos),
            _ => continue,
        };
        if let Some(&base) = tiers.get(bottom.as_str())
            && tiers.contains_key(top.as_str())
        {
            plan.column(bottom, top, base);
        }
    }
    for (id, tier) in tiers {
        if plan.slots.contains_key(id) {
            continue;
        }
        let mut x = if id.starts_with('C') { 1 } else { -1 };
        while plan.occupied.contains(&(x, tier)) {
            x = next_column(x);
        }
        plan.assign(id, x, tier, TransformD4::R0);
    }
    let mut side = plan
        .occupied
        .iter()
        .map(|(x, _)| x.abs())
        .max()
        .unwrap_or(1)
        + 2;
    for (i, id) in sources.into_iter().enumerate() {
        let col = i as i64 / 5;
        let x = if col % 2 == 0 {
            -(side + col)
        } else {
            side + col - 1
        };
        plan.assign(id, x, 2 - (i as i64 % 5), TransformD4::R0);
    }
    for (_, inst) in db.instances.iter_mut() {
        inst.pin_nets.clone_from(&nets[&inst.refdes]);
        if let Some(&(x, y, transform)) = plan.slots.get(&inst.refdes) {
            inst.origin = PointI64::from_grid(x * plan.pitch / 2, y * plan.pitch)?;
            inst.transform = transform;
            inst.label_offset = None;
            side = side.max(x.abs());
        }
    }
    let mut port_ids: Vec<_> = db
        .ports
        .iter()
        .map(|(id, p)| (p.direction == PinDirection::Output, p.name.clone(), id))
        .collect();
    port_ids.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let inputs = port_ids.partition_point(|(out, _, _)| !*out);
    let total = port_ids.len();
    for (i, (output, _, id)) in port_ids.into_iter().enumerate() {
        let (sign, count, index) = if output {
            (1, total - inputs, i - inputs)
        } else {
            (-1, inputs, i)
        };
        let x = sign * (side + 2) * plan.pitch / 2;
        let y = (count as i64 - 1 - 2 * index as i64) * 3;
        if let Some(port) = db.ports.get_mut(id) {
            port.pos = PointI64::from_grid(x, y)?;
        }
    }
    Ok(primitives)
}
