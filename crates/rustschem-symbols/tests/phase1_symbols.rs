// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 1 acceptance tests for the clean-room `rustschem-symbols` library: catalog
//! completeness and integrity, normative Razavi pin geometry, byte-identical JSON round-trips,
//! golden-fixture pin/connectivity resolution, and attribution-enforcing pack loading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rustschem_core::{
    GRID_STEP_MGU, PinDirection, PointI64, RectI64, ResourceLimits, SYMBOL_SCHEMA_V1, SchemResult,
    SchematicDb, StrokeRole, SymbolDoc, SymbolPrimitive,
};
use rustschem_formats::{parse_rsym_str, read_rschem_file, read_rsym_file, to_canonical_rsym_json};
use rustschem_symbols::{
    NETLIST_DIALECTS, SymbolLibrary, build_snp_nport, build_subsheet_symbol, validate_symbol,
};

const G: i64 = GRID_STEP_MGU;

const FIXTURES: [&str; 5] = [
    "diff_amp",
    "folded_cascode_ota",
    "bandgap",
    "ring_osc",
    "lna_28ghz_em",
];

const REQUIRED_IDS: &[&str] = &[
    "analog_basic:nmos_3t",
    "analog_basic:nmos_4t",
    "analog_basic:pmos_3t",
    "analog_basic:pmos_4t",
    "analog_basic:pmos_bubble",
    "analog_basic:npn",
    "analog_basic:pnp",
    "analog_basic:jfet_n",
    "analog_basic:jfet_p",
    "analog_basic:diode",
    "analog_basic:schottky",
    "analog_basic:varactor",
    "analog_basic:res",
    "analog_basic:cap",
    "analog_basic:ind",
    "analog_basic:xfmr",
    "analog_basic:opamp",
    "analog_basic:ota",
    "analog_basic:comp",
    "analog_basic:vdc",
    "analog_basic:vac",
    "analog_basic:vsin",
    "analog_basic:vpulse",
    "analog_basic:vpwl",
    "analog_basic:idc",
    "analog_basic:vcvs",
    "analog_basic:vccs",
    "analog_basic:ccvs",
    "analog_basic:cccs",
    "analog_basic:b_source",
    "analog_basic:gnd",
    "analog_basic:vdd",
    "analog_basic:vss",
    "analog_basic:port_in",
    "analog_basic:port_out",
    "analog_basic:port_inout",
    "analog_basic:net_label",
    "analog_basic:bus_ripper",
    "rf_ems:rf_port",
    "rf_ems:tline",
    "rf_ems:balun",
    "rf_ems:coupler",
    "rf_ems:coupler_90_ideal",
    "rf_ems:wilkinson_ideal",
    "rf_ems:dc_block",
    "rf_ems:rf_choke",
    "rf_ems:bias_tee",
    "rf_ems:harmonic_tuner",
    "rf_ems:ideal_xfmr",
    "rf_ems:em_spiral_ind",
    "rf_ems:em_xfmr",
    "rf_ems:em_bondwire",
    "rf_ems:em_pcb_block",
    "rf_ems:snp_nport",
    "rf_ems:em_nport",
    "rf_ems:em_ind_ct",
    "rf_ems:em_xfmr_ct",
    "ihp:sg13_lv_nmos",
    "ihp:sg13_lv_pmos",
    "ihp:sg13_hv_nmos",
    "ihp:sg13_hv_pmos",
    "ihp:npn13G2",
    "ihp:npn13G2l",
    "ihp:npn13G2v",
    "ihp:svaricap",
    "ihp:bondpad",
    "ihp:rhigh",
    "ihp:rppd",
    "ihp:cmim",
    "ihp:rfcmim",
    "ihp:inductor2",
    "ihp:inductor3",
    "sky130:nfet_01v8",
    "sky130:pfet_01v8",
    "sky130:res_high_po",
    "sky130:cap_mim_m3",
    "gf180:nfet_03v3",
    "gf180:pfet_03v3",
];

fn module_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> PathBuf {
    module_root().join(format!("fixtures/canonical/{name}.rschem"))
}

fn grid(gx: i64, gy: i64) -> PointI64 {
    PointI64::new(gx * G, gy * G)
}

fn rect_g(x0: i64, y0: i64, x1: i64, y1: i64) -> RectI64 {
    RectI64 {
        min_x: x0 * G,
        min_y: y0 * G,
        max_x: x1 * G,
        max_y: y1 * G,
    }
}

fn err_code<T: std::fmt::Debug>(r: SchemResult<T>) -> &'static str {
    r.expect_err("expected an error").code()
}

/// Extract `{...}` placeholders from a netlist template.
fn placeholders(template: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        let j = after.find('}').expect("unbalanced `{` in template");
        out.push(&after[..j]);
        rest = &after[j + 1..];
    }
    out
}

fn check_doc_integrity(doc: &SymbolDoc, pins_in_bbox: bool) {
    let id = &doc.id;
    validate_symbol(doc, false).unwrap_or_else(|e| panic!("{id}: {e}"));
    assert_eq!(doc.schema, SYMBOL_SCHEMA_V1, "{id}");
    assert!(
        !doc.display_name.is_empty() && !doc.refdes_prefix.is_empty(),
        "{id}"
    );
    assert!(!doc.variants.is_empty(), "{id}: no variants");
    assert!(
        doc.variants.contains_key(&doc.default_variant),
        "{id}: bad default variant"
    );
    assert!(!doc.pins.is_empty(), "{id}: no pins");

    let mut orders: Vec<u16> = doc.pins.iter().map(|p| p.netlist_order).collect();
    orders.sort_unstable();
    let expected: Vec<u16> = (0..doc.pins.len() as u16).collect();
    assert_eq!(
        orders, expected,
        "{id}: netlist_order must be a unique 0..n permutation"
    );

    for pin in &doc.pins {
        assert!(
            pin.pos.x % G == 0 && pin.pos.y % G == 0,
            "{id}: pin {} is off the major grid",
            pin.name
        );
    }

    for (vname, var) in &doc.variants {
        assert!(!var.primitives.is_empty(), "{id}/{vname}: empty artwork");
        if pins_in_bbox {
            for pin in doc.pins.iter().chain(&var.extra_pins) {
                assert!(
                    var.body_bbox.contains_point(pin.pos),
                    "{id}/{vname}: pin {} outside body bbox",
                    pin.name
                );
            }
        }
        for prim in &var.primitives {
            match prim {
                SymbolPrimitive::Line { p0, p1, .. } => assert_ne!(p0, p1, "{id}: zero line"),
                SymbolPrimitive::Polyline { points, .. } => {
                    assert!(points.len() >= 2, "{id}: degenerate polyline");
                }
                SymbolPrimitive::Circle { radius_mgu, .. } => assert!(*radius_mgu > 0, "{id}"),
                SymbolPrimitive::Arc {
                    radius_mgu,
                    start_deg,
                    sweep_deg,
                    ..
                } => {
                    assert!(*radius_mgu > 0, "{id}");
                    assert!(start_deg.is_finite() && sweep_deg.is_finite() && *sweep_deg != 0.0);
                }
                SymbolPrimitive::Rect { rect, .. } => {
                    assert!(
                        rect.min_x < rect.max_x && rect.min_y < rect.max_y,
                        "{id}: rect"
                    );
                }
                SymbolPrimitive::Text { text, size_pt, .. } => {
                    assert!(!text.is_empty() && *size_pt > 0.0, "{id}: text");
                    assert!(!text.contains('{'), "{id}: artwork text must be literal");
                }
            }
        }
    }

    let mut keys = BTreeSet::new();
    for p in &doc.params {
        assert!(
            keys.insert(p.key.as_str()),
            "{id}: duplicate param {}",
            p.key
        );
        assert!(
            !p.default_value.trim().is_empty(),
            "{id}: empty default for {}",
            p.key
        );
    }

    if doc.category.ends_with("/connectivity") {
        assert!(
            doc.netlist_templates.is_empty(),
            "{id}: net-only symbol has templates"
        );
        return;
    }
    let mut allowed: BTreeSet<&str> = ["refdes", "pins"].into_iter().collect();
    allowed.extend(doc.pins.iter().map(|p| p.name.as_str()));
    allowed.extend(keys);
    for dialect in NETLIST_DIALECTS {
        let tpl = doc
            .netlist_templates
            .get(dialect)
            .unwrap_or_else(|| panic!("{id}: missing `{dialect}` template"));
        assert!(!tpl.trim().is_empty(), "{id}: empty `{dialect}` template");
        for ph in placeholders(tpl) {
            assert!(
                allowed.contains(ph),
                "{id}/{dialect}: unknown placeholder `{{{ph}}}`"
            );
        }
    }
}

#[test]
fn builtin_catalog_is_complete() {
    let lib = SymbolLibrary::builtin();
    assert!(lib.len() >= 50, "only {} built-in symbols", lib.len());
    assert!(!lib.is_empty());
    for id in REQUIRED_IDS {
        assert!(lib.get(id).is_some(), "missing built-in symbol `{id}`");
    }
    assert_eq!(
        lib.len(),
        REQUIRED_IDS.len(),
        "unexpected extra built-in symbols"
    );
    let ids = lib.list_ids();
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "list_ids must be sorted"
    );
    assert!(
        lib.attributions().is_empty(),
        "built-ins are clean-room, no third-party credits"
    );
    for id in ids {
        let doc = lib.get(id).expect("listed id resolves");
        assert_eq!(doc.id, id);
        assert!(
            doc.attribution.is_none(),
            "{id}: built-ins carry no external attribution"
        );
        let pack = id.split(':').next().unwrap_or_default();
        let expected_pdk = match pack {
            "ihp" => Some("ihp-sg13g2"),
            "sky130" => Some("sky130A"),
            "gf180" => Some("gf180mcuD"),
            _ => None,
        };
        assert_eq!(doc.pdk.as_deref(), expected_pdk, "{id}: pdk tag");
    }
}

#[test]
fn builtin_symbols_are_schema_valid() {
    let lib = SymbolLibrary::builtin();
    for id in lib.list_ids() {
        let doc = lib.get(id).expect("listed id resolves");
        check_doc_integrity(doc, !matches!(id, "rf_ems:snp_nport" | "rf_ems:em_nport"));
    }
    for n in 1..=32 {
        let doc = build_snp_nport(n);
        check_doc_integrity(&doc, false);
        assert_eq!(doc.pins.len(), n + 1);
    }
}

#[test]
fn builtin_variants_match_spec() {
    let lib = SymbolLibrary::builtin();
    let expect = |id: &str, default: &str, all: &[&str]| {
        let doc = lib.get(id).expect(id);
        assert_eq!(doc.default_variant, default, "{id}");
        let names: Vec<&str> = doc.variants.keys().map(String::as_str).collect();
        let mut want = all.to_vec();
        want.sort_unstable();
        assert_eq!(names, want, "{id}");
    };
    expect("analog_basic:res", "us", &["us", "iec"]);
    expect(
        "analog_basic:cap",
        "generic",
        &["generic", "mim", "pol", "var"],
    );
    expect("analog_basic:nmos_3t", "3t", &["3t"]);
    expect("analog_basic:pmos_3t", "3t", &["3t", "bubble"]);
    expect("analog_basic:pmos_bubble", "bubble", &["bubble"]);
    expect("analog_basic:nmos_4t", "4t", &["4t", "3t"]);
    expect("analog_basic:pmos_4t", "4t", &["4t", "3t", "bubble"]);
    expect("ihp:sg13_lv_nmos", "4t", &["4t", "3t"]);
    expect("ihp:sg13_lv_pmos", "4t", &["4t", "3t", "bubble"]);
    expect("ihp:rhigh", "us", &["us", "iec"]);
    // Unknown variants fall back to the default.
    let res = lib.get("analog_basic:res").expect("res");
    let fallback = SymbolLibrary::resolve_variant(res, Some("does_not_exist")).expect("fallback");
    assert_eq!(fallback, &res.variants["us"]);
}

#[test]
fn normative_pin_geometry_matches_visual_style() {
    let lib = SymbolLibrary::builtin();
    let nmos4: &[(&str, i64, i64)] = &[("G", -2, 0), ("D", 1, 2), ("S", 1, -2), ("B", 2, 0)];
    let pmos4: &[(&str, i64, i64)] = &[("G", -2, 0), ("S", 1, 2), ("D", 1, -2), ("B", 2, 0)];
    let nmos3: &[(&str, i64, i64)] = &[("G", -2, 0), ("D", 1, 2), ("S", 1, -2)];
    let pmos3: &[(&str, i64, i64)] = &[("G", -2, 0), ("S", 1, 2), ("D", 1, -2)];
    let npn: &[(&str, i64, i64)] = &[("B", -2, 0), ("C", 1, 2), ("E", 1, -2)];
    // IHP SG13G2 HBTs and substrate-isolated passives expose an optional bulk `BN` pin.
    let npn_bn: &[(&str, i64, i64)] = &[("B", -2, 0), ("C", 1, 2), ("E", 1, -2), ("BN", -1, -2)];
    let pn: &[(&str, i64, i64)] = &[("P", 0, 2), ("N", 0, -2)];
    let pn_bn: &[(&str, i64, i64)] = &[("P", 0, 2), ("N", 0, -2), ("BN", -1, 0)];
    let p12: &[(&str, i64, i64)] = &[("P1", 0, 2), ("P2", 0, -2)];
    let amp: &[(&str, i64, i64)] = &[("INP", -3, 1), ("INN", -3, -1), ("OUT", 3, 0)];
    let mos_bbox = rect_g(-2, -2, 2, 2);
    let two_bbox = rect_g(-1, -2, 1, 2);
    let amp_bbox = rect_g(-3, -2, 3, 2);

    let cases: Vec<(&str, &[(&str, i64, i64)], Option<RectI64>)> = vec![
        ("analog_basic:nmos_4t", nmos4, Some(mos_bbox)),
        ("ihp:sg13_lv_nmos", nmos4, Some(mos_bbox)),
        ("ihp:sg13_hv_nmos", nmos4, Some(mos_bbox)),
        ("sky130:nfet_01v8", nmos4, Some(mos_bbox)),
        ("gf180:nfet_03v3", nmos4, Some(mos_bbox)),
        ("analog_basic:pmos_4t", pmos4, Some(mos_bbox)),
        ("ihp:sg13_lv_pmos", pmos4, Some(mos_bbox)),
        ("ihp:sg13_hv_pmos", pmos4, Some(mos_bbox)),
        ("sky130:pfet_01v8", pmos4, Some(mos_bbox)),
        ("gf180:pfet_03v3", pmos4, Some(mos_bbox)),
        ("analog_basic:nmos_3t", nmos3, Some(mos_bbox)),
        ("analog_basic:pmos_3t", pmos3, Some(mos_bbox)),
        ("analog_basic:pmos_bubble", pmos3, Some(mos_bbox)),
        ("analog_basic:npn", npn, Some(mos_bbox)),
        ("ihp:npn13G2", npn_bn, Some(mos_bbox)),
        ("ihp:npn13G2l", npn_bn, Some(mos_bbox)),
        ("ihp:npn13G2v", npn_bn, Some(mos_bbox)),
        ("analog_basic:res", pn, Some(two_bbox)),
        ("analog_basic:cap", pn, Some(two_bbox)),
        ("analog_basic:ind", pn, Some(two_bbox)),
        ("analog_basic:vdc", pn, Some(two_bbox)),
        ("analog_basic:vac", pn, Some(two_bbox)),
        ("analog_basic:vsin", pn, Some(two_bbox)),
        ("analog_basic:vpulse", pn, Some(two_bbox)),
        ("analog_basic:vpwl", pn, Some(two_bbox)),
        ("analog_basic:idc", pn, Some(two_bbox)),
        ("analog_basic:b_source", pn, Some(two_bbox)),
        ("ihp:rhigh", pn_bn, Some(two_bbox)),
        ("ihp:rppd", pn_bn, Some(two_bbox)),
        ("ihp:cmim", pn, Some(two_bbox)),
        ("ihp:rfcmim", pn_bn, Some(two_bbox)),
        ("ihp:inductor2", pn, Some(two_bbox)),
        ("sky130:cap_mim_m3", pn, Some(two_bbox)),
        ("rf_ems:rf_port", pn, Some(two_bbox)),
        ("rf_ems:em_spiral_ind", p12, Some(two_bbox)),
        ("rf_ems:em_bondwire", p12, Some(two_bbox)),
        ("analog_basic:opamp", amp, Some(amp_bbox)),
        ("analog_basic:ota", amp, Some(amp_bbox)),
        ("analog_basic:comp", amp, Some(amp_bbox)),
    ];
    for (id, pins, bbox) in cases {
        let doc = lib.get(id).expect(id);
        let got: BTreeMap<&str, PointI64> =
            doc.pins.iter().map(|p| (p.name.as_str(), p.pos)).collect();
        let want: BTreeMap<&str, PointI64> =
            pins.iter().map(|&(n, x, y)| (n, grid(x, y))).collect();
        assert_eq!(got, want, "{id}: pins differ from visual-style §5");
        if let Some(bbox) = bbox {
            let var = &doc.variants[&doc.default_variant];
            assert_eq!(var.body_bbox, bbox, "{id}: body bbox");
        }
    }
    let gate = lib.get("analog_basic:nmos_4t").expect("nmos").pins[1].clone();
    assert_eq!(
        (gate.name.as_str(), gate.direction),
        ("G", PinDirection::Input)
    );
}

fn vertical_heavy_lines(prims: &[SymbolPrimitive]) -> Vec<(i64, i64, i64)> {
    prims
        .iter()
        .filter_map(|p| match p {
            SymbolPrimitive::Line {
                p0,
                p1,
                role: StrokeRole::ChannelHeavy,
                ..
            } if p0.x == p1.x => Some((p0.x, p0.y.min(p1.y), p0.y.max(p1.y))),
            _ => None,
        })
        .collect()
}

fn filled_arrowheads(prims: &[SymbolPrimitive]) -> usize {
    prims
        .iter()
        .filter(|p| {
            matches!(
                p,
                SymbolPrimitive::Polyline {
                    points,
                    closed: true,
                    filled: true,
                    ..
                } if points.len() == 3
            )
        })
        .count()
}

#[test]
fn razavi_artwork_proportions() {
    let lib = SymbolLibrary::builtin();
    // MOSFET: gate plate x=-0.60G (y ±1.0G), channel x=-0.25G (y ±1.2G) → 0.35G gap.
    for id in [
        "analog_basic:nmos_4t",
        "analog_basic:pmos_4t",
        "ihp:sg13_lv_nmos",
    ] {
        let doc = lib.get(id).expect(id);
        for (vname, var) in &doc.variants {
            let mut heavy = vertical_heavy_lines(&var.primitives);
            heavy.sort_unstable();
            assert_eq!(
                heavy,
                vec![(-6_000, -10_000, 10_000), (-2_500, -12_000, 12_000)]
            );
            assert_eq!(
                heavy[1].0 - heavy[0].0,
                3_500,
                "{id}/{vname}: 0.35G gate gap"
            );
            let arrows = filled_arrowheads(&var.primitives);
            let expected = usize::from(vname != "bubble");
            assert_eq!(arrows, expected, "{id}/{vname}: polarity arrowheads");
        }
    }
    for id in ["analog_basic:npn", "analog_basic:pnp", "ihp:npn13G2"] {
        let var = &lib.get(id).expect(id).variants["default"];
        assert_eq!(
            filled_arrowheads(&var.primitives),
            1,
            "{id}: emitter arrowhead"
        );
    }

    // US resistor: 3 peaks (right side), 6 zigzag segments, ±0.45G amplitude over 2G.
    let res = &lib.get("analog_basic:res").expect("res").variants["us"];
    let SymbolPrimitive::Polyline { points, .. } = &res.primitives[0] else {
        panic!("US resistor must be a single polyline");
    };
    let zig: Vec<_> = points.iter().filter(|p| p.y.abs() <= 10_000).collect();
    assert_eq!(zig.len(), 7, "6 zigzag segments over the 2G body");
    assert_eq!(points.iter().filter(|p| p.x == 4_500).count(), 3, "3 peaks");
    assert_eq!(points.iter().filter(|p| p.x == -4_500).count(), 2);

    // Capacitor: 1.6G-wide heavy plates with a 0.32G gap.
    let cap = &lib.get("analog_basic:cap").expect("cap").variants["generic"];
    let plates: Vec<_> = cap
        .primitives
        .iter()
        .filter_map(|p| match p {
            SymbolPrimitive::Line {
                p0,
                p1,
                role: StrokeRole::ChannelHeavy,
                ..
            } => Some((p0.y, (p1.x - p0.x).abs())),
            _ => None,
        })
        .collect();
    assert_eq!(plates, vec![(1_600, 16_000), (-1_600, 16_000)]);

    // Inductor: four equal-radius tangent semicircles.
    let ind = &lib.get("analog_basic:ind").expect("ind").variants["default"];
    let arcs: Vec<_> = ind
        .primitives
        .iter()
        .filter_map(|p| match p {
            SymbolPrimitive::Arc {
                center,
                radius_mgu,
                sweep_deg,
                ..
            } => Some((center.y, *radius_mgu, *sweep_deg)),
            _ => None,
        })
        .collect();
    assert_eq!(arcs.len(), 4);
    for w in arcs.windows(2) {
        assert_eq!(w[0].1, w[1].1, "equal radii");
        assert_eq!(w[0].0 - w[1].0, 2 * w[0].1, "tangent lobes");
        assert!((w[0].2.abs() - 180.0).abs() < f64::EPSILON, "semicircles");
    }

    // Sources: 0.8G radius circle.
    for id in ["analog_basic:vdc", "analog_basic:vsin", "analog_basic:idc"] {
        let var = &lib.get(id).expect(id).variants["default"];
        assert!(var.primitives.iter().any(|p| matches!(
            p,
            SymbolPrimitive::Circle {
                radius_mgu: 8_000,
                filled: false,
                ..
            }
        )));
    }

    // Transformer: dot markers + dashed double core.
    let xfmr = &lib.get("analog_basic:xfmr").expect("xfmr").variants["default"];
    let dots = xfmr
        .primitives
        .iter()
        .filter(|p| matches!(p, SymbolPrimitive::Circle { filled: true, .. }))
        .count();
    let cores = xfmr
        .primitives
        .iter()
        .filter(|p| matches!(p, SymbolPrimitive::Line { dashed: true, .. }))
        .count();
    assert_eq!((dots, cores), (2, 2));

    // EM-backed devices carry an em_accent outline; RF port shows a Z0 badge.
    for id in [
        "rf_ems:em_spiral_ind",
        "rf_ems:em_xfmr",
        "rf_ems:em_bondwire",
    ] {
        let var = &lib.get(id).expect(id).variants["default"];
        assert!(var.primitives.iter().any(|p| matches!(
            p,
            SymbolPrimitive::Rect {
                role: StrokeRole::EmAccent,
                ..
            }
        )));
    }
    let port = &lib.get("rf_ems:rf_port").expect("rf_port").variants["default"];
    assert!(
        port.primitives
            .iter()
            .any(|p| matches!(p, SymbolPrimitive::Text { text, .. } if text == "Z0"))
    );
}

#[test]
fn json_round_trip_is_byte_identical() {
    let lib = SymbolLibrary::builtin();
    let limits = ResourceLimits::default();
    let mut docs: Vec<SymbolDoc> = lib
        .list_ids()
        .into_iter()
        .map(|id| lib.get(id).expect("id").clone())
        .collect();
    docs.extend((1..=8).map(build_snp_nport));
    let ring = read_rschem_file(&fixture("ring_osc"), &limits).expect("ring_osc");
    docs.push(build_subsheet_symbol("inv", &ring.subsheets["inv"]));
    for doc in docs {
        let json = to_canonical_rsym_json(&doc).expect("serialize");
        let parsed = parse_rsym_str(&json, &limits, false).expect("parse");
        assert_eq!(parsed, doc, "{}: structural round-trip", doc.id);
        let again = to_canonical_rsym_json(&parsed).expect("reserialize");
        assert_eq!(again, json, "{}: byte-identical round-trip", doc.id);
        let compact = serde_json::to_string(&doc).expect("compact");
        let reparsed: SymbolDoc = serde_json::from_str(&compact).expect("compact parse");
        assert_eq!(
            serde_json::to_string(&reparsed).expect("compact again"),
            compact
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Golden fixture resolution & geometric connectivity
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Pt(i64, i64),
    Name(String),
}

fn node(p: PointI64) -> Node {
    Node::Pt(p.x, p.y)
}

#[derive(Debug, Default)]
struct Dsu {
    parent: BTreeMap<Node, Node>,
}

impl Dsu {
    fn find(&mut self, n: &Node) -> Node {
        let mut cur = n.clone();
        loop {
            let parent = self
                .parent
                .entry(cur.clone())
                .or_insert_with(|| cur.clone())
                .clone();
            if parent == cur {
                return cur;
            }
            cur = parent;
        }
    }

    fn union(&mut self, a: &Node, b: &Node) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.parent.insert(ra, rb);
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    sheets: usize,
    instances: usize,
    pins: usize,
}

/// Resolve every instance and check that each transformed world pin lands on the fixture's
/// wires/labels/ports and joins exactly the net named in `pin_nets` (no opens, no shorts).
fn check_sheet(lib: &SymbolLibrary, db: &SchematicDb, path: &str, stats: &mut Stats) {
    let mut dsu = Dsu::default();
    let mut touched: BTreeMap<Node, usize> = BTreeMap::new();
    let mut hints: Vec<(Node, String)> = Vec::new();
    let mut names: Vec<Node> = Vec::new();
    for (_, w) in db.wires.iter() {
        dsu.union(&node(w.p0), &node(w.p1));
        for p in [w.p0, w.p1] {
            *touched.entry(node(p)).or_default() += 1;
        }
        if let Some(h) = &w.net_hint {
            hints.push((node(w.p0), h.clone()));
        }
    }
    let named = db
        .labels
        .iter()
        .map(|(_, l)| (l.pos, l.name.clone()))
        .chain(db.ports.iter().map(|(_, p)| (p.pos, p.name.clone())));
    for (pos, name) in named {
        let n = Node::Name(name);
        dsu.union(&node(pos), &n);
        *touched.entry(node(pos)).or_default() += 1;
        names.push(n);
    }

    let mut pins = Vec::new();
    let mut pins_at: BTreeMap<Node, usize> = BTreeMap::new();
    for (_, inst) in db.instances.iter() {
        let doc = lib.resolve_instance(db, inst).unwrap_or_else(|| {
            panic!(
                "{path}/{}: unresolved symbol `{}`",
                inst.refdes, inst.symbol
            )
        });
        assert!(
            SymbolLibrary::resolve_variant(&doc, inst.variant.as_deref()).is_some(),
            "{path}/{}: no variant",
            inst.refdes
        );
        if !inst.symbol.starts_with("sheet:") {
            for key in inst.params.keys() {
                assert!(
                    doc.params.iter().any(|p| &p.key == key),
                    "{path}/{}: param `{key}` missing from `{}` schema",
                    inst.refdes,
                    doc.id
                );
            }
        }
        let world = lib.instance_pins_world(db, inst).expect("world pins");
        let got: BTreeSet<&str> = world.iter().map(|(n, _, _)| n.as_str()).collect();
        let want: BTreeSet<&str> = inst.pin_nets.keys().map(String::as_str).collect();
        assert_eq!(got, want, "{path}/{}: pin set vs pin_nets", inst.refdes);
        let bbox = lib
            .instance_body_bbox_world(db, inst)
            .expect("bbox")
            .expect("resolved bbox");
        for (name, pos, _) in world {
            if !inst.symbol.starts_with("sheet:") {
                assert!(
                    bbox.contains_point(pos),
                    "{path}/{}.{name}: pin outside body",
                    inst.refdes
                );
            }
            *pins_at.entry(node(pos)).or_default() += 1;
            let net = inst.pin_nets[&name].clone();
            pins.push((format!("{}.{name}", inst.refdes), pos, net));
        }
    }

    let mut root_names: BTreeMap<Node, BTreeSet<String>> = BTreeMap::new();
    for n in &names {
        if let Node::Name(s) = n {
            root_names.entry(dsu.find(n)).or_default().insert(s.clone());
        }
    }
    let mut root_hints: BTreeMap<Node, BTreeSet<String>> = BTreeMap::new();
    for (n, h) in &hints {
        root_hints.entry(dsu.find(n)).or_default().insert(h.clone());
    }

    let mut net_roots: BTreeMap<String, BTreeSet<Node>> = BTreeMap::new();
    let mut root_nets: BTreeMap<Node, BTreeSet<String>> = BTreeMap::new();
    for (pin, pos, net) in &pins {
        let at = node(*pos);
        assert!(
            touched.get(&at).copied().unwrap_or(0) > 0 || pins_at[&at] >= 2,
            "{path}/{pin}: world pin {pos:?} touches no wire/label/port/pin"
        );
        let root = dsu.find(&at);
        if let Some(derived) = root_names.get(&root).or_else(|| root_hints.get(&root)) {
            assert!(
                derived.len() == 1 && derived.contains(net),
                "{path}/{pin}: geometric net {derived:?} != pin_nets `{net}`"
            );
        }
        net_roots
            .entry(net.clone())
            .or_default()
            .insert(root.clone());
        root_nets.entry(root).or_default().insert(net.clone());
    }
    for (net, roots) in &net_roots {
        assert_eq!(
            roots.len(),
            1,
            "{path}: net `{net}` is open ({} islands)",
            roots.len()
        );
    }
    for nets in root_nets.values() {
        assert_eq!(nets.len(), 1, "{path}: short between {nets:?}");
    }

    stats.sheets += 1;
    stats.instances += db.instances.len();
    stats.pins += pins.len();
    for (name, sub) in &db.subsheets {
        check_sheet(lib, sub, &format!("{path}/{name}"), stats);
    }
}

#[test]
fn golden_fixtures_resolve_and_connect() {
    let lib = SymbolLibrary::builtin();
    let limits = ResourceLimits::default();
    let mut total = Stats::default();
    for name in FIXTURES {
        let db = read_rschem_file(&fixture(name), &limits).expect(name);
        let mut stats = Stats::default();
        check_sheet(&lib, &db, name, &mut stats);
        assert!(
            stats.instances > 0 && stats.pins > 0,
            "{name}: empty fixture"
        );
        eprintln!(
            "{name}: {} sheet(s), {} instances, {} pins resolved and connected",
            stats.sheets, stats.instances, stats.pins
        );
        total.sheets += stats.sheets;
        total.instances += stats.instances;
        total.pins += stats.pins;
    }
    eprintln!(
        "TOTAL: {} sheets, {} instances, {} world pins verified",
        total.sheets, total.instances, total.pins
    );
}

#[test]
fn ring_osc_subsheet_ports_align() {
    let limits = ResourceLimits::default();
    let lib = SymbolLibrary::builtin();
    let db = read_rschem_file(&fixture("ring_osc"), &limits).expect("ring_osc");
    let sym = build_subsheet_symbol("inv", &db.subsheets["inv"]);
    let pins: BTreeMap<&str, PointI64> =
        sym.pins.iter().map(|p| (p.name.as_str(), p.pos)).collect();
    let want: BTreeMap<&str, PointI64> = [
        ("in", grid(-3, 0)),
        ("out", grid(3, 0)),
        ("vdd", grid(0, 3)),
        ("vss", grid(0, -3)),
    ]
    .into_iter()
    .collect();
    assert_eq!(pins, want);
    assert_eq!(sym.variants["default"].body_bbox, rect_g(-2, -2, 2, 2));
    for (_, inst) in db.instances.iter() {
        if inst.symbol == "sheet:inv" {
            assert_eq!(
                lib.resolve_instance(&db, inst).expect("inv").id,
                "sheet:inv"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// External pack loading & attribution enforcement
// ---------------------------------------------------------------------------------------------

const FULL_ATTRIBUTION: &str = r#"
[attribution]
source_repo = "https://example.org/ext-ok-symbols"
license_spdx = "MIT"
copyright = "2026 Example Symbol Authors"
attribution_text = "Example symbols, used under the MIT license."
"#;

fn manifest(name: &str, attribution: &str) -> String {
    format!(
        "schema = \"rustschem.symbolpack.v1\"\nname = \"{name}\"\nversion = \"0.1.0\"\n{attribution}"
    )
}

fn external_rsym(id: &str) -> String {
    let lib = SymbolLibrary::builtin();
    let mut doc = lib.get("analog_basic:diode").expect("diode").clone();
    doc.id = id.to_owned();
    doc.category = "external/diodes".to_owned();
    to_canonical_rsym_json(&doc).expect("serialize")
}

fn write_pack(dir: &Path, manifest: Option<&str>, files: &[(&str, String)]) {
    fs::create_dir_all(dir).expect("mkdir");
    if let Some(m) = manifest {
        fs::write(dir.join("pack.toml"), m).expect("write manifest");
    }
    for (name, body) in files {
        fs::write(dir.join(name), body).expect("write rsym");
    }
}

#[test]
fn external_pack_with_full_attribution_loads() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("ext_ok");
    write_pack(
        &dir,
        Some(&manifest("ext_ok", FULL_ATTRIBUTION)),
        &[
            ("a_diode.rsym", external_rsym("ext_ok:diode")),
            ("b_diode2.rsym", external_rsym("ext_ok:diode2")),
            ("README.txt", "not a symbol".to_owned()),
        ],
    );
    let mut lib = SymbolLibrary::builtin();
    let before = lib.len();
    let added = lib
        .load_external_pack(&dir, &ResourceLimits::default())
        .expect("attributed pack loads");
    assert_eq!(added, 2);
    assert_eq!(lib.len(), before + 2);
    assert_eq!(lib.attributions().len(), 1);
    let meta = &lib.attributions()[0];
    assert_eq!(meta.license_spdx, "MIT");
    assert_eq!(meta.source_repo, "https://example.org/ext-ok-symbols");
    assert!(!meta.is_builtin_clean_room);
    let doc = lib.get("ext_ok:diode").expect("registered");
    assert_eq!(
        doc.attribution.as_ref(),
        Some(meta),
        "symbol inherits pack attribution"
    );

    // Re-loading the same pack collides with the now-registered ids and changes nothing.
    let code = err_code(lib.load_external_pack(&dir, &ResourceLimits::default()));
    assert_eq!(code, "RSCHEM_INVALID_OP");
    assert_eq!(lib.len(), before + 2);
}

#[test]
fn external_pack_without_complete_attribution_is_rejected() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let limits = ResourceLimits::default();
    let blank = FULL_ATTRIBUTION.replace("2026 Example Symbol Authors", "   ");
    let partial = FULL_ATTRIBUTION.replace("license_spdx = \"MIT\"\n", "");
    let cases: Vec<(&str, Option<String>)> = vec![
        ("no_manifest", None),
        ("no_table", Some(manifest("no_table", ""))),
        (
            "empty_table",
            Some(manifest("empty_table", "[attribution]\n")),
        ),
        ("blank_field", Some(manifest("blank_field", &blank))),
        ("partial_table", Some(manifest("partial_table", &partial))),
    ];
    for (name, m) in cases {
        let dir = tmp.path().join(name);
        write_pack(
            &dir,
            m.as_deref(),
            &[("d.rsym", external_rsym(&format!("{name}:d")))],
        );
        let mut lib = SymbolLibrary::builtin();
        let before = lib.len();
        let code = err_code(lib.load_external_pack(&dir, &limits));
        assert_eq!(code, "RSCHEM_MISSING_ATTRIBUTION", "{name}");
        assert_eq!(
            lib.len(),
            before,
            "{name}: failed load must not register symbols"
        );
        assert!(lib.attributions().is_empty(), "{name}");
    }

    // A symbol-level attribution must itself be complete even inside an attributed pack.
    let mut doc: SymbolDoc = serde_json::from_str(&external_rsym("sym_partial:d")).expect("json");
    doc.attribution = Some(rustschem_core::AttributionMeta {
        source_repo: "https://example.org/x".to_owned(),
        license_spdx: "CC0-1.0".to_owned(),
        copyright: String::new(),
        attribution_text: "x".to_owned(),
        is_builtin_clean_room: false,
    });
    let dir = tmp.path().join("sym_partial");
    write_pack(
        &dir,
        Some(&manifest("sym_partial", FULL_ATTRIBUTION)),
        &[("d.rsym", to_canonical_rsym_json(&doc).expect("json"))],
    );
    let mut lib = SymbolLibrary::builtin();
    let code = err_code(lib.load_external_pack(&dir, &limits));
    assert_eq!(code, "RSCHEM_MISSING_ATTRIBUTION");
}

#[test]
fn hostile_missing_attribution_rsym_is_rejected() {
    let limits = ResourceLimits::default();
    let hostile = module_root().join("fixtures/hostile/missing_attribution.rsym");
    assert_eq!(
        err_code(read_rsym_file(&hostile, &limits, true)),
        "RSCHEM_MISSING_ATTRIBUTION"
    );
    let doc = read_rsym_file(&hostile, &limits, false).expect("parses as non-external");
    assert!(doc.attribution.is_none());
    assert_eq!(
        err_code(validate_symbol(&doc, true)),
        "RSCHEM_MISSING_ATTRIBUTION"
    );
    let mut lib = SymbolLibrary::builtin();
    let before = lib.len();
    assert_eq!(
        err_code(lib.register_external_symbol(doc)),
        "RSCHEM_MISSING_ATTRIBUTION"
    );
    assert_eq!(lib.len(), before);

    // The same file inside a pack whose manifest lacks attribution is rejected as a whole.
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("ext_unattributed");
    let body = fs::read_to_string(&hostile).expect("read hostile");
    write_pack(
        &dir,
        Some(&manifest("ext_unattributed", "")),
        &[("missing_attribution.rsym", body)],
    );
    assert_eq!(
        err_code(lib.load_external_pack(&dir, &limits)),
        "RSCHEM_MISSING_ATTRIBUTION"
    );
    assert_eq!(lib.len(), before);
    assert!(lib.get("ext_unattributed:schottky").is_none());
}

#[test]
fn external_pack_rejects_malformed_manifests_and_reserved_ids() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let limits = ResourceLimits::default();
    let mut lib = SymbolLibrary::builtin();

    let unknown = tmp.path().join("unknown_key");
    write_pack(
        &unknown,
        Some(&format!(
            "{}\nlicense_url = \"x\"\n",
            manifest("unknown_key", FULL_ATTRIBUTION)
        )),
        &[],
    );
    assert_eq!(
        err_code(lib.load_external_pack(&unknown, &limits)),
        "RSCHEM_INVALID_OP"
    );

    let bad_schema = tmp.path().join("bad_schema");
    write_pack(
        &bad_schema,
        Some(&manifest("bad_schema", FULL_ATTRIBUTION).replace("symbolpack.v1", "symbolpack.v9")),
        &[],
    );
    assert_eq!(
        err_code(lib.load_external_pack(&bad_schema, &limits)),
        "RSCHEM_UNSUPPORTED_SCHEMA"
    );

    for (name, id) in [("shadow", "analog_basic:res"), ("reserved", "sheet:inv")] {
        let dir = tmp.path().join(name);
        write_pack(
            &dir,
            Some(&manifest(name, FULL_ATTRIBUTION)),
            &[("x.rsym", external_rsym(id))],
        );
        let before = lib.get("analog_basic:res").cloned();
        assert_eq!(
            err_code(lib.load_external_pack(&dir, &limits)),
            "RSCHEM_INVALID_OP"
        );
        assert_eq!(
            lib.get("analog_basic:res").cloned(),
            before,
            "built-ins are never shadowed"
        );
    }

    let tiny = ResourceLimits {
        max_file_bytes: 64,
        ..ResourceLimits::default()
    };
    let big = tmp.path().join("big");
    write_pack(&big, Some(&manifest("big", FULL_ATTRIBUTION)), &[]);
    assert_eq!(
        err_code(lib.load_external_pack(&big, &tiny)),
        "RSCHEM_RESOURCE_LIMIT"
    );
    assert!(lib.attributions().is_empty());
}
