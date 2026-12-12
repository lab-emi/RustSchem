// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `rf_ems:*` — clean-room RF ports, transmission structures, and EM-backed (`RustEMS`) device
//! symbols, plus the dynamic N-port Touchstone block (`rf_ems:snp_nport`).
//!
//! EM-backed symbols draw their base glyph with an `em_accent` outline and `P1…PN` port indices;
//! the renderer adds the `EM` corner badge and cache-status dot when an instance has `em_block`.

use std::collections::BTreeMap;

use rustschem_core::{
    GRID_STEP_MGU, ParamSchema, PinDirection, PointI64, RectI64, SYMBOL_SCHEMA_V1, StrokeRole,
    SymbolDoc, SymbolPinDef, SymbolPrimitive, SymbolVariant,
};

use crate::analog_basic::{TWO_TERM_BBOX, ind_art, source_ring, xfmr_art};
use crate::art::{
    BADGE_PT, CDL_IDEAL, PRIMARY_PT, SymbolBuilder, arc, bbox, dashed, line, polyline, rect, text,
    tilde,
};

use PinDirection::{InOut, Passive};
use StrokeRole::{Auxiliary, ChannelHeavy, Device, EmAccent};

/// Build every static `rf_ems:*` symbol (including the default 2-port `snp_nport`).
#[must_use]
pub fn symbols() -> Vec<SymbolDoc> {
    vec![
        rf_port(),
        tline(),
        balun(),
        coupler(),
        em_spiral_ind(),
        em_xfmr(),
        em_bondwire(),
        em_pcb_block(),
        build_snp_nport(2),
    ]
}

fn idx(pos: (i64, i64), label: &str) -> SymbolPrimitive {
    text(pos, label, BADGE_PT, EmAccent)
}

/// Leads from the `[-2,2]×[-2,2]` block edge to pins at `x = ±3G` and the `REF(0,-3)` pin.
fn block_leads(left: &[i64], right: &[i64]) -> Vec<SymbolPrimitive> {
    let mut v: Vec<_> = left
        .iter()
        .map(|&y| line((-300, y), (-200, y), Device))
        .chain(right.iter().map(|&y| line((200, y), (300, y), Device)))
        .collect();
    v.push(line((0, -200), (0, -300), Device));
    v
}

const BLOCK_BBOX: RectI64 = bbox((-300, -300), (300, 200));

fn rf_port() -> SymbolDoc {
    let mut art = source_ring();
    art.extend(tilde((0, 28), 14));
    art.push(text((0, -32), "Z0", BADGE_PT, StrokeRole::TextParam));
    SymbolBuilder::new(
        "rf_ems:rf_port",
        "rf_ems/port",
        "RF port (Z0 reference)",
        "P",
    )
    .variant("default", TWO_TERM_BBOX, art)
    .pin("P", 0, 2, Passive)
    .pin("N", 0, -2, Passive)
    .param("num", "1", None, "S-parameter port number")
    .param("z0", "50", Some("Ω"), "Reference impedance Z0")
    .hidden("freq", "1G", Some("Hz"), "Large-signal drive frequency")
    .hidden(
        "pwr_dbm",
        "-30",
        Some("dBm"),
        "Large-signal available power",
    )
    .netlist(
        "V{refdes} {P} {N} DC 0 AC 1 portnum {num} z0 {z0}",
        "{refdes} ({P} {N}) port num={num} r={z0} type=sine freq={freq} dbm={pwr_dbm}",
        CDL_IDEAL,
    )
    .build()
}

fn tline() -> SymbolDoc {
    let art = vec![
        rect((-200, 60), (200, 140), false, Device),
        line((-300, 100), (-200, 100), Device),
        line((200, 100), (300, 100), Device),
        dashed((-200, -100), (200, -100), Auxiliary),
        line((-300, -100), (-200, -100), Device),
        line((200, -100), (300, -100), Device),
        text((0, 20), "Z0, TD", BADGE_PT, StrokeRole::TextParam),
    ];
    SymbolBuilder::new(
        "rf_ems:tline",
        "rf_ems/passive",
        "Lossless transmission line",
        "T",
    )
    .variant("default", bbox((-300, -200), (300, 200)), art)
    .pin("P1", -3, 1, Passive)
    .pin("N1", -3, -1, Passive)
    .pin("P2", 3, 1, Passive)
    .pin("N2", 3, -1, Passive)
    .param("z0", "50", Some("Ω"), "Characteristic impedance")
    .param("td", "10p", Some("s"), "Transmission delay")
    .netlist(
        "{refdes} {P1} {N1} {P2} {N2} Z0={z0} TD={td}",
        "{refdes} ({P1} {N1} {P2} {N2}) tline z0={z0} td={td}",
        CDL_IDEAL,
    )
    .build()
}

fn balun() -> SymbolDoc {
    let mut art = vec![rect((-200, -200), (200, 200), false, Device)];
    art.extend(
        [25, -25]
            .into_iter()
            .map(|cy| arc((-60, cy), 25, -90.0, 180.0, Device)),
    );
    art.extend(
        [25, -25]
            .into_iter()
            .map(|cy| arc((60, cy), 25, 90.0, 180.0, Device)),
    );
    art.extend([
        polyline(&[(-200, 0), (-130, 0), (-130, 50), (-60, 50)], Device),
        polyline(&[(-60, -50), (-60, -120), (0, -120), (0, -200)], Device),
        polyline(&[(60, 50), (130, 50), (130, 100), (200, 100)], Device),
        polyline(&[(60, -50), (130, -50), (130, -100), (200, -100)], Device),
    ]);
    art.extend(block_leads(&[0], &[100, -100]));
    SymbolBuilder::new(
        "rf_ems:balun",
        "rf_ems/passive",
        "Balun (1 unbalanced : 2 balanced)",
        "X",
    )
    .variant("default", BLOCK_BBOX, art)
    .pin("P1", -3, 0, InOut)
    .pin("P2", 3, 1, InOut)
    .pin("P3", 3, -1, InOut)
    .pin("REF", 0, -3, Passive)
    .param("z0", "50", Some("Ω"), "Unbalanced reference impedance")
    .hidden(
        "model",
        "balun_ideal",
        None,
        "Subcircuit / S-parameter model",
    )
    .netlist(
        "X{refdes} {P1} {P2} {P3} {REF} {model}",
        "{refdes} ({P1} {P2} {P3} {REF}) {model}",
        "X{refdes} {P1} {P2} {P3} {REF} {model}",
    )
    .build()
}

fn coupler() -> SymbolDoc {
    let mut art = vec![
        rect((-200, -200), (200, 200), false, Device),
        polyline(
            &[
                (-200, 100),
                (-120, 100),
                (-120, 40),
                (120, 40),
                (120, 100),
                (200, 100),
            ],
            Device,
        ),
        polyline(
            &[
                (-200, -100),
                (-120, -100),
                (-120, -40),
                (120, -40),
                (120, -100),
                (200, -100),
            ],
            Device,
        ),
        line((-90, 40), (90, 40), ChannelHeavy),
        line((-90, -40), (90, -40), ChannelHeavy),
    ];
    art.extend(block_leads(&[100, -100], &[100, -100]));
    SymbolBuilder::new(
        "rf_ems:coupler",
        "rf_ems/passive",
        "Directional coupler",
        "X",
    )
    .variant("default", BLOCK_BBOX, art)
    .pin("P1", -3, 1, InOut)
    .pin("P2", 3, 1, InOut)
    .pin("P3", 3, -1, InOut)
    .pin("P4", -3, -1, InOut)
    .pin("REF", 0, -3, Passive)
    .param("cpl_db", "20", Some("dB"), "Coupling factor")
    .hidden(
        "model",
        "coupler_ideal",
        None,
        "Subcircuit / S-parameter model",
    )
    .netlist(
        "X{refdes} {P1} {P2} {P3} {P4} {REF} {model}",
        "{refdes} ({P1} {P2} {P3} {P4} {REF}) {model}",
        "X{refdes} {P1} {P2} {P3} {P4} {REF} {model}",
    )
    .build()
}

fn em_spiral_ind() -> SymbolDoc {
    let mut art = ind_art();
    art.push(rect((-60, -125), (60, 125), false, EmAccent));
    art.push(idx((62, 160), "P1"));
    art.push(idx((62, -160), "P2"));
    SymbolBuilder::new(
        "rf_ems:em_spiral_ind",
        "rf_ems/em",
        "EM-backed spiral inductor",
        "L",
    )
    .variant("default", TWO_TERM_BBOX, art)
    .pin("P1", 0, 2, Passive)
    .pin("P2", 0, -2, Passive)
    .param(
        "l_nom",
        "1n",
        Some("H"),
        "Nominal inductance before EM extraction",
    )
    .hidden(
        "model",
        "em_spiral_ind",
        None,
        "Extracted S-parameter / subcircuit model",
    )
    .netlist(
        "X{refdes} {P1} {P2} {model}",
        "{refdes} ({P1} {P2}) {model}",
        "X{refdes} {P1} {P2} {model}",
    )
    .build()
}

fn em_xfmr() -> SymbolDoc {
    let mut art = xfmr_art();
    art.push(rect((-165, -125), (165, 125), false, EmAccent));
    art.push(idx((-45, 165), "P1"));
    art.push(idx((-45, -165), "P2"));
    art.push(idx((45, 165), "P3"));
    art.push(idx((45, -165), "P4"));
    SymbolBuilder::new("rf_ems:em_xfmr", "rf_ems/em", "EM-backed transformer", "X")
        .variant("default", bbox((-200, -200), (200, 200)), art)
        .pin("P1", -1, 2, Passive)
        .pin("P2", -1, -2, Passive)
        .pin("P3", 1, 2, Passive)
        .pin("P4", 1, -2, Passive)
        .param(
            "k_nom",
            "0.8",
            None,
            "Nominal coupling before EM extraction",
        )
        .hidden(
            "model",
            "em_xfmr",
            None,
            "Extracted S-parameter / subcircuit model",
        )
        .netlist(
            "X{refdes} {P1} {P2} {P3} {P4} {model}",
            "{refdes} ({P1} {P2} {P3} {P4}) {model}",
            "X{refdes} {P1} {P2} {P3} {P4} {model}",
        )
        .build()
}

fn em_bondwire() -> SymbolDoc {
    let art = vec![
        line((0, 200), (0, 85), Device),
        rect((-15, 55), (15, 85), true, Device),
        arc((0, 0), 70, -90.0, 180.0, Device),
        rect((-15, -85), (15, -55), true, Device),
        line((0, -85), (0, -200), Device),
        rect((-45, -115), (95, 115), false, EmAccent),
        idx((-50, 160), "P1"),
        idx((-50, -160), "P2"),
    ];
    SymbolBuilder::new(
        "rf_ems:em_bondwire",
        "rf_ems/em",
        "EM-backed bond wire",
        "L",
    )
    .variant("default", TWO_TERM_BBOX, art)
    .pin("P1", 0, 2, Passive)
    .pin("P2", 0, -2, Passive)
    .param("len", "500u", Some("m"), "Bond-wire length")
    .hidden(
        "model",
        "em_bondwire",
        None,
        "Extracted S-parameter / subcircuit model",
    )
    .netlist(
        "X{refdes} {P1} {P2} {model}",
        "{refdes} ({P1} {P2}) {model}",
        "X{refdes} {P1} {P2} {model}",
    )
    .build()
}

fn em_pcb_block() -> SymbolDoc {
    let mut art = vec![
        rect((-200, -200), (200, 200), false, EmAccent),
        text((0, 30), "PCB", PRIMARY_PT, EmAccent),
        idx((-150, 100), "P1"),
        idx((-150, -100), "P2"),
        idx((150, 100), "P3"),
        idx((150, -100), "P4"),
    ];
    art.extend(block_leads(&[100, -100], &[100, -100]));
    SymbolBuilder::new(
        "rf_ems:em_pcb_block",
        "rf_ems/em",
        "EM-backed PCB block (4-port)",
        "X",
    )
    .variant("default", BLOCK_BBOX, art)
    .pin("P1", -3, 1, InOut)
    .pin("P2", -3, -1, InOut)
    .pin("P3", 3, 1, InOut)
    .pin("P4", 3, -1, InOut)
    .pin("REF", 0, -3, Passive)
    .hidden(
        "model",
        "em_pcb_block",
        None,
        "Extracted S-parameter / subcircuit model",
    )
    .netlist(
        "X{refdes} {P1} {P2} {P3} {P4} {REF} {model}",
        "{refdes} ({P1} {P2} {P3} {P4} {REF}) {model}",
        "X{refdes} {P1} {P2} {P3} {P4} {REF} {model}",
    )
    .build()
}

/// Synthesize a dynamic N-port EM/Touchstone symbol (`rf_ems:snp_nport`) with `P1..PN` + `REF`.
///
/// Templates use the `{pins}` placeholder (all pin nets in `netlist_order`).
#[must_use]
pub fn build_snp_nport(n_ports: usize) -> SymbolDoc {
    let n = n_ports.clamp(1, 32);
    let g = GRID_STEP_MGU;
    let left_count = n.div_ceil(2);
    let right_count = n - left_count;
    let half_h = ((left_count.max(right_count).max(1) as i64) * g).max(2 * g);
    let body_bbox = RectI64 {
        min_x: -2 * g,
        min_y: -half_h,
        max_x: 2 * g,
        max_y: half_h,
    };

    let mut primitives = vec![
        SymbolPrimitive::Rect {
            rect: body_bbox,
            filled: false,
            role: EmAccent,
            dashed: false,
        },
        SymbolPrimitive::Text {
            pos: PointI64::new(0, 0),
            text: format!("S{n}P"),
            size_pt: 7.5,
            role: EmAccent,
        },
    ];
    let mut pins = Vec::new();
    for i in 0..left_count {
        let y = (left_count as i64 - 1 - 2 * i as i64) * g;
        let pos = PointI64::new(-3 * g, y);
        primitives.push(SymbolPrimitive::Line {
            p0: pos,
            p1: PointI64::new(-2 * g, y),
            role: EmAccent,
            dashed: false,
        });
        pins.push(SymbolPinDef {
            name: format!("P{}", i + 1),
            pos,
            direction: InOut,
            netlist_order: i as u16,
            optional_bulk: false,
        });
    }
    for i in 0..right_count {
        let y = (right_count as i64 - 1 - 2 * i as i64) * g;
        let pos = PointI64::new(3 * g, y);
        primitives.push(SymbolPrimitive::Line {
            p0: PointI64::new(2 * g, y),
            p1: pos,
            role: EmAccent,
            dashed: false,
        });
        pins.push(SymbolPinDef {
            name: format!("P{}", left_count + i + 1),
            pos,
            direction: InOut,
            netlist_order: (left_count + i) as u16,
            optional_bulk: false,
        });
    }
    let ref_pos = PointI64::new(0, -(half_h + g));
    primitives.push(SymbolPrimitive::Line {
        p0: PointI64::new(0, -half_h),
        p1: ref_pos,
        role: Auxiliary,
        dashed: false,
    });
    pins.push(SymbolPinDef {
        name: "REF".to_owned(),
        pos: ref_pos,
        direction: PinDirection::Power,
        netlist_order: n as u16,
        optional_bulk: false,
    });

    let mut variants = BTreeMap::new();
    variants.insert(
        "default".to_owned(),
        SymbolVariant {
            body_bbox,
            primitives,
            extra_pins: Vec::new(),
        },
    );

    let param =
        |key: &str, default: String, unit: Option<&str>, desc: &str, show: bool| ParamSchema {
            key: key.to_owned(),
            default_value: default,
            unit: unit.map(str::to_owned),
            description: Some(desc.to_owned()),
            show_on_schematic: show,
        };
    let spice = "X{refdes} {pins} {model}".to_owned();
    let mut netlist_templates = BTreeMap::new();
    netlist_templates.insert("rustspice".to_owned(), spice.clone());
    netlist_templates.insert("ngspice".to_owned(), spice);
    netlist_templates.insert(
        "spectre".to_owned(),
        "{refdes} ({pins}) nport file=\"{file}\"".to_owned(),
    );
    netlist_templates.insert("cdl".to_owned(), CDL_IDEAL.to_owned());

    SymbolDoc {
        schema: SYMBOL_SCHEMA_V1.to_owned(),
        id: "rf_ems:snp_nport".to_owned(),
        category: "rf_ems".to_owned(),
        display_name: format!("{n}-Port Touchstone EM Block"),
        refdes_prefix: "Y".to_owned(),
        pdk: None,
        default_variant: "default".to_owned(),
        variants,
        pins,
        params: vec![
            param("ports", n.to_string(), None, "Number of signal ports", true),
            param(
                "file",
                format!("block.s{n}p"),
                None,
                "Touchstone file",
                true,
            ),
            param(
                "model",
                "snp_block".to_owned(),
                None,
                "Subcircuit model",
                false,
            ),
        ],
        netlist_templates,
        attribution: None,
    }
}
