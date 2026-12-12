// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

use rustschem_core::*;
use rustschem_layout::*;
use rustschem_symbols::SymbolLibrary;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const GOLDENS: [&str; 5] = [
    include_str!("../../../fixtures/canonical/diff_amp.rschem"),
    include_str!("../../../fixtures/canonical/folded_cascode_ota.rschem"),
    include_str!("../../../fixtures/canonical/bandgap.rschem"),
    include_str!("../../../fixtures/canonical/lna_28ghz_em.rschem"),
    include_str!("../../../fixtures/canonical/ring_osc.rschem"),
];

fn sheet(index: usize) -> SchematicDb {
    SchematicDb::from_json_str(GOLDENS[index], &ResourceLimits::default()).unwrap()
}
fn point(x: i64, y: i64) -> PointI64 {
    PointI64::from_grid(x, y).unwrap()
}
fn instance(name: &str, symbol: &str, origin: PointI64) -> InstanceRec {
    InstanceRec {
        refdes: name.to_owned(),
        symbol: symbol.to_owned(),
        origin,
        subsheet: None,
        variant: None,
        transform: TransformD4::R0,
        params: BTreeMap::new(),
        pin_nets: BTreeMap::new(),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}
fn wire(p0: PointI64, p1: PointI64, name: &str) -> WireRec {
    WireRec {
        p0,
        p1,
        net_hint: Some(name.to_owned()),
        bus_width: 1,
        locked: false,
    }
}
fn label(pos: PointI64, name: &str, kind: LabelKind) -> NetLabelRec {
    NetLabelRec {
        name: name.to_owned(),
        kind,
        pos,
        bus_width: 1,
        orientation: None,
    }
}
fn expected(db: &SchematicDb) -> BTreeMap<(String, String), String> {
    db.instances
        .iter()
        .flat_map(|(_, i)| {
            i.pin_nets
                .iter()
                .map(|(pin, net)| ((i.refdes.clone(), pin.clone()), net.clone()))
        })
        .collect()
}

#[test]
fn golden_drawings_match_semantic_nets_and_pass_erc() {
    let lib = SymbolLibrary::builtin();
    for index in 0..GOLDENS.len() {
        let db = sheet(index);
        let report = run_sheet_erc(&db, &lib, &ResourceLimits::default(), false).unwrap();
        assert_eq!(report.error_count, 0, "{} {report:?}", db.name);
        let graph = extract_sheet_connectivity(&db, &lib).unwrap();
        assert_eq!(graph.pin_to_net, expected(&db), "{}", db.name);
        let mut dots: Vec<_> = db.junctions.iter().map(|(_, j)| j.pos).collect();
        dots.sort_unstable();
        assert_eq!(graph.derived_junctions, dots);
    }
}

#[test]
fn crossings_taps_and_disconnected_hints() {
    let mut db = SchematicDb::new("x", None);
    db.add_wire(wire(point(-2, 0), point(2, 0), "same"));
    db.add_wire(wire(point(0, -2), point(0, 2), "same"));
    db.add_wire(wire(point(-1, 1), point(0, 1), "branch"));
    let initial = extract_connectivity(&db, &[]).unwrap();
    assert_eq!(initial.nets.len(), 3);
    assert_eq!(initial.dangling_wire_endpoints.len(), 6);
    db.add_junction(JunctionRec {
        pos: point(0, 0),
        explicit: true,
    });
    db.add_junction(JunctionRec {
        pos: point(0, 1),
        explicit: true,
    });
    db.add_label(label(point(1, 0), " sig ", LabelKind::Local));
    let graph = extract_connectivity(&db, &[]).unwrap();
    assert_eq!(graph.derived_junctions, [point(0, 0), point(0, 1)]);
    assert_eq!(graph.nets.len(), 1);
    assert_eq!(graph.nets["sig"].explicit_names, ["branch", "same", "sig"]);
    assert_eq!(graph.dangling_wire_endpoints.len(), 5);
}

#[test]
fn twelve_independent_fault_injections() {
    let lib = SymbolLibrary::builtin();
    let check = |db: &SchematicDb, code: &str| {
        let r = run_sheet_erc(db, &lib, &ResourceLimits::default(), false).unwrap();
        assert!(
            !r.ok
                && !r.truncated
                && r.diagnostics
                    .iter()
                    .all(|d| d.code == code && d.severity == Severity::Error),
            "expected only {code}, got {r:?}"
        );
    };
    let mut db = sheet(0);
    // A named local gate can still float when no other terminal drives it.
    db.add_instance(instance("Mfloat", "analog_basic:nmos_3t", point(100, 0)))
        .unwrap();
    db.add_label(label(point(98, 0), "isolated", LabelKind::Local));
    db.add_label(label(point(101, 2), "vdd", LabelKind::Supply));
    db.add_label(label(point(101, -2), "vss", LabelKind::Ground));
    check(&db, ERC_FLOATING_INPUT);
    let mut db = sheet(0);
    db.add_instance(instance("Copen", "analog_basic:cap", point(100, 0)))
        .unwrap();
    db.add_label(label(point(100, -2), "vss", LabelKind::Ground));
    check(&db, ERC_UNCONNECTED_PIN);
    let mut db = sheet(0);
    db.add_label(label(point(100, 0), "vdd_1v2", LabelKind::Supply));
    db.add_label(label(point(100, 0), "vdd_3v3", LabelKind::Supply));
    check(&db, ERC_SUPPLY_SHORT);
    let mut db = sheet(0);
    db.instances.iter_mut().next().unwrap().1.refdes = "M2".to_owned();
    check(&db, ERC_DUPLICATE_REFDES);
    let mut db = sheet(0);
    db.ports.iter_mut().next().unwrap().1.bus_width = 8;
    check(&db, ERC_BUS_WIDTH_MISMATCH);
    let mut db = sheet(0);
    let id = db
        .labels
        .iter()
        .find(|(_, l)| l.pos == point(-3, 0))
        .unwrap()
        .0;
    db.labels.remove(id);
    check(&db, ERC_MISSING_BULK);
    let mut db = sheet(0);
    db.instances
        .iter_mut()
        .next()
        .unwrap()
        .1
        .params
        .insert("c".into(), "Missing*2".into());
    check(&db, ERC_UNRESOLVED_PARAM);
    let mut db = sheet(0);
    db.add_instance(instance("Xunknown", "missing:device", point(100, 0)))
        .unwrap();
    check(&db, ERC_UNKNOWN_MODEL);
    let mut db = sheet(4);
    let symbol = format!("sheet:{}", db.name);
    db.subsheets
        .get_mut("inv")
        .unwrap()
        .add_instance(instance("X_LOOP", &symbol, point(1, 1)))
        .unwrap();
    check(&db, ERC_CYCLIC_HIERARCHY);
    let mut db = sheet(0);
    db.add_label(label(point(100, 0), "stub", LabelKind::Local));
    db.add_wire(wire(point(100, 0), point(101, 0), "stub"));
    check(&db, ERC_DANGLING_WIRE);
    let mut db = sheet(0);
    db.add_label(label(point(-9, 0), "VINP", LabelKind::Local));
    check(&db, ERC_CONFLICTING_NET_NAMES);
    let mut db = sheet(3);
    let id = db.find_instance("L_g").unwrap();
    let em = db.instances.get_mut(id).unwrap().em_block.as_mut().unwrap();
    em.port_map.remove("P1");
    em.port_map.insert("P3".into(), "P1".into());
    check(&db, ERC_EM_PORT_MISMATCH);
}

#[test]
fn thousand_device_incremental_erc() {
    let lib = SymbolLibrary::builtin();
    let mut db = SchematicDb::new("array", None);
    for i in 0..1000 {
        let x = i * 6;
        let mut device = instance(&format!("M{i:04}"), "analog_basic:nmos_4t", point(x, 0));
        device.params.insert("w".into(), "2*width".into());
        db.add_instance(device).unwrap();
        for (dx, y, name, kind) in [
            (-2, 0, "bias", LabelKind::Global),
            (1, 2, "output", LabelKind::Local),
            (1, -2, "vss", LabelKind::Ground),
            (2, 0, "vss", LabelKind::Ground),
        ] {
            db.add_label(label(point(x + dx, y), name, kind));
        }
    }
    let limits = ResourceLimits::default();
    let (pins, infos) = resolve_sheet_pins(&db, &lib).unwrap();
    let graph = extract_connectivity(&db, &pins).unwrap();
    let mut times = Vec::new();
    for i in 1..=11 {
        db.params.insert("width".into(), format!("{i}u"));
        let start = Instant::now();
        let r = check_erc(&db, &graph, &pins, &infos, &limits, false).unwrap();
        times.push(start.elapsed());
        assert!(r.ok, "{r:?}");
    }
    times.sort_unstable();
    eprintln!("1000 MOS, 4000 pins, incremental ERC median {:?}", times[5]);
    if !cfg!(debug_assertions) {
        assert!(times[5] < Duration::from_millis(2));
    }
}

fn stress(devices: usize) -> SchematicDb {
    let stages = devices / 6;
    let mut db = SchematicDb::new("multistage", None);
    for stage in 0..stages {
        let signal = format!("out_{stage}");
        let bias = format!("bias_{stage}");
        let tail = format!("tail_{stage}");
        let input = format!("out_{}", (stage + stages - 1) % stages);
        let stages: [(&str, &str, &str, &str); 6] = [
            ("n", &input, &bias, &tail),
            ("n", &signal, &signal, &tail),
            ("p", &bias, &bias, "vdd"),
            ("p", &bias, &signal, "vdd"),
            ("n", "ibias", &tail, "vss"),
            ("n", "ibias", "ibias", "vss"),
        ];
        for (index, (polarity, gate, drain, source)) in stages.into_iter().enumerate() {
            let mut m = instance(
                &format!("M{stage:02}_{index}"),
                &format!("analog_basic:{polarity}mos_4t"),
                PointI64::ZERO,
            );
            m.pin_nets = BTreeMap::from([
                ("D".into(), drain.into()),
                ("G".into(), gate.into()),
                ("S".into(), source.into()),
                (
                    "B".into(),
                    if polarity == "n" { "vss" } else { "vdd" }.into(),
                ),
            ]);
            db.add_instance(m).unwrap();
        }
    }
    for i in 0..devices % 6 {
        let mut load = instance(&format!("C{i}"), "analog_basic:cap", PointI64::ZERO);
        load.pin_nets.insert("P".into(), format!("out_{i}"));
        load.pin_nets.insert("N".into(), "vss".into());
        db.add_instance(load).unwrap();
    }
    db
}

fn assert_drawing(db: &SchematicDb, lib: &SymbolLibrary) {
    let graph = extract_sheet_connectivity(db, lib).unwrap();
    assert_eq!(graph.pin_to_net, expected(db));
    assert!(graph.dangling_wire_endpoints.is_empty());
    assert!(graph.conflicting_name_nets.is_empty());
    assert!(graph.bus_width_mismatches.is_empty());
    let report = run_sheet_erc(db, lib, &ResourceLimits::default(), false).unwrap();
    assert!(report.ok, "{} {report:?}", db.name);
    assert_eq!(count_wire_body_crossings(db, lib).unwrap(), 0);
    let mut dots: Vec<_> = db.junctions.iter().map(|(_, j)| j.pos).collect();
    dots.sort_unstable();
    assert_eq!(graph.derived_junctions, dots);
    let bodies: Vec<_> = db
        .instances
        .iter()
        .map(|(_, i)| lib.instance_body_bbox_world(db, i).unwrap().unwrap())
        .collect();
    for (index, b) in bodies.iter().enumerate() {
        assert!(!bodies[..index].iter().any(|other| b.intersects(*other)));
    }
    for (_, w) in db.wires.iter() {
        assert!(w.p0 != w.p1 && (w.p0.x == w.p1.x || w.p0.y == w.p1.y));
        let span = RectI64::from_corners(w.p0, w.p1);
        for (_, other) in db.wires.iter() {
            for p in [other.p0, other.p1] {
                assert!(
                    p == w.p0 || p == w.p1 || !span.contains_point(p),
                    "unsplit wire {w:?} at {p:?}"
                );
            }
        }
    }
}

#[test]
fn analog_layout_preserves_every_pin_and_mirrors_matched_pairs() {
    let lib = SymbolLibrary::builtin();
    for original in [
        sheet(0),
        sheet(1),
        sheet(2),
        sheet(3),
        sheet(4),
        stress(20),
        stress(60),
        stress(100),
    ] {
        let before = expected(&original);
        let mut times = Vec::new();
        for _ in 0..5 {
            let mut db = original.clone();
            let start = Instant::now();
            let report =
                auto_layout_schematic(&mut db, &lib, &AutoLayoutConfig::default()).unwrap();
            times.push(start.elapsed());
            assert_eq!(report.body_crossings, 0);
            assert!(report.wire_segments > 0);
            assert_eq!(report.labels_placed, db.instances.len());
            assert!(db.instances.iter().all(|(_, i)| i.label_offset.is_some()));
            assert_eq!(expected(&db), before);
            assert_drawing(&db, &lib);
            let get = |id: &str| db.instances.get(db.find_instance(id).unwrap()).unwrap();
            for p in &report.primitives {
                let (l, r) = match p {
                    AnalogPrimitive::DiffPair { left, right, .. } => (left, right),
                    AnalogPrimitive::CurrentMirror {
                        reference, mirrors, ..
                    } => (reference, &mirrors[0]),
                    _ => continue,
                };
                let (l, r) = (get(l), get(r));
                assert_eq!(
                    (l.transform, r.transform),
                    (TransformD4::R0, TransformD4::My)
                );
                assert_eq!(l.origin.x, -r.origin.x);
                assert_eq!(l.origin.y, r.origin.y);
            }
        }
        times.sort_unstable();
        eprintln!(
            "{} ({} devices), layout median {:?}",
            original.name,
            original.instances.len(),
            times[2]
        );
        if !cfg!(debug_assertions) {
            assert!(times[2] < Duration::from_millis(30));
        }
    }
}

#[test]
fn rubber_band_preserves_unrelated_ids_and_segments() {
    let lib = SymbolLibrary::builtin();
    let mut db = sheet(0);
    // Verify membership comes from geometry, even without net hints.
    for (_, w) in db.wires.iter_mut() {
        w.net_hint = None;
    }
    let graph = extract_sheet_connectivity(&db, &lib).unwrap();
    let old = db.clone();
    let moved = "M1";
    let related: Vec<_> = graph
        .nets
        .values()
        .filter(|n| n.pins.iter().any(|p| p.refdes == moved))
        .flat_map(|n| n.wire_indices.iter().copied())
        .collect();
    let delta = point(-1, 1);
    let id = db.find_instance(moved).unwrap();
    let origin = db.instances.get(id).unwrap().origin;
    assert_eq!(
        rubber_band_move(&mut db, &lib, &[moved.into()], delta).unwrap(),
        1
    );
    assert_eq!(
        db.instances.get(id).unwrap().origin,
        origin.checked_add(delta).unwrap()
    );
    assert_eq!(
        extract_sheet_connectivity(&db, &lib).unwrap().pin_to_net,
        graph.pin_to_net
    );
    let mut checked = 0;
    for (i, (id, w)) in old.wires.iter().enumerate() {
        if !related.contains(&i) {
            assert_eq!(db.wires.get(id), Some(w));
            checked += 1;
        }
    }
    assert!(checked > 0);
    let before = db.to_canonical_json().unwrap();
    assert!(
        rubber_band_move(&mut db, &lib, &["M1".into(), "missing".into()], point(2, 1)).is_err()
    );
    assert_eq!(db.to_canonical_json().unwrap(), before);
}

#[test]
fn splice_both_orientations_and_refuse_misses() {
    let lib = SymbolLibrary::builtin();
    for (symbol, transform, p0, p1) in [
        (
            "analog_basic:res",
            TransformD4::R90,
            point(-7, 0),
            point(5, 0),
        ),
        (
            "analog_basic:cap",
            TransformD4::R0,
            point(0, -7),
            point(0, 5),
        ),
    ] {
        let mut db = SchematicDb::new("series", None);
        let mut w = wire(p0, p1, "bus");
        w.bus_width = 8;
        db.add_wire(w);
        assert!(!auto_splice_instance(&mut db, &lib, "X", symbol, point(4, 4), transform).unwrap());
        assert_eq!(db.instances.len(), 0);
        assert!(
            auto_splice_instance(&mut db, &lib, "X", symbol, PointI64::ZERO, transform).unwrap()
        );
        assert_eq!((db.instances.len(), db.wires.len()), (1, 2));
        let pins = lib
            .instance_pins_world(&db, db.instances.iter().next().unwrap().1)
            .unwrap();
        let endpoints: Vec<_> = db
            .wires
            .iter()
            .flat_map(|(_, w)| {
                assert_eq!((w.bus_width, w.net_hint.as_deref()), (8, Some("bus")));
                [w.p0, w.p1]
            })
            .collect();
        for p in [p0, p1, pins[0].1, pins[1].1] {
            assert!(endpoints.contains(&p));
        }
        let graph = extract_sheet_connectivity(&db, &lib).unwrap();
        assert_eq!(graph.nets.len(), 2);
        assert_eq!(graph.pin_to_net, expected(&db));
        assert_eq!(count_wire_body_crossings(&db, &lib).unwrap(), 0);
    }
}

#[test]
fn topology_from_geometry_and_all_primitive_kinds() {
    let lib = SymbolLibrary::builtin();
    let mut diff = sheet(0);
    let before = expected(&diff);
    for (_, inst) in diff.instances.iter_mut() {
        inst.pin_nets.clear();
    }
    let p = auto_layout_schematic(&mut diff, &lib, &AutoLayoutConfig::default())
        .unwrap()
        .primitives;
    assert_eq!(
        extract_sheet_connectivity(&diff, &lib).unwrap().pin_to_net,
        before
    );
    assert!(
        p.iter()
            .any(|x| matches!(x,AnalogPrimitive::DiffPair{tail_net,..} if tail_net=="vtail"))
    );
    assert_eq!(
        p.iter()
            .filter(|x| matches!(x, AnalogPrimitive::CurrentMirror { .. }))
            .count(),
        2
    );
    let lna = recognize_analog_primitives(&sheet(3), &lib).unwrap();
    assert!(lna.iter().any(
        |x| matches!(x,AnalogPrimitive::CascodeStack{bottom,top,..} if bottom=="M1" && top=="M2")
    ));
    assert!(
        lna.iter()
            .any(|x| matches!(x, AnalogPrimitive::LcTank { .. }))
    );
    let ring = sheet(4);
    let inv = recognize_analog_primitives(&ring.subsheets["inv"], &lib).unwrap();
    assert!(
        inv.iter()
            .any(|x| matches!(x, AnalogPrimitive::InverterPair { .. }))
    );
    let mut db = SchematicDb::new("follower", None);
    for (id, symbol, names) in [
        (
            "Q1",
            "analog_basic:npn",
            vec![("C", "vcc"), ("B", "vin"), ("E", "out")],
        ),
        ("R1", "analog_basic:res", vec![("P", "out"), ("N", "vss")]),
        ("C1", "analog_basic:cap", vec![("P", "out"), ("N", "vss")]),
    ] {
        let mut inst = instance(id, symbol, PointI64::ZERO);
        inst.pin_nets = names
            .into_iter()
            .map(|(pin, net)| (pin.into(), net.into()))
            .collect();
        db.add_instance(inst).unwrap();
    }
    let p = recognize_analog_primitives(&db, &lib).unwrap();
    assert!(
        p.iter()
            .any(|x| matches!(x, AnalogPrimitive::RcBranch { .. }))
    );
    assert!(
        p.iter()
            .any(|x| matches!(x, AnalogPrimitive::SourceFollower { .. }))
    );
}

#[test]
fn detour_and_label_avoidance() {
    let lib = SymbolLibrary::builtin();
    let mut db = SchematicDb::new("detour", None);
    for (i, x) in [-8, 0, 8].into_iter().enumerate() {
        let mut inst = instance(&format!("R{i}"), "analog_basic:res", point(x, 0));
        if x != 0 {
            inst.transform = TransformD4::R90;
            inst.pin_nets
                .insert(if x < 0 { "N" } else { "P" }.into(), "signal".into());
            inst.pin_nets
                .insert(if x < 0 { "P" } else { "N" }.into(), "vss".into());
        } else {
            inst.pin_nets.insert("P".into(), "vdd".into());
            inst.pin_nets.insert("N".into(), "vss".into());
        }
        db.add_instance(inst).unwrap();
    }
    assert!(route_schematic_astar(&mut db, &lib).unwrap().wire_segments >= 3);
    assert_eq!(place_labels_collision_free(&mut db, &lib).unwrap(), 3);
    assert_drawing(&db, &lib);
    let mut labels = Vec::new();
    for (_, inst) in db.instances.iter() {
        let pos = inst.origin.checked_add(inst.label_offset.unwrap()).unwrap();
        let area = RectI64::from_corners(
            pos.checked_sub(PointI64::new(0, 2500)).unwrap(),
            pos.checked_add(PointI64::new(13000, 8000)).unwrap(),
        );
        assert!(db.instances.iter().all(|(_, i)| {
            !lib.instance_body_bbox_world(&db, i)
                .unwrap()
                .unwrap()
                .intersects(area)
        }));
        assert!(
            db.wires
                .iter()
                .all(|(_, w)| !RectI64::from_corners(w.p0, w.p1).intersects(area))
        );
        assert!(labels.iter().all(|other| !area.intersects(*other)));
        labels.push(area);
    }
}

#[test]
fn erc_diagnostic_budget_and_expression_scope() {
    let lib = SymbolLibrary::builtin();
    let mut db = sheet(0);
    db.params.insert("corner".into(), "tt".into());
    let inst = db.instances.iter_mut().next().unwrap().1;
    inst.params.insert("model".into(), "sky130.custom".into());
    assert!(
        run_sheet_erc(&db, &lib, &ResourceLimits::default(), true)
            .unwrap()
            .ok
    );
    db.params.insert("bad".into(), "absent + 1".into());
    db.add_wire(wire(point(100, 0), point(101, 0), "floating"));
    let limits = ResourceLimits {
        max_diagnostics: 1,
        ..ResourceLimits::default()
    };
    let report = run_sheet_erc(&db, &lib, &limits, false).unwrap();
    assert!(report.truncated && !report.ok);
    assert_eq!(report.diagnostics.len(), 1);
    let muted = ResourceLimits {
        max_diagnostics: 0,
        ..limits
    };
    let hidden = run_sheet_erc(&db, &lib, &muted, false).unwrap();
    assert!(hidden.truncated && !hidden.ok && hidden.diagnostics.is_empty());
    assert_eq!(hidden.error_count, report.error_count);
}

#[test]
fn dense_collinear_sweep_and_name_precedence() {
    let mut db = SchematicDb::new("tap", None);
    for x in -100..100 {
        let p = PointI64::new(x, 0);
        db.add_junction(JunctionRec {
            pos: p,
            explicit: true,
        });
        db.add_wire(wire(p, PointI64::new(x + 10, 0), "hint"));
    }
    db.add_wire(wire(
        PointI64::new(i64::MIN, 0),
        PointI64::new(i64::MAX, 0),
        "hint",
    ));
    db.add_label(label(PointI64::ZERO, "local", LabelKind::Local));
    db.add_port(PortRec {
        name: "port".into(),
        direction: PinDirection::Input,
        pos: PointI64::ZERO,
        bus_width: 2,
        orientation: None,
    });
    let graph = extract_connectivity(&db, &[]).unwrap();
    assert_eq!(graph.nets.len(), 1);
    assert_eq!(graph.nets["port"].wire_indices.len(), 201);
    assert_eq!(graph.derived_junctions.len(), 200);
    db.add_label(label(PointI64::ZERO, "rail", LabelKind::Supply));
    let graph = extract_connectivity(&db, &[]).unwrap();
    assert_eq!(
        graph.nets["rail"].explicit_names,
        ["hint", "local", "port", "rail"]
    );
    assert_eq!(graph.bus_width_mismatches, [("rail".into(), vec![1, 2])]);
}

#[test]
fn locked_bus_and_distant_fallback_stay_connected() {
    let lib = SymbolLibrary::builtin();
    let mut db = SchematicDb::new("fixed", None);
    for i in [0, 1, 1000] {
        let mut r = instance(&format!("R{i}"), "analog_basic:res", point(i * 6, 0));
        r.pin_nets.insert("P".into(), "data".into());
        r.pin_nets.insert("N".into(), "vss".into());
        db.add_instance(r).unwrap();
    }
    let mut fixed = wire(point(0, 2), point(6, 2), "data");
    fixed.locked = true;
    fixed.bus_width = 4;
    let id = db.add_wire(fixed.clone());
    route_schematic_astar(&mut db, &lib).unwrap();
    assert_eq!(db.wires.get(id), Some(&fixed));
    assert_eq!(db.wires.len(), 1);
    assert_drawing(&db, &lib);
    let graph = extract_sheet_connectivity(&db, &lib).unwrap();
    assert_eq!(graph.nets["data"].bus_width, 4);
    assert!(graph.bus_width_mismatches.is_empty());
    assert!(
        db.labels
            .iter()
            .any(|(_, l)| l.pos == point(6000, 2) && l.name == "data")
    );
}
