// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
use rustschem_sim::{BusFormat, DigitalTrace, ExprContext, ExprValue, Logic, evaluate_expr};
#[test]
fn interpolated_edges_and_event_indexing() {
    let mut ctx = ExprContext::default();
    let x = vec![0., 1., 3., 5., 8.];
    ctx.bindings.insert(
        "gate".into(),
        ExprValue::VecReal {
            x: x.clone(),
            y: vec![0., 2., 0., 2., 0.],
        },
    );
    ctx.bindings.insert(
        "ramp".into(),
        ExprValue::VecReal {
            x: x.clone(),
            y: x.iter().map(|t| t * 3. + 1.).collect(),
        },
    );
    let eval = |e| evaluate_expr(e, &ctx, &Default::default());
    let ExprValue::VecReal { x, y } = eval("sample(ramp, rising(gate))").unwrap() else {
        panic!()
    };
    assert_eq!(x, [0.5, 4.]);
    assert_eq!(y, [2.5, 13.]);
    let ExprValue::VecReal { y, .. } = eval("falling(gate)").unwrap() else {
        panic!()
    };
    assert_eq!(y, [2., 6.5]);
    assert_eq!(
        eval("edge_time(gate, 3)")
            .unwrap()
            .as_scalar_real()
            .unwrap(),
        6.5
    );
    for e in [
        "edge_time(gate,-1)",
        "edge_time(gate,0.5)",
        "edge_time(gate,4)",
        "sample(ramp, 12)",
    ] {
        assert!(eval(e).is_err(), "{e}");
    }
}
#[test]
fn four_state_formatting_and_sub_fs_lookup() {
    for (bits, state) in [
        (b'0', Logic::Zero),
        (b'1', Logic::One),
        (b'x', Logic::X),
        (b'Z', Logic::Z),
    ] {
        assert_eq!(Logic::decode(bits), Some(state));
    }
    let mut trace = DigitalTrace {
        name: "data".into(),
        width: 8,
        left: 0,
        right: 7,
        signed: true,
        transitions: vec![
            (1, "10100101".into()),
            (2, "XXXXXXXX".into()),
            (4, "ZZZZZZZZ".into()),
        ],
    };
    trace.validate().unwrap();
    assert_eq!(trace.at(0.), None);
    for (format, label) in [
        (BusFormat::Hex, "0xA5"),
        (BusFormat::Unsigned, "165"),
        (BusFormat::Signed, "-91"),
        (BusFormat::Binary, "10100101"),
    ] {
        assert_eq!(trace.formatted_at(1.9e-15, format), label);
    }
    assert_eq!(trace.formatted_at(2e-15, BusFormat::Hex), "X");
    assert_eq!(trace.formatted_at(4e-15, BusFormat::Hex), "Z");
    assert_eq!(BusFormat::Signed.format("11110100"), "-12");
    assert_eq!(BusFormat::Signed.format(&"1".repeat(256)), "-1");
    trace.transitions.swap(0, 2);
    assert!(trace.validate().is_err());
}
