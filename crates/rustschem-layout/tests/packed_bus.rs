// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
use rustschem_core::{
    AnnotationRec, GRID_STEP_MGU as G, LabelKind, NetLabelRec, PointI64 as Pt, ResourceLimits,
    WireRec, v2::*,
};
use rustschem_formats::hdl::rtl_interface;
use rustschem_layout::mixed::resolve_bits;

const BUS: PortShape = PortShape::Packed { left: 7, right: 0 };
fn port(name: &str, pos: Pt, shape: PortShape) -> PortRec {
    PortRec {
        name: name.into(),
        port_id: name.into(),
        direction: PortDirection::Input,
        discipline: Discipline::Logic,
        shape,
        signed: false,
        domain_id: None,
        pos,
        orientation: None,
    }
}
fn wire(p0: Pt, p1: Pt, width: u16) -> WireRec {
    WireRec {
        p0,
        p1,
        bus_width: width,
        locked: true,
        net_hint: None,
    }
}
fn fixture() -> SheetDoc {
    let mut d = SheetDoc::new("top");
    let mut c=rtl_interface("sink",r#"{"schema":"rustsys.module-interface.v1","ok":true,"module":"sink","params":[],"ports":[{"name":"in","direction":"input","width":8,"shape":{"kind":"packed","left":7,"right":0},"signed":false}]}"#,RtlSource{files:vec!["sink.sv".into()],..Default::default()}).unwrap();
    c.symbol.pins[0].pos = Pt::ZERO;
    d.instances.push(InstanceRec::new("top", "U", "sink"));
    d.cells.insert(c.id.clone(), c);
    d.ports.push(port("d", Pt::new(-8 * G, 0), BUS));
    d.wires.push(wire(d.ports[0].pos, Pt::ZERO, 8));
    d
}
fn graph(d: &SheetDoc) -> BitGraph {
    resolve_bits(d, &ResourceLimits::default()).unwrap()
}
fn rev(d: &SheetDoc) -> String {
    d.electrical_revision_sha256_with(&graph(d)).unwrap()
}
fn mutate(code: &str, change: impl FnOnce(&mut SheetDoc)) {
    let mut d = fixture();
    change(&mut d);
    let g = graph(&d);
    assert!(
        g.report.diagnostics.iter().any(|e| e.code == code),
        "{code} missed: {:?}",
        g.report
    );
}
fn sink(d: &mut SheetDoc) -> &mut PortRec {
    &mut d.cells.get_mut("sink").unwrap().symbol.pins[0]
}
#[test]
fn bus_mutants() {
    let clean = graph(&fixture());
    assert!(clean.report.ok, "{:?}", clean.report);
    assert_eq!(clean.nets.len(), 8);
    for n in clean.nets {
        assert_eq!(n.endpoints.len(), 2);
        assert!(n.endpoints.iter().all(|p| p.declared_index == n.bit_index))
    }
    mutate("ERC_BUS_SHORT", |d| {
        d.bus_taps.push(BusTap {
            ripper_uid: None,
            from: "d[2]".parse().unwrap(),
            to: "d[1]".parse().unwrap(),
        })
    });
    mutate("ERC_BUS_OPEN", |d| d.wires[0].p1.x -= G);
    mutate("ERC_BUS_REVERSED", |d| {
        sink(d).shape = PortShape::Packed { left: 0, right: 7 }
    });
    mutate("ERC_BUS_WIDTH_MISMATCH", |d| d.wires[0].bus_width = 7);
    mutate("ERC_SLICE_OUT_OF_RANGE", |d| {
        d.bus_taps.push(BusTap {
            ripper_uid: None,
            from: "d[8:1]".parse().unwrap(),
            to: "d".parse().unwrap(),
        })
    });
    mutate("ERC_FLOATING_INPUT_BIT", |d| {
        d.wires.clear();
    });
    mutate("ERC_MULTI_DRIVER", |d| {
        sink(d).direction = PortDirection::Output
    });
    mutate("ERC_CROSS_DOMAIN", |d| {
        d.ports[0].domain_id = Some("DV".into());
        d.instances[0].domain_id = Some("AV".into());
    });
    mutate("ERC_UNRESOLVED_BRIDGE", |d| {
        d.ports[0].discipline = Discipline::Electrical
    });
    mutate("ERC_MISSING_RECEIVER_RAIL", |d| {
        d.ports[0].discipline = Discipline::Electrical;
        d.bridge_policies.push(BridgePolicy {
            bridge_id: "A".into(),
            kind: BridgeKind::A2d,
            analog_net: "d[0]".into(),
            digital_signal: "sense".into(),
            domain_id: "DV".into(),
            params: Default::default(),
        });
    });
    let mut open = fixture();
    open.wires.clear();
    let g = resolve_bits(
        &open,
        &ResourceLimits {
            max_diagnostics: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(g.report.truncated);
    assert_eq!(g.report.diagnostics.len(), 1);
}

#[test]
fn ripper_contacts_and_concatenated_lanes() {
    let mut d = SheetDoc::new("top");
    let mut rip = InstanceRec::new("top", "T", RIPPER);
    rip.params
        .insert("from".into(), ParamValue::Text("d[0]".into()));
    rip.params.insert("to".into(), ParamValue::Text("q".into()));
    d.instances.push(rip);
    d.ports.push(port("d", Pt::new(-G, 0), BUS));
    let mut q = port("q", Pt::new(2 * G, G), PortShape::Scalar);
    q.direction = PortDirection::Output;
    d.ports.push(q);
    d.wires.push(wire(d.ports[0].pos, Pt::ZERO, 8));
    d.wires.push(wire(Pt::new(G, G), d.ports[1].pos, 1));
    let g = graph(&d);
    assert!(g.report.ok, "{:?}", g.report);
    assert_eq!(g.nets.len(), 8);
    assert_eq!(
        g.nets
            .iter()
            .find(|n| n.name == "d[0]")
            .unwrap()
            .endpoints
            .len(),
        2
    );
    let shapes = [
        ("a".into(), PortShape::Packed { left: 0, right: 7 }),
        ("b".into(), PortShape::Packed { left: 3, right: -2 }),
    ]
    .into();
    let s: SignalRef = "{a[3:0], {b[1:-2], a[6]}}".parse().unwrap();
    let indices: Vec<_> = s
        .expand(&shapes)
        .unwrap()
        .into_iter()
        .map(|(_, i)| i.unwrap())
        .collect();
    assert_eq!(indices, [3, 2, 1, 0, 1, 0, -1, -2, 6]);
    assert!(
        PortShape::Packed {
            left: i64::MIN,
            right: i64::MAX
        }
        .width()
        .is_err()
    );
    let keys = ["clk", "CLK", "\\a.b", "q[-1]", "rs_61", "Á", "0"];
    let mut nodes = std::collections::BTreeSet::new();
    for key in keys {
        let s = escape_spice(key).to_uppercase();
        assert!(nodes.insert(s.clone()));
        assert_eq!(unescape_spice(&s).unwrap(), key)
    }
}

#[test]
fn revision_uses_connectivity_and_stable_uid() {
    let mut d = fixture();
    let before = rev(&d);
    d.annotations.push(AnnotationRec {
        id: "N".into(),
        pos: Pt::ZERO,
        text: "note".into(),
        style: String::new(),
    });
    d.instances[0].origin.y = G;
    d.wires[0].p1 = Pt::new(0, 0);
    d.wires.push(wire(Pt::ZERO, Pt::new(0, G), 8));
    assert_eq!(rev(&d), before);
    for change in 0..5 {
        let mut m = d.clone();
        match change {
            0 => m.ports[0].signed = true,
            1 => m.instances[0].domain_id = Some("DV".into()),
            2 => {
                m.wires.clear();
            }
            3 => m.bus_taps.push(BusTap {
                ripper_uid: None,
                from: "d[2]".parse().unwrap(),
                to: "d[3]".parse().unwrap(),
            }),
            _ => m.labels.push(NetLabelRec {
                pos: Pt::ZERO,
                name: "VSS".into(),
                kind: LabelKind::Ground,
                bus_width: 8,
                orientation: None,
            }),
        }
        assert_ne!(rev(&m), before, "mutation {change}")
    }
    let id = d.instances[0].uid.clone();
    let op = EditOp::Rename {
        uid: id.clone(),
        refdes: "NEW".into(),
    };
    let batch = EditBatch {
        schema: EDIT_SCHEMA_V2.into(),
        base_rev: Some(d.revision_sha256().unwrap()),
        ops: vec![op],
    };
    batch.apply(&mut d, &ResourceLimits::default()).unwrap();
    assert_eq!(d.instances[0].uid, id);
    let copy = d.clone();
    assert!(batch.apply(&mut d, &ResourceLimits::default()).is_err());
    assert_eq!(d, copy);
    assert_eq!(
        SheetDoc::from_json_str(&canonical(&d).unwrap(), &ResourceLimits::default()).unwrap(),
        d
    );
}
