// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Exact integer-grid (`mgu`) schematic connectivity extraction.

use std::collections::BTreeMap;

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::db::SchematicDb;
use crate::error::SchemResult;
use crate::geom::PointI64;
use crate::schema::{LabelKind, PinDirection};

/// World-resolved pin descriptor supplied to the symbol-agnostic connectivity solver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPin {
    pub refdes: String,
    pub pin: String,
    pub pos: PointI64,
    pub direction: PinDirection,
    pub optional_bulk: bool,
    pub is_mos_gate_or_bjt_base: bool,
}

/// One pin connected to an extracted electrical net.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PinRef {
    pub refdes: String,
    pub pin: String,
}

/// Extracted electrical net with deterministic naming and pin/wire/label membership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedNet {
    pub name: String,
    pub bus_width: u16,
    pub is_supply: bool,
    pub is_ground: bool,
    pub pins: Vec<PinRef>,
    pub explicit_names: Vec<String>,
    pub label_kinds: Vec<LabelKind>,
    pub wire_indices: Vec<usize>,
    pub port_names: Vec<String>,
}

/// Complete extracted connectivity graph for a single schematic sheet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectivityGraph {
    pub nets: BTreeMap<String, ExtractedNet>,
    /// Map `(refdes, pin)` -> canonical extracted net name.
    pub pin_to_net: BTreeMap<(String, String), String>,
    /// Wire endpoints that do not touch any pin, label, port, or other wire.
    pub dangling_wire_endpoints: Vec<PointI64>,
    /// Derived T-junction locations where >= 3 connections meet.
    pub derived_junctions: Vec<PointI64>,
    /// Nets where multiple distinct explicit names were shorted together.
    pub conflicting_name_nets: Vec<(String, Vec<String>)>,
    /// Nets where wires/labels/ports disagreed on `bus_width`.
    pub bus_width_mismatches: Vec<(String, Vec<u16>)>,
}

#[derive(Default)]
struct Contact {
    parent: usize,
    size: usize,
    degree: usize,
    named: bool,
    // Only pins, labels, ports and explicit dots tap a wire's interior.
    tap: bool,
}

#[derive(Default)]
struct Contacts {
    index: FxHashMap<PointI64, usize>,
    nodes: Vec<Contact>,
}

impl Contacts {
    fn at(&mut self, pos: PointI64) -> usize {
        *self.index.entry(pos).or_insert_with(|| {
            let id = self.nodes.len();
            self.nodes.push(Contact {
                parent: id,
                size: 1,
                ..Contact::default()
            });
            id
        })
    }

    fn root(&mut self, mut n: usize) -> usize {
        while self.nodes[n].parent != n {
            let parent = self.nodes[n].parent;
            self.nodes[n].parent = self.nodes[parent].parent;
            n = self.nodes[n].parent;
        }
        n
    }

    fn join(&mut self, a: usize, b: usize) {
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        if self.nodes[a].size < self.nodes[b].size {
            std::mem::swap(&mut a, &mut b);
        }
        self.nodes[b].parent = a;
        self.nodes[a].size += self.nodes[b].size;
    }

    // A row/column sweep only visits endpoints and taps, even if a large
    // number of collinear segments overlap, or coordinates are far apart.
    fn attach_interiors(&mut self, db: &SchematicDb) {
        if db.wires.is_empty() {
            return;
        }
        let mut lines: FxHashMap<_, Vec<_>> = FxHashMap::default();
        for (_, w) in db.wires.iter() {
            let (line, a, b) = if w.p0.y == w.p1.y {
                ((true, w.p0.y), w.p0.x, w.p1.x)
            } else if w.p0.x == w.p1.x {
                ((false, w.p0.x), w.p0.y, w.p1.y)
            } else {
                continue;
            };
            if a.abs_diff(b) <= 1 {
                continue;
            }
            let end = a.max(b);
            let line = lines.entry(line).or_default();
            // The interval is open at both endpoints. Integer mgu permits
            // an inclusive start one unit after the lesser endpoint.
            line.push((a.min(b) + 1, Event::Start(end, self.index[&w.p0])));
            line.push((end, Event::End));
        }
        // Stable ordering puts all start/end events before taps at a tie.
        for (&p, &id) in &self.index {
            if self.nodes[id].tap {
                if let Some(line) = lines.get_mut(&(true, p.y)) {
                    line.push((p.x, Event::Tap(id)));
                }
                if let Some(line) = lines.get_mut(&(false, p.x)) {
                    line.push((p.y, Event::Tap(id)));
                }
            }
        }
        let mut pending = Vec::new();
        for events in lines.values_mut() {
            sort_events(events);
            pending.clear();
            let mut active = 0;
            let mut bridge = None;
            for &(x, event) in events.iter() {
                match event {
                    Event::Start(end, id) => {
                        pending.push((end, id));
                        active += 1;
                    }
                    Event::End => active -= 1,
                    Event::Tap(id) => {
                        self.nodes[id].degree += 2 * active;
                        // All intervals still active from the previous tap
                        // already share a component. Only the longest one
                        // can extend that component to a later tap.
                        if let Some(previous) = bridge.take() {
                            pending.push(previous);
                        }
                        for (end, wire) in pending.drain(..) {
                            if end > x {
                                self.join(id, wire);
                                bridge = bridge.max(Some((end, wire)));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Event {
    Start(i64, usize),
    End,
    Tap(usize),
}

// Bounded small sorts for short lines, stable byte radix passes for long
// ones. Flipping the sign bit places negative coordinates before zero.
fn sort_events(events: &mut [(i64, Event)]) {
    if events.len() <= 128 {
        events.sort_by_key(|e| e.0);
        return;
    }
    let mut scratch = events.to_vec();
    for shift in (0..64).step_by(8) {
        let digit = |x: i64| (((x ^ i64::MIN) as u64 >> shift) & 255) as usize;
        let mut offsets = [0; 256];
        for &(x, _) in events.iter() {
            offsets[digit(x)] += 1;
        }
        let mut total = 0;
        for offset in &mut offsets {
            let count = *offset;
            *offset = total;
            total += count;
        }
        for &event in events.iter() {
            let index = &mut offsets[digit(event.0)];
            scratch[*index] = event;
            *index += 1;
        }
        events.copy_from_slice(&scratch);
    }
}

#[derive(Default)]
struct NetBuilder<'a> {
    pins: Vec<PinRef>,
    wires: Vec<usize>,
    kinds: Vec<LabelKind>,
    ports: Vec<String>,
    names: Vec<&'a str>,
    widths: Vec<u16>,
    preferred: Option<(u8, &'a str)>,
}

impl<'a> NetBuilder<'a> {
    fn add(&mut self, name: &'a str, priority: u8, width: u16) {
        if self.widths.last() != Some(&width) {
            self.widths.push(width);
        }
        let name = name.trim();
        if !name.is_empty() {
            if self.names.last() != Some(&name) {
                self.names.push(name);
            }
            let candidate = (priority, name);
            self.preferred = Some(self.preferred.map_or(candidate, |old| old.min(candidate)));
        }
    }
}

/// Extract geometric and named connectivity. Semantic pin hints deliberately
/// play no role here, so a deleted connection stays observable by ERC.
pub fn extract_connectivity(
    db: &SchematicDb,
    pins: &[ResolvedPin],
) -> SchemResult<ConnectivityGraph> {
    let mut contacts = Contacts::default();
    let capacity = pins.len() + db.wires.len() + db.labels.len() + db.ports.len();
    contacts.index.reserve(capacity);
    contacts.nodes.reserve(capacity);

    for pin in pins {
        let id = contacts.at(pin.pos);
        contacts.nodes[id].degree += 1;
        contacts.nodes[id].tap = true;
    }
    for (_, w) in db.wires.iter() {
        let a = contacts.at(w.p0);
        let b = contacts.at(w.p1);
        contacts.nodes[a].degree += 1;
        contacts.nodes[b].degree += 1;
        contacts.join(a, b);
    }
    for (_, dot) in db.junctions.iter().filter(|(_, j)| j.explicit) {
        let id = contacts.at(dot.pos);
        contacts.nodes[id].tap = true;
    }
    let mut named = FxHashMap::default();
    for (pos, name) in db
        .labels
        .iter()
        .map(|(_, l)| (l.pos, l.name.trim()))
        .chain(db.ports.iter().map(|(_, p)| (p.pos, p.name.trim())))
    {
        let id = contacts.at(pos);
        contacts.nodes[id].tap = true;
        contacts.nodes[id].named = true;
        if !name.is_empty()
            && let Some(other) = named.insert(name, id)
        {
            contacts.join(id, other);
        }
    }
    contacts.attach_interiors(db);

    let mut graph = ConnectivityGraph::default();
    for (&pos, &id) in &contacts.index {
        if contacts.nodes[id].degree >= 3 {
            graph.derived_junctions.push(pos);
        }
    }
    graph.derived_junctions.sort_unstable();
    // Compact the forest into component indices in first-encounter order,
    // independent of hash table iteration and union rank.
    let mut components = vec![usize::MAX; contacts.nodes.len()];
    let mut nets = Vec::new();
    for id in 0..contacts.nodes.len() {
        let root = contacts.root(id);
        if components[root] == usize::MAX {
            components[root] = nets.len();
            nets.push(NetBuilder::default());
        }
        components[id] = components[root];
    }
    let component = |pos| components[contacts.index[&pos]];
    for p in pins {
        nets[component(p.pos)].pins.push(PinRef {
            refdes: p.refdes.clone(),
            pin: p.pin.clone(),
        });
    }
    for (i, (_, w)) in db.wires.iter().enumerate() {
        let net = &mut nets[component(w.p0)];
        net.wires.push(i);
        net.add(w.net_hint.as_deref().unwrap_or_default(), 3, w.bus_width);
        for pos in [w.p0, w.p1] {
            let c = &contacts.nodes[contacts.index[&pos]];
            if c.degree == 1 && !c.named {
                graph.dangling_wire_endpoints.push(pos);
            }
        }
    }
    graph.dangling_wire_endpoints.sort_unstable();
    for (_, l) in db.labels.iter() {
        let net = &mut nets[component(l.pos)];
        net.kinds.push(l.kind);
        let rail = matches!(l.kind, LabelKind::Supply | LabelKind::Ground);
        net.add(&l.name, if rail { 0 } else { 2 }, l.bus_width);
    }
    for (_, p) in db.ports.iter() {
        let net = &mut nets[component(p.pos)];
        net.ports.push(p.name.trim().to_owned());
        net.add(&p.name, 1, p.bus_width);
    }

    // A hint names a connected component but never bridges two components.
    // Reserve all explicit names before numbering isolated or ambiguous nets.
    let reserved: FxHashSet<_> = nets.iter().flat_map(|n| n.names.iter().copied()).collect();
    let mut serial = 0;
    for mut n in nets {
        if n.pins.is_empty() && n.widths.is_empty() {
            continue;
        } // orphan dot
        let preferred = n.preferred.filter(|&(rank, name)| {
            (rank != 3 || !named.contains_key(name)) && !graph.nets.contains_key(name)
        });
        let name = if let Some((_, name)) = preferred {
            name.to_owned()
        } else {
            loop {
                serial += 1;
                let candidate = format!("net_{serial:04}");
                if !reserved.contains(candidate.as_str()) {
                    break candidate;
                }
            }
        };
        n.pins.sort_unstable();
        n.ports.sort_unstable();
        n.ports.dedup();
        n.kinds.sort_unstable();
        n.kinds.dedup();
        n.widths.sort_unstable();
        n.widths.dedup();
        n.names.sort_unstable();
        n.names.dedup();
        let explicit_names: Vec<_> = n.names.into_iter().map(str::to_owned).collect();
        if explicit_names.len() > 1 {
            graph
                .conflicting_name_nets
                .push((name.clone(), explicit_names.clone()));
        }
        let bus_width = n.widths.first().copied().unwrap_or(1);
        if n.widths.len() > 1 {
            graph.bus_width_mismatches.push((name.clone(), n.widths));
        }
        for p in &n.pins {
            graph
                .pin_to_net
                .insert((p.refdes.clone(), p.pin.clone()), name.clone());
        }
        graph.nets.insert(
            name.clone(),
            ExtractedNet {
                name,
                bus_width,
                is_supply: n.kinds.contains(&LabelKind::Supply),
                is_ground: n.kinds.contains(&LabelKind::Ground),
                pins: n.pins,
                explicit_names,
                label_kinds: n.kinds,
                wire_indices: n.wires,
                port_names: n.ports,
            },
        );
    }
    graph.bus_width_mismatches.sort_unstable();
    graph.conflicting_name_nets.sort_unstable();
    Ok(graph)
}
