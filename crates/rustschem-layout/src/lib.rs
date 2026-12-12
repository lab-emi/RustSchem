// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Symbol-aware connectivity, 12-rule ERC, analog symmetry-aware auto-placer, Manhattan A*
//! obstacle-avoiding router, rubber-band, auto-splice, collision-free labeler, and schematic diff.

pub mod diff;
pub mod interactive;
pub mod labeler;
pub mod placer;
pub mod router;

use rustschem_core::{
    ConnectivityGraph, ErcInstanceInfo, ErcReport, ResolvedPin, ResourceLimits, SchemResult,
    SchematicDb, check_erc, extract_connectivity,
};
use rustschem_symbols::SymbolLibrary;

pub use diff::{InstanceDiff, ParamChange, SchematicDiff, diff_schematics};
pub use interactive::{auto_splice_instance, rubber_band_move};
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
/// and collision-free label placement.
pub fn auto_layout_schematic(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    cfg: &AutoLayoutConfig,
) -> SchemResult<AutoLayoutReport> {
    let primitives = place_analog_schematic(db, symbols, cfg)?;
    let route_stats = if cfg.route {
        route_schematic_astar(db, symbols)?
    } else {
        RouteStats::default()
    };
    let labels_placed = if cfg.avoid_label_collisions {
        place_labels_collision_free(db, symbols)?
    } else {
        0
    };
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
