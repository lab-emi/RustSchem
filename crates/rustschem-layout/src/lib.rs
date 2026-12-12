// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Symbol-aware connectivity, 12-rule ERC, analog symmetry-aware auto-placer, Manhattan A*
//! obstacle-avoiding router, rubber-band, auto-splice, collision-free labeler, and schematic diff.

pub mod diff;
pub mod interactive;
pub mod labeler;
pub mod mixed;
pub mod placer;
pub mod router;

use rustschem_core::{
    ConnectivityGraph, ErcInstanceInfo, ErcReport, GRID_STEP_MGU as G, PointI64, RectI64,
    ResolvedPin, ResourceLimits, SUBGRID_MGU as U, SchemResult, SchematicDb, check_erc,
    extract_connectivity,
};
use rustschem_symbols::SymbolLibrary;

pub use diff::{InstanceDiff, ParamChange, SchematicDiff, diff_schematics};
pub use interactive::{auto_splice_instance, rubber_band_move, rubber_band_transform};
pub use labeler::place_labels_collision_free;
pub use placer::{
    AnalogPrimitive, AutoLayoutConfig, AutoLayoutReport, place_analog_schematic,
    recognize_analog_primitives,
};
pub use router::{RouteStats, count_wire_body_crossings, route_schematic_astar};

/// Resolve all world-space pins and ERC instance descriptors using `symbols`.
pub fn resolve_sheet_pins(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<(Vec<ResolvedPin>, Vec<ErcInstanceInfo>)> {
    let mut pins = Vec::new();
    let mut infos = Vec::new();
    let mut insts: Vec<_> = db.instances.iter().map(|(_, i)| i).collect();
    insts.sort_by(|a, b| a.refdes.cmp(&b.refdes));

    for inst in insts {
        if let Some(doc) = symbols.resolve_instance(db, inst) {
            let mut all_pins = doc.pins.clone();
            if let Some(var) = SymbolLibrary::resolve_variant(&doc, inst.variant.as_deref()) {
                all_pins.extend(var.extra_pins.iter().cloned());
            }
            let is_mos = doc.id.contains("mos")
                || doc.id.contains("fet")
                || doc.refdes_prefix.eq_ignore_ascii_case("M");
            let is_bjt = doc.id.contains("npn")
                || doc.id.contains("pnp")
                || doc.refdes_prefix.eq_ignore_ascii_case("Q");
            let mut valid_pin_names = Vec::with_capacity(all_pins.len());
            let mut signal_em_pins = 0usize;
            for p in &all_pins {
                valid_pin_names.push(p.name.clone());
                if !p.optional_bulk
                    && !p.name.eq_ignore_ascii_case("REF")
                    && !p.name.eq_ignore_ascii_case("GND")
                {
                    signal_em_pins += 1;
                }
                let world = inst.transform.apply_to_world(p.pos, inst.origin)?;
                let is_gate_or_base = (is_mos && p.name.eq_ignore_ascii_case("G"))
                    || (is_bjt && p.name.eq_ignore_ascii_case("B"));
                pins.push(ResolvedPin {
                    refdes: inst.refdes.clone(),
                    pin: p.name.clone(),
                    pos: world,
                    direction: p.direction,
                    optional_bulk: p.optional_bulk,
                    is_mos_gate_or_bjt_base: is_gate_or_base,
                });
            }
            infos.push(ErcInstanceInfo {
                refdes: inst.refdes.clone(),
                symbol: inst.symbol.clone(),
                symbol_known: true,
                expected_em_ports: inst.em_block.as_ref().map(|_| signal_em_pins),
                valid_pin_names,
            });
        } else {
            infos.push(ErcInstanceInfo {
                refdes: inst.refdes.clone(),
                symbol: inst.symbol.clone(),
                symbol_known: false,
                expected_em_ports: None,
                valid_pin_names: Vec::new(),
            });
        }
    }
    Ok((pins, infos))
}

/// Extract the exact symbol-aware connectivity graph for `db`.
pub fn extract_sheet_connectivity(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<ConnectivityGraph> {
    let (pins, _) = resolve_sheet_pins(db, symbols)?;
    extract_connectivity(db, &pins)
}

/// Run all 12 ERC checks on `db` using `symbols`.
pub fn run_sheet_erc(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    limits: &ResourceLimits,
    strict: bool,
) -> SchemResult<ErcReport> {
    let (pins, infos) = resolve_sheet_pins(db, symbols)?;
    let graph = extract_connectivity(db, &pins)?;
    check_erc(db, &graph, &pins, &infos, limits, strict)
}

/// End-to-end analog-aware auto-placement, Manhattan A* obstacle-avoiding routing,
/// collision-free label placement, and re-anchoring of free text notes outside
/// the new drawing.
pub fn auto_layout_schematic(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    cfg: &AutoLayoutConfig,
) -> SchemResult<AutoLayoutReport> {
    let before = drawing_bounds(db, symbols)?;
    let primitives = place_analog_schematic(db, symbols, cfg)?;
    let route_stats = if cfg.route {
        route_schematic_astar(db, symbols)?
    } else {
        RouteStats::default()
    };
    dedupe_labels(db);
    let labels_placed = if cfg.avoid_label_collisions {
        place_labels_collision_free(db, symbols)?
    } else {
        0
    };
    reanchor_annotations(db, symbols, before)?;
    Ok(AutoLayoutReport {
        primitives,
        placed_instances: db.instances.len(),
        routed_nets: route_stats.routed_nets,
        wire_segments: route_stats.wire_segments,
        junctions: route_stats.junctions,
        labels_placed,
        body_crossings: route_stats.body_crossings,
    })
}

/// Extent of everything drawn on `db` except free annotations: device bodies,
/// pins, refdes/parameter blocks, wires, junctions, and net labels / ports
/// including their name text.
pub fn drawing_bounds(db: &SchematicDb, symbols: &SymbolLibrary) -> SchemResult<Option<RectI64>> {
    let mut bounds: Option<RectI64> = None;
    let mut grow = |r: RectI64| bounds = Some(bounds.map_or(r, |b| b.union(r)));
    for (_, inst) in db.instances.iter() {
        if let Some(body) = symbols.instance_body_bbox_world(db, inst)? {
            grow(body);
        }
        for (_, pos, _) in symbols.instance_pins_world(db, inst)? {
            grow(RectI64::from_point(pos));
        }
        if let Some(area) = labeler::label_area(inst) {
            grow(area);
        }
    }
    for (_, w) in db.wires.iter() {
        grow(RectI64::from_corners(w.p0, w.p1));
    }
    for (_, j) in db.junctions.iter() {
        grow(RectI64::from_point(j.pos));
    }
    for (pos, name) in db
        .labels
        .iter()
        .map(|(_, l)| (l.pos, &l.name))
        .chain(db.ports.iter().map(|(_, p)| (p.pos, &p.name)))
    {
        let pad = PointI64::new((name.chars().count() as i64 * 4 + 2) * U, 12 * U);
        grow(RectI64::from_corners(
            pos.checked_sub(pad)?,
            pos.checked_add(pad)?,
        ));
    }
    Ok(bounds)
}

/// Drop net labels that only repeat a name already printed at the same point:
/// an identical earlier label, or a port of the same net.
fn dedupe_labels(db: &mut SchematicDb) {
    let ports: std::collections::BTreeSet<_> = db
        .ports
        .iter()
        .map(|(_, p)| (p.pos, p.name.trim().to_owned()))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let repeated: Vec<_> = db
        .labels
        .iter()
        .filter(|(_, l)| {
            let key = (l.pos, l.name.trim().to_owned());
            ports.contains(&key) || !seen.insert(key)
        })
        .map(|(id, _)| id)
        .collect();
    for id in repeated {
        db.labels.remove(id);
    }
}

/// Baseline-relative ink of a free annotation line: (ascent, descent).
fn annotation_metrics(style: &str) -> (i64, i64) {
    if style.eq_ignore_ascii_case("title") {
        (8 * U, 3 * U)
    } else {
        (5 * U, 2 * U)
    }
}

/// Move free text notes off the new drawing. Titles (and notes that sat in the
/// upper half of the original drawing) stack above the laid-out circuit; all
/// other notes stack below it, keeping their original top-to-bottom order and
/// a left-aligned, grid-snapped baseline.
fn reanchor_annotations(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    before: Option<RectI64>,
) -> SchemResult<()> {
    if db.annotations.is_empty() {
        return Ok(());
    }
    let Some(bounds) = drawing_bounds(db, symbols)? else {
        return Ok(());
    };
    let gap = 4 * U;
    let floor = |v: i64| v.div_euclid(G) * G;
    let ceil = |v: i64| -(-v).div_euclid(G) * G;
    let mut notes: Vec<_> = db
        .annotations
        .iter()
        .map(|(id, a)| {
            let above = a.style.eq_ignore_ascii_case("title")
                || before.is_some_and(|b| a.pos.y > b.center().y);
            (above, std::cmp::Reverse(a.pos.y), a.id.clone(), id)
        })
        .collect();
    // Top-to-bottom reading order within each band.
    notes.sort();
    let style = |db: &SchematicDb, id| {
        db.annotations
            .get(id)
            .map(|a| annotation_metrics(&a.style))
            .unwrap_or((5 * U, 2 * U))
    };
    let x = floor(bounds.min_x);
    // Above: stack upwards from the line closest to the drawing.
    let above: Vec<_> = notes.iter().filter(|n| n.0).map(|n| n.3).collect();
    let mut cursor: Option<(i64, i64)> = None; // (baseline, ascent) of the previous line
    for &id in above.iter().rev() {
        let (ascent, descent) = style(db, id);
        let y = match cursor {
            None => ceil(bounds.max_y.saturating_add(gap + descent)),
            Some((base, prev_ascent)) => ceil(base.saturating_add(prev_ascent + gap + descent)),
        };
        cursor = Some((y, ascent));
        if let Some(a) = db.annotations.get_mut(id) {
            a.pos = PointI64::new(x, y);
        }
    }
    // Below: stack downwards from the line closest to the drawing.
    let mut cursor: Option<(i64, i64)> = None; // (baseline, descent) of the previous line
    for id in notes.iter().filter(|n| !n.0).map(|n| n.3) {
        let (ascent, descent) = style(db, id);
        let y = match cursor {
            None => floor(bounds.min_y.saturating_sub(gap + ascent)),
            Some((base, prev_descent)) => floor(base.saturating_sub(prev_descent + gap + ascent)),
        };
        cursor = Some((y, descent));
        if let Some(a) = db.annotations.get_mut(id) {
            a.pos = PointI64::new(x, y);
        }
    }
    Ok(())
}
