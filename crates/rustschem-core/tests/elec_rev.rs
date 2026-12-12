// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Coordinate-invariant electrical revision (`elec_rev`) contract tests.
//!
//! Visual edits (moving symbols, re-routing wires without changing what they connect, text
//! notes, label offsets) must change `revision_sha256` while leaving `elec_rev` bit-identical;
//! electrical edits (parameters, devices, ports, analyses, connectivity) must change `elec_rev`.

use std::collections::BTreeMap;

use rustschem_core::{
    AnalysisKind, AnalysisRec, AnnotationRec, InstanceRec, LabelKind, NetLabelRec, PinDirection,
    PointI64, PortRec, ResolvedPin, ResourceLimits, SchematicDb, TransformD4, WireRec,
};

const G: i64 = 10_000;

fn p(x: i64, y: i64) -> PointI64 {
    PointI64::new(x, y)
}

/// Two-pin test symbol: `P` two grid steps above the origin, `N` two below.
fn resolver(db: &SchematicDb) -> Option<Vec<ResolvedPin>> {
    let mut pins = Vec::new();
    for (_, inst) in db.instances.iter() {
        for (name, local) in [("P", p(0, -2 * G)), ("N", p(0, 2 * G))] {
            pins.push(ResolvedPin {
                refdes: inst.refdes.clone(),
                pin: name.to_owned(),
                pos: inst.transform.apply_to_world(local, inst.origin).ok()?,
                direction: PinDirection::Passive,
                optional_bulk: false,
                is_mos_gate_or_bjt_base: false,
            });
        }
    }
    Some(pins)
}

fn elec(db: &SchematicDb) -> String {
    db.electrical_revision_sha256_with(&resolver)
}

fn rev(db: &SchematicDb) -> String {
    db.revision_sha256().expect("revision")
}

fn res(refdes: &str, origin: PointI64, value: &str) -> InstanceRec {
    InstanceRec {
        refdes: refdes.to_owned(),
        symbol: "test:res".to_owned(),
        subsheet: None,
        variant: None,
        origin,
        transform: TransformD4::R0,
        params: BTreeMap::from([("r".to_owned(), value.to_owned())]),
        pin_nets: BTreeMap::new(),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}

fn wire(a: PointI64, b: PointI64) -> WireRec {
    WireRec {
        p0: a,
        p1: b,
        net_hint: None,
        bus_width: 1,
        locked: false,
    }
}

/// `R1` / `R2` with `P` pins joined through a labeled, ported net `a` and `N` pins joined by an
/// anonymous wire. Connectivity exists only as drawn geometry (no `pin_nets`).
fn drawn_sheet() -> SchematicDb {
    let mut db = SchematicDb::new("pair", Some("ihp-sg13g2".to_owned()));
    db.params.insert("VDD".to_owned(), "1.2".to_owned());
    db.add_instance(res("R1", p(0, 0), "10k")).expect("R1");
    db.add_instance(res("R2", p(5 * G, 0), "10k")).expect("R2");
    db.add_wire(wire(p(0, -2 * G), p(0, -4 * G)));
    db.add_wire(wire(p(0, -4 * G), p(5 * G, -4 * G)));
    db.add_wire(wire(p(5 * G, -4 * G), p(5 * G, -2 * G)));
    db.add_wire(wire(p(0, 2 * G), p(5 * G, 2 * G)));
    db.add_label(NetLabelRec {
        name: "a".to_owned(),
        pos: p(2 * G, -4 * G),
        kind: LabelKind::Local,
        bus_width: 1,
        orientation: None,
    });
    db.add_port(PortRec {
        name: "a".to_owned(),
        direction: PinDirection::Input,
        pos: p(0, -4 * G),
        bus_width: 1,
        orientation: None,
    });
    db.upsert_analysis(AnalysisRec {
        id: "op".to_owned(),
        kind: AnalysisKind::Op,
        enabled: true,
        config: BTreeMap::new(),
    });
    db
}

/// Rebuild `db` with every coordinate shifted by `d` (same arena insertion order).
fn translated(db: &SchematicDb, d: PointI64) -> SchematicDb {
    let shift = |q: PointI64| p(q.x + d.x, q.y + d.y);
    let mut out = SchematicDb::new(db.name.clone(), db.pdk.clone());
    out.params.clone_from(&db.params);
    for (_, i) in db.instances.iter() {
        let mut i = i.clone();
        i.origin = shift(i.origin);
        out.add_instance(i).expect("instance");
    }
    for (_, w) in db.wires.iter() {
        out.add_wire(wire(shift(w.p0), shift(w.p1)));
    }
    for (_, l) in db.labels.iter() {
        let mut l = l.clone();
        l.pos = shift(l.pos);
        out.add_label(l);
    }
    for (_, port) in db.ports.iter() {
        let mut port = port.clone();
        port.pos = shift(port.pos);
        out.add_port(port);
    }
    for (_, a) in db.analyses.iter() {
        out.upsert_analysis(a.clone());
    }
    for (_, a) in db.annotations.iter() {
        let mut a = a.clone();
        a.pos = shift(a.pos);
        out.add_annotation(a);
    }
    for (name, sub) in &db.subsheets {
        out.subsheets.insert(name.clone(), translated(sub, d));
    }
    out
}

fn is_sha256_tag(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn elec_rev_is_a_tagged_sha256_and_deterministic() {
    let db = drawn_sheet();
    let e = elec(&db);
    assert!(is_sha256_tag(&e), "{e}");
    assert!(is_sha256_tag(&db.electrical_revision_sha256()));
    assert_eq!(e, elec(&db.clone()));
    // Distinct from the full-document revision.
    assert_ne!(e, rev(&db));
}

#[test]
fn moving_everything_changes_rev_but_not_elec_rev() {
    let db = drawn_sheet();
    let moved = translated(&db, p(30 * G, -7 * G));
    assert_ne!(rev(&db), rev(&moved));
    assert_eq!(elec(&db), elec(&moved));
}

#[test]
fn rerouting_a_wire_with_the_same_connectivity_keeps_elec_rev() {
    let db = drawn_sheet();
    let mut rerouted = db.clone();
    let straight = rerouted
        .wires
        .iter()
        .find(|(_, w)| w.p0 == p(0, 2 * G) && w.p1 == p(5 * G, 2 * G))
        .map(|(id, _)| id)
        .expect("N wire");
    rerouted.wires.remove(straight);
    rerouted.add_wire(wire(p(0, 2 * G), p(0, 6 * G)));
    rerouted.add_wire(wire(p(0, 6 * G), p(5 * G, 6 * G)));
    rerouted.add_wire(wire(p(5 * G, 6 * G), p(5 * G, 2 * G)));
    assert_ne!(rev(&db), rev(&rerouted));
    assert_eq!(elec(&db), elec(&rerouted));

    // Sliding the net label along its wire is also purely visual.
    let mut slid = db.clone();
    let (_, label) = slid.labels.iter_mut().next().expect("label");
    label.pos = p(4 * G, -4 * G);
    assert_ne!(rev(&db), rev(&slid));
    assert_eq!(elec(&db), elec(&slid));
}

#[test]
fn notes_label_offsets_transforms_and_locks_are_visual_only() {
    let db = drawn_sheet();
    let base = elec(&db);

    let mut noted = db.clone();
    noted.add_annotation(AnnotationRec {
        id: "n1".to_owned(),
        pos: p(9 * G, 9 * G),
        text: "bias trimmed on silicon".to_owned(),
        style: String::new(),
    });
    noted.description = Some("annotated".to_owned());
    assert_ne!(rev(&db), rev(&noted));
    assert_eq!(base, elec(&noted));

    let mut moved_note = noted.clone();
    let (_, note) = moved_note.annotations.iter_mut().next().expect("note");
    note.pos = p(-9 * G, 3 * G);
    assert_ne!(rev(&noted), rev(&moved_note));
    assert_eq!(base, elec(&moved_note));

    let mut offset = db.clone();
    let id = offset.find_instance("R1").expect("R1");
    let inst = offset.instances.get_mut(id).expect("R1");
    inst.label_offset = Some(p(G, G));
    inst.locked = true;
    assert_ne!(rev(&db), rev(&offset));
    assert_eq!(base, elec(&offset));
}

#[test]
fn rewiring_a_pin_to_a_different_net_changes_elec_rev() {
    let db = drawn_sheet();
    // Detach R2.N from the anonymous N net and tie it to net `a` instead.
    let mut rewired = db.clone();
    let straight = rewired
        .wires
        .iter()
        .find(|(_, w)| w.p0 == p(0, 2 * G) && w.p1 == p(5 * G, 2 * G))
        .map(|(id, _)| id)
        .expect("N wire");
    rewired.wires.remove(straight);
    rewired.add_wire(wire(p(5 * G, 2 * G), p(7 * G, 2 * G)));
    rewired.add_wire(wire(p(7 * G, 2 * G), p(7 * G, -4 * G)));
    rewired.add_wire(wire(p(5 * G, -4 * G), p(7 * G, -4 * G)));
    assert_ne!(elec(&db), elec(&rewired));

    let nets = rewired.effective_pin_nets(resolver(&rewired).as_deref());
    assert_eq!(nets["R2"]["N"], "a");
    assert_eq!(nets["R2"]["P"], "a");
    assert!(
        !nets["R1"].contains_key("N"),
        "R1.N is now unconnected: {nets:?}"
    );
}

#[test]
fn anonymous_nets_are_named_without_coordinates_or_traversal_order() {
    let db = drawn_sheet();
    let nets = db.effective_pin_nets(resolver(&db).as_deref());
    assert_eq!(nets["R1"]["P"], "a");
    assert_eq!(nets["R2"]["P"], "a");
    assert_eq!(nets["R1"]["N"], "net@R1.N");
    assert_eq!(nets["R2"]["N"], "net@R1.N");

    // A semantic hint names the anonymous net; drawing it as a wire does not change `elec_rev`.
    let mut hinted = db.clone();
    for refdes in ["R1", "R2"] {
        let id = hinted.find_instance(refdes).expect("inst");
        let inst = hinted.instances.get_mut(id).expect("inst");
        inst.pin_nets.insert("P".to_owned(), "a".to_owned());
        inst.pin_nets.insert("N".to_owned(), "mid".to_owned());
    }
    let nets = hinted.effective_pin_nets(resolver(&hinted).as_deref());
    assert_eq!(nets["R1"]["N"], "mid");
    let mut unrouted = hinted.clone();
    let straight = unrouted
        .wires
        .iter()
        .find(|(_, w)| w.p0 == p(0, 2 * G) && w.p1 == p(5 * G, 2 * G))
        .map(|(id, _)| id)
        .expect("N wire");
    unrouted.wires.remove(straight);
    assert_eq!(
        elec(&hinted),
        elec(&unrouted),
        "routing a hinted net is visual"
    );
}

#[test]
fn electrical_edits_change_elec_rev() {
    let db = drawn_sheet();
    let base = elec(&db);
    let edit = |f: &dyn Fn(&mut SchematicDb)| {
        let mut d = db.clone();
        f(&mut d);
        elec(&d)
    };

    let param = |v: &'static str| {
        move |d: &mut SchematicDb| {
            let id = d.find_instance("R1").expect("R1");
            d.instances
                .get_mut(id)
                .expect("R1")
                .params
                .insert("r".to_owned(), v.to_owned());
        }
    };
    assert_ne!(base, edit(&param("20k")), "M1.w-style parameter edit");
    assert_eq!(base, edit(&param("10000")), "10k == 10000 by SI value");
    assert_eq!(base, edit(&param(" 10e3 ")), "10k == 10e3 by SI value");
    assert_ne!(
        base,
        edit(&|d| {
            d.params.insert("VDD".to_owned(), "1.8".to_owned());
        }),
        "sheet parameter"
    );
    assert_ne!(
        base,
        edit(&|d| {
            d.add_instance(res("R3", p(20 * G, 20 * G), "1k"))
                .expect("R3");
        }),
        "added device"
    );
    assert_ne!(
        base,
        edit(&|d| {
            d.remove_instance_by_refdes("R2").expect("R2");
        }),
        "removed device"
    );
    assert_ne!(
        base,
        edit(&|d| {
            let (_, port) = d.ports.iter_mut().next().expect("port");
            port.direction = PinDirection::Output;
        }),
        "port direction"
    );
    assert_ne!(
        base,
        edit(&|d| {
            let (_, port) = d.ports.iter_mut().next().expect("port");
            port.bus_width = 4;
        }),
        "port width"
    );
    assert_eq!(
        base,
        edit(&|d| {
            let (_, port) = d.ports.iter_mut().next().expect("port");
            port.orientation = Some(TransformD4::R90);
        }),
        "port orientation is visual"
    );
    assert_ne!(
        base,
        edit(&|d| {
            d.upsert_analysis(AnalysisRec {
                id: "tran".to_owned(),
                kind: AnalysisKind::Tran,
                enabled: true,
                config: BTreeMap::from([("tstop".to_owned(), serde_json::json!("1u"))]),
            });
        }),
        "added analysis"
    );
    assert_ne!(
        base,
        edit(&|d| {
            let id = d.find_instance("R1").expect("R1");
            d.instances.get_mut(id).expect("R1").spice_ignore = true;
        }),
        "spice_ignore"
    );
    assert_ne!(
        base,
        edit(&|d| {
            let id = d.find_instance("R1").expect("R1");
            d.instances.get_mut(id).expect("R1").symbol = "test:res_hv".to_owned();
        }),
        "symbol swap"
    );
    assert_ne!(
        base,
        edit(&|d| {
            let (_, label) = d.labels.iter_mut().next().expect("label");
            label.name = "b".to_owned();
            let (_, port) = d.ports.iter_mut().next().expect("port");
            port.name = "b".to_owned();
        }),
        "net rename"
    );
    assert_ne!(base, edit(&|d| d.name = "pair2".to_owned()), "sheet name");
    assert_ne!(base, edit(&|d| d.pdk = Some("sky130A".to_owned())), "pdk");
}

#[test]
fn analysis_config_hashes_canonically() {
    let mk = |json: &str| {
        let mut db = drawn_sheet();
        let config: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(json).expect("config");
        db.upsert_analysis(AnalysisRec {
            id: "ac".to_owned(),
            kind: AnalysisKind::Ac,
            enabled: true,
            config,
        });
        elec(&db)
    };
    let a = mk(r#"{"sweep":{"points":10,"start":"1","stop":"1g"},"type":"dec"}"#);
    let b = mk(r#"{"type":"dec","sweep":{"stop":"1g","start":"1","points":10}}"#);
    let c = mk(r#"{"type":"dec","sweep":{"stop":"10g","start":"1","points":10}}"#);
    assert_eq!(a, b);
    assert_ne!(a, c);
}

#[test]
fn instance_insertion_order_does_not_matter() {
    let mut forward = SchematicDb::new("order", None);
    let mut backward = SchematicDb::new("order", None);
    let names = ["M1", "M2", "M3", "R7", "C_L"];
    for (i, n) in names.iter().enumerate() {
        let mut inst = res(n, p(i as i64 * G * 6, 0), "1k");
        inst.pin_nets.insert("P".to_owned(), format!("n{i}"));
        forward.add_instance(inst).expect("fwd");
    }
    for (i, n) in names.iter().enumerate().rev() {
        let mut inst = res(n, p(i as i64 * G * 6, 0), "1k");
        inst.pin_nets.insert("P".to_owned(), format!("n{i}"));
        backward.add_instance(inst).expect("bwd");
    }
    assert_eq!(elec(&forward), elec(&backward));
    assert_eq!(
        forward.electrical_revision_sha256(),
        backward.electrical_revision_sha256()
    );
}

#[test]
fn semantic_elec_rev_tracks_pin_nets_and_ignores_coordinates() {
    let mut db = SchematicDb::new("semantic", None);
    let mut m1 = res("M1", p(0, 0), "10u");
    m1.pin_nets = BTreeMap::from([
        ("P".to_owned(), "vout".to_owned()),
        ("N".to_owned(), "vss".to_owned()),
    ]);
    db.add_instance(m1).expect("M1");
    let base = db.electrical_revision_sha256();

    let mut moved = db.clone();
    let id = moved.find_instance("M1").expect("M1");
    let inst = moved.instances.get_mut(id).expect("M1");
    inst.origin = p(13 * G, -4 * G);
    inst.transform = TransformD4::My;
    assert_ne!(rev(&db), rev(&moved));
    assert_eq!(base, moved.electrical_revision_sha256());

    let mut rewired = db.clone();
    let id = rewired.find_instance("M1").expect("M1");
    rewired
        .instances
        .get_mut(id)
        .expect("M1")
        .pin_nets
        .insert("P".to_owned(), "n1".to_owned());
    assert_ne!(base, rewired.electrical_revision_sha256());

    // An empty hint means "unconnected", exactly like a missing one.
    let mut blank = db.clone();
    let id = blank.find_instance("M1").expect("M1");
    blank
        .instances
        .get_mut(id)
        .expect("M1")
        .pin_nets
        .insert("G".to_owned(), "  ".to_owned());
    assert_eq!(base, blank.electrical_revision_sha256());
}

#[test]
fn unplaced_imports_use_semantic_nets_even_with_symbol_geometry() {
    // A coordinate-free SPICE import stacks every symbol on the origin: its coincident pins do
    // not touch electrically, so geometry must not short them together.
    let mut db = SchematicDb::new("import", None);
    for (refdes, a, b) in [("R1", "in", "mid"), ("R2", "mid", "0")] {
        let mut r = res(refdes, PointI64::default(), "1k");
        r.pin_nets = BTreeMap::from([
            ("P".to_owned(), a.to_owned()),
            ("N".to_owned(), b.to_owned()),
        ]);
        db.add_instance(r).expect("inst");
    }
    assert_eq!(elec(&db), db.electrical_revision_sha256());
    let nets = db.effective_pin_nets(resolver(&db).as_deref());
    assert_eq!(nets["R1"]["N"], "mid");
    assert_eq!(nets["R2"]["N"], "0");
}

#[test]
fn subsheets_contribute_their_own_elec_rev() {
    let mut top = drawn_sheet();
    let mut sub = SchematicDb::new("inv", None);
    sub.add_instance(res("MN", p(0, 0), "1u")).expect("MN");
    sub.add_wire(wire(p(0, 2 * G), p(0, 5 * G)));
    sub.add_port(PortRec {
        name: "out".to_owned(),
        direction: PinDirection::Output,
        pos: p(0, 5 * G),
        bus_width: 1,
        orientation: None,
    });
    top.subsheets.insert("inv".to_owned(), sub);
    let base = elec(&top);
    assert_ne!(base, elec(&drawn_sheet()));

    let moved = translated(&top, p(-11 * G, 2 * G));
    assert_ne!(rev(&top), rev(&moved));
    assert_eq!(base, elec(&moved), "moving inside a subsheet is visual");

    let mut edited = top.clone();
    let sub = edited.subsheets.get_mut("inv").expect("inv");
    let id = sub.find_instance("MN").expect("MN");
    sub.instances
        .get_mut(id)
        .expect("MN")
        .params
        .insert("r".to_owned(), "2u".to_owned());
    assert_ne!(base, elec(&edited), "subsheet parameter edit propagates");
}

#[test]
fn elec_rev_survives_a_canonical_json_round_trip() {
    let db = drawn_sheet();
    let json = db.to_canonical_json().expect("json");
    let back = SchematicDb::from_json_str(&json, &ResourceLimits::default()).expect("parse");
    assert_eq!(json, back.to_canonical_json().expect("json"));
    assert_eq!(rev(&db), rev(&back));
    assert_eq!(elec(&db), elec(&back));
}
