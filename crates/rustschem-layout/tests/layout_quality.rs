// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Auto-layout readability regressions: signal-flow port columns, annotations
//! clear of the circuit, wired (not label-only) local nets, and no stacked
//! duplicate net names.

#![deny(unsafe_code)]

use rustschem_core::erc::rail_kind;
use rustschem_core::*;
use rustschem_formats::import_spice_str;
use rustschem_layout::*;
use rustschem_symbols::SymbolLibrary;
use std::collections::BTreeMap;

const GOLDENS: [&str; 5] = [
    include_str!("../../../fixtures/canonical/diff_amp.rschem"),
    include_str!("../../../fixtures/canonical/folded_cascode_ota.rschem"),
    include_str!("../../../fixtures/canonical/bandgap.rschem"),
    include_str!("../../../fixtures/canonical/lna_28ghz_em.rschem"),
    include_str!("../../../fixtures/canonical/ring_osc.rschem"),
];

/// Coordinate-free import: every port is `InOut`, so `out` must be recognised
/// by name, and `Rc` leaves `n2r` as a single-pin net.
const MILLER: &str = "* Two-stage Miller OTA
.subckt miller_ota inp inn out vdd vss
M1 n1 inp tail vss sg13_lv_nmos w=10u l=0.5u
M2 n2 inn tail vss sg13_lv_nmos w=10u l=0.5u
M3 n1 n1 vdd vdd sg13_lv_pmos w=5u l=0.5u
M4 n2 n1 vdd vdd sg13_lv_pmos w=5u l=0.5u
M5 tail nbias vss vss sg13_lv_nmos w=8u l=1u
M6 out n2 vdd vdd sg13_lv_pmos w=20u l=0.5u
M7 out nbias vss vss sg13_lv_nmos w=16u l=1u
Cc n2 out 2p
Rc n2 n2r 1k
.ends miller_ota
";

fn pin_nets(db: &SchematicDb) -> BTreeMap<(String, String), String> {
    db.instances
        .iter()
        .flat_map(|(_, i)| {
            i.pin_nets
                .iter()
                .map(|(pin, net)| ((i.refdes.clone(), pin.clone()), net.clone()))
        })
        .collect()
}

fn config() -> AutoLayoutConfig {
    AutoLayoutConfig {
        style: "razavi".to_owned(),
        symmetry: true,
        route: true,
        avoid_label_collisions: true,
    }
}

/// Every golden sheet plus the imported Miller OTA, auto-laid-out the way
/// `rustschem auto-layout --style razavi --symmetry auto --route astar` does.
fn laid_out(lib: &SymbolLibrary) -> Vec<SchematicDb> {
    let limits = ResourceLimits::default();
    let mut sheets: Vec<_> = GOLDENS
        .iter()
        .map(|text| SchematicDb::from_json_str(text, &limits).unwrap())
        .collect();
    sheets.push(import_spice_str(MILLER, "miller_ota", &limits).unwrap().db);
    for db in &mut sheets {
        let before = pin_nets(db);
        let report = auto_layout_schematic(db, lib, &config()).unwrap();
        assert_eq!(report.body_crossings, 0, "{}", db.name);
        let graph = extract_sheet_connectivity(db, lib).unwrap();
        // Unassigned pins (e.g. optional bulk terminals) may float under
        // generated names; every assigned pin must keep its net.
        for (pin, net) in &before {
            assert_eq!(graph.pin_to_net.get(pin), Some(net), "{} {pin:?}", db.name);
        }
        assert!(graph.conflicting_name_nets.is_empty(), "{}", db.name);
        assert_eq!(count_wire_body_crossings(db, lib).unwrap(), 0);
    }
    sheets
}

/// Union of symbol bodies, pins and wires: everything a port column must
/// clear.
fn circuit_extent(db: &SchematicDb, lib: &SymbolLibrary) -> RectI64 {
    let mut extent: Option<RectI64> = None;
    let mut grow = |r: RectI64| extent = Some(extent.map_or(r, |e| e.union(r)));
    for (_, inst) in db.instances.iter() {
        if let Some(body) = lib.instance_body_bbox_world(db, inst).unwrap() {
            grow(body);
        }
        for (_, pos, _) in lib.instance_pins_world(db, inst).unwrap() {
            grow(RectI64::from_point(pos));
        }
    }
    for (_, w) in db.wires.iter() {
        grow(RectI64::from_corners(w.p0, w.p1));
    }
    extent.unwrap()
}

fn is_output(port: &PortRec) -> bool {
    port.direction == PinDirection::Output
        || (port.direction == PinDirection::InOut
            && matches!(port.name.as_str(), "out" | "vout" | "outp" | "outn"))
}

fn is_input(port: &PortRec) -> bool {
    port.direction == PinDirection::Input
        || (port.direction == PinDirection::InOut && port.name.starts_with("in"))
}

#[test]
fn output_ports_are_rightmost_and_input_ports_leftmost() {
    let lib = SymbolLibrary::builtin();
    let mut outputs = 0;
    let mut inputs = 0;
    for db in laid_out(&lib) {
        let extent = circuit_extent(&db, &lib);
        for (_, port) in db.ports.iter() {
            if is_output(port) {
                outputs += 1;
                assert_eq!(port.pos.x, extent.max_x, "{} {}", db.name, port.name);
            } else if is_input(port) {
                inputs += 1;
                assert_eq!(port.pos.x, extent.min_x, "{} {}", db.name, port.name);
            }
            if rail_kind(&port.name).is_none() {
                // A signal port is a real wire terminal, never stranded.
                assert!(
                    db.wires
                        .iter()
                        .any(|(_, w)| w.p0 == port.pos || w.p1 == port.pos),
                    "{} port {} has no wire",
                    db.name,
                    port.name
                );
            }
        }
    }
    // diff_amp, folded_cascode, bandgap, ring_osc and miller each export an
    // output; diff_amp, folded_cascode and miller each have two inputs.
    assert!(
        outputs >= 5 && inputs >= 6,
        "{outputs} outputs, {inputs} inputs"
    );
}

#[test]
fn imported_power_ports_stack_supply_over_ground_on_the_left() {
    let lib = SymbolLibrary::builtin();
    let db = laid_out(&lib).pop().unwrap();
    let extent = circuit_extent(&db, &lib);
    let port = |name: &str| {
        db.ports
            .iter()
            .map(|(_, p)| p)
            .find(|p| p.name == name)
            .unwrap()
            .pos
    };
    let (vdd, vss) = (port("vdd"), port("vss"));
    assert_eq!((vdd.x, vss.x), (extent.min_x, extent.min_x));
    for signal in ["inp", "inn"] {
        assert!(vss.y < port(signal).y && port(signal).y < vdd.y);
    }
}

#[test]
fn annotations_sit_outside_the_circuit_bbox() {
    let lib = SymbolLibrary::builtin();
    let mut checked = 0;
    for mut db in laid_out(&lib) {
        // A note dropped on top of the devices must be pulled out as well.
        let centre = drawing_bounds(&db, &lib).unwrap().unwrap().center();
        db.add_annotation(AnnotationRec {
            id: "zz_overlap".into(),
            pos: centre,
            text: "dropped mid-circuit".into(),
            style: "note".into(),
        });
        auto_layout_schematic(&mut db, &lib, &config()).unwrap();
        let bounds = drawing_bounds(&db, &lib).unwrap().unwrap();
        let mut rows = Vec::new();
        for (_, a) in db.annotations.iter() {
            checked += 1;
            rows.push(a.pos.y);
            assert!(a.pos.x <= bounds.min_x, "{} {}", db.name, a.id);
            let above = a.pos.y - 3 * SUBGRID_MGU > bounds.max_y;
            let below = a.pos.y + 8 * SUBGRID_MGU < bounds.min_y;
            assert!(above || below, "{} {} at {:?}", db.name, a.id, a.pos);
            if a.style == "title" {
                assert!(above, "{} title below the circuit", db.name);
            }
        }
        rows.sort_unstable();
        assert!(
            rows.windows(2).all(|w| w[1] - w[0] >= GRID_STEP_MGU),
            "{} annotation lines overlap: {rows:?}",
            db.name
        );
    }
    // The fixtures' own title/notes plus one injected note per sheet.
    assert!(checked > 6, "only {checked} annotations checked");
}

#[test]
fn no_net_name_is_drawn_twice_at_one_point() {
    let lib = SymbolLibrary::builtin();
    for db in laid_out(&lib) {
        let mut seen = std::collections::BTreeSet::new();
        for (_, port) in db.ports.iter() {
            assert!(seen.insert((port.pos, port.name.clone())), "{}", db.name);
        }
        for (_, label) in db.labels.iter() {
            assert!(
                seen.insert((label.pos, label.name.clone())),
                "{}: {} drawn twice at {:?}",
                db.name,
                label.name,
                label.pos
            );
        }
    }
}

#[test]
fn multi_pin_local_nets_are_wired_not_label_only() {
    let lib = SymbolLibrary::builtin();
    for db in laid_out(&lib) {
        let mut pins: BTreeMap<&str, usize> = BTreeMap::new();
        for net in db.instances.iter().flat_map(|(_, i)| i.pin_nets.values()) {
            *pins.entry(net.as_str()).or_default() += 1;
        }
        for (_, label) in db.labels.iter() {
            if label.kind == LabelKind::Local {
                assert_eq!(
                    pins.get(label.name.as_str()),
                    Some(&1),
                    "{}: net {} fell back to a label",
                    db.name,
                    label.name
                );
            }
        }
    }
}

#[test]
fn rail_symbols_have_a_real_lead_and_no_duplicate_glyph() {
    let lib = SymbolLibrary::builtin();
    for (mut db, original) in laid_out(&lib).into_iter().zip(GOLDENS) {
        let before = SchematicDb::from_json_str(original, &ResourceLimits::default()).unwrap();
        assert!(
            diff_schematics(&before, &db, &lib).unwrap().identical,
            "{}",
            db.name
        );
        // Exercise real supply/VSS symbols in addition to the fixture's GND.
        for (symbol, pin, net) in [
            ("analog_basic:vdd", "VDD", "vdd"),
            ("analog_basic:vss", "VSS", "vss"),
        ] {
            let mut inst = db
                .instances
                .get(db.find_instance("#GND1").unwrap())
                .unwrap()
                .clone();
            inst.refdes = format!("#{pin}");
            inst.symbol = symbol.into();
            inst.pin_nets = BTreeMap::from([(pin.into(), net.into())]);
            db.add_instance(inst).unwrap();
        }
        let report = auto_layout_schematic(&mut db, &lib, &config()).unwrap();
        assert_eq!(report.body_crossings, 0);
        let graph = extract_sheet_connectivity(&db, &lib).unwrap();
        assert!(graph.dangling_wire_endpoints.is_empty());
        let mut positions = std::collections::BTreeSet::new();
        for (_, inst) in db
            .instances
            .iter()
            .filter(|(_, i)| i.refdes.starts_with('#'))
        {
            let pos = inst.origin;
            assert!(positions.insert(pos));
            assert!(
                db.wires.iter().any(|(_, w)| w.p0 == pos || w.p1 == pos),
                "{} {}",
                db.name,
                inst.refdes
            );
            assert!(!db.labels.iter().any(|(_, l)| l.pos == pos));
        }
        let vss = db.instances.get(db.find_instance("V_SS").unwrap()).unwrap();
        for (pin, pos, _) in lib.instance_pins_world(&db, vss).unwrap() {
            assert_eq!(
                graph.pin_to_net[&(vss.refdes.clone(), pin.clone())],
                vss.pin_nets[&pin]
            );
            assert!(
                !db.labels.iter().any(|(_, l)| l.pos == pos
                    && matches!(l.kind, LabelKind::Ground | LabelKind::Supply))
            );
        }
    }
}

#[test]
fn ring_has_a_single_bottom_return_and_rf_matching_network_is_in_signal_order() {
    let lib = SymbolLibrary::builtin();
    let sheets = laid_out(&lib);
    let ring = &sheets[4];
    let x = |db: &SchematicDb, id: &str| {
        db.instances
            .get(db.find_instance(id).unwrap())
            .unwrap()
            .origin
            .x
    };
    let stages = ["X1", "X2", "X3", "X4", "X5"].map(|id| x(ring, id));
    eprintln!("ring x (mgu) {stages:?}");
    assert!(stages.windows(2).all(|p| p[0] < p[1]));
    let returns: Vec<_> = ring
        .wires
        .iter()
        .filter(|(_, w)| w.net_hint.as_deref() == Some("vosc") && w.p0.y == w.p1.y && w.p0.y < 0)
        .map(|(_, w)| w)
        .collect();
    assert_eq!(returns.len(), 1);
    assert!(returns[0].p0.x < stages[0] && returns[0].p1.x > stages[4]);
    let lna = &sheets[3];
    let path = ["P1", "C_in", "L_g", "M1", "C_out", "P2"].map(|id| x(lna, id));
    eprintln!("RF x (mgu) {path:?}");
    assert!(path.windows(2).all(|p| p[0] < p[1]));
    assert_eq!(x(lna, "M1"), x(lna, "M2"));
    assert!(
        lna.instances
            .iter()
            .all(|(_, i)| (path[0]..=path[5]).contains(&i.origin.x))
    );
    let coil = lna
        .instances
        .get(lna.find_instance("L_g").unwrap())
        .unwrap();
    let b = lib.instance_body_bbox_world(lna, coil).unwrap().unwrap();
    assert!(b.width_u128() > b.height_u128());
    let text = coil.origin.checked_add(coil.label_offset.unwrap()).unwrap();
    let badge = RectI64::from_corners(
        PointI64::new(b.center().x - 13000, b.min_y - 14000),
        PointI64::new(b.center().x + 13000, b.min_y),
    );
    assert!(!badge.intersects(RectI64::from_corners(
        text.checked_sub(PointI64::new(1000, 3000)).unwrap(),
        text.checked_add(PointI64::new(23000, 9000)).unwrap()
    )));
}
