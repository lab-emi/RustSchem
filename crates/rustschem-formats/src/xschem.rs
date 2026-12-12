// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room `xschem` v1.3 `.sch` bidirectional ASCII codec.
//!
//! Written from scratch against the publicly documented record syntax only; no `xschem` source
//! code or upstream fixture was consulted. Conventions:
//!
//! - **Coordinates**: 20 `xschem` units = 1 grid step (`GRID_STEP_MGU`), i.e. `mgu = x * 500`.
//!   `xschem` uses a screen (`+y` down) frame, so `y` is negated into the `+y`-up world.
//! - **Orientation**: `rot` is a clockwise quarter turn as seen on screen and `flip` then mirrors
//!   horizontally, i.e. `T = My^flip ∘ R270^rot`. Export inverts this exactly.
//! - **Security**: any embedded `tcleval(...)` is rejected with `RSCHEM_UNSUPPORTED_XSCHEM_TCL`;
//!   nothing is ever evaluated.
//! - **Zero silent drops**: every skipped record, attribute, or directive yields a coded diagnostic.
//! - **Connectivity**: imported wires/labels are reconciled with the built-in symbol pin geometry
//!   (T-junction dots, short pin stubs for off-grid third-party pins), and `pin_nets` are
//!   synthesized for every named net, so `extract_connectivity` sees the drawn netlist.
//! - **Round trip**: `import_xschem_str(export_xschem_str(db))` reproduces `db` exactly (same
//!   revision hash) for single-sheet designs. A `RustSchem` export is self-describing: the `G`
//!   block carries `rustschem_sheet` / `rustschem_pdk` / junction dots / deliberately open
//!   T-points, every `C` record carries its exact `rustschem_pin_nets`, wire hints travel as
//!   `rustschem_hint`, and the simulation set-up travels as a JSON side-car on the
//!   `code_shown.sym` block (used only while its SPICE text is unedited). `lab` attributes of
//!   such files are display-only; instances added later in `xschem` (no `rustschem_pin_nets`)
//!   still get the third-party stub and `pin_nets` treatment.
//! - **Limits**: hierarchical sheets are exported one sheet at a time; `xschem` symbol pin
//!   geometry is not known clean-room, so third-party pins within 2 grid steps of a dangling wire
//!   end are bridged by coded stubs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use rustschem_core::{
    AnalysisKind, AnalysisRec, AnnotationRec, Diagnostic, EmBlockSpec, ExtractedNet, InstanceRec,
    JunctionRec, LabelKind, NetLabelRec, PinDirection, PointI64, PortRec, ResolvedPin,
    ResourceLimits, SchemError, SchemResult, SchematicDb, Severity, SymbolDoc, TransformD4, WireId,
    WireRec, extract_connectivity,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

/// Result of importing a third-party schematic format, preserving coded diagnostics (zero silent drops).
#[derive(Debug, Clone)]
pub struct ImportResult {
    pub db: SchematicDb,
    pub diagnostics: Vec<Diagnostic>,
}

/// `mgu` per `xschem` coordinate unit (20 units = 1 grid step = 10_000 mgu).
const MGU_PER_UNIT: i64 = 500;
/// Largest pin-to-wire gap bridged by an automatic stub (2 grid steps).
const STUB_MAX_MGU: i64 = 20_000;
/// Fixed header written by the exporter.
const HEADER: &str = "v {xschem version=3.4.5 file_version=1.3}";
/// Attribute prefix escaping instance params that collide with reserved `xschem` keys.
const PARAM_PREFIX: &str = "rustschem_p_";

// =============================================================================================
// Shared import helpers (also used by the Qucs-S importer)
// =============================================================================================

/// Bounded diagnostic collector honouring `ResourceLimits::max_diagnostics`.
#[derive(Debug)]
pub(crate) struct Diags {
    list: Vec<Diagnostic>,
    max: usize,
    dropped: usize,
    sheet: String,
}

impl Diags {
    pub(crate) fn new(limits: &ResourceLimits, sheet: &str) -> Self {
        Self {
            list: Vec::new(),
            max: limits.max_diagnostics.max(1),
            dropped: 0,
            sheet: sheet.to_owned(),
        }
    }

    pub(crate) fn push(&mut self, mut d: Diagnostic) {
        if self.list.len() < self.max {
            d.sheet.get_or_insert_with(|| self.sheet.clone());
            self.list.push(d);
        } else {
            self.dropped += 1;
        }
    }

    pub(crate) fn info(&mut self, code: &str, msg: impl Into<String>) {
        let mut d = Diagnostic::warning(code, msg);
        d.severity = Severity::Info;
        self.push(d);
    }

    pub(crate) fn warn(&mut self, code: &str, msg: impl Into<String>) {
        self.push(Diagnostic::warning(code, msg));
    }

    pub(crate) fn warn_at(&mut self, code: &str, refdes: &str, msg: impl Into<String>) {
        let mut d = Diagnostic::warning(code, msg);
        d.refdes = Some(refdes.to_owned());
        self.push(d);
    }

    pub(crate) fn finish(mut self) -> Vec<Diagnostic> {
        if self.dropped > 0 {
            let mut d = Diagnostic::warning(
                "RSCHEM_DIAGNOSTICS_TRUNCATED",
                format!("{} further diagnostics were truncated", self.dropped),
            );
            d.sheet = Some(self.sheet.clone());
            self.list.push(d);
        }
        self.list
    }
}

/// Infer a label kind from a conventional rail name.
pub(crate) fn label_kind_for(name: &str) -> LabelKind {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "0" | "gnd" | "gnd!" | "vss" | "vss!" | "agnd" | "dgnd" | "avss" | "dvss" | "vgnd"
        | "vee" => LabelKind::Ground,
        "vdd" | "vdd!" | "vcc" | "avdd" | "dvdd" | "vdda" | "vddd" | "vpwr" | "vddio" => {
            LabelKind::Supply
        }
        _ => LabelKind::Local,
    }
}

const fn kind_str(kind: LabelKind) -> &'static str {
    match kind {
        LabelKind::Local => "local",
        LabelKind::Global => "global",
        LabelKind::Supply => "supply",
        LabelKind::Ground => "ground",
        LabelKind::Bus => "bus",
    }
}

fn parse_kind(s: &str) -> Option<LabelKind> {
    match s.trim().to_ascii_lowercase().as_str() {
        "local" => Some(LabelKind::Local),
        "global" => Some(LabelKind::Global),
        "supply" => Some(LabelKind::Supply),
        "ground" => Some(LabelKind::Ground),
        "bus" => Some(LabelKind::Bus),
        _ => None,
    }
}

/// Sorted, prefix-maxed collinear spans for `O(log n)` strict-interior hit tests.
#[derive(Debug, Default)]
struct Lines {
    spans: Vec<(i64, i64)>,
    prefix_max: Vec<i64>,
}

impl Lines {
    fn seal(&mut self) {
        self.spans.sort_unstable();
        let mut m = i64::MIN;
        self.prefix_max = self
            .spans
            .iter()
            .map(|s| {
                m = m.max(s.1);
                m
            })
            .collect();
    }

    fn strictly_inside(&self, v: i64) -> bool {
        let n = self.spans.partition_point(|s| s.0 < v);
        n > 0 && self.prefix_max[n - 1] > v
    }
}

/// Geometric wire index: endpoint degrees plus strict-interior lookups.
#[derive(Debug, Default)]
pub(crate) struct SegIndex {
    rows: HashMap<i64, Lines>,
    cols: HashMap<i64, Lines>,
    ends: HashMap<PointI64, usize>,
}

impl SegIndex {
    pub(crate) fn build<'a>(wires: impl Iterator<Item = &'a WireRec>) -> Self {
        let mut idx = Self::default();
        let mut seen = HashSet::new();
        for w in wires {
            if !seen.insert((w.p0.min(w.p1), w.p0.max(w.p1))) {
                continue;
            }
            *idx.ends.entry(w.p0).or_default() += 1;
            *idx.ends.entry(w.p1).or_default() += 1;
            if w.p0 == w.p1 {
                continue;
            }
            if w.p0.y == w.p1.y {
                let span = (w.p0.x.min(w.p1.x), w.p0.x.max(w.p1.x));
                idx.rows.entry(w.p0.y).or_default().spans.push(span);
            } else if w.p0.x == w.p1.x {
                let span = (w.p0.y.min(w.p1.y), w.p0.y.max(w.p1.y));
                idx.cols.entry(w.p0.x).or_default().spans.push(span);
            }
        }
        idx.rows.values_mut().for_each(Lines::seal);
        idx.cols.values_mut().for_each(Lines::seal);
        idx
    }

    fn on_row(&self, p: PointI64) -> bool {
        self.rows.get(&p.y).is_some_and(|l| l.strictly_inside(p.x))
    }

    fn on_col(&self, p: PointI64) -> bool {
        self.cols.get(&p.x).is_some_and(|l| l.strictly_inside(p.y))
    }

    /// `p` lies strictly inside at least one axis-aligned wire (the core connectivity model never
    /// taps diagonal wire interiors).
    pub(crate) fn on_interior(&self, p: PointI64) -> bool {
        self.on_row(p) || self.on_col(p)
    }

    /// `p` is a wire endpoint or lies on a wire interior.
    pub(crate) fn touches(&self, p: PointI64) -> bool {
        self.ends.contains_key(&p) || self.on_interior(p)
    }
}

fn strictly_on_segment(p: PointI64, a: PointI64, b: PointI64) -> bool {
    if p == a || p == b {
        return false;
    }
    let (ax, ay, bx, by) = (
        i128::from(a.x),
        i128::from(a.y),
        i128::from(b.x),
        i128::from(b.y),
    );
    let (px, py) = (i128::from(p.x), i128::from(p.y));
    (bx - ax) * (py - ay) == (by - ay) * (px - ax)
        && px >= ax.min(bx)
        && px <= ax.max(bx)
        && py >= ay.min(by)
        && py <= ay.max(by)
}

/// Add an explicit junction dot wherever a wire endpoint lands strictly inside another wire
/// (third-party T-junction semantics; the `RustSchem` core only taps wire interiors at dots),
/// except at `open` points a `RustSchem` export recorded as deliberately unconnected.
pub(crate) fn add_t_junctions(db: &mut SchematicDb, open: &HashSet<PointI64>) -> usize {
    let idx = SegIndex::build(db.wires.iter().map(|(_, w)| w));
    let existing: HashSet<PointI64> = db
        .junctions
        .iter()
        .filter(|(_, j)| j.explicit)
        .map(|(_, j)| j.pos)
        .collect();
    let mut points: Vec<PointI64> = idx
        .ends
        .keys()
        .copied()
        .filter(|p| !existing.contains(p) && !open.contains(p) && idx.on_interior(*p))
        .collect();
    points.sort_unstable();
    for &pos in &points {
        db.add_junction(JunctionRec {
            pos,
            explicit: true,
        });
    }
    points.len()
}

/// Materialize the per-wire net names of a third-party format as labels (one per drawn net and
/// name, placed where it cannot short a crossing wire or mask a dangling end) and record them as
/// wire `net_hint`s.
pub(crate) fn materialize_wire_labels(
    db: &mut SchematicDb,
    labs: HashMap<WireId, String>,
) -> SchemResult<()> {
    if labs.is_empty() {
        return Ok(());
    }
    let graph = extract_connectivity(db, &[])?;
    let wire_ids: Vec<WireId> = db.wires.iter().map(|(id, _)| id).collect();
    let mut net_of = vec![None; wire_ids.len()];
    for net in graph.nets.values() {
        for &wi in &net.wire_indices {
            net_of[wi] = Some(net);
        }
    }
    let idx = SegIndex::build(db.wires.iter().map(|(_, w)| w));
    let mut done: HashSet<(String, String)> = HashSet::new();
    let mut new_labels = Vec::new();
    for (wi, id) in wire_ids.iter().enumerate() {
        let (Some(lab), Some(net), Some(w)) = (labs.get(id), net_of[wi], db.wires.get(*id)) else {
            continue;
        };
        if net.explicit_names.iter().any(|n| n == lab)
            || net.port_names.iter().any(|n| n == lab)
            || !done.insert((net.name.clone(), lab.clone()))
        {
            continue;
        }
        let mid = PointI64::new(
            ((i128::from(w.p0.x) + i128::from(w.p1.x)).div_euclid(2)) as i64,
            ((i128::from(w.p0.y) + i128::from(w.p1.y)).div_euclid(2)) as i64,
        );
        // Labels tap only axis-aligned interiors; never place one where a crossing wire passes.
        let mid_ok = strictly_on_segment(mid, w.p0, w.p1)
            && !idx.ends.contains_key(&mid)
            && if w.p0.y == w.p1.y {
                !idx.on_col(mid)
            } else if w.p0.x == w.p1.x {
                !idx.on_row(mid)
            } else {
                false
            };
        let end_ok =
            |p: PointI64| idx.ends.get(&p).copied().unwrap_or(0) >= 2 || idx.on_interior(p);
        let pos = if mid_ok {
            mid
        } else if end_ok(w.p0) {
            w.p0
        } else if end_ok(w.p1) {
            w.p1
        } else {
            mid
        };
        new_labels.push(NetLabelRec {
            name: lab.clone(),
            pos,
            kind: label_kind_for(lab),
            bus_width: w.bus_width,
            orientation: None,
        });
    }
    for l in new_labels {
        db.add_label(l);
    }
    for (id, lab) in labs {
        if let Some(w) = db.wires.get_mut(id) {
            w.net_hint = Some(lab);
        }
    }
    Ok(())
}

/// World pins of every resolvable instance (sorted by refdes) and the set of connector refdes.
fn world_pins(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<(Vec<ResolvedPin>, BTreeSet<String>)> {
    let mut insts: Vec<&InstanceRec> = db.instances.iter().map(|(_, i)| i).collect();
    insts.sort_by(|a, b| a.refdes.cmp(&b.refdes));
    let mut pins = Vec::new();
    let mut connectors = BTreeSet::new();
    for inst in insts {
        let Some(doc) = symbols.resolve_instance(db, inst) else {
            continue;
        };
        if doc.category.ends_with("/connectivity") {
            connectors.insert(inst.refdes.clone());
        }
        let mut defs = doc.pins.clone();
        if let Some(var) = SymbolLibrary::resolve_variant(&doc, inst.variant.as_deref()) {
            defs.extend(var.extra_pins.iter().cloned());
        }
        for def in defs {
            pins.push(ResolvedPin {
                refdes: inst.refdes.clone(),
                pin: def.name,
                pos: inst.transform.apply_to_world(def.pos, inst.origin)?,
                direction: def.direction,
                optional_bulk: def.optional_bulk,
                is_mos_gate_or_bjt_base: false,
            });
        }
    }
    Ok((pins, connectors))
}

/// A net carries an explicit (label / port / hint) name, not an auto-numbered one.
fn is_named(net: &ExtractedNet) -> bool {
    net.explicit_names.contains(&net.name) || net.port_names.contains(&net.name)
}

/// A lone pin touching nothing drawn.
fn is_trivial(net: &ExtractedNet) -> bool {
    net.pins.len() <= 1
        && net.wire_indices.is_empty()
        && net.explicit_names.is_empty()
        && net.port_names.is_empty()
        && net.label_kinds.is_empty()
}

/// Reconcile imported geometry with built-in pin geometry and synthesize `pin_nets`:
/// 1. every device pin touching nothing is joined to the nearest dangling wire end or floating
///    label/port within 2 grid steps by an orthogonal stub (coded `Info` diagnostic each);
/// 2. every pin on an explicitly named net receives that name in `pin_nets` (anonymous nets
///    stay geometry-only so their identity remains traversal-order independent).
///
/// Instances in `native` (exact `RustSchem` exports carrying their own `pin_nets`) are left
/// untouched by both passes.
pub(crate) fn finalize_connectivity(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    native: &BTreeSet<String>,
    stub_code: &str,
    diags: &mut Diags,
) -> SchemResult<usize> {
    let (pins, connectors) = world_pins(db, symbols)?;
    let idx = SegIndex::build(db.wires.iter().map(|(_, w)| w));
    let named_pos: HashSet<PointI64> = db
        .labels
        .iter()
        .map(|(_, l)| l.pos)
        .chain(db.ports.iter().map(|(_, p)| p.pos))
        .collect();
    let mut pin_count: HashMap<PointI64, usize> = HashMap::new();
    let mut device_pin_at: HashSet<PointI64> = HashSet::new();
    for p in &pins {
        *pin_count.entry(p.pos).or_default() += 1;
        if !connectors.contains(&p.refdes) {
            device_pin_at.insert(p.pos);
        }
    }
    let lonely: Vec<&ResolvedPin> = pins
        .iter()
        .filter(|p| {
            !connectors.contains(&p.refdes)
                && !native.contains(&p.refdes)
                && !idx.touches(p.pos)
                && !named_pos.contains(&p.pos)
                && pin_count.get(&p.pos) == Some(&1)
        })
        .collect();
    let mut targets: BTreeSet<PointI64> = idx
        .ends
        .iter()
        .filter(|&(p, &deg)| {
            deg == 1 && !idx.on_interior(*p) && !named_pos.contains(p) && !pin_count.contains_key(p)
        })
        .map(|(p, _)| *p)
        .collect();
    targets.extend(
        named_pos
            .iter()
            .filter(|p| !idx.touches(**p) && !device_pin_at.contains(p)),
    );

    let mut stubs = 0usize;
    if !lonely.is_empty() && !targets.is_empty() {
        let cell = STUB_MAX_MGU;
        let key = |p: PointI64| (p.x.div_euclid(cell), p.y.div_euclid(cell));
        let mut grid: HashMap<(i64, i64), Vec<PointI64>> = HashMap::new();
        for &t in &targets {
            grid.entry(key(t)).or_default().push(t);
        }
        let mut cands: Vec<(u128, usize, PointI64)> = Vec::new();
        for (i, p) in lonely.iter().enumerate() {
            let (cx, cy) = key(p.pos);
            for dx in -1..=1 {
                for dy in -1..=1 {
                    for &t in grid.get(&(cx + dx, cy + dy)).into_iter().flatten() {
                        let d = p.pos.manhattan_dist(t);
                        if d > 0 && d <= STUB_MAX_MGU as u128 {
                            cands.push((d, i, t));
                        }
                    }
                }
            }
        }
        cands.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| lonely[a.1].refdes.cmp(&lonely[b.1].refdes))
                .then_with(|| lonely[a.1].pin.cmp(&lonely[b.1].pin))
                .then_with(|| a.2.cmp(&b.2))
        });
        let mut pin_used = vec![false; lonely.len()];
        let mut target_used = HashSet::new();
        for (d, i, t) in cands {
            if pin_used[i] || target_used.contains(&t) {
                continue;
            }
            pin_used[i] = true;
            target_used.insert(t);
            let p = lonely[i];
            let mut add = |a: PointI64, b: PointI64| {
                db.add_wire(WireRec {
                    p0: a,
                    p1: b,
                    net_hint: None,
                    bus_width: 1,
                    locked: false,
                });
            };
            if p.pos.x == t.x || p.pos.y == t.y {
                add(p.pos, t);
            } else {
                let corner = PointI64::new(p.pos.x, t.y);
                add(p.pos, corner);
                add(corner, t);
            }
            stubs += 1;
            let mut diag = Diagnostic::warning(
                stub_code,
                format!(
                    "attached pin {}.{} to the drawn net at ({}, {}) mgu with a {d} mgu stub",
                    p.refdes, p.pin, t.x, t.y
                ),
            );
            diag.severity = Severity::Info;
            diag.refdes = Some(p.refdes.clone());
            diag.pin = Some(p.pin.clone());
            diag.location = Some(t);
            diags.push(diag);
        }
    }

    let (pins, _) = world_pins(db, symbols)?;
    let graph = extract_connectivity(db, &pins)?;
    let mut assign: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for ((refdes, pin), key) in &graph.pin_to_net {
        if native.contains(refdes) {
            continue;
        }
        if let Some(net) = graph.nets.get(key).filter(|n| is_named(n)) {
            assign
                .entry(refdes.clone())
                .or_default()
                .insert(pin.clone(), net.name.clone());
        }
    }
    let ids: Vec<_> = db.instances.iter().map(|(id, _)| id).collect();
    for id in ids {
        if let Some(inst) = db.instances.get_mut(id) {
            if let Some(map) = assign.remove(&inst.refdes) {
                inst.pin_nets = map;
            }
        }
    }
    Ok(stubs)
}

/// Unique analysis id `base`, `base_2`, `base_3`, ...
pub(crate) fn unique_id(base: &str, taken: &mut BTreeSet<String>) -> String {
    let mut id = base.to_owned();
    let mut n = 2usize;
    while taken.contains(&id) {
        id = format!("{base}_{n}");
        n += 1;
    }
    taken.insert(id.clone());
    id
}

/// JSON value for a SPICE token: integers become numbers, everything else stays a string.
pub(crate) fn num_or_str(s: &str) -> serde_json::Value {
    s.parse::<u64>()
        .map_or_else(|_| serde_json::Value::from(s), serde_json::Value::from)
}

/// Parsed SPICE control text: `.param` bindings and analysis cards.
#[derive(Debug, Default)]
pub(crate) struct SpiceDeck {
    pub params: Vec<(String, String)>,
    pub analyses: Vec<AnalysisRec>,
}

/// Parse `.param` assignments (`k=v`, `k = v`, `{..}` / `'..'` / `".."` grouped values).
pub(crate) fn parse_assignments(s: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let start = i;
        while i < n && !chars[i].is_whitespace() && chars[i] != '=' {
            i += 1;
        }
        let key: String = chars[start..i].iter().collect();
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= n || chars[i] != '=' {
            continue;
        }
        i += 1;
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        let vstart = i;
        match chars.get(i) {
            Some('{') => {
                let mut depth = 0i32;
                while i < n {
                    match chars[i] {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
            }
            Some(&q @ ('\'' | '"')) => {
                i += 1;
                while i < n && chars[i] != q {
                    i += 1;
                }
                i = (i + 1).min(n);
            }
            _ => {
                while i < n && !chars[i].is_whitespace() {
                    i += 1;
                }
            }
        }
        let value: String = chars[vstart..i].iter().collect();
        if !key.is_empty() && !value.is_empty() {
            out.push((key, value));
        }
    }
    out
}

fn analysis(id: String, kind: AnalysisKind, config: &[(&str, serde_json::Value)]) -> AnalysisRec {
    AnalysisRec {
        id,
        kind,
        enabled: true,
        config: config
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    }
}

fn sweep_cfg(sweep: &str, points: &str) -> Option<(String, &'static str)> {
    let sweep = sweep.to_ascii_lowercase();
    let key = match sweep.as_str() {
        "dec" => "points_per_decade",
        "oct" | "lin" => "points",
        _ => return None,
    };
    points.parse::<u64>().ok()?;
    Some((sweep, key))
}

/// Parse SPICE directives (`.param`, `.op`, `.ac`, `.tran`, `.dc`, `.noise`, `.sp`) into sheet
/// params and analyses. `.control` blocks and simulator-only cards yield `Info`; anything else
/// yields a coded warning.
pub(crate) fn parse_spice_directives(
    text: &str,
    origin: &str,
    code_prefix: &str,
    diags: &mut Diags,
    taken: &mut BTreeSet<String>,
) -> SpiceDeck {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let t = raw.trim();
        if let Some(rest) = t.strip_prefix('+') {
            if let Some(last) = lines.last_mut() {
                last.push(' ');
                last.push_str(rest.trim());
                continue;
            }
        }
        lines.push(t.to_owned());
    }
    let mut deck = SpiceDeck::default();
    let mut in_control = false;
    let directive_code = format!("{code_prefix}_UNSUPPORTED_DIRECTIVE");
    let ignored_code = format!("{code_prefix}_DIRECTIVE_IGNORED");
    for line in lines {
        if line.is_empty() || line.starts_with('*') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if in_control {
            if lower.starts_with(".endc") {
                in_control = false;
            }
            continue;
        }
        let toks: Vec<&str> = line.split_whitespace().collect();
        let head = toks[0].to_ascii_lowercase();
        let args = &toks[1..];
        let bad = |diags: &mut Diags, what: &str| {
            diags.warn(
                &directive_code,
                format!("{origin}: malformed `{what}` card `{line}` ignored"),
            );
        };
        match head.as_str() {
            ".control" => {
                in_control = true;
                diags.info(
                    &ignored_code,
                    format!("{origin}: simulator `.control` block not imported"),
                );
            }
            ".param" | ".params" => {
                let rest = line[toks[0].len()..].trim();
                let pairs = parse_assignments(rest);
                if pairs.is_empty() {
                    bad(diags, ".param");
                }
                deck.params
                    .extend(pairs.into_iter().map(|(k, v)| (k, strip_expr_delims(&v))));
            }
            ".op" => deck
                .analyses
                .push(analysis(unique_id("op", taken), AnalysisKind::Op, &[])),
            ".ac" | ".sp" => {
                let kind = if head == ".ac" {
                    AnalysisKind::Ac
                } else {
                    AnalysisKind::Sp
                };
                match (args.len() >= 4)
                    .then(|| sweep_cfg(args[0], args[1]))
                    .flatten()
                {
                    Some((sweep, pkey)) => deck.analyses.push(analysis(
                        unique_id(&head[1..], taken),
                        kind,
                        &[
                            ("sweep", sweep.into()),
                            (pkey, num_or_str(args[1])),
                            ("f_start", args[2].into()),
                            ("f_stop", args[3].into()),
                        ],
                    )),
                    None => bad(diags, &head),
                }
            }
            ".noise" => match (args.len() >= 6)
                .then(|| sweep_cfg(args[2], args[3]))
                .flatten()
            {
                Some((sweep, pkey)) => {
                    let mut cfg = vec![
                        ("output", args[0].into()),
                        ("input_source", args[1].into()),
                        ("sweep", sweep.into()),
                        (pkey, num_or_str(args[3])),
                        ("f_start", args[4].into()),
                        ("f_stop", args[5].into()),
                    ];
                    if let Some(iv) = args.get(6) {
                        cfg.push(("interval", num_or_str(iv)));
                    }
                    deck.analyses.push(analysis(
                        unique_id("noise", taken),
                        AnalysisKind::Noise,
                        &cfg,
                    ));
                }
                None => bad(diags, ".noise"),
            },
            ".tran" => {
                let uic = args.iter().any(|a| a.eq_ignore_ascii_case("uic"));
                let vals: Vec<&str> = args
                    .iter()
                    .copied()
                    .filter(|a| !a.eq_ignore_ascii_case("uic"))
                    .collect();
                if vals.len() < 2 {
                    bad(diags, ".tran");
                    continue;
                }
                let mut cfg = vec![("t_step", vals[0].into()), ("t_stop", vals[1].into())];
                if let Some(v) = vals.get(2) {
                    cfg.push(("t_start", (*v).into()));
                }
                if let Some(v) = vals.get(3) {
                    cfg.push(("t_max", (*v).into()));
                }
                if uic {
                    cfg.push(("uic", true.into()));
                }
                deck.analyses
                    .push(analysis(unique_id("tran", taken), AnalysisKind::Tran, &cfg));
            }
            ".dc" => {
                if args.len() < 4 {
                    bad(diags, ".dc");
                    continue;
                }
                if args.len() > 4 {
                    diags.warn(
                        &directive_code,
                        format!("{origin}: nested `.dc` sweep beyond the first source ignored"),
                    );
                }
                deck.analyses.push(analysis(
                    unique_id("dc", taken),
                    AnalysisKind::Dc,
                    &[
                        ("source", args[0].into()),
                        ("start", args[1].into()),
                        ("stop", args[2].into()),
                        ("step", args[3].into()),
                    ],
                ));
            }
            ".end" | ".include" | ".inc" | ".lib" | ".option" | ".options" | ".opt" | ".temp"
            | ".save" | ".print" | ".plot" | ".meas" | ".measure" | ".ic" | ".nodeset"
            | ".global" | ".probe" | ".four" | ".width" | ".title" | ".csparam" => diags.info(
                &ignored_code,
                format!("{origin}: simulator card `{head}` is not schematic data; not imported"),
            ),
            h if h.starts_with('.') => diags.warn(
                &directive_code,
                format!("{origin}: unsupported directive `{line}` ignored"),
            ),
            _ => diags.warn(
                &directive_code,
                format!("{origin}: non-directive SPICE line `{line}` ignored"),
            ),
        }
    }
    deck
}

fn cfg_str(a: &AnalysisRec, key: &str, default: &str) -> String {
    a.config.get(key).map_or_else(
        || default.to_owned(),
        |v| match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        },
    )
}

/// Render an analysis as an informational SPICE card (the inverse of `parse_spice_directives`).
pub(crate) fn spice_card(a: &AnalysisRec) -> String {
    let get = |k: &str, d: &str| cfg_str(a, k, d);
    let points = || {
        let key = if a.config.contains_key("points_per_decade") {
            "points_per_decade"
        } else {
            "points"
        };
        get(key, "10")
    };
    let card = match a.kind {
        AnalysisKind::Op => ".op".to_owned(),
        AnalysisKind::Dc => format!(
            ".dc {} {} {} {}",
            get("source", &get("sweep", "V1")),
            get("start", "0"),
            get("stop", "1"),
            get("step", "0.01")
        ),
        AnalysisKind::Ac | AnalysisKind::Sp => format!(
            "{} {} {} {} {}",
            if a.kind == AnalysisKind::Ac {
                ".ac"
            } else {
                ".sp"
            },
            get("sweep", "dec"),
            points(),
            get("f_start", "1"),
            get("f_stop", "1G")
        ),
        AnalysisKind::Noise => format!(
            ".noise {} {} {} {} {} {}",
            get("output", "v(out)"),
            get("input_source", "V1"),
            get("sweep", "dec"),
            points(),
            get("f_start", "1"),
            get("f_stop", "1G")
        ),
        AnalysisKind::Tran => {
            let mut s = format!(".tran {} {}", get("t_step", "1n"), get("t_stop", "1u"));
            if a.config.contains_key("t_start") || a.config.contains_key("t_max") {
                let _ = write!(s, " {}", get("t_start", "0"));
            }
            if a.config.contains_key("t_max") {
                let _ = write!(s, " {}", get("t_max", ""));
            }
            if a.config.get("uic").and_then(serde_json::Value::as_bool) == Some(true) {
                s.push_str(" uic");
            }
            s
        }
        other => format!("* {other:?} analysis `{}` has no SPICE card", a.id),
    };
    if a.enabled {
        card
    } else {
        format!("* disabled: {card}")
    }
}

// =============================================================================================
// Lexer, record splitter, and attribute (property) codec
// =============================================================================================

#[derive(Debug, Clone, Copy)]
enum Tok<'a> {
    Word(&'a str),
    Block(&'a str),
    Newline,
}

fn syntax(line: usize, msg: &str) -> SchemError {
    SchemError::InvalidOp(format!("xschem syntax error at line {line}: {msg}"))
}

fn lex(input: &str) -> SchemResult<Vec<(Tok<'_>, usize)>> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                out.push((Tok::Newline, line));
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'{' => {
                let start_line = line;
                let mut depth = 1usize;
                let mut j = i + 1;
                while j < bytes.len() {
                    match bytes[j] {
                        b'\\' => {
                            if bytes.get(j + 1) == Some(&b'\n') {
                                line += 1;
                            }
                            j += 2;
                            continue;
                        }
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        b'\n' => line += 1,
                        _ => {}
                    }
                    j += 1;
                }
                if j >= bytes.len() {
                    return Err(syntax(start_line, "unterminated `{` block"));
                }
                out.push((Tok::Block(&input[i + 1..j]), start_line));
                i = j + 1;
            }
            _ => {
                let start = i;
                while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'{') {
                    i += 1;
                }
                out.push((Tok::Word(&input[start..i]), line));
            }
        }
    }
    Ok(out)
}

#[derive(Debug)]
struct Record<'a> {
    tag: &'a str,
    line: usize,
    fields: Vec<Tok<'a>>,
}

impl<'a> Record<'a> {
    fn block(&self, i: usize) -> SchemResult<&'a str> {
        match self.fields.get(i) {
            Some(Tok::Block(b)) => Ok(b),
            _ => Err(syntax(
                self.line,
                &format!("`{}` record expects a `{{...}}` field #{}", self.tag, i + 1),
            )),
        }
    }

    fn opt_block(&self, i: usize) -> &'a str {
        match self.fields.get(i) {
            Some(Tok::Block(b)) => b,
            _ => "",
        }
    }

    fn num(&self, i: usize) -> SchemResult<f64> {
        match self.fields.get(i) {
            Some(Tok::Word(w)) => w
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| syntax(self.line, &format!("invalid number `{w}`"))),
            _ => Err(syntax(
                self.line,
                &format!("`{}` record expects a number field #{}", self.tag, i + 1),
            )),
        }
    }
}

fn split_records<'a>(toks: &[(Tok<'a>, usize)]) -> Vec<Record<'a>> {
    let mut out = Vec::new();
    let mut cur: Option<Record<'a>> = None;
    for &(tok, line) in toks {
        match tok {
            Tok::Newline => {
                if let Some(r) = cur.take() {
                    out.push(r);
                }
            }
            _ => match cur.as_mut() {
                Some(r) => r.fields.push(tok),
                None => {
                    let (tag, fields) = match tok {
                        Tok::Word(w) => (w, Vec::new()),
                        _ => ("", vec![tok]),
                    };
                    cur = Some(Record { tag, line, fields });
                }
            },
        }
    }
    if let Some(r) = cur {
        out.push(r);
    }
    out
}

/// Parse an attribute block `key=value key="quoted value" flag` with backslash escapes.
fn parse_props(raw: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut i = 0;
    let read = |i: &mut usize, stop: &dyn Fn(char) -> bool, out: &mut String| {
        while *i < n && !stop(chars[*i]) {
            if chars[*i] == '\\' && *i + 1 < n {
                out.push(chars[*i + 1]);
                *i += 2;
            } else {
                out.push(chars[*i]);
                *i += 1;
            }
        }
    };
    loop {
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let mut key = String::new();
        read(&mut i, &|c| c.is_whitespace() || c == '=', &mut key);
        let mut value = String::new();
        if i < n && chars[i] == '=' {
            i += 1;
            if i < n && chars[i] == '"' {
                i += 1;
                read(&mut i, &|c| c == '"', &mut value);
                i += 1;
            } else {
                read(&mut i, &char::is_whitespace, &mut value);
            }
        }
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut it = raw.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(next) = it.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn escape_into(out: &mut String, v: &str) {
    for c in v.chars() {
        if matches!(c, '\\' | '"' | '{' | '}') {
            out.push('\\');
        }
        out.push(c);
    }
}

fn valid_key(k: &str) -> bool {
    !k.is_empty()
        && !k
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '=' | '"' | '{' | '}' | '\\'))
}

/// Ordered `xschem` attribute block writer.
#[derive(Debug, Default)]
struct Props(String);

impl Props {
    fn put(&mut self, key: &str, value: &str) -> SchemResult<()> {
        if !valid_key(key) {
            return Err(SchemError::InvalidOp(format!(
                "attribute key `{key}` cannot be represented in xschem format"
            )));
        }
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(key);
        self.0.push('=');
        let quote = value.is_empty() || value.chars().any(|c| c.is_whitespace() || c == '"');
        if quote {
            self.0.push('"');
        }
        escape_into(&mut self.0, value);
        if quote {
            self.0.push('"');
        }
        Ok(())
    }

    fn block(&self) -> String {
        format!("{{{}}}", self.0)
    }
}

// =============================================================================================
// Coordinates and orientation
// =============================================================================================

fn to_mgu(v: f64, limits: &ResourceLimits) -> SchemResult<i64> {
    let m = (v * MGU_PER_UNIT as f64).round();
    if !m.is_finite() || m.abs() > limits.max_coord_abs_mgu as f64 {
        return Err(SchemError::CoordOverflow {
            context: "xschem_import_coordinate",
        });
    }
    Ok(m as i64)
}

fn point(rec: &Record<'_>, ix: usize, iy: usize, limits: &ResourceLimits) -> SchemResult<PointI64> {
    let x = to_mgu(rec.num(ix)?, limits)?;
    let y = to_mgu(-rec.num(iy)?, limits)?;
    Ok(PointI64::new(x, y))
}

/// Exact decimal rendering of `mgu / 500`.
fn fmt_unit(mgu: i64) -> String {
    let v = i128::from(mgu) * 2;
    let a = v.unsigned_abs();
    let (int, frac) = (a / 1000, a % 1000);
    let mut s = String::new();
    if v < 0 {
        s.push('-');
    }
    let _ = write!(s, "{int}");
    if frac != 0 {
        let f = format!("{frac:03}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s
}

fn fmt_xy(p: PointI64) -> String {
    format!("{} {}", fmt_unit(p.x), fmt_unit(p.y.saturating_neg()))
}

fn xs_transform(rot: i64, flip: i64) -> TransformD4 {
    let r = match rot.rem_euclid(4) {
        0 => TransformD4::R0,
        1 => TransformD4::R270,
        2 => TransformD4::R180,
        _ => TransformD4::R90,
    };
    if flip.rem_euclid(2) == 1 {
        TransformD4::My.compose(r)
    } else {
        r
    }
}

fn xs_orientation(t: TransformD4) -> (i64, i64) {
    for flip in 0..2 {
        for rot in 0..4 {
            if xs_transform(rot, flip) == t {
                return (rot, flip);
            }
        }
    }
    (0, 0)
}

fn orientation(rec: &Record<'_>, irot: usize, iflip: usize) -> SchemResult<TransformD4> {
    let rot = rec.num(irot)?;
    let flip = rec.num(iflip)?;
    if rot.fract() != 0.0 || flip.fract() != 0.0 {
        return Err(syntax(rec.line, "rotation/flip must be integers"));
    }
    Ok(xs_transform(rot as i64, flip as i64))
}

// =============================================================================================
// Symbol mapping and value codecs
// =============================================================================================

/// How an `xschem` `value=` attribute maps onto instance params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    /// No `value` mapping.
    Plain,
    /// `value` holds exactly one param (`r`, `c`, `l`, `gain`, `gm`).
    Single(&'static str),
    /// SPICE independent voltage source spec (`DC`/`AC`/`PULSE`/`SIN`/`PWL`).
    VSource,
    /// SPICE independent current source spec (`DC`/`AC`).
    ISource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Device(&'static str, Codec),
    /// Rail connector instance plus a label of the given kind.
    Rail(&'static str, LabelKind),
    /// Port instance plus a sheet port.
    Port(&'static str, PinDirection),
    /// Net label only (`lab_pin.sym`, `lab_wire.sym`).
    Label,
    /// SPICE code block (`code.sym`, `code_shown.sym`).
    Code,
}

fn classify(path: &str) -> Option<Kind> {
    use Codec::{ISource, Plain, Single, VSource};
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let base = base.to_ascii_lowercase();
    let dev = |id, codec| Some(Kind::Device(id, codec));
    match base.as_str() {
        "res.sym" => dev("analog_basic:res", Single("r")),
        "capa.sym" | "cap.sym" => dev("analog_basic:cap", Single("c")),
        "ind.sym" => dev("analog_basic:ind", Single("l")),
        "diode.sym" => dev("analog_basic:diode", Plain),
        "vsource.sym" => dev("analog_basic:vdc", VSource),
        "isource.sym" => dev("analog_basic:idc", ISource),
        "vcvs.sym" => dev("analog_basic:vcvs", Single("gain")),
        "vccs.sym" => dev("analog_basic:vccs", Single("gm")),
        "nmos4.sym" => dev("analog_basic:nmos_4t", Plain),
        "pmos4.sym" => dev("analog_basic:pmos_4t", Plain),
        "nmos.sym" | "nmos3.sym" => dev("analog_basic:nmos_3t", Plain),
        "pmos.sym" | "pmos3.sym" => dev("analog_basic:pmos_3t", Plain),
        "npn.sym" => dev("analog_basic:npn", Plain),
        "pnp.sym" => dev("analog_basic:pnp", Plain),
        "opamp.sym" => dev("analog_basic:opamp", Plain),
        "sg13_lv_nmos.sym" => dev("ihp:sg13_lv_nmos", Plain),
        "sg13_lv_pmos.sym" => dev("ihp:sg13_lv_pmos", Plain),
        "sg13_hv_nmos.sym" => dev("ihp:sg13_hv_nmos", Plain),
        "sg13_hv_pmos.sym" => dev("ihp:sg13_hv_pmos", Plain),
        "npn13g2.sym" => dev("ihp:npn13G2", Plain),
        "rhigh.sym" => dev("ihp:rhigh", Plain),
        "rppd.sym" => dev("ihp:rppd", Plain),
        "cap_cmim.sym" | "cmim.sym" => dev("ihp:cmim", Plain),
        "cap_rfcmim.sym" | "rfcmim.sym" => dev("ihp:rfcmim", Plain),
        "inductor2.sym" => dev("ihp:inductor2", Plain),
        "inductor3.sym" => dev("ihp:inductor3", Plain),
        "nfet_01v8.sym" => dev("sky130:nfet_01v8", Plain),
        "pfet_01v8.sym" => dev("sky130:pfet_01v8", Plain),
        "res_high_po.sym" => dev("sky130:res_high_po", Plain),
        "cap_mim_m3_1.sym" | "cap_mim_m3.sym" => dev("sky130:cap_mim_m3", Plain),
        "nfet_03v3.sym" => dev("gf180:nfet_03v3", Plain),
        "pfet_03v3.sym" => dev("gf180:pfet_03v3", Plain),
        "gnd.sym" => Some(Kind::Rail("analog_basic:gnd", LabelKind::Ground)),
        "vdd.sym" => Some(Kind::Rail("analog_basic:vdd", LabelKind::Supply)),
        "vss.sym" => Some(Kind::Rail("analog_basic:vss", LabelKind::Ground)),
        "ipin.sym" => Some(Kind::Port("analog_basic:port_in", PinDirection::Input)),
        "opin.sym" => Some(Kind::Port("analog_basic:port_out", PinDirection::Output)),
        "iopin.sym" => Some(Kind::Port("analog_basic:port_inout", PinDirection::InOut)),
        "lab_pin.sym" | "lab_wire.sym" => Some(Kind::Label),
        "code.sym" | "code_shown.sym" => Some(Kind::Code),
        _ => None,
    }
}

/// `rustschem/<pack>/<name>.sym` round-trip path for ids without a standard `xschem` symbol.
fn rustschem_path_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("rustschem/")?.strip_suffix(".sym")?;
    let (pack, name) = rest.split_once('/')?;
    (!pack.is_empty() && !name.is_empty() && !name.contains('/')).then(|| format!("{pack}:{name}"))
}

fn export_path(id: &str) -> String {
    let fixed = match id {
        "analog_basic:res" => "devices/res.sym",
        "analog_basic:cap" => "devices/capa.sym",
        "analog_basic:ind" => "devices/ind.sym",
        "analog_basic:diode" => "devices/diode.sym",
        "analog_basic:vdc"
        | "analog_basic:vac"
        | "analog_basic:vpulse"
        | "analog_basic:vsin"
        | "analog_basic:vpwl" => "devices/vsource.sym",
        "analog_basic:idc" => "devices/isource.sym",
        "analog_basic:vcvs" => "devices/vcvs.sym",
        "analog_basic:vccs" => "devices/vccs.sym",
        "analog_basic:nmos_4t" => "devices/nmos4.sym",
        "analog_basic:pmos_4t" => "devices/pmos4.sym",
        "analog_basic:nmos_3t" => "devices/nmos3.sym",
        "analog_basic:pmos_3t" => "devices/pmos3.sym",
        "analog_basic:npn" => "devices/npn.sym",
        "analog_basic:pnp" => "devices/pnp.sym",
        "analog_basic:opamp" => "devices/opamp.sym",
        "analog_basic:gnd" => "devices/gnd.sym",
        "analog_basic:vdd" => "devices/vdd.sym",
        "analog_basic:vss" => "devices/vss.sym",
        "analog_basic:port_in" => "devices/ipin.sym",
        "analog_basic:port_out" => "devices/opin.sym",
        "analog_basic:port_inout" => "devices/iopin.sym",
        "ihp:cmim" => "sg13g2_pr/cap_cmim.sym",
        "ihp:rfcmim" => "sg13g2_pr/cap_rfcmim.sym",
        "sky130:cap_mim_m3" => "sky130_fd_pr/cap_mim_m3_1.sym",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.to_owned();
    }
    match id.split_once(':') {
        Some(("ihp", name)) if is_mapped(&format!("{name}.sym")) => {
            format!("sg13g2_pr/{name}.sym")
        }
        Some(("sky130", name)) if is_mapped(&format!("{name}.sym")) => {
            format!("sky130_fd_pr/{name}.sym")
        }
        Some(("gf180", name)) if is_mapped(&format!("{name}.sym")) => {
            format!("symbols/{name}.sym")
        }
        Some((pack, name)) => format!("rustschem/{pack}/{name}.sym"),
        None => format!("rustschem/unknown/{id}.sym"),
    }
}

fn is_mapped(base: &str) -> bool {
    matches!(classify(base), Some(Kind::Device(..)))
}

const SOURCE_KEYWORDS: [&str; 11] = [
    "DC", "AC", "PULSE", "SIN", "PWL", "EXP", "SFFM", "AM", "TRNOISE", "TRRANDOM", "DISTOF1",
];

fn fn_parts(tok: &str) -> Option<(String, &str)> {
    let open = tok.find('(')?;
    let inner = tok[open + 1..].strip_suffix(')')?;
    let name = tok[..open].to_ascii_uppercase();
    SOURCE_KEYWORDS
        .contains(&name.as_str())
        .then_some((name, inner))
}

fn is_keyword(tok: &str) -> bool {
    SOURCE_KEYWORDS.contains(&tok.to_ascii_uppercase().as_str()) || fn_parts(tok).is_some()
}

fn source_tokens(v: &str) -> Vec<String> {
    let mut toks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    for c in v.chars() {
        match c {
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth = (depth - 1).max(0);
                cur.push(c);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    let mut merged: Vec<String> = Vec::new();
    for t in toks {
        if t.starts_with('(')
            && let Some(prev) = merged.last_mut()
            && !prev.contains('(')
            && SOURCE_KEYWORDS.contains(&prev.to_ascii_uppercase().as_str())
        {
            prev.push_str(&t);
            continue;
        }
        merged.push(t);
    }
    merged
}

fn fn_args(inner: &str) -> Vec<String> {
    inner
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Debug, Default)]
struct SourceSpec {
    dc: Option<String>,
    has_ac: bool,
    ac: Vec<String>,
    func: Option<(String, String)>,
    leftovers: Vec<String>,
}

fn parse_source(v: &str) -> SourceSpec {
    let toks = source_tokens(v);
    let mut spec = SourceSpec::default();
    let mut i = 0;
    if let Some(first) = toks.first()
        && !is_keyword(first)
    {
        spec.dc = Some(first.clone());
        i = 1;
    }
    while i < toks.len() {
        let t = toks[i].to_ascii_uppercase();
        if t == "DC" {
            i += 1;
            if i < toks.len() && !is_keyword(&toks[i]) {
                spec.dc = Some(toks[i].clone());
                i += 1;
            }
        } else if t == "AC" {
            spec.has_ac = true;
            i += 1;
            while spec.ac.len() < 2 && i < toks.len() && !is_keyword(&toks[i]) {
                spec.ac.push(toks[i].clone());
                i += 1;
            }
        } else if let Some((name, inner)) = fn_parts(&toks[i]) {
            spec.func = Some((name, inner.trim().to_owned()));
            i += 1;
        } else {
            spec.leftovers.push(toks[i].clone());
            i += 1;
        }
    }
    spec
}

const PULSE_KEYS: [&str; 7] = ["v1", "v2", "td", "tr", "tf", "pw", "per"];
const SIN_KEYS: [Option<&str>; 6] = [
    Some("vo"),
    Some("va"),
    Some("freq"),
    None,
    None,
    Some("phase"),
];

/// Decode a voltage-source `value` into `(symbol id, params)`.
fn decode_vsource(
    v: &str,
    refdes: &str,
    diags: &mut Diags,
) -> (&'static str, Vec<(&'static str, String)>) {
    let spec = parse_source(v);
    let mut params: Vec<(&'static str, String)> = Vec::new();
    let code = "RSCHEM_XSCHEM_SOURCE_SPEC";
    let id = match spec.func.as_ref().map(|(n, _)| n.as_str()) {
        Some("PULSE") => "analog_basic:vpulse",
        Some("SIN") => "analog_basic:vsin",
        Some("PWL") => "analog_basic:vpwl",
        Some(other) => {
            diags.warn_at(
                code,
                refdes,
                format!("`{other}(...)` waveform is not supported; transient function ignored"),
            );
            if spec.has_ac {
                "analog_basic:vac"
            } else {
                "analog_basic:vdc"
            }
        }
        None if spec.has_ac => "analog_basic:vac",
        None => "analog_basic:vdc",
    };
    let dc_ac_ok = matches!(
        id,
        "analog_basic:vdc" | "analog_basic:vac" | "analog_basic:vsin"
    );
    if dc_ac_ok {
        if let Some(dc) = spec.dc {
            params.push(("dc", dc));
        }
        if id != "analog_basic:vdc" {
            if let Some(m) = spec.ac.first() {
                params.push(("ac_mag", m.clone()));
            }
            if let Some(p) = spec.ac.get(1) {
                params.push(("ac_phase", p.clone()));
            }
        }
    } else if spec.dc.is_some() || spec.has_ac {
        diags.warn_at(
            code,
            refdes,
            format!("DC/AC terms are not part of the `{id}` card; ignored"),
        );
    }
    if let Some((name, inner)) = &spec.func {
        let args = fn_args(inner);
        match name.as_str() {
            "PULSE" => {
                for (i, a) in args.iter().enumerate() {
                    match PULSE_KEYS.get(i) {
                        Some(k) => params.push((k, a.clone())),
                        None => diags.warn_at(
                            code,
                            refdes,
                            format!("extra PULSE argument `{a}` ignored"),
                        ),
                    }
                }
            }
            "SIN" => {
                for (i, a) in args.iter().enumerate() {
                    match SIN_KEYS.get(i) {
                        Some(Some(k)) => params.push((k, a.clone())),
                        Some(None) => {
                            if a != "0" {
                                diags.warn_at(
                                    code,
                                    refdes,
                                    format!("SIN delay/damping `{a}` unsupported; treated as 0"),
                                );
                            }
                        }
                        None => {
                            diags.warn_at(code, refdes, format!("extra SIN argument `{a}` ignored"))
                        }
                    }
                }
            }
            "PWL" if !inner.is_empty() => params.push(("points", inner.clone())),
            _ => {}
        }
    }
    if !spec.leftovers.is_empty() {
        diags.warn_at(
            code,
            refdes,
            format!(
                "unrecognized source terms `{}` ignored",
                spec.leftovers.join(" ")
            ),
        );
    }
    (id, params)
}

fn decode_isource(v: &str, refdes: &str, diags: &mut Diags) -> Vec<(&'static str, String)> {
    let spec = parse_source(v);
    let mut params = Vec::new();
    if let Some(dc) = spec.dc {
        params.push(("dc", dc));
    }
    if let Some(m) = spec.ac.first() {
        params.push(("ac_mag", m.clone()));
    }
    if let Some(p) = spec.ac.get(1) {
        params.push(("ac_phase", p.clone()));
    }
    if spec.func.is_some() || !spec.leftovers.is_empty() {
        diags.warn_at(
            "RSCHEM_XSCHEM_SOURCE_SPEC",
            refdes,
            format!("current source spec `{v}` reduced to its DC/AC terms"),
        );
    }
    params
}

/// A token that survives positional encoding inside a SPICE source spec.
fn simple(v: &str) -> bool {
    !v.is_empty()
        && !v
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '"'))
        && !is_keyword(v)
}

/// Encode the codec-owned params of `inst` into a `value` string; returns the consumed keys.
fn encode_value(
    codec: Codec,
    id: &str,
    params: &BTreeMap<String, String>,
) -> (Option<String>, BTreeSet<String>) {
    let mut used = BTreeSet::new();
    let get = |k: &str| params.get(k).map(String::as_str);
    match codec {
        Codec::Plain => (None, used),
        Codec::Single(key) => match get(key) {
            Some(v) if !v.is_empty() => {
                used.insert(key.to_owned());
                (Some(v.to_owned()), used)
            }
            _ => (None, used),
        },
        Codec::ISource | Codec::VSource => {
            let mut parts: Vec<String> = Vec::new();
            let mut take = |k: &str, parts: &mut Vec<String>| -> bool {
                match get(k) {
                    Some(v) if simple(v) => {
                        parts.push(v.to_owned());
                        used.insert(k.to_owned());
                        true
                    }
                    _ => false,
                }
            };
            let func = matches!(
                id,
                "analog_basic:vpulse" | "analog_basic:vsin" | "analog_basic:vpwl"
            );
            let dc_ok = codec == Codec::ISource
                || matches!(
                    id,
                    "analog_basic:vdc" | "analog_basic:vac" | "analog_basic:vsin"
                );
            if dc_ok && get("dc").is_some_and(simple) {
                parts.push("DC".to_owned());
                take("dc", &mut parts);
            }
            let ac_ok =
                codec == Codec::ISource || matches!(id, "analog_basic:vac" | "analog_basic:vsin");
            let want_ac = id == "analog_basic:vac" || (ac_ok && get("ac_mag").is_some_and(simple));
            if want_ac {
                parts.push("AC".to_owned());
                if take("ac_mag", &mut parts) {
                    take("ac_phase", &mut parts);
                }
            }
            if func {
                let (name, args) = match id {
                    "analog_basic:vpulse" => {
                        let slots: Vec<Option<&str>> =
                            PULSE_KEYS.iter().map(|k| Some(*k)).collect();
                        ("PULSE", encode_slots(&slots, params, &mut used))
                    }
                    "analog_basic:vsin" => ("SIN", encode_slots(&SIN_KEYS, params, &mut used)),
                    _ => {
                        let pts = match get("points") {
                            Some(p) if !p.is_empty() && !p.contains(['(', ')', '"']) => {
                                used.insert("points".to_owned());
                                p.to_owned()
                            }
                            _ => String::new(),
                        };
                        ("PWL", pts)
                    }
                };
                parts.push(format!("{name}({args})"));
            }
            if parts.is_empty() {
                (None, used)
            } else {
                (Some(parts.join(" ")), used)
            }
        }
    }
}

/// Longest encodable positional prefix; `None` slots are implicit zeros.
fn encode_slots(
    slots: &[Option<&str>],
    params: &BTreeMap<String, String>,
    used: &mut BTreeSet<String>,
) -> String {
    let last = slots
        .iter()
        .rposition(|s| s.is_some_and(|k| params.contains_key(k)));
    let Some(last) = last else {
        return String::new();
    };
    let mut args = Vec::new();
    for slot in &slots[..=last] {
        match slot {
            None => args.push("0".to_owned()),
            Some(k) => match params.get(*k) {
                Some(v) if simple(v) => {
                    args.push(v.clone());
                    used.insert((*k).to_owned());
                }
                _ => break,
            },
        }
    }
    args.join(" ")
}

/// `xschem` presentation attributes with no electrical meaning in `RustSchem`.
const XSCHEM_ONLY: [&str; 22] = [
    "savecurrent",
    "spiceprefix",
    "footprint",
    "device",
    "sig_type",
    "verilog_type",
    "xvalue",
    "pinnumber",
    "embed",
    "only_toplevel",
    "format",
    "template",
    "type",
    "schematic",
    "spice_sym_def",
    "tclcommand",
    "comm",
    "net_name",
    "highlight",
    "place",
    "dir",
    "lock",
];

fn is_reserved_key(k: &str) -> bool {
    matches!(
        k,
        "name" | "value" | "lab" | "spice_ignore" | "lvs_ignore" | "xschem_symbol"
    ) || k.starts_with("rustschem_")
        || XSCHEM_ONLY.iter().any(|x| x.eq_ignore_ascii_case(k))
}

fn truthy(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "open" | "short" => Some(true),
        "false" | "0" | "no" | "off" | "" => Some(false),
        _ => None,
    }
}

/// Params whose values are literal strings (model names, PWL lists), never expressions.
fn is_string_param(key: &str) -> bool {
    matches!(key, "model" | "points" | "file" | "expr" | "xschem_symbol")
}

/// Strip one SPICE expression delimiter layer: `{expr}` (or `'expr'`) becomes `expr`, the
/// bare-expression form used by `RustSchem` params.
pub(crate) fn strip_expr_delims(v: &str) -> String {
    let t = v.trim();
    if t.contains('"') {
        return v.to_owned();
    }
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') && !t[1..t.len() - 1].contains('\'')
    {
        return t[1..t.len() - 1].trim().to_owned();
    }
    if !(t.starts_with('{') && t.ends_with('}')) {
        return v.to_owned();
    }
    let mut depth = 0i32;
    for (i, c) in t.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 && i + 1 != t.len() {
                    return v.to_owned();
                }
            }
            _ => {}
        }
    }
    t[1..t.len() - 1].trim().to_owned()
}

/// Wrap a non-numeric expression in SPICE braces for `xschem` netlisting (inverse of
/// [`strip_expr_delims`]).
fn wrap_expr(key: &str, v: &str) -> String {
    if is_string_param(key)
        || v.trim().is_empty()
        || v.contains('"')
        || rustschem_core::parse_si_number(v).is_ok()
    {
        return v.to_owned();
    }
    let wrapped = format!("{{{v}}}");
    if strip_expr_delims(&wrapped) == v {
        wrapped
    } else {
        v.to_owned()
    }
}

/// Map an attribute key onto the symbol's param schema (case-insensitive, `m` ↔ `mult`).
fn schema_key(doc: &SymbolDoc, k: &str) -> Option<String> {
    let has = |key: &str| doc.params.iter().any(|p| p.key == key);
    if has(k) {
        return Some(k.to_owned());
    }
    if let Some(p) = doc.params.iter().find(|p| p.key.eq_ignore_ascii_case(k)) {
        return Some(p.key.clone());
    }
    let lower = k.to_ascii_lowercase();
    match lower.as_str() {
        "mult" if has("m") => Some("m".to_owned()),
        "m" if has("mult") => Some("mult".to_owned()),
        "m" => Some("m".to_owned()),
        _ => None,
    }
}

// =============================================================================================
// Import
// =============================================================================================

/// Side-car JSON carrying the exact `RustSchem` simulation set-up of a `code_shown.sym` block.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SimSidecar {
    #[serde(default)]
    params: BTreeMap<String, String>,
    #[serde(default)]
    analyses: Vec<AnalysisRec>,
    #[serde(default)]
    spice: String,
}

#[derive(Debug)]
struct PendingWire {
    p0: PointI64,
    p1: PointI64,
    lab: Option<String>,
    hint: Option<String>,
    bus_width: u16,
}

#[derive(Debug)]
struct Builder<'l> {
    db: SchematicDb,
    diags: Diags,
    limits: &'l ResourceLimits,
    symbols: SymbolLibrary,
    wires: Vec<PendingWire>,
    instances: Vec<InstanceRec>,
    labels: Vec<NetLabelRec>,
    ports: Vec<PortRec>,
    code_blocks: Vec<(String, Option<String>, usize)>,
    spice_block: String,
    refdes: BTreeSet<String>,
    auto_names: BTreeMap<String, usize>,
    has_marker: bool,
    open_tees: HashSet<PointI64>,
    dots: Vec<JunctionRec>,
    native: BTreeSet<String>,
    graphics: BTreeMap<&'static str, usize>,
    saw_header: bool,
}

fn connector_instance(
    refdes: String,
    symbol: &str,
    origin: PointI64,
    transform: TransformD4,
) -> InstanceRec {
    InstanceRec {
        refdes,
        symbol: symbol.to_owned(),
        subsheet: None,
        variant: None,
        origin,
        transform,
        params: BTreeMap::new(),
        pin_nets: BTreeMap::new(),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}

fn parse_pin_nets(v: &str, line: usize) -> SchemResult<BTreeMap<String, String>> {
    serde_json::from_str(v)
        .map_err(|e| syntax(line, &format!("invalid rustschem_pin_nets JSON: {e}")))
}

/// Reject embedded `tcleval(...)` anywhere in the document (case-insensitive).
fn reject_tcleval(input: &str, name: &str) -> SchemResult<()> {
    let lower = input.to_ascii_lowercase();
    let mut from = 0;
    while let Some(off) = lower[from..].find("tcleval") {
        let at = from + off;
        let rest = lower[at + "tcleval".len()..].trim_start();
        if rest.starts_with('(') {
            let line = 1 + input[..at].bytes().filter(|&b| b == b'\n').count();
            let snippet: String = input[at..].chars().take(48).collect();
            return Err(SchemError::UnsupportedXschemTcl(format!(
                "{name}:{line}: {}",
                snippet.lines().next().unwrap_or_default()
            )));
        }
        from = at + 1;
    }
    Ok(())
}

impl<'l> Builder<'l> {
    fn new(name: &str, limits: &'l ResourceLimits) -> Self {
        Self {
            db: SchematicDb::new(name, None),
            diags: Diags::new(limits, name),
            limits,
            symbols: SymbolLibrary::builtin(),
            wires: Vec::new(),
            instances: Vec::new(),
            labels: Vec::new(),
            ports: Vec::new(),
            code_blocks: Vec::new(),
            spice_block: String::new(),
            refdes: BTreeSet::new(),
            auto_names: BTreeMap::new(),
            has_marker: false,
            open_tees: HashSet::new(),
            dots: Vec::new(),
            native: BTreeSet::new(),
            graphics: BTreeMap::new(),
            saw_header: false,
        }
    }

    fn record(&mut self, rec: &Record<'_>) -> SchemResult<()> {
        match rec.tag {
            "v" => self.header(rec),
            "G" => {
                self.global(rec.opt_block(0));
                Ok(())
            }
            "S" => {
                self.spice_block.push_str(&unescape(rec.opt_block(0)));
                self.spice_block.push('\n');
                Ok(())
            }
            "K" | "V" | "E" | "F" => {
                if !rec.opt_block(0).trim().is_empty() {
                    self.diags.info(
                        "RSCHEM_XSCHEM_SECTION_IGNORED",
                        format!(
                            "line {}: `{}` section (symbol/HDL/netlist-format metadata) not imported",
                            rec.line, rec.tag
                        ),
                    );
                }
                Ok(())
            }
            "N" => self.wire(rec),
            "C" => self.component(rec),
            "T" => self.text(rec),
            "L" => self.graphic("L"),
            "B" => self.graphic("B"),
            "A" => self.graphic("A"),
            "P" => self.graphic("P"),
            _ => {
                self.diags.warn(
                    "RSCHEM_XSCHEM_UNKNOWN_RECORD",
                    format!("line {}: unknown record `{}` ignored", rec.line, rec.tag),
                );
                Ok(())
            }
        }
    }

    fn graphic(&mut self, tag: &'static str) -> SchemResult<()> {
        *self.graphics.entry(tag).or_default() += 1;
        Ok(())
    }

    fn header(&mut self, rec: &Record<'_>) -> SchemResult<()> {
        self.saw_header = true;
        let props = parse_props(rec.opt_block(0));
        let version = props
            .iter()
            .find(|(k, _)| k == "file_version")
            .map(|(_, v)| v.as_str());
        match version {
            Some("1.0" | "1.1" | "1.2" | "1.3") => {}
            Some(v) => self.diags.warn(
                "RSCHEM_XSCHEM_VERSION",
                format!("file_version `{v}` is newer than the supported 1.3; parsing best-effort"),
            ),
            None => self.diags.warn(
                "RSCHEM_XSCHEM_VERSION",
                "header carries no file_version; assuming 1.3",
            ),
        }
        Ok(())
    }

    fn global(&mut self, raw: &str) {
        let mut ignored = Vec::new();
        for (k, v) in parse_props(raw) {
            match k.as_str() {
                "rustschem_sheet" => {
                    self.has_marker = true;
                    if !v.trim().is_empty() {
                        self.db.name = v.trim().to_owned();
                    }
                }
                "rustschem_pdk" => self.db.pdk = (!v.is_empty()).then_some(v),
                "rustschem_open_tees" => {
                    let pts = self.point_list(&k, &v);
                    self.open_tees.extend(pts);
                }
                "rustschem_dots" | "rustschem_auto_dots" => {
                    let explicit = k == "rustschem_dots";
                    let pts = self.point_list(&k, &v);
                    self.dots
                        .extend(pts.into_iter().map(|pos| JunctionRec { pos, explicit }));
                }
                "rustschem_description" => self.db.description = (!v.is_empty()).then_some(v),
                _ => ignored.push(k),
            }
        }
        if !ignored.is_empty() {
            self.diags.info(
                "RSCHEM_XSCHEM_SECTION_IGNORED",
                format!(
                    "`G` section attributes not imported: {}",
                    ignored.join(", ")
                ),
            );
        }
    }

    /// Parse a `x,y;x,y` mgu point list from a `G` attribute (bounded, coordinate-checked).
    fn point_list(&mut self, key: &str, v: &str) -> Vec<PointI64> {
        let mut out = Vec::new();
        for pt in v.split(';').filter(|t| !t.trim().is_empty()) {
            let parsed = pt
                .split_once(',')
                .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)))
                .filter(|&(x, y): &(i64, i64)| {
                    self.limits.check_coord(x).is_ok() && self.limits.check_coord(y).is_ok()
                });
            match parsed {
                Some((x, y)) if out.len() < self.limits.max_wires => out.push(PointI64::new(x, y)),
                _ => self.diags.warn(
                    "RSCHEM_XSCHEM_PROPERTY_IGNORED",
                    format!("malformed or excess `{key}` entry `{pt}` ignored"),
                ),
            }
        }
        out
    }

    fn wire(&mut self, rec: &Record<'_>) -> SchemResult<()> {
        let p0 = point(rec, 0, 1, self.limits)?;
        let p1 = point(rec, 2, 3, self.limits)?;
        let mut lab = None;
        let mut hint = None;
        let mut bus_width = 1u16;
        for (k, v) in parse_props(rec.opt_block(4)) {
            match k.as_str() {
                "rustschem_hint" if !v.trim().is_empty() => hint = Some(v.trim().to_owned()),
                "lab" => {
                    let v = v.trim();
                    if !v.is_empty() && !v.starts_with('#') {
                        lab = Some(v.to_owned());
                    }
                }
                "rustschem_bus_width" => {
                    bus_width = v.parse().unwrap_or(1).max(1);
                }
                "bus" if truthy(&v) == Some(true) && bus_width == 1 => bus_width = 2,
                _ => {}
            }
        }
        self.wires.push(PendingWire {
            p0,
            p1,
            lab,
            hint,
            bus_width,
        });
        self.limits
            .check_usize("wires", self.wires.len(), self.limits.max_wires)
    }

    fn text(&mut self, rec: &Record<'_>) -> SchemResult<()> {
        let text = unescape(rec.block(0)?);
        let pos = point(rec, 1, 2, self.limits)?;
        let mut id = None;
        let mut style = String::new();
        for (k, v) in parse_props(rec.opt_block(7)) {
            match k.as_str() {
                "rustschem_id" => id = Some(v),
                "rustschem_style" => style = v,
                _ => {}
            }
        }
        let n = self.db.annotations.len() + 1;
        self.db.add_annotation(AnnotationRec {
            id: id.unwrap_or_else(|| format!("xschem_text_{n}")),
            pos,
            text,
            style,
        });
        self.limits.check_usize(
            "annotations",
            self.db.annotations.len(),
            self.limits.max_annotations,
        )
    }

    fn claim_refdes(&mut self, wanted: Option<&str>, prefix: &str, line: usize) -> String {
        let base = match wanted.map(str::trim).filter(|s| !s.is_empty()) {
            Some(n) => n.to_owned(),
            None => {
                let n = self.auto_names.entry(prefix.to_owned()).or_insert(0);
                loop {
                    *n += 1;
                    let cand = format!("{prefix}{n}");
                    if !self.refdes.contains(&cand) {
                        break cand;
                    }
                }
            }
        };
        let mut name = base.clone();
        let mut k = 2usize;
        while self.refdes.contains(&name) {
            name = format!("{base}_{k}");
            k += 1;
        }
        if name != base {
            self.diags.warn_at(
                "RSCHEM_XSCHEM_DUPLICATE_NAME",
                &name,
                format!("line {line}: duplicate instance name `{base}` renamed to `{name}`"),
            );
        }
        self.refdes.insert(name.clone());
        name
    }

    fn component(&mut self, rec: &Record<'_>) -> SchemResult<()> {
        let path = unescape(rec.block(0)?).trim().to_owned();
        let origin = point(rec, 1, 2, self.limits)?;
        let transform = orientation(rec, 3, 4)?;
        let props = parse_props(rec.opt_block(5));
        let get = |key: &str| props.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v);
        let orient = (transform != TransformD4::R0).then_some(transform);

        if let Some(id) = rustschem_path_id(&path) {
            return self.device(
                rec.line,
                &path,
                &id,
                Codec::Plain,
                origin,
                transform,
                &props,
            );
        }
        match classify(&path) {
            Some(Kind::Device(id, codec)) => {
                self.device(rec.line, &path, id, codec, origin, transform, &props)
            }
            Some(Kind::Label)
                if self.has_marker
                    && get("rustschem_synth").and_then(|v| truthy(v)) == Some(true) =>
            {
                // Display-only label a RustSchem export drew for an unrouted named pin.
                Ok(())
            }
            Some(Kind::Label) => {
                let Some(lab) = get("lab")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                else {
                    self.diags.warn(
                        "RSCHEM_XSCHEM_EMPTY_LABEL",
                        format!("line {}: `{path}` without `lab` ignored", rec.line),
                    );
                    return Ok(());
                };
                let kind = get("rustschem_kind")
                    .and_then(|k| parse_kind(k))
                    .unwrap_or_else(|| label_kind_for(&lab));
                let bus_width = get("rustschem_bus_width")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1u16)
                    .max(1);
                self.labels.push(NetLabelRec {
                    name: lab,
                    pos: origin,
                    kind,
                    bus_width,
                    orientation: orient,
                });
                self.limits
                    .check_usize("labels", self.labels.len(), self.limits.max_labels)
            }
            Some(Kind::Port(id, direction)) => {
                let lab = get("lab")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let port_only = get("rustschem_port_only").and_then(|v| truthy(v)) == Some(true);
                let name = match lab {
                    Some(l) => l,
                    None => {
                        let n = get("name").cloned().unwrap_or_else(|| "port".to_owned());
                        self.diags.warn(
                            "RSCHEM_XSCHEM_EMPTY_LABEL",
                            format!("line {}: port without `lab`; using `{n}`", rec.line),
                        );
                        n
                    }
                };
                self.ports.push(PortRec {
                    name,
                    direction,
                    pos: origin,
                    bus_width: 1,
                    orientation: orient,
                });
                self.limits
                    .check_usize("ports", self.ports.len(), self.limits.max_ports)?;
                if !port_only {
                    let refdes = self.claim_refdes(get("name").map(String::as_str), "#P", rec.line);
                    let mut inst = connector_instance(refdes, id, origin, transform);
                    self.connector_attrs(&mut inst, &props, rec.line)?;
                    self.push_instance(inst)?;
                }
                Ok(())
            }
            Some(Kind::Rail(id, label_kind)) => {
                // Third-party rail names get the `#` connector prefix; RustSchem exports
                // already carry the exact refdes.
                let wanted = get("name").map(|n| {
                    if n.starts_with('#') || self.has_marker {
                        n.clone()
                    } else {
                        format!("#{n}")
                    }
                });
                let refdes = self.claim_refdes(wanted.as_deref(), "#PWR", rec.line);
                if let Some(lab) = get("lab")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                {
                    self.labels.push(NetLabelRec {
                        name: lab,
                        pos: origin,
                        kind: label_kind,
                        bus_width: 1,
                        orientation: None,
                    });
                }
                let mut inst = connector_instance(refdes, id, origin, transform);
                self.connector_attrs(&mut inst, &props, rec.line)?;
                self.push_instance(inst)
            }
            Some(Kind::Code) => {
                let value = get("value").cloned().unwrap_or_default();
                let sidecar = get("rustschem_sheet").cloned();
                self.code_blocks.push((value, sidecar, rec.line));
                Ok(())
            }
            None => self.device(rec.line, &path, "", Codec::Plain, origin, transform, &props),
        }
    }

    /// Exact `RustSchem` attributes on connector (rail / port) instances.
    fn connector_attrs(
        &mut self,
        inst: &mut InstanceRec,
        props: &[(String, String)],
        line: usize,
    ) -> SchemResult<()> {
        for (k, v) in props {
            match k.as_str() {
                "rustschem_pin_nets" => {
                    inst.pin_nets = parse_pin_nets(v, line)?;
                    self.native.insert(inst.refdes.clone());
                }
                "rustschem_variant" => inst.variant = Some(v.clone()),
                "rustschem_subsheet" => inst.subsheet = Some(v.clone()),
                "rustschem_locked" => inst.locked = truthy(v) == Some(true),
                "spice_ignore" => inst.spice_ignore = truthy(v).unwrap_or(false),
                "lvs_ignore" => inst.lvs_ignore = truthy(v).unwrap_or(false),
                _ if k.starts_with(PARAM_PREFIX) => {
                    inst.params
                        .insert(k[PARAM_PREFIX.len()..].to_owned(), v.clone());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn push_instance(&mut self, inst: InstanceRec) -> SchemResult<()> {
        self.instances.push(inst);
        self.limits
            .check_usize("instances", self.instances.len(), self.limits.max_instances)
    }

    /// Import a device instance; `id == ""` means an unknown third-party symbol.
    fn device(
        &mut self,
        line: usize,
        path: &str,
        id: &str,
        codec: Codec,
        origin: PointI64,
        transform: TransformD4,
        props: &[(String, String)],
    ) -> SchemResult<()> {
        let get = |key: &str| props.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v);
        let unknown = id.is_empty();
        let symbol_id = if unknown {
            let sanitized: String = path
                .trim_end_matches(".sym")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            format!("xschem:{}", sanitized.trim_matches('_'))
        } else {
            id.to_owned()
        };
        let value = get("value").map(|v| v.trim().to_owned());
        let wanted = get("name").cloned();
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        let mut symbol = symbol_id.clone();
        // Decoding needs the refdes for diagnostics; claim it first.
        let doc_prefix = self
            .symbols
            .get(&symbol_id)
            .map_or_else(|| "X".to_owned(), |d| d.refdes_prefix.clone());
        let refdes = self.claim_refdes(wanted.as_deref(), &doc_prefix, line);
        if let Some(v) = value.as_deref().filter(|v| !v.is_empty()) {
            match codec {
                Codec::Single(key) => {
                    params.insert(key.to_owned(), v.to_owned());
                }
                Codec::VSource => {
                    let (sym, decoded) = decode_vsource(v, &refdes, &mut self.diags);
                    symbol = sym.to_owned();
                    params.extend(decoded.into_iter().map(|(k, v)| (k.to_owned(), v)));
                }
                Codec::ISource => {
                    let decoded = decode_isource(v, &refdes, &mut self.diags);
                    params.extend(decoded.into_iter().map(|(k, v)| (k.to_owned(), v)));
                }
                Codec::Plain if unknown => {
                    params.insert("value".to_owned(), v.to_owned());
                }
                Codec::Plain => self.diags.info(
                    "RSCHEM_XSCHEM_PROPERTY_IGNORED",
                    format!("{refdes}: `value={v}` has no `{symbol}` parameter; not imported"),
                ),
            }
        }
        let doc = self.symbols.get(&symbol).cloned();
        let mut inst = InstanceRec {
            refdes: refdes.clone(),
            symbol: symbol.clone(),
            subsheet: None,
            variant: None,
            origin,
            transform,
            params: BTreeMap::new(),
            pin_nets: BTreeMap::new(),
            label_offset: None,
            em_block: None,
            spice_ignore: false,
            lvs_ignore: false,
            locked: false,
        };
        let mut ignored: Vec<String> = Vec::new();
        for (k, v) in props {
            match k.as_str() {
                "name" | "value" => {}
                "spice_ignore" | "lvs_ignore" => {
                    let flag = truthy(v).unwrap_or(false);
                    if matches!(v.trim().to_ascii_lowercase().as_str(), "short" | "open") {
                        self.diags.warn_at(
                            "RSCHEM_XSCHEM_PROPERTY_APPROXIMATED",
                            &refdes,
                            format!("`{k}={v}` approximated as `{k}=true`"),
                        );
                    }
                    if k == "spice_ignore" {
                        inst.spice_ignore = flag;
                    } else {
                        inst.lvs_ignore = flag;
                    }
                }
                "rustschem_variant" => inst.variant = Some(v.clone()),
                "rustschem_subsheet" => inst.subsheet = Some(v.clone()),
                "rustschem_locked" => inst.locked = truthy(v) == Some(true),
                "rustschem_pin_nets" => {
                    inst.pin_nets = parse_pin_nets(v, line)?;
                    self.native.insert(refdes.clone());
                }
                "rustschem_em_block" => {
                    let em: EmBlockSpec = serde_json::from_str(v).map_err(|e| {
                        syntax(line, &format!("invalid rustschem_em_block JSON: {e}"))
                    })?;
                    inst.em_block = Some(em);
                }
                "xschem_symbol" if unknown => {}
                _ if k.starts_with(PARAM_PREFIX) => {
                    params.insert(k[PARAM_PREFIX.len()..].to_owned(), v.clone());
                }
                _ if k.starts_with("rustschem_") => ignored.push(k.clone()),
                _ if unknown => {
                    params.insert(k.clone(), v.clone());
                }
                _ if XSCHEM_ONLY.iter().any(|x| x.eq_ignore_ascii_case(k)) || k == "lab" => {
                    ignored.push(k.clone());
                }
                _ => match doc.as_ref().and_then(|d| schema_key(d, k)) {
                    Some(key)
                        if key == "m"
                            && v.trim() == "1"
                            && doc
                                .as_ref()
                                .is_some_and(|d| !d.params.iter().any(|p| p.key == "m")) =>
                    {
                        ignored.push(format!("{k}={v}"));
                    }
                    Some(key) => {
                        params.insert(key, v.clone());
                    }
                    None => ignored.push(format!("{k}={v}")),
                },
            }
        }
        if unknown {
            params.insert("xschem_symbol".to_owned(), path.to_owned());
            self.diags.warn_at(
                "RSCHEM_XSCHEM_UNKNOWN_SYMBOL",
                &refdes,
                format!(
                    "line {line}: symbol `{path}` has no built-in equivalent; preserved as `{symbol}` without pins"
                ),
            );
        } else if doc.is_none() {
            self.diags.warn_at(
                "RSCHEM_XSCHEM_UNKNOWN_SYMBOL",
                &refdes,
                format!("line {line}: symbol id `{symbol}` is not in the built-in library"),
            );
        }
        if !ignored.is_empty() {
            self.diags.info(
                "RSCHEM_XSCHEM_PROPERTY_IGNORED",
                format!(
                    "{refdes}: attributes without a `{symbol}` parameter not imported: {}",
                    ignored.join(", ")
                ),
            );
        }
        if !unknown {
            for (k, v) in &mut params {
                if !is_string_param(k) {
                    *v = strip_expr_delims(v);
                }
            }
        }
        inst.params = params;
        self.push_instance(inst)
    }

    fn finish(mut self) -> SchemResult<ImportResult> {
        if !self.saw_header {
            self.diags.warn(
                "RSCHEM_XSCHEM_VERSION",
                "missing `v {xschem version=... file_version=...}` header",
            );
        }
        if !self.graphics.is_empty() {
            let summary: Vec<String> = self
                .graphics
                .iter()
                .map(|(t, n)| format!("{n}×{t}"))
                .collect();
            self.diags.info(
                "RSCHEM_XSCHEM_GRAPHICS_SKIPPED",
                format!(
                    "non-electrical drawing primitives not imported: {}",
                    summary.join(", ")
                ),
            );
        }

        // 1. Wires (without hints), T-junction dots, labels, ports.
        let mut labs: HashMap<WireId, String> = HashMap::new();
        let mut hints: Vec<(WireId, String)> = Vec::new();
        for w in std::mem::take(&mut self.wires) {
            let id = self.db.add_wire(WireRec {
                p0: w.p0,
                p1: w.p1,
                net_hint: None,
                bus_width: w.bus_width,
                locked: false,
            });
            // A RustSchem export spells every label, port, and hint explicitly; its `lab`
            // attributes are display-only. Third-party `lab` names become labels + hints.
            if let (Some(l), false) = (w.lab, self.has_marker) {
                labs.insert(id, l);
            }
            if let Some(h) = w.hint {
                hints.push((id, h));
            }
        }
        for j in std::mem::take(&mut self.dots) {
            self.db.add_junction(j);
        }
        add_t_junctions(&mut self.db, &self.open_tees);
        for l in std::mem::take(&mut self.labels) {
            self.db.add_label(l);
        }
        for p in std::mem::take(&mut self.ports) {
            self.db.add_port(p);
        }

        // 2. Materialize one label per wire-group whose `lab` no label/port spells yet.
        materialize_wire_labels(&mut self.db, labs)?;
        for (id, h) in hints {
            if let Some(w) = self.db.wires.get_mut(id) {
                w.net_hint = Some(h);
            }
        }

        // 3. Instances.
        for inst in std::mem::take(&mut self.instances) {
            self.db.add_instance(inst)?;
        }

        // 4. Sheet params and analyses: `S {}` SPICE text, then code blocks.
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let spice = std::mem::take(&mut self.spice_block);
        if !spice.trim().is_empty() {
            let deck = parse_spice_directives(
                &spice,
                "S section",
                "RSCHEM_XSCHEM",
                &mut self.diags,
                &mut taken,
            );
            self.apply_deck(deck);
        }
        for (value, sidecar, line) in std::mem::take(&mut self.code_blocks) {
            let parsed = sidecar.and_then(|s| match serde_json::from_str::<SimSidecar>(&s) {
                Ok(sc) if sc.spice == value => Some(sc),
                Ok(_) => {
                    self.diags.info(
                        "RSCHEM_XSCHEM_SIDECAR_STALE",
                        format!("line {line}: code block edited after export; re-parsed its SPICE text"),
                    );
                    None
                }
                Err(e) => {
                    self.diags.warn(
                        "RSCHEM_XSCHEM_SIDECAR_STALE",
                        format!("line {line}: invalid rustschem_sheet side-car ({e}); re-parsed SPICE text"),
                    );
                    None
                }
            });
            if let Some(sc) = parsed {
                self.db.params.extend(sc.params);
                for a in sc.analyses {
                    taken.insert(a.id.clone());
                    self.db.upsert_analysis(a);
                }
            } else {
                let origin = format!("code block (line {line})");
                let deck = parse_spice_directives(
                    &value,
                    &origin,
                    "RSCHEM_XSCHEM",
                    &mut self.diags,
                    &mut taken,
                );
                self.apply_deck(deck);
            }
        }

        // 5. Pin geometry reconciliation and `pin_nets`.
        let symbols = std::mem::take(&mut self.symbols);
        let native = std::mem::take(&mut self.native);
        finalize_connectivity(
            &mut self.db,
            &symbols,
            &native,
            "RSCHEM_XSCHEM_PIN_STUB",
            &mut self.diags,
        )?;

        // 6. PDK inference for third-party sheets (exported sheets carry it explicitly).
        if !self.has_marker && self.db.pdk.is_none() {
            let pdks: BTreeSet<String> = self
                .db
                .instances
                .iter()
                .filter_map(|(_, i)| symbols.get(&i.symbol)?.pdk.clone())
                .collect();
            if pdks.len() == 1 {
                self.db.pdk = pdks.into_iter().next();
            }
        }

        // Final validation through the canonical document path (limits, coordinates, ids).
        let db = SchematicDb::from_doc(&self.db.to_canonical_doc(), self.limits)?;
        Ok(ImportResult {
            db,
            diagnostics: self.diags.finish(),
        })
    }

    fn apply_deck(&mut self, deck: SpiceDeck) {
        for (k, v) in deck.params {
            self.db.params.insert(k, v);
        }
        for a in deck.analyses {
            self.db.upsert_analysis(a);
        }
    }
}

/// Import an `xschem` v1.3 `.sch` ASCII string into a canonical `SchematicDb`.
/// Emits `RSCHEM_UNSUPPORTED_XSCHEM_TCL` on embedded `tcleval(...)` expressions.
pub fn import_xschem_str(
    input: &str,
    name: &str,
    limits: &ResourceLimits,
) -> SchemResult<ImportResult> {
    limits.check_usize("file_bytes", input.len(), limits.max_file_bytes)?;
    reject_tcleval(input, name)?;
    let toks = lex(input)?;
    let records = split_records(&toks);
    let mut b = Builder::new(name, limits);
    let mut i = 0;
    while i < records.len() {
        let rec = &records[i];
        if rec.tag == "[" {
            // Embedded symbol definition: skip through the closing `]`.
            let start = rec.line;
            i += 1;
            while i < records.len() && records[i].tag != "]" {
                i += 1;
            }
            b.diags.info(
                "RSCHEM_XSCHEM_EMBEDDED_SYMBOL",
                format!("line {start}: embedded symbol definition not imported (built-in pin geometry used)"),
            );
            i += 1;
            continue;
        }
        b.record(rec)?;
        i += 1;
    }
    b.finish()
}

// =============================================================================================
// Export
// =============================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Rail,
    Port,
    Device,
}

fn role_of(id: &str) -> (Role, Codec) {
    match classify(&export_path(id)) {
        Some(Kind::Rail(..)) => (Role::Rail, Codec::Plain),
        Some(Kind::Port(..)) => (Role::Port, Codec::Plain),
        Some(Kind::Device(_, codec)) => (Role::Device, codec),
        _ => (Role::Device, Codec::Plain),
    }
}

/// Split axis-aligned wires at explicit junction dots in their interior, so every connection
/// becomes an endpoint coincidence (the `xschem` connection rule).
fn split_at_dots(w: &WireRec, dots: &[PointI64]) -> Vec<(PointI64, PointI64)> {
    let mut cuts: Vec<PointI64> = dots
        .iter()
        .copied()
        .filter(|&d| (w.p0.y == w.p1.y || w.p0.x == w.p1.x) && strictly_on_segment(d, w.p0, w.p1))
        .collect();
    if cuts.is_empty() {
        return vec![(w.p0, w.p1)];
    }
    let (a, b) = if w.p0 <= w.p1 {
        (w.p0, w.p1)
    } else {
        (w.p1, w.p0)
    };
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::with_capacity(cuts.len() + 1);
    let mut prev = a;
    for c in cuts {
        out.push((prev, c));
        prev = c;
    }
    out.push((prev, b));
    out
}

/// Export a canonical `SchematicDb` to valid `xschem` v1.3 `.sch` ASCII format.
pub fn export_xschem_str(db: &SchematicDb, symbols: &SymbolLibrary) -> SchemResult<String> {
    if !db.subsheets.is_empty() {
        return Err(SchemError::InvalidOp(format!(
            "xschem export of `{}` with {} hierarchical subsheet(s) is not supported; export each sheet separately",
            db.name,
            db.subsheets.len()
        )));
    }
    let mut out = String::new();
    let mut g = Props::default();
    g.put("rustschem_sheet", &db.name)?;
    if let Some(pdk) = &db.pdk {
        g.put("rustschem_pdk", pdk)?;
    }
    if let Some(desc) = &db.description {
        g.put("rustschem_description", desc)?;
    }
    // Endpoints resting on another wire's interior without a dot are unconnected in RustSchem
    // but connected in xschem; record them so a re-import keeps them open.
    let dots_set: HashSet<PointI64> = db
        .junctions
        .iter()
        .filter(|(_, j)| j.explicit)
        .map(|(_, j)| j.pos)
        .collect();
    let seg = SegIndex::build(db.wires.iter().map(|(_, w)| w));
    let mut open: Vec<PointI64> = seg
        .ends
        .keys()
        .copied()
        .filter(|p| !dots_set.contains(p) && seg.on_interior(*p))
        .collect();
    open.sort_unstable();
    let point_list = |pts: &[PointI64]| -> String {
        pts.iter()
            .map(|p| format!("{},{}", p.x, p.y))
            .collect::<Vec<_>>()
            .join(";")
    };
    if !open.is_empty() {
        g.put("rustschem_open_tees", &point_list(&open))?;
    }
    for (key, explicit) in [("rustschem_dots", true), ("rustschem_auto_dots", false)] {
        let mut pts: Vec<PointI64> = db
            .junctions
            .iter()
            .filter(|(_, j)| j.explicit == explicit)
            .map(|(_, j)| j.pos)
            .collect();
        pts.sort_unstable();
        pts.dedup();
        if !pts.is_empty() {
            g.put(key, &point_list(&pts))?;
        }
    }
    let _ = writeln!(out, "{HEADER}");
    let _ = writeln!(out, "G {}", g.block());
    out.push_str("K {}\nV {}\nS {}\nE {}\n");

    let (pins, _) = world_pins(db, symbols)?;
    let graph = extract_connectivity(db, &pins)?;
    let semantic: BTreeMap<(&str, &str), &str> = db
        .instances
        .iter()
        .flat_map(|(_, i)| {
            i.pin_nets
                .iter()
                .filter(|(_, n)| !n.trim().is_empty())
                .map(|(p, n)| ((i.refdes.as_str(), p.as_str()), n.as_str()))
        })
        .collect();

    // Net display names: explicit name, else smallest semantic hint of its pins, else `#netK`.
    let mut anon = 0usize;
    let mut net_lab: BTreeMap<&str, String> = BTreeMap::new();
    for (key, net) in &graph.nets {
        let lab = if is_named(net) {
            net.name.clone()
        } else if let Some(s) = net
            .pins
            .iter()
            .filter_map(|p| semantic.get(&(p.refdes.as_str(), p.pin.as_str())))
            .min()
        {
            (*s).to_owned()
        } else {
            anon += 1;
            format!("#net{anon}")
        };
        net_lab.insert(key.as_str(), lab);
    }
    let mut wire_lab: Vec<Option<&str>> = vec![None; db.wires.len()];
    for (key, net) in &graph.nets {
        for &wi in &net.wire_indices {
            wire_lab[wi] = net_lab.get(key.as_str()).map(String::as_str);
        }
    }

    // Annotations.
    let doc = db.to_canonical_doc();
    for a in &doc.annotations {
        let mut p = Props::default();
        p.put("rustschem_id", &a.id)?;
        if !a.style.is_empty() {
            p.put("rustschem_style", &a.style)?;
        }
        let mut text = String::new();
        escape_into(&mut text, &a.text);
        let _ = writeln!(
            out,
            "T {{{text}}} {} 0 0 0.4 0.4 {}",
            fmt_xy(a.pos),
            p.block()
        );
    }

    // Wires, split at explicit crossing dots: xschem joins a wire end resting on another wire
    // (a T), but never two wires crossing mid-span, so only end-free dots need a split.
    let dots: Vec<PointI64> = dots_set
        .iter()
        .copied()
        .filter(|p| !seg.ends.contains_key(p))
        .collect();
    let mut wires: Vec<(PointI64, PointI64, String, u16, String)> = Vec::new();
    for (wi, (_, w)) in db.wires.iter().enumerate() {
        let lab = wire_lab[wi].unwrap_or_default().to_owned();
        let hint = w.net_hint.clone().unwrap_or_default();
        for (a, b) in split_at_dots(w, &dots) {
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            wires.push((a, b, lab.clone(), w.bus_width, hint.clone()));
        }
    }
    wires.sort();
    wires.dedup();
    for (a, b, lab, bus, hint) in &wires {
        let mut p = Props::default();
        if !lab.is_empty() {
            p.put("lab", lab)?;
        }
        if !hint.trim().is_empty() {
            p.put("rustschem_hint", hint)?;
        }
        if *bus > 1 {
            p.put("rustschem_bus_width", &bus.to_string())?;
        }
        let _ = writeln!(out, "N {} {} {}", fmt_xy(*a), fmt_xy(*b), p.block());
    }

    // Instances (sorted by refdes); connectors claim their coincident label / port.
    let mut label_owned = vec![false; doc.labels.len()];
    let mut port_owned = vec![false; doc.ports.len()];
    for inst in &doc.instances {
        let (role, codec) = role_of(&inst.symbol);
        let path = if inst.symbol.starts_with("xschem:") {
            inst.params
                .get("xschem_symbol")
                .cloned()
                .unwrap_or_else(|| export_path(&inst.symbol))
        } else {
            export_path(&inst.symbol)
        };
        let anchor = symbols
            .instance_pins_world(db, inst)?
            .first()
            .map_or(inst.origin, |p| p.1);
        let mut p = Props::default();
        p.put("name", &inst.refdes)?;
        let pin_nets = serde_json::to_string(&inst.pin_nets)
            .map_err(|e| SchemError::InvalidJson(e.to_string()))?;
        match role {
            Role::Rail => {
                if let Some(i) = doc
                    .labels
                    .iter()
                    .enumerate()
                    .position(|(i, l)| !label_owned[i] && l.pos == anchor)
                {
                    label_owned[i] = true;
                    p.put("lab", &doc.labels[i].name)?;
                }
            }
            Role::Port => {
                if let Some(i) = doc
                    .ports
                    .iter()
                    .enumerate()
                    .position(|(i, q)| !port_owned[i] && q.pos == anchor)
                {
                    port_owned[i] = true;
                    p.put("lab", &doc.ports[i].name)?;
                }
            }
            Role::Device => {}
        }
        let foreign = inst.symbol.starts_with("xschem:") || symbols.get(&inst.symbol).is_none();
        let params: BTreeMap<String, String> = inst
            .params
            .iter()
            .map(|(k, v)| {
                let v = if foreign { v.clone() } else { wrap_expr(k, v) };
                (k.clone(), v)
            })
            .collect();
        let (value, used) = encode_value(codec, &inst.symbol, &params);
        if let Some(v) = &value {
            p.put("value", v)?;
        }
        let doc_sym = symbols.get(&inst.symbol);
        for (k, v) in &params {
            if used.contains(k) || (inst.symbol.starts_with("xschem:") && k == "xschem_symbol") {
                continue;
            }
            let bare = doc_sym.is_some_and(|d| d.params.iter().any(|s| s.key == *k))
                || (k == "m" && doc_sym.is_some())
                || (inst.symbol.starts_with("xschem:") || doc_sym.is_none());
            if bare && !is_reserved_key(k) && valid_key(k) {
                p.put(k, v)?;
            } else {
                p.put(&format!("{PARAM_PREFIX}{k}"), v)?;
            }
        }
        if inst.spice_ignore {
            p.put("spice_ignore", "true")?;
        }
        if inst.lvs_ignore {
            p.put("lvs_ignore", "true")?;
        }
        if let Some(v) = &inst.variant {
            p.put("rustschem_variant", v)?;
        }
        if let Some(s) = &inst.subsheet {
            p.put("rustschem_subsheet", s)?;
        }
        if inst.locked {
            p.put("rustschem_locked", "true")?;
        }
        p.put("rustschem_pin_nets", &pin_nets)?;
        if let Some(em) = &inst.em_block {
            let json =
                serde_json::to_string(em).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
            p.put("rustschem_em_block", &json)?;
        }
        let (rot, flip) = xs_orientation(inst.transform);
        let mut sym = String::new();
        escape_into(&mut sym, &path);
        let _ = writeln!(
            out,
            "C {{{sym}}} {} {rot} {flip} {}",
            fmt_xy(inst.origin),
            p.block()
        );
    }

    // Free labels and ports.
    let mut serial = 0usize;
    let mut emit_label = |out: &mut String,
                          name: &str,
                          pos: PointI64,
                          kind: LabelKind,
                          bus: u16,
                          orient: Option<TransformD4>,
                          synth: bool|
     -> SchemResult<()> {
        serial += 1;
        let mut p = Props::default();
        p.put("name", &format!("rs_lab{serial}"))?;
        p.put("sig_type", "std_logic")?;
        p.put("lab", name)?;
        if synth {
            p.put("rustschem_synth", "true")?;
        }
        if kind != label_kind_for(name) {
            p.put("rustschem_kind", kind_str(kind))?;
        }
        if bus > 1 {
            p.put("rustschem_bus_width", &bus.to_string())?;
        }
        let (rot, flip) = xs_orientation(orient.unwrap_or_default());
        let _ = writeln!(
            out,
            "C {{devices/lab_pin.sym}} {} {rot} {flip} {}",
            fmt_xy(pos),
            p.block()
        );
        Ok(())
    };
    for (i, l) in doc.labels.iter().enumerate() {
        if !label_owned[i] {
            emit_label(
                &mut out,
                &l.name,
                l.pos,
                l.kind,
                l.bus_width,
                l.orientation,
                false,
            )?;
        }
    }
    // Unrouted pins that only carry a semantic net name.
    for p in &pins {
        let Some(net) = graph
            .pin_to_net
            .get(&(p.refdes.clone(), p.pin.clone()))
            .and_then(|k| graph.nets.get(k))
        else {
            continue;
        };
        if !is_trivial(net) {
            continue;
        }
        if let Some(name) = semantic.get(&(p.refdes.as_str(), p.pin.as_str())) {
            emit_label(&mut out, name, p.pos, label_kind_for(name), 1, None, true)?;
        }
    }
    for (i, q) in doc.ports.iter().enumerate() {
        if port_owned[i] {
            continue;
        }
        let path = match q.direction {
            PinDirection::Input => "devices/ipin.sym",
            PinDirection::Output => "devices/opin.sym",
            _ => "devices/iopin.sym",
        };
        let mut p = Props::default();
        p.put("name", &format!("rs_port{}", i + 1))?;
        p.put("lab", &q.name)?;
        p.put("rustschem_port_only", "true")?;
        let (rot, flip) = xs_orientation(q.orientation.unwrap_or_default());
        let _ = writeln!(
            out,
            "C {{{path}}} {} {rot} {flip} {}",
            fmt_xy(q.pos),
            p.block()
        );
    }

    // Simulation set-up: readable SPICE text plus an exact JSON side-car.
    if !doc.params.is_empty() || !doc.analyses.is_empty() {
        let mut spice = String::new();
        for (k, v) in &doc.params {
            let _ = writeln!(spice, ".param {k}={v}");
        }
        for a in &doc.analyses {
            let _ = writeln!(spice, "{}", spice_card(a));
        }
        let sidecar = SimSidecar {
            params: doc.params.clone(),
            analyses: doc.analyses.clone(),
            spice: spice.clone(),
        };
        let json =
            serde_json::to_string(&sidecar).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
        let mut p = Props::default();
        p.put("name", "rs_sim")?;
        p.put("only_toplevel", "false")?;
        p.put("value", &spice)?;
        p.put("rustschem_sheet", &json)?;
        let (min_x, min_y) = doc
            .instances
            .iter()
            .map(|i| i.origin)
            .chain(doc.wires.iter().flat_map(|w| [w.p0, w.p1]))
            .fold((0i64, 0i64), |(x, y), p| (x.min(p.x), y.min(p.y)));
        let at = PointI64::new(min_x, min_y.saturating_sub(60_000));
        let _ = writeln!(
            out,
            "C {{devices/code_shown.sym}} {} 0 0 {}",
            fmt_xy(at),
            p.block()
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_roundtrips_all_d4_elements() {
        for t in TransformD4::ALL {
            let (rot, flip) = xs_orientation(t);
            assert_eq!(xs_transform(rot, flip), t);
        }
        assert_eq!(xs_transform(1, 0), TransformD4::R270);
        assert_eq!(xs_transform(0, 1), TransformD4::My);
    }

    #[test]
    fn coordinates_are_exact_decimals() {
        assert_eq!(fmt_unit(10_000), "20");
        assert_eq!(fmt_unit(-1_250), "-2.5");
        assert_eq!(fmt_unit(1), "0.002");
        let lim = ResourceLimits::default();
        assert_eq!(to_mgu(-2.5, &lim).unwrap(), -1_250);
        assert_eq!(to_mgu(0.002, &lim).unwrap(), 1);
    }

    #[test]
    fn props_parse_quotes_escapes_and_flags() {
        let p = parse_props(r#"name=R1 value="DC 1 AC 1" note=a\{b\} flag x="q\"t""#);
        assert_eq!(p[0], ("name".into(), "R1".into()));
        assert_eq!(p[1], ("value".into(), "DC 1 AC 1".into()));
        assert_eq!(p[2], ("note".into(), "a{b}".into()));
        assert_eq!(p[3], ("flag".into(), String::new()));
        assert_eq!(p[4], ("x".into(), "q\"t".into()));
        let mut w = Props::default();
        w.put("value", "DC 1 {X}").unwrap();
        assert_eq!(parse_props(&w.0)[0].1, "DC 1 {X}");
    }

    #[test]
    fn source_codec_roundtrips() {
        let mut d = Diags::new(&ResourceLimits::default(), "t");
        let (id, p) = decode_vsource("DC 0.6 AC 0.5 180 SIN(0.6 1m 1meg 0 0 90)", "V1", &mut d);
        assert_eq!(id, "analog_basic:vsin");
        let params: BTreeMap<String, String> =
            p.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        let (v, used) = encode_value(Codec::VSource, id, &params);
        assert_eq!(used.len(), params.len());
        let (id2, p2) = decode_vsource(&v.unwrap(), "V1", &mut d);
        assert_eq!(id2, id);
        let params2: BTreeMap<String, String> =
            p2.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        assert_eq!(params, params2);
        let (id3, p3) = decode_vsource("pulse (0 1 0 1n 1n 5u 10u)", "V2", &mut d);
        assert_eq!(id3, "analog_basic:vpulse");
        assert_eq!(p3.len(), 7);
        assert_eq!(decode_vsource("AC", "V3", &mut d).0, "analog_basic:vac");
        assert_eq!(
            decode_vsource("1.2", "V4", &mut d).1,
            vec![("dc", "1.2".into())]
        );
        assert!(d.finish().is_empty());
    }

    fn import(src: &str) -> SchemResult<ImportResult> {
        import_xschem_str(src, "t", &ResourceLimits::default())
    }

    fn codes(r: &ImportResult) -> Vec<&str> {
        r.diagnostics.iter().map(|d| d.code.as_str()).collect()
    }

    const HDR: &str = "v {xschem version=3.4.5 file_version=1.3}\n";

    #[test]
    fn hostile_inputs_fail_with_coded_errors() {
        let cases = [
            (
                format!("{HDR}C {{devices/res.sym}} 0 0 0 0 {{name=R1"),
                "RSCHEM_INVALID_OP",
            ),
            (format!("{HDR}N nan 0 0 0 {{}}"), "RSCHEM_INVALID_OP"),
            (format!("{HDR}N 1e300 0 0 0 {{}}"), "RSCHEM_COORD_OVERFLOW"),
            (
                format!("{HDR}C {{devices/res.sym}} 0 0 0.5 0 {{}}"),
                "RSCHEM_INVALID_OP",
            ),
            (
                format!("{HDR}C {{devices/res.sym}} 0 0 0 0 {{rustschem_pin_nets=oops}}"),
                "RSCHEM_INVALID_OP",
            ),
        ];
        for (src, code) in cases {
            assert_eq!(import(&src).unwrap_err().code(), code, "{src}");
        }
        let tight = ResourceLimits {
            max_file_bytes: 8,
            ..ResourceLimits::default()
        };
        let err = import_xschem_str(HDR, "t", &tight).unwrap_err();
        assert_eq!(err.code(), "RSCHEM_RESOURCE_LIMIT");
    }

    #[test]
    fn unknown_records_symbols_and_duplicates_are_coded() {
        let src = format!(
            "{HDR}W 1 2 3\n[\nv {{xschem}}\n]\n\
             C {{my/odd.sym}} 0 0 0 0 {{name=X1 foo=bar}}\n\
             C {{devices/res.sym}} 100 0 1 0 {{name=R1 value=1k}}\n\
             C {{devices/res.sym}} 200 0 1 0 {{name=R1 value=2k}}\n"
        );
        let r = import(&src).unwrap();
        let c = codes(&r);
        for code in [
            "RSCHEM_XSCHEM_UNKNOWN_RECORD",
            "RSCHEM_XSCHEM_EMBEDDED_SYMBOL",
            "RSCHEM_XSCHEM_UNKNOWN_SYMBOL",
            "RSCHEM_XSCHEM_DUPLICATE_NAME",
        ] {
            assert!(c.contains(&code), "missing {code} in {c:?}");
        }
        let x1 =
            r.db.instances
                .iter()
                .find(|(_, i)| i.refdes == "X1")
                .unwrap()
                .1;
        assert_eq!(x1.symbol, "xschem:my_odd");
        assert_eq!(x1.params["foo"], "bar");
        assert_eq!(x1.params["xschem_symbol"], "my/odd.sym");
        assert!(r.db.instances.iter().any(|(_, i)| i.refdes == "R1_2"));
        // The unknown symbol path survives export and re-import verbatim.
        let back = import(&export_xschem_str(&r.db, &SymbolLibrary::builtin()).unwrap()).unwrap();
        assert_eq!(
            r.db.revision_sha256().unwrap(),
            back.db.revision_sha256().unwrap()
        );
    }

    #[test]
    fn third_party_tees_labels_and_offset_pins_connect() {
        // R1 vertical at (0,0): pins (0,-40)/(0,40). Wires stop 20 units short of the top pin
        // (bridged by a stub), and a T lands on the bottom bus interior without a dot.
        let src = format!(
            "{HDR}N 0 -60 0 -100 {{lab=a}}\n\
             N -40 60 40 60 {{lab=GND}}\n\
             N 0 40 0 60 {{lab=GND}}\n\
             C {{devices/res.sym}} 0 0 0 0 {{name=R1 value=1k}}\n\
             C {{devices/gnd.sym}} 40 60 0 0 {{name=l1 lab=GND}}\n"
        );
        let r = import(&src).unwrap();
        let c = codes(&r);
        assert!(c.contains(&"RSCHEM_XSCHEM_PIN_STUB"), "{c:?}");
        assert_eq!(r.db.junctions.len(), 1, "T-junction dot at (0,60)");
        let r1 =
            r.db.instances
                .iter()
                .find(|(_, i)| i.refdes == "R1")
                .unwrap()
                .1;
        assert_eq!(r1.pin_nets["P"], "a");
        assert_eq!(r1.pin_nets["N"], "GND");
        assert!(r.db.labels.iter().any(|(_, l)| l.name == "a"));
    }

    #[test]
    fn spice_braces_strip_on_import_and_wrap_on_export() {
        assert_eq!(strip_expr_delims("{2*VIN}"), "2*VIN");
        assert_eq!(strip_expr_delims("'VIN'"), "VIN");
        assert_eq!(strip_expr_delims("{a}{b}"), "{a}{b}");
        for v in ["VIN", "{X}", "1}", "{a", "2*(A+B)", "1k", "a b"] {
            assert_eq!(strip_expr_delims(&wrap_expr("r", v)), v, "{v}");
        }
        assert_eq!(wrap_expr("model", "nch"), "nch");
        assert_eq!(wrap_expr("w", "10u"), "10u");
    }

    #[test]
    fn tcleval_is_rejected_case_insensitively() {
        let err =
            reject_tcleval("C {res.sym} 0 0 0 0 {value=\"TclEval ([exec id])\"}", "h").unwrap_err();
        assert_eq!(err.code(), "RSCHEM_UNSUPPORTED_XSCHEM_TCL");
        assert!(reject_tcleval("T {tcleval is a word} 0 0 0 0 0.4 0.4 {}", "ok").is_ok());
    }
}
