// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
use rustschem_core::v2::*;
use rustschem_formats::hdl::verilog_a;

#[test]
fn va_ranges_qualification_and_evaluated_defaults() {
    let cell = verilog_a(
        r#"/* module bogus(a); */
        module m(p,n,y);
        input p,n; output y; electrical p,n,y;
        parameter real scale=0.25 from (0:1];
        parameter integer count=4;
        parameter real tau=scale*count*1e-12 from [0:inf);
        parameter string label="tau";
        analog V(y) <+ transition(V(p,n),0,tau);
        endmodule"#,
    )
    .unwrap();
    assert_eq!(cell.symbol.pins[2].direction, PortDirection::Output);
    assert_eq!(cell.parameters[0].range.as_deref(), Some("from (0:1]"));
    assert_eq!(cell.parameters[1].default, ParamValue::Integer(4));
    assert_eq!(cell.parameters[2].default, ParamValue::Real(1e-12));
    assert_eq!(cell.parameters[3].default, ParamValue::Text("tau".into()));
    assert!(cell.requires_transient_qualification);
    assert!(verilog_a("module m(a); electrical a; parameter real a = missing; endmodule").is_err());
    assert!(verilog_a("module m(a); input a; endmodule").is_err());
}
#[test]
fn view_order_and_presets() {
    let c = verilog_a("module a(y); electrical y; endmodule").unwrap();
    let mut i = InstanceRec::new("top", "X", "a");
    i.domain_id = Some("AN".into());
    let mut cfg = ViewConfig::preset("functional").unwrap();
    let path = "top/adc/X";
    assert_eq!(cfg.resolve(path, &i, &c), "verilog_a");
    cfg.domains.insert("AN".into(), "domain".into());
    assert_eq!(cfg.resolve(path, &i, &c), "domain");
    cfg.cells.insert("a".into(), "cell".into());
    assert_eq!(cfg.resolve(path, &i, &c), "cell");
    i.view_override = Some("override".into());
    assert_eq!(cfg.resolve(path, &i, &c), "override");
    cfg.instances.insert(path.into(), "path".into());
    assert_eq!(cfg.resolve(path, &i, &c), "path");
    for (name, analog, digital) in [
        ("functional", "verilog_a", "rtl"),
        ("transistor", "spice", "rtl"),
        ("timed", "spice", "mapped"),
        ("extracted", "pex", "mapped"),
    ] {
        let preset = ViewConfig::preset(name).unwrap();
        assert_eq!(
            (preset.analog.as_str(), preset.digital.as_str()),
            (analog, digital)
        );
    }
}
