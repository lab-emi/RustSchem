// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Orthogonal Manhattan A* obstacle-avoiding schematic auto-router with T-junction splitting
//! and zero device-body crossings.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use crate::{
    placer::{Topology, is_rail_symbol, topology},
    resolve_sheet_pins,
};
use rustc_hash::{FxHashMap, FxHashSet};
use rustschem_core::{
    GRID_STEP_MGU as G, JunctionRec, LabelKind, NetLabelRec, PointI64 as Point, RectI64,
    ResolvedPin, SchemError, SchemResult, SchematicDb, WireRec, erc::rail_kind,
    extract_connectivity,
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

/// Search budget per branch. Perpendicular crossings make most local nets
/// routable well inside this bound, so only true dead ends exhaust it.
const MAX_EXPANSIONS: usize = 4096;
/// Longest attachment worth drawing, in grid steps. Farther terminals read
/// better as a net label than as a sheet-spanning wire, and skipping the
/// search keeps large sheets inside the layout time budget.
const MAX_REACH: u128 = 128;
/// Extra cost of crossing another net, in units of one grid step (10):
/// a detour of up to three steps is preferred over a crossing.
const CROSSING_PENALTY: u32 = 30;
/// Owner of a pin access cell shared by pins of different nets.
const CONTESTED: usize = usize::MAX;
/// Owner of the access cell of a pin whose net is not being routed.
const FOREIGN: usize = usize::MAX - 1;

/// The grid cell just outside a pin on the edge of its body, in the pin's
/// outward direction. A body-edge pin can only be wired through this cell.
fn access_cell(pos: Point, body: RectI64) -> Option<Point> {
    let (dx, dy) = if pos.y >= body.max_y {
        (0, G)
    } else if pos.y <= body.min_y {
        (0, -G)
    } else if pos.x <= body.min_x {
        (-G, 0)
    } else if pos.x >= body.max_x {
        (G, 0)
    } else {
        return None;
    };
    pos.checked_add(Point::new(dx, dy)).ok()
}

#[derive(Default)]
struct Grid {
    blocked: FxHashSet<Point>,
    /// Straight interior points of already-routed nets, keyed to `true` for a
    /// horizontal run. Another net may cross such a point at a right angle,
    /// but it can never bend, branch, end or run collinearly there, so the
    /// crossing stays electrically open (no endpoint or tap touches it).
    crossable: FxHashMap<Point, bool>,
    /// The cell just outside each pin, owned by the pin's net. It is the only
    /// way into a pin on a body edge, so no other net may route through it.
    reserved: FxHashMap<Point, usize>,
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

    /// One A* move from `p` in direction `step`: a unit step, or a straight
    /// jump over consecutive perpendicular runs of other nets. Returns the
    /// landing point and the number of crossed runs.
    fn advance(
        &self,
        p: Point,
        step: Point,
        tree: &BTreeSet<Point>,
        owner: usize,
    ) -> Option<(Point, u32)> {
        let horizontal = step.y == 0;
        let mut next = p.checked_add(step).ok()?;
        let mut crossings = 0;
        while self.crossable.get(&next).is_some_and(|&h| h != horizontal) {
            crossings += 1;
            next = next.checked_add(step).ok()?;
        }
        if !tree.contains(&next)
            && (self.blocked.contains(&next)
                || self.crossable.contains_key(&next)
                || self
                    .reserved
                    .get(&next)
                    .is_some_and(|&o| o != owner && o != CONTESTED))
        {
            return None;
        }
        let swept = RectI64::from_corners(p, next);
        if self.spans.iter().any(|b| b.intersects(swept)) {
            return None;
        }
        Some((next, crossings))
    }

    /// Integer Manhattan A* towards `end`, the nearest point of the net's
    /// tree. The search stops at the first tree point it reaches, so an
    /// enclosed nearest point (e.g. a pin whose only lead is already wired)
    /// never blocks a connection. Each successful path adds one simple branch.
    fn path(
        &self,
        start: Point,
        end: Point,
        tree: &BTreeSet<Point>,
        owner: usize,
    ) -> Option<Vec<Point>> {
        if [start.x, start.y, end.x, end.y].iter().any(|v| v % G != 0)
            || start.manhattan_dist(end) > MAX_REACH * G as u128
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
            if tree.contains(&p) {
                let mut path = vec![p];
                let mut node = p;
                while node != start {
                    node = best[&node].1;
                    path.push(node);
                }
                return Some(path);
            }
            for (dx, dy) in [(0, G), (G, 0), (0, -G), (-G, 0)] {
                let Some((next, crossings)) = self.advance(p, Point::new(dx, dy), tree, owner)
                else {
                    continue;
                };
                let bend = prev.x != next.x && prev.y != next.y;
                let candidate =
                    g + 10 * (crossings + 1) + crossings * CROSSING_PENALTY + u32::from(bend) * 3;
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

    /// Reserve the crossed points of a freshly added branch, so no later
    /// path (of any net) can turn, end, or run collinearly through them.
    fn claim_crossings(&mut self, path: &[Point]) {
        for edge in path.windows(2) {
            let (a, b) = (edge[0], edge[1]);
            let (dx, dy) = ((b.x - a.x).signum() * G, (b.y - a.y).signum() * G);
            let mut p = a;
            while let Ok(next) = p.checked_add(Point::new(dx, dy)) {
                if next == b {
                    break;
                }
                self.crossable.remove(&next);
                self.blocked.insert(next);
                p = next;
            }
        }
    }

    /// Retire a finished tree: straight interior points become crossable at
    /// a right angle, while terminals, corners, branches and stubs stay blocked.
    fn retire(&mut self, tree: &Tree, terminals: &[Point]) {
        for &p in &tree.points {
            let axis = match tree.neighbors.get(&p).map(Vec::as_slice) {
                Some(&[a, b]) if terminals.binary_search(&p).is_err() && a != b => {
                    if a.y == p.y && b.y == p.y {
                        Some(true)
                    } else if a.x == p.x && b.x == p.x {
                        Some(false)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            match axis {
                Some(horizontal) => {
                    self.crossable.insert(p, horizontal);
                }
                None => {
                    self.blocked.insert(p);
                }
            }
        }
    }
}

/// The unrouted terminal nearest to the tree, and its attachment point.
/// Prim order grows the shortest branches first, which keeps trees compact.
fn closest(pending: &[Point], tree: &BTreeSet<Point>) -> (usize, Point) {
    let mut best = (u128::MAX, 0, pending[0]);
    for (index, &terminal) in pending.iter().enumerate() {
        for &p in tree {
            let d = p.manhattan_dist(terminal);
            if d < best.0 {
                best = (d, index, p);
            }
        }
    }
    (best.1, best.2)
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
    id: usize,
    terminals: Vec<Point>,
    /// Port positions of this net. A port already names its point, so a
    /// label stacked on it would only print the same name twice.
    ports: Vec<Point>,
    fixed: BTreeSet<Point>,
    /// Explicit ground/supply instances already carry their own artwork.
    rail_symbols: BTreeSet<Point>,
    /// A rail glyph pointing back into its device is drawn as a net name instead.
    text_only: BTreeSet<Point>,
    kind: LabelKind,
    width: u16,
}

impl Net {
    fn route(&mut self, name: &str, db: &mut SchematicDb, grid: &mut Grid) {
        self.terminals.sort_unstable();
        self.terminals.dedup();
        self.ports.sort_unstable();
        let width = self.width.max(1);
        let kind = rail_kind(name).unwrap_or(self.kind);
        let ports = &self.ports;
        let is_port = |p: &Point| ports.binary_search(p).is_ok();
        let label = |db: &mut SchematicDb, pos: Point| {
            if !is_port(&pos) {
                db.add_label(NetLabelRec {
                    name: name.into(),
                    pos,
                    kind: if self.text_only.contains(&pos) {
                        LabelKind::Global
                    } else {
                        kind
                    },
                    bus_width: width,
                    orientation: None,
                });
            }
        };
        // Preserve the locked wire as its own connected island. Routing
        // between its endpoints again could duplicate a segment or add a loop.
        for &p in &self.fixed {
            label(db, p);
        }
        self.terminals.retain(|p| !self.fixed.contains(p));
        if self.terminals.is_empty() || matches!(kind, LabelKind::Ground | LabelKind::Supply) {
            // Connect real symbols with a lead. A hint names an isolated
            // two-pin rail, but shared rails also need a global name at the
            // device end to join the other islands of the same net.
            let mut attached = BTreeSet::new();
            for &symbol in &self.rail_symbols {
                let Some(&pin) = self
                    .terminals
                    .iter()
                    .filter(|p| !self.rail_symbols.contains(p))
                    .min_by_key(|p| p.manhattan_dist(symbol))
                else {
                    continue;
                };
                let mut tree = Tree::default();
                tree.points.insert(pin);
                if let Some(path) = grid.path(symbol, pin, &tree.points, self.id) {
                    grid.claim_crossings(&path);
                    tree.add(&path);
                    tree.emit(db, &self.terminals, name, width);
                    grid.retire(&tree, &self.terminals);
                    attached.extend([pin, symbol]);
                }
            }
            for &p in &self.terminals {
                if attached.contains(&p) {
                    if !self.rail_symbols.contains(&p)
                        && !is_port(&p)
                        && (self.terminals.len() > 2 || !self.fixed.is_empty())
                    {
                        db.add_label(NetLabelRec {
                            name: name.into(),
                            pos: p,
                            kind: LabelKind::Global,
                            bus_width: width,
                            orientation: None,
                        });
                    }
                } else {
                    label(db, p);
                }
            }
            return;
        }

        let mut tree = Tree::default();
        let root = self.terminals[0];
        tree.points.insert(root);
        let mut islands = !self.fixed.is_empty();
        let mut pending = self.terminals[1..].to_vec();
        while !pending.is_empty() {
            let (index, target) = closest(&pending, &tree.points);
            let terminal = pending.remove(index);
            if let Some(path) = grid.path(terminal, target, &tree.points, self.id) {
                grid.claim_crossings(&path);
                tree.add(&path);
            } else {
                // Both islands need an actual name. A net_hint alone
                // deliberately cannot connect disjoint wire components.
                label(db, terminal);
                islands = true;
            }
        }
        if islands || self.terminals.len() == 1 || kind != LabelKind::Local {
            // A local tree that reaches a port is already named by it.
            let tapped: Vec<_> = self
                .terminals
                .iter()
                .filter(|p| tree.points.contains(p))
                .collect();
            if kind != LabelKind::Local || !tapped.iter().any(|p| is_port(p)) {
                if let Some(&&p) = tapped.iter().find(|p| !is_port(p)) {
                    label(db, p);
                }
            }
        }
        tree.emit(db, &self.terminals, name, width);
        grid.retire(&tree, &self.terminals);
    }
}

/// The grid cell covered by the rail artwork drawn at a ground (below) or
/// supply (above) label.
fn rail_glyph(pos: Point, kind: LabelKind) -> Option<Point> {
    let dy = match kind {
        LabelKind::Ground => -G,
        LabelKind::Supply => G,
        _ => return None,
    };
    pos.checked_add(Point::new(0, dy)).ok()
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
    let rail_refs: BTreeSet<_> = db
        .instances
        .iter()
        .filter(|(_, i)| is_rail_symbol(&i.symbol))
        .map(|(_, i)| i.refdes.as_str())
        .collect();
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
            let net = nets.entry(name.into()).or_default();
            net.terminals.push(p.pos);
            if rail_refs.contains(p.refdes.as_str()) {
                net.rail_symbols.insert(p.pos);
            }
        }
    }
    for (_, port) in db.ports.iter() {
        grid.block(RectI64::from_point(port.pos));
        let name = port.name.trim();
        if include(name) {
            let n = nets.entry(name.into()).or_default();
            n.terminals.push(port.pos);
            n.ports.push(port.pos);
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
    for (id, net) in nets.values_mut().enumerate() {
        net.id = id;
    }
    {
        let owners: FxHashMap<&str, RectI64> = db
            .instances
            .iter()
            .zip(&rects)
            .map(|((_, inst), &body)| (inst.refdes.as_str(), body))
            .collect();
        for p in &pins {
            let Some(cell) = owners
                .get(p.refdes.as_str())
                .and_then(|&body| access_cell(p.pos, body))
            else {
                continue;
            };
            let owner = topology[&p.refdes]
                .get(&p.pin)
                .and_then(|name| {
                    let net = nets.get_mut(name.trim())?;
                    if rail_glyph(p.pos, rail_kind(name).unwrap_or(net.kind)).is_some_and(|glyph| {
                        (glyph.y - p.pos.y).signum() == (p.pos.y - cell.y).signum()
                    }) {
                        net.text_only.insert(p.pos);
                    }
                    Some(net.id)
                })
                .unwrap_or(FOREIGN);
            grid.reserved
                .entry(cell)
                .and_modify(|o| {
                    if *o != owner {
                        *o = CONTESTED;
                    }
                })
                .or_insert(owner);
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
            if let Some(glyph) = rail_glyph(l.pos, rail_kind(&l.name).unwrap_or(l.kind)) {
                grid.blocked.insert(glyph);
            }
        }
    } else {
        db.labels.clear();
        db.junctions.clear();
    }
    // Every terminal of a rail net receives a ground glyph below or a supply
    // bar above it. Keep the wires of other nets off that artwork.
    for (name, net) in &nets {
        let kind = rail_kind(name).unwrap_or(net.kind);
        for &p in net.terminals.iter().filter(|p| {
            !net.ports.contains(p) && !net.text_only.contains(p) && !net.rail_symbols.contains(p)
        }) {
            if let Some(glyph) = rail_glyph(p, kind) {
                grid.blocked.insert(glyph);
            }
        }
    }

    if selected.is_none() {
        port_walls(db, &rects, &pins, &mut grid);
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

/// Ports left (right) of every body, pin and kept wire form the sheet's
/// outer signal columns: no wire may run beyond the outermost one, so a port
/// is always entered from the circuit side instead of by an outside detour.
fn port_walls(db: &SchematicDb, rects: &[RectI64], pins: &[ResolvedPin], grid: &mut Grid) {
    let mut extent: Option<RectI64> = None;
    let mut grow = |r: RectI64| extent = Some(extent.map_or(r, |e| e.union(r)));
    rects.iter().copied().for_each(&mut grow);
    pins.iter().for_each(|p| grow(RectI64::from_point(p.pos)));
    db.wires
        .iter()
        .for_each(|(_, w)| grow(RectI64::from_corners(w.p0, w.p1)));
    let Some(extent) = extent else {
        return;
    };
    let xs = || db.ports.iter().map(|(_, p)| p.pos.x);
    let reach = (MAX_REACH as i64 + 1) * G;
    let (low, high) = (
        extent.min_y.saturating_sub(reach),
        extent.max_y.saturating_add(reach),
    );
    if let Some(left) = xs().filter(|&x| x < extent.min_x).min() {
        grid.spans.push(RectI64 {
            min_x: left.saturating_sub(reach),
            min_y: low,
            max_x: left - 1,
            max_y: high,
        });
    }
    if let Some(right) = xs().filter(|&x| x > extent.max_x).max() {
        grid.spans.push(RectI64 {
            min_x: right + 1,
            min_y: low,
            max_x: right.saturating_add(reach),
            max_y: high,
        });
    }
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
