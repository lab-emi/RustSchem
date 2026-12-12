// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Analog topology primitive recognizer and symmetric Razavi-style schematic auto-placer.

use std::collections::{BTreeMap, BTreeSet};

use rustschem_core::{
    GRID_STEP_MGU as G, LabelKind, PinDirection, PointI64, RectI64, SchemError, SchemResult,
    SchematicDb, TransformD4, erc::rail_kind,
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

/// One input net drives one stage (a sheet or a complementary MOS pair).
/// Follow connectivity, not reference numbering, and cut a ring at its probe.
fn place_ring(
    plan: &mut Floorplan,
    db: &SchematicDb,
    stages: &BTreeMap<&str, (&str, &str, Option<&str>)>,
) {
    if stages.len() < 3 {
        return;
    }
    let probe = db
        .ports
        .iter()
        .filter(|(_, p)| p.direction == PinDirection::Output)
        .map(|(_, p)| p.name.as_str())
        .chain(
            db.labels
                .iter()
                .filter(|(_, l)| l.kind == LabelKind::Local)
                .map(|(_, l)| l.name.as_str()),
        )
        .find(|name| stages.contains_key(name));
    let Some(start) = probe.or_else(|| {
        stages
            .iter()
            .min_by_key(|(_, (_, id, _))| id)
            .map(|(&net, _)| net)
    }) else {
        return;
    };
    let mut net = start;
    let mut order = Vec::new();
    for _ in 0..stages.len() {
        let Some(&(output, id, pair)) = stages.get(net) else {
            return;
        };
        order.push((id, pair));
        net = output;
        if net == start {
            break;
        }
    }
    if net != start || order.len() < 3 {
        return;
    }
    let mut x = 1 - order.len() as i64;
    for (id, pair) in order {
        while plan.occupied.contains(&(x, 0)) || plan.occupied.contains(&(x, 1)) {
            x += 2;
        }
        plan.assign(id, x, 0, TransformD4::R0);
        if let Some(top) = pair {
            plan.assign(top, x, 1, TransformD4::R0);
        }
        x += 2;
    }
}

/// Follow the unbranched matching network inwards from each RF terminal.
/// Stop on reaching the amplifier, a shunt branch, or a shared signal net.
fn place_rf_chain(
    plan: &mut Floorplan,
    nets: &Topology,
    tiers: &BTreeMap<&str, i64>,
    ports: &[(u32, &str)],
) {
    if ports.len() < 2 {
        return;
    }
    let mut by_net: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, pins) in nets {
        for net in pins.values().filter(|n| rail_kind(n).is_none()) {
            by_net.entry(net).or_default().push(id);
        }
    }
    for (side, port) in [(-1, ports[0].1), (1, ports[ports.len() - 1].1)] {
        let Some(mut net) = nets[port].get("P") else {
            continue;
        };
        let mut previous = port;
        let mut chain = Vec::new();
        let mut seen = BTreeSet::new();
        while let Some([a, b]) = by_net.get(net.as_str()).map(Vec::as_slice) {
            let id = if *a == previous { *b } else { *a };
            if !tiers.contains_key(id) || plan.slots.contains_key(id) || !seen.insert(id) {
                break;
            }
            let pins = &nets[id];
            let Some((p, n)) = pins
                .get("P")
                .zip(pins.get("N"))
                .or_else(|| pins.get("P1").zip(pins.get("P2")))
            else {
                break;
            };
            let forward = net == p;
            if !forward && net != n {
                break;
            }
            net = if forward { n } else { p };
            if rail_kind(net).is_some() {
                break;
            }
            let transform = if forward == (side < 0) {
                TransformD4::R90
            } else {
                TransformD4::R270
            };
            chain.push((id, transform));
            previous = id;
        }
        let mut x = side;
        for (id, t) in chain.into_iter().rev() {
            while plan.occupied.contains(&(x, 0)) {
                x += 2 * side;
            }
            plan.assign(id, x, 0, t);
            x += 2 * side;
        }
    }
}

pub(crate) fn is_rail_symbol(symbol: &str) -> bool {
    matches!(
        symbol,
        "analog_basic:gnd" | "analog_basic:vss" | "analog_basic:vdd" | "rf_ems:gnd_rf"
    )
}

/// Reserve a short lead to an actual terminal instead of placing a power
/// glyph in a stimulus slot. Prefer a pin facing out along the rail axis.
fn attach_rails(db: &mut SchematicDb, symbols: &SymbolLibrary) -> SchemResult<()> {
    let mut rails = Vec::new();
    let mut pins: BTreeMap<&str, Vec<(PointI64, RectI64)>> = BTreeMap::new();
    let mut bodies = Vec::new();
    for (id, inst) in db.instances.iter() {
        if is_rail_symbol(&inst.symbol) && !inst.locked {
            rails.push((&inst.refdes, id, inst));
        } else if let Some(body) = symbols.instance_body_bbox_world(db, inst)? {
            bodies.push(body);
            if !is_rail_symbol(&inst.symbol) {
                for (pin, pos, _) in symbols.instance_pins_world(db, inst)? {
                    if let Some(net) = inst.pin_nets.get(&pin) {
                        pins.entry(net).or_default().push((pos, body));
                    }
                }
            }
        }
    }
    rails.sort_by_key(|r| r.0);
    let mut updates = Vec::new();
    for (_, id, inst) in rails {
        let Some(targets) = inst
            .pin_nets
            .values()
            .next()
            .and_then(|n| pins.get(n.as_str()))
        else {
            continue;
        };
        let dy = if inst.symbol == "analog_basic:vdd" {
            G
        } else {
            -G
        };
        let mut candidates = Vec::new();
        for &(pos, body) in targets {
            if (dy > 0 && pos.y >= body.max_y) || (dy < 0 && pos.y <= body.min_y) {
                candidates.push((0, pos.checked_add(PointI64::new(0, dy))?));
            }
            for dx in [-3 * G, 3 * G] {
                candidates.push((1, pos.checked_add(PointI64::new(dx, 0))?));
            }
        }
        candidates.sort_unstable();
        for (_, origin) in candidates {
            let rect = RectI64::from_corners(
                origin.checked_add(PointI64::new(-G, 0))?,
                origin.checked_add(PointI64::new(G, dy))?,
            );
            if !bodies.iter().any(|b| b.intersects(rect)) {
                bodies.push(rect);
                updates.push((id, origin));
                break;
            }
        }
    }
    for (id, origin) in updates {
        if let Some(inst) = db.instances.get_mut(id) {
            inst.origin = origin;
            inst.transform = TransformD4::R0;
            inst.label_offset = None;
        }
    }
    Ok(())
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
    let mut stages = BTreeMap::new();
    let mut rf_ports = Vec::new();
    let mut has_rails = false;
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
        if is_rail_symbol(&inst.symbol) && !nets[id].is_empty() {
            has_rails = true;
            continue;
        }
        if symbol == "rf_port" {
            let number = inst
                .params
                .get("portnum")
                .or_else(|| inst.params.get("num"))
                .map(String::as_str)
                .or_else(|| id.strip_prefix('P'))
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(u32::MAX);
            rf_ports.push((number, id.as_str()));
            continue;
        }
        if inst.subsheet.is_some() || inst.symbol.starts_with("sheet:") {
            let signal = |dir| {
                let mut pins = doc
                    .pins
                    .iter()
                    .filter(|p| p.direction == dir)
                    .filter_map(|p| nets[id].get(&p.name))
                    .filter(|n| rail_kind(n).is_none());
                let net = pins.next()?;
                pins.next().is_none().then_some(net.as_str())
            };
            if let (Some(input), Some(output)) =
                (signal(PinDirection::Input), signal(PinDirection::Output))
            {
                stages.insert(input, (output, id.as_str(), None));
            }
        }
        // Testbench sources and net-only connectors (ground/rail symbols,
        // port and label anchors) stay outside the signal path.
        if matches!(symbol, "vdc" | "idc" | "vsin" | "vpulse" | "isin")
            || doc.category.ends_with("/connectivity")
        {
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
        if let AnalogPrimitive::InverterPair {
            pmos,
            nmos,
            gate_net,
            drain_net,
        } = primitive
            && tiers.contains_key(nmos.as_str())
            && tiers.contains_key(pmos.as_str())
            && !plan.slots.contains_key(nmos)
            && !plan.slots.contains_key(pmos)
        {
            stages.insert(
                gate_net.as_str(),
                (drain_net.as_str(), nmos.as_str(), Some(pmos.as_str())),
            );
        }
    }
    place_ring(&mut plan, db, &stages);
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
    rf_ports.sort_unstable();
    place_rf_chain(&mut plan, &nets, &tiers, &rf_ports);
    for (id, mut tier) in tiers {
        if plan.slots.contains_key(id) {
            continue;
        }
        if rf_ports.len() >= 2 && tier == 0 && !nets[id].contains_key("G") {
            tier = if nets[id]
                .values()
                .any(|n| rail_kind(n) == Some(LabelKind::Supply))
            {
                2
            } else {
                -1
            };
        }
        let mut x = if id.starts_with('C') { 1 } else { -1 };
        while plan.occupied.contains(&(x, tier)) {
            x = next_column(x);
        }
        plan.assign(id, x, tier, TransformD4::R0);
    }
    let side = plan
        .occupied
        .iter()
        .map(|(x, _)| x.abs())
        .max()
        .unwrap_or(1)
        + 2;
    // RF sources go below the signal path. For other sheets stack sources
    // in left-hand columns, leaving the right edge free for output ports.
    let source_row = plan
        .occupied
        .iter()
        .map(|(_, y)| *y)
        .min()
        .unwrap_or(0)
        .min(-1)
        - 1;
    for (i, id) in sources.into_iter().enumerate() {
        let col = i as i64 / 5;
        if rf_ports.len() >= 2 {
            let x = -side + 2 + 2 * (i as i64 % (side - 1));
            let y = source_row - i as i64 / (side - 1);
            plan.assign(id, x, y, TransformD4::R0);
        } else {
            plan.assign(id, -(side + 2 * col), 2 - (i as i64 % 5), TransformD4::R0);
        }
    }
    let right = plan.occupied.iter().map(|(x, _)| *x).max().unwrap_or(1) + 2;
    for (i, (_, id)) in rf_ports.into_iter().enumerate() {
        plan.assign(
            id,
            if i == 0 { -side } else { right },
            (i as i64 - 1).max(0),
            TransformD4::R0,
        );
    }
    for (_, inst) in db.instances.iter_mut() {
        inst.pin_nets.clone_from(&nets[&inst.refdes]);
        if let Some(&(x, y, transform)) = plan.slots.get(&inst.refdes) {
            // Enter the top RF pin one grid step above its body, aligned
            // with the horizontal matching elements.
            let drop = if inst.symbol == "rf_ems:rf_port" {
                3
            } else {
                0
            };
            inst.origin = PointI64::from_grid(x * plan.pitch / 2, y * plan.pitch - drop)?;
            inst.transform = transform;
            inst.label_offset = None;
        }
    }
    if has_rails {
        attach_rails(db, symbols)?;
    }
    place_ports(db, symbols, &nets)?;
    Ok(primitives)
}

/// Output-like port names (`out`, `vout`, `outp`, `rf_out`, `q`, ...).
fn output_like(name: &str) -> bool {
    let stem: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    ["out", "vout", "iout"].iter().any(|p| stem.starts_with(p))
        || stem.ends_with("out")
        || matches!(
            stem.as_str(),
            "vo" | "vop" | "von" | "q" | "qb" | "qn" | "y" | "z"
        )
}

/// Port columns follow signal flow: outputs on the far right, inputs (and
/// bidirectional or rail ports) on the far left. A signal port shares the
/// row of the nearest pin of its net so it can be wired with a straight run;
/// supply ports go to the top and ground ports to the bottom of the column.
fn place_ports(db: &mut SchematicDb, symbols: &SymbolLibrary, nets: &Topology) -> SchemResult<()> {
    if db.ports.is_empty() {
        return Ok(());
    }
    let mut extent = RectI64::from_point(PointI64::ZERO);
    let mut first = true;
    let mut grow = |r: RectI64| {
        extent = if first { r } else { extent.union(r) };
        first = false;
    };
    let mut net_pins: BTreeMap<&str, Vec<PointI64>> = BTreeMap::new();
    for (_, inst) in db.instances.iter() {
        let body = symbols.instance_body_bbox_world(db, inst)?;
        if let Some(body) = body {
            grow(body);
        }
        let assigned = nets.get(&inst.refdes);
        for (pin, pos, _) in symbols.instance_pins_world(db, inst)? {
            grow(RectI64::from_point(pos));
            if let Some(net) = assigned.and_then(|m| m.get(&pin)) {
                // A pin on the top or bottom edge is entered vertically, so
                // the straight run from a port lands one row outside it.
                let row = match body {
                    Some(b) if pos.y >= b.max_y => pos.y.saturating_add(G),
                    Some(b) if pos.y <= b.min_y => pos.y.saturating_sub(G),
                    _ => pos.y,
                };
                net_pins
                    .entry(net.trim())
                    .or_default()
                    .push(PointI64::new(pos.x, row));
            }
        }
    }
    let floor = |v: i64| v.div_euclid(G) * G;
    let ceil = |v: i64| -(-v).div_euclid(G) * G;
    let columns = [
        floor(extent.min_x).saturating_sub(3 * G),
        ceil(extent.max_x).saturating_add(3 * G),
    ];
    // (band, right side, preferred row, name, id): signal ports claim their
    // aligned rows before rail ports, in deterministic name order.
    let mut wanted: Vec<_> = db
        .ports
        .iter()
        .map(|(id, p)| {
            let rail = rail_kind(&p.name);
            let right = match p.direction {
                PinDirection::Output => true,
                PinDirection::Input => false,
                _ => rail.is_none() && output_like(&p.name),
            };
            let pins = net_pins.get(p.name.trim());
            let (band, row) = match rail {
                Some(LabelKind::Supply) if !right => (1, ceil(extent.max_y)),
                Some(LabelKind::Ground) if !right => (2, floor(extent.min_y)),
                _ => {
                    let nearest = pins.and_then(|pins| {
                        if right {
                            pins.iter().max_by_key(|p| (p.x, p.y))
                        } else {
                            pins.iter().min_by_key(|p| (p.x, -p.y))
                        }
                    });
                    (0, nearest.map_or(floor(extent.center().y), |p| floor(p.y)))
                }
            };
            (band, right, row, p.name.clone(), id)
        })
        .collect();
    wanted.sort_by(|a, b| (a.0, a.1, &a.3).cmp(&(b.0, b.1, &b.3)));
    let mut used: [Vec<i64>; 2] = [Vec::new(), Vec::new()];
    for (_, right, row, _, id) in wanted {
        let taken = &mut used[usize::from(right)];
        let free = |y: i64| taken.iter().all(|&u| u.abs_diff(y) >= 2 * G as u64);
        let mut y = row;
        for k in 0..=taken.len() as i64 * 2 + 1 {
            if let Some(&candidate) = [row.saturating_add(k * G), row.saturating_sub(k * G)]
                .iter()
                .find(|&&c| free(c))
            {
                y = candidate;
                break;
            }
        }
        taken.push(y);
        if let Some(port) = db.ports.get_mut(id) {
            port.pos = PointI64::new(columns[usize::from(right)], y);
        }
    }
    Ok(())
}
