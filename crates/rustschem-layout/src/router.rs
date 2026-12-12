// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Orthogonal Manhattan A* obstacle-avoiding schematic auto-router with T-junction splitting
//! and zero device-body crossings.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use crate::{
    placer::{Topology, topology},
    resolve_sheet_pins,
};
use rustc_hash::{FxHashMap, FxHashSet};
use rustschem_core::{
    GRID_STEP_MGU as G, JunctionRec, LabelKind, NetLabelRec, PointI64 as Point, RectI64,
    SchemError, SchemResult, SchematicDb, WireRec, erc::rail_kind, extract_connectivity,
};
use rustschem_symbols::SymbolLibrary;

/// Routing statistics returned by the Manhattan A* router.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteStats {
    pub routed_nets: usize,
    pub wire_segments: usize,
    pub junctions: usize,
    pub body_crossings: usize,
}

fn bodies(db: &SchematicDb, symbols: &SymbolLibrary) -> SchemResult<Vec<RectI64>> {
    db.instances
        .iter()
        .map(|(_, i)| {
            symbols
                .instance_body_bbox_world(db, i)?
                .ok_or_else(|| SchemError::NotFound {
                    kind: "symbol",
                    name: i.symbol.clone(),
                })
        })
        .collect()
}

fn crosses(w: &WireRec, b: RectI64) -> bool {
    let span = RectI64::from_corners(w.p0, w.p1);
    span.max_x > b.min_x && span.min_x < b.max_x && span.max_y > b.min_y && span.min_y < b.max_y
}

/// Count orthogonal segments entering at least one open body rectangle.
/// Leads ending on a boundary and paths running along an edge are legal.
pub fn count_wire_body_crossings(db: &SchematicDb, symbols: &SymbolLibrary) -> SchemResult<usize> {
    let rects = bodies(db, symbols)?;
    Ok(db
        .wires
        .iter()
        .filter(|(_, w)| rects.iter().any(|b| crosses(w, *b)))
        .count())
}

#[derive(Default)]
struct Grid {
    blocked: FxHashSet<Point>,
    // Large, fixed geometry is checked by span instead of rasterizing a
    // potentially unbounded number of cells.
    spans: Vec<RectI64>,
}

impl Grid {
    fn block(&mut self, rect: RectI64) {
        let x = rect.min_x.div_euclid(G);
        let y = rect.min_y.div_euclid(G);
        let right = rect.max_x.div_euclid(G) + i64::from(rect.max_x.rem_euclid(G) != 0);
        let top = rect.max_y.div_euclid(G) + i64::from(rect.max_y.rem_euclid(G) != 0);
        if i128::from(right - x + 1) * i128::from(top - y + 1) > 2048 {
            self.spans.push(rect);
            return;
        }
        for i in x..=right {
            for j in y..=top {
                self.blocked
                    .insert(Point::new(i.saturating_mul(G), j.saturating_mul(G)));
            }
        }
    }

    /// Integer Manhattan A*. Reserve the entire already-routed tree except
    /// the chosen attachment, so each successful path adds one simple branch.
    fn path(&self, start: Point, end: Point, tree: &BTreeSet<Point>) -> Option<Vec<Point>> {
        const MAX_EXPANSIONS: usize = 512;
        if [start.x, start.y, end.x, end.y].iter().any(|v| v % G != 0)
            || start.manhattan_dist(end) > 256 * G as u128
        {
            return None;
        }
        let distance = |p: Point| (p.manhattan_dist(end) / G as u128) as u32 * 10;
        let mut open = BinaryHeap::new();
        let mut best = FxHashMap::default();
        best.insert(start, (0, start));
        open.push(Reverse((distance(start), distance(start), start)));
        for _ in 0..MAX_EXPANSIONS {
            let Reverse((f, h, p)) = open.pop()?;
            let (g, prev) = best[&p];
            if g + h != f {
                continue;
            }
            if p == end {
                let mut path = vec![end];
                let mut node = end;
                while node != start {
                    node = best[&node].1;
                    path.push(node);
                }
                return Some(path);
            }
            for (dx, dy) in [(0, G), (G, 0), (0, -G), (-G, 0)] {
                let Ok(next) = p.checked_add(Point::new(dx, dy)) else {
                    continue;
                };
                if next != end && (self.blocked.contains(&next) || tree.contains(&next)) {
                    continue;
                }
                if self
                    .spans
                    .iter()
                    .any(|b| b.intersects(RectI64::from_corners(p, next)))
                {
                    continue;
                }
                let bend = prev.x != next.x && prev.y != next.y;
                let candidate = g + 10 + u32::from(bend) * 3;
                if best.get(&next).is_some_and(|&(cost, _)| cost <= candidate) {
                    continue;
                }
                best.insert(next, (candidate, p));
                let h = distance(next);
                open.push(Reverse((candidate + h, h, next)));
            }
        }
        None
    }
}

#[derive(Default)]
struct Tree {
    points: BTreeSet<Point>,
    neighbors: BTreeMap<Point, Vec<Point>>,
}

impl Tree {
    fn add(&mut self, path: &[Point]) {
        self.points.extend(path);
        for edge in path.windows(2) {
            let (a, b) = (edge[0], edge[1]);
            self.neighbors.entry(a).or_default().push(b);
            self.neighbors.entry(b).or_default().push(a);
        }
    }

    // Coalesce straight runs, stopping at every tap, corner or branch.
    // Walking in the positive direction emits each atomic segment once.
    fn emit(&self, db: &mut SchematicDb, terminals: &[Point], name: &str, width: u16) {
        let stop = |p: Point| {
            let n = &self.neighbors[&p];
            n.len() != 2
                || terminals.binary_search(&p).is_ok()
                || (n[0].x != n[1].x && n[0].y != n[1].y)
        };
        for (&p, neighbors) in &self.neighbors {
            if !stop(p) {
                continue;
            }
            for &next in neighbors.iter().filter(|&&q| q > p) {
                let mut end = next;
                while !stop(end) {
                    let n = &self.neighbors[&end];
                    end = n[0].max(n[1]);
                }
                db.add_wire(WireRec {
                    p0: p,
                    p1: end,
                    net_hint: Some(name.into()),
                    bus_width: width,
                    locked: false,
                });
            }
        }
    }
}

#[derive(Default)]
struct Net {
    terminals: Vec<Point>,
    fixed: BTreeSet<Point>,
    kind: LabelKind,
    width: u16,
}

impl Net {
    fn route(&mut self, name: &str, db: &mut SchematicDb, grid: &mut Grid) {
        self.terminals.sort_unstable();
        self.terminals.dedup();
        let width = self.width.max(1);
        let kind = rail_kind(name).unwrap_or(self.kind);
        let label = |pos| NetLabelRec {
            name: name.into(),
            pos,
            kind,
            bus_width: width,
            orientation: None,
        };
        // Preserve the locked wire as its own connected island. Routing
        // between its endpoints again could duplicate a segment or add a loop.
        for &p in &self.fixed {
            db.add_label(label(p));
        }
        self.terminals.retain(|p| !self.fixed.contains(p));
        if self.terminals.is_empty() || matches!(kind, LabelKind::Ground | LabelKind::Supply) {
            for &p in &self.terminals {
                db.add_label(label(p));
            }
            return;
        }

        let mut tree = Tree::default();
        let root = self.terminals[0];
        tree.points.insert(root);
        let mut needs_label =
            !self.fixed.is_empty() || self.terminals.len() == 1 || kind != LabelKind::Local;
        for &terminal in &self.terminals[1..] {
            let target = tree
                .points
                .iter()
                .min_by_key(|&&p| p.manhattan_dist(terminal))
                .copied()
                .unwrap_or(root);
            if let Some(path) = grid.path(terminal, target, &tree.points) {
                tree.add(&path);
            } else {
                // Both islands need an actual label. A net_hint alone
                // deliberately cannot connect disjoint wire components.
                db.add_label(label(terminal));
                needs_label = true;
            }
        }
        if needs_label {
            db.add_label(label(root));
        }
        tree.emit(db, &self.terminals, name, width);
        grid.blocked.extend(tree.points);
    }
}

/// Pre-move wire membership. Hints may be absent, or repeated on
/// independent components, and cannot identify the wires to replace.
#[derive(Default)]
pub(crate) struct Selection {
    pub names: BTreeSet<String>,
    pub wires: BTreeMap<usize, String>,
}

/// Preserve locked segments and unselected nets, including their arena IDs.
pub(crate) fn route_selected(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    topology: &Topology,
    selected: Option<&Selection>,
) -> SchemResult<RouteStats> {
    let (pins, infos) = resolve_sheet_pins(db, symbols)?;
    let rects = bodies(db, symbols)?;
    let include = |name: &str| selected.is_none_or(|s| s.names.contains(name));
    let mut grid = Grid::default();
    for &b in &rects {
        grid.block(b);
    }
    let mut nets: BTreeMap<String, Net> = BTreeMap::new();
    for info in &infos {
        if let Some(pin) = topology[&info.refdes]
            .keys()
            .find(|p| !info.valid_pin_names.contains(p))
        {
            return Err(SchemError::NotFound {
                kind: "pin",
                name: format!("{}.{}", info.refdes, pin),
            });
        }
    }
    for p in &pins {
        grid.block(RectI64::from_point(p.pos));
        if let Some(name) = topology[&p.refdes].get(&p.pin).map(|s| s.trim())
            && include(name)
        {
            if name.is_empty() {
                return Err(SchemError::InvalidOp(format!(
                    "Empty net for {}.{}",
                    p.refdes, p.pin
                )));
            }
            nets.entry(name.into()).or_default().terminals.push(p.pos);
        }
    }
    for (_, port) in db.ports.iter() {
        grid.block(RectI64::from_point(port.pos));
        let name = port.name.trim();
        if include(name) {
            let n = nets.entry(name.into()).or_default();
            n.terminals.push(port.pos);
            n.width = port.bus_width;
        }
    }
    for (_, l) in db.labels.iter() {
        if let Some(net) = nets.get_mut(l.name.trim()) {
            if l.kind != LabelKind::Local {
                net.kind = l.kind;
            }
            if net.width == 0 {
                net.width = l.bus_width;
            }
        }
    }
    let mut remove = Vec::new();
    let mut fixed_names = BTreeMap::new();
    if selected.is_none()
        && db
            .wires
            .iter()
            .any(|(_, w)| w.locked && w.net_hint.is_none())
    {
        for (name, net) in extract_connectivity(db, &pins)?.nets {
            for index in net.wire_indices {
                fixed_names.insert(index, name.clone());
            }
        }
    }
    for (index, (id, w)) in db.wires.iter().enumerate() {
        let hint = match selected {
            Some(s) => s.wires.get(&index),
            None => w.net_hint.as_ref().or_else(|| fixed_names.get(&index)),
        };
        if let Some(hint) = hint
            && let Some(n) = nets.get_mut(hint.trim())
        {
            if n.width == 0 {
                n.width = w.bus_width;
            }
            if w.locked {
                n.fixed.extend([w.p0, w.p1]);
            }
        }
        if (selected.is_none() || hint.is_some()) && !w.locked {
            remove.push(id);
        } else {
            grid.block(RectI64::from_corners(w.p0, w.p1));
        }
    }
    for id in remove {
        db.wires.remove(id);
    }
    if let Some(selection) = selected {
        let ids: Vec<_> = db
            .labels
            .iter()
            .filter(|(_, l)| selection.names.contains(l.name.trim()))
            .map(|(id, _)| id)
            .collect();
        for id in ids {
            db.labels.remove(id);
        }
        for (_, l) in db.labels.iter() {
            grid.block(RectI64::from_point(l.pos));
        }
    } else {
        db.labels.clear();
        db.junctions.clear();
    }

    // Connect short local nets first and route shared biases around them.
    let mut ordered: Vec<_> = nets.into_iter().collect();
    ordered.sort_by_key(|(_, n)| n.terminals.len());
    for (name, net) in &mut ordered {
        net.route(name, db, &mut grid);
    }
    let graph = extract_connectivity(db, &pins)?;
    for (refdes, assignments) in topology {
        for (pin, name) in assignments {
            let key = (refdes.clone(), pin.clone());
            if graph.pin_to_net.get(&key).map(String::as_str) != Some(name.trim()) {
                return Err(SchemError::InvalidOp(format!(
                    "Routing could not preserve {refdes}.{pin} on {name}"
                )));
            }
        }
    }
    if let Some((name, conflict)) = graph.conflicting_name_nets.iter().find(|(n, _)| include(n)) {
        return Err(SchemError::InvalidOp(format!(
            "Routing short on {name} ({conflict:?})"
        )));
    }
    let existing: FxHashSet<_> = db.junctions.iter().map(|(_, j)| j.pos).collect();
    for pos in graph.derived_junctions {
        if !existing.contains(&pos) {
            db.add_junction(JunctionRec {
                pos,
                explicit: true,
            });
        }
    }
    let body_crossings = db
        .wires
        .iter()
        .filter(|(_, w)| rects.iter().any(|b| crosses(w, *b)))
        .count();
    Ok(RouteStats {
        routed_nets: ordered.len(),
        wire_segments: db.wires.len(),
        junctions: db.junctions.len(),
        body_crossings,
    })
}

/// Route a complete sheet transactionally. A pin collision or a short to
/// locked geometry leaves the original drawing intact.
pub fn route_schematic_astar(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<RouteStats> {
    let nets = topology(db, symbols)?;
    let mut routed = db.clone();
    let stats = route_selected(&mut routed, symbols, &nets, None)?;
    if stats.body_crossings != 0 {
        return Err(SchemError::InvalidOp(format!(
            "{} wire segments intersect device interiors",
            stats.body_crossings
        )));
    }
    *db = routed;
    Ok(stats)
}
