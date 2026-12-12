// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room 3-PDK device presets: `ihp:*` (IHP SG13G2), `sky130:*` (SkyWater SKY130A), and
//! `gf180:*` (GF180MCU D). Artwork reuses the Razavi glyphs from [`crate::analog_basic`]; only
//! pin geometry, parameter schemas, and PDK model names are device-specific.

use rustschem_core::{PinDirection, StrokeRole, SymbolDoc, SymbolPrimitive};

use crate::analog_basic::{
    MOS_BBOX, Mos, TWO_TERM_BBOX, bjt_art, cap_mim_art, ind_art, mos_4t_variant_set, mos_pins,
    res_iec_art, res_us_art,
};
use crate::art::{BADGE_PT, SymbolBuilder, line, text};

use PinDirection::{Input, Passive};

const IHP: &str = "ihp-sg13g2";
const SKY130: &str = "sky130A";
const GF180: &str = "gf180mcuD";

/// Build every PDK preset symbol.
#[must_use]
pub fn symbols() -> Vec<SymbolDoc> {
    let mut v = ihp();
    v.extend(sky130());
    v.extend(gf180());
    v
}

/// PDK MOS geometry + per-PDK multiplier key (`ng`/`nf`, `m`/`mult`).
struct MosSpec<'a> {
    pdk: &'a str,
    pack: &'a str,
    name: &'a str,
    model: &'a str,
    display: &'a str,
    pol: Mos,
    w: &'a str,
    l: &'a str,
    unit: &'a str,
    fingers: &'a str,
    mult: &'a str,
    hv: bool,
}

fn pdk_mos(s: &MosSpec<'_>) -> SymbolDoc {
    let id = format!("{}:{}", s.pack, s.name);
    let mut b = SymbolBuilder::new(&id, &format!("pdk/{}", s.pdk), s.display, "M").pdk(s.pdk);
    for (variant, mut art) in mos_4t_variant_set(s.pol) {
        if s.hv {
            art.push(text((-140, -80), "HV", BADGE_PT, StrokeRole::TextParam));
        }
        b = b.variant(variant, MOS_BBOX, art);
    }
    let (f, m, model) = (s.fingers, s.mult, s.model);
    mos_pins(b, s.pol, true)
        .param("w", s.w, Some(s.unit), "Gate width (total)")
        .param("l", s.l, Some(s.unit), "Gate length")
        .param(f, "1", None, "Number of gate fingers")
        .param(m, "1", None, "Parallel multiplier")
        .netlist(
            &format!("X{{refdes}} {{D}} {{G}} {{S}} {{B}} {model} w={{w}} l={{l}} {f}={{{f}}} {m}={{{m}}}"),
            &format!("{{refdes}} ({{D}} {{G}} {{S}} {{B}}) {model} w={{w}} l={{l}} {f}={{{f}}} {m}={{{m}}}"),
            &format!("{{refdes}} {{D}} {{G}} {{S}} {{B}} {model} W={{w}} L={{l}} {f}={{{f}}} m={{{m}}}"),
        )
        .build()
}

/// Two-terminal PDK passive (`P(0,2)` / `N(0,-2)`) instantiated as a PDK subcircuit.
fn pdk_two_term(
    id: &str,
    pdk: &str,
    display: &str,
    prefix: &str,
    variants: Vec<(&str, Vec<SymbolPrimitive>)>,
) -> SymbolBuilder {
    let mut b = SymbolBuilder::new(id, &format!("pdk/{pdk}"), display, prefix).pdk(pdk);
    for (name, art) in variants {
        b = b.variant(name, TWO_TERM_BBOX, art);
    }
    b.pin("P", 0, 2, Passive).pin("N", 0, -2, Passive)
}

fn sized_netlist(b: SymbolBuilder, pins: &str, model: &str, extra: &str) -> SymbolBuilder {
    let spice_pins = pins
        .split_whitespace()
        .map(|p| format!("{{{p}}}"))
        .collect::<Vec<_>>()
        .join(" ");
    b.netlist(
        &format!("X{{refdes}} {spice_pins} {model} {extra}"),
        &format!("{{refdes}} ({spice_pins}) {model} {extra}"),
        &format!("X{{refdes}} {spice_pins} {model} {extra}"),
    )
}

fn ihp() -> Vec<SymbolDoc> {
    let mos = |name: &str, display: &str, pol: Mos, w: &str, l: &str, hv: bool| {
        pdk_mos(&MosSpec {
            pdk: IHP,
            pack: "ihp",
            name,
            model: name,
            display,
            pol,
            w,
            l,
            unit: "m",
            fingers: "ng",
            mult: "m",
            hv,
        })
    };
    let res = |name: &str, display: &str, w: &str, l: &str| {
        let b = pdk_two_term(
            &format!("ihp:{name}"),
            IHP,
            display,
            "R",
            vec![("us", res_us_art()), ("iec", res_iec_art())],
        )
        .param("w", w, Some("m"), "Resistor width")
        .param("l", l, Some("m"), "Resistor length")
        .param("m", "1", None, "Parallel multiplier");
        sized_netlist(b, "P N", name, "w={w} l={l} m={m}").build()
    };
    let cap = |name: &str, model: &str, display: &str, wl: &str| {
        let b = pdk_two_term(
            &format!("ihp:{name}"),
            IHP,
            display,
            "C",
            vec![("mim", cap_mim_art())],
        )
        .param("w", wl, Some("m"), "MIM plate width")
        .param("l", wl, Some("m"), "MIM plate length")
        .param("m", "1", None, "Parallel multiplier");
        sized_netlist(b, "P N", model, "w={w} l={l} m={m}").build()
    };
    let ind = |name: &str, display: &str, center_tap: bool| {
        let mut art = ind_art();
        if center_tap {
            art.push(line((0, 0), (-100, 0), StrokeRole::Device));
        }
        let mut b = pdk_two_term(
            &format!("ihp:{name}"),
            IHP,
            display,
            "L",
            vec![("default", art)],
        );
        if center_tap {
            b = b.pin("CT", -1, 0, Passive);
        }
        let b = b
            .param("w", "2u", Some("m"), "Trace width")
            .param("s", "2.1u", Some("m"), "Trace spacing")
            .param("d", "25.35u", Some("m"), "Inner diameter")
            .param("nr_r", "1", None, "Number of turns");
        let pins = if center_tap { "P N CT" } else { "P N" };
        sized_netlist(b, pins, name, "w={w} s={s} d={d} nr_r={nr_r}").build()
    };
    let npn = SymbolBuilder::new("ihp:npn13G2", "pdk/ihp-sg13g2", "SiGe HBT npn13G2", "Q")
        .pdk(IHP)
        .variant("default", MOS_BBOX, bjt_art(true))
        .pin("C", 1, 2, Passive)
        .pin("B", -2, 0, Input)
        .pin("E", 1, -2, Passive)
        .param("Nx", "1", None, "Number of emitters")
        .param("m", "1", None, "Parallel multiplier");
    vec![
        mos(
            "sg13_lv_nmos",
            "IHP SG13G2 LV NMOS",
            Mos::N,
            "0.15u",
            "0.13u",
            false,
        ),
        mos(
            "sg13_lv_pmos",
            "IHP SG13G2 LV PMOS",
            Mos::P,
            "0.15u",
            "0.13u",
            false,
        ),
        mos(
            "sg13_hv_nmos",
            "IHP SG13G2 HV NMOS",
            Mos::N,
            "0.6u",
            "0.45u",
            true,
        ),
        mos(
            "sg13_hv_pmos",
            "IHP SG13G2 HV PMOS",
            Mos::P,
            "0.6u",
            "0.4u",
            true,
        ),
        sized_netlist(npn, "C B E", "npn13G2", "Nx={Nx} m={m}").build(),
        res(
            "rhigh",
            "IHP SG13G2 high-resistance poly resistor",
            "0.5u",
            "0.96u",
        ),
        res("rppd", "IHP SG13G2 p+ poly resistor", "0.5u", "0.5u"),
        cap("cmim", "cap_cmim", "IHP SG13G2 MIM capacitor", "5u"),
        cap("rfcmim", "cap_rfcmim", "IHP SG13G2 RF MIM capacitor", "7u"),
        ind("inductor2", "IHP SG13G2 2-terminal inductor", false),
        ind("inductor3", "IHP SG13G2 center-tapped inductor", true),
    ]
}

fn sky130() -> Vec<SymbolDoc> {
    let mos = |name: &str, display: &str, pol: Mos| {
        pdk_mos(&MosSpec {
            pdk: SKY130,
            pack: "sky130",
            name,
            model: &format!("sky130_fd_pr__{name}"),
            display,
            pol,
            w: "1",
            l: "0.15",
            unit: "um",
            fingers: "nf",
            mult: "mult",
            hv: false,
        })
    };
    let mut res_us = res_us_art();
    res_us.push(line((-100, 0), (-60, 0), StrokeRole::Auxiliary));
    let mut res_iec = res_iec_art();
    res_iec.push(line((-100, 0), (-50, 0), StrokeRole::Auxiliary));
    let res = pdk_two_term(
        "sky130:res_high_po",
        SKY130,
        "SKY130 high-sheet-resistance poly resistor",
        "R",
        vec![("us", res_us), ("iec", res_iec)],
    )
    .bulk_pin("B", -1, 0)
    .param("w", "0.35", Some("um"), "Resistor width")
    .param("l", "5", Some("um"), "Resistor length")
    .param("mult", "1", None, "Parallel multiplier");
    let cap = pdk_two_term(
        "sky130:cap_mim_m3",
        SKY130,
        "SKY130 MIM capacitor (metal 3)",
        "C",
        vec![("mim", cap_mim_art())],
    )
    .param("w", "2", Some("um"), "MIM plate width")
    .param("l", "2", Some("um"), "MIM plate length")
    .param("mf", "1", None, "Multiplication factor");
    vec![
        mos("nfet_01v8", "SKY130 1.8 V NFET", Mos::N),
        mos("pfet_01v8", "SKY130 1.8 V PFET", Mos::P),
        sized_netlist(
            res,
            "P N B",
            "sky130_fd_pr__res_high_po",
            "w={w} l={l} mult={mult}",
        )
        .build(),
        sized_netlist(
            cap,
            "P N",
            "sky130_fd_pr__cap_mim_m3_1",
            "W={w} L={l} MF={mf}",
        )
        .build(),
    ]
}

fn gf180() -> Vec<SymbolDoc> {
    let mos = |name: &str, display: &str, pol: Mos| {
        pdk_mos(&MosSpec {
            pdk: GF180,
            pack: "gf180",
            name,
            model: name,
            display,
            pol,
            w: "0.22u",
            l: "0.28u",
            unit: "m",
            fingers: "nf",
            mult: "m",
            hv: false,
        })
    };
    vec![
        mos("nfet_03v3", "GF180MCU 3.3 V NFET", Mos::N),
        mos("pfet_03v3", "GF180MCU 3.3 V PFET", Mos::P),
    ]
}
