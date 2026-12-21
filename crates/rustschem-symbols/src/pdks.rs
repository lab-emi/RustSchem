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
use crate::art::{BADGE_PT, SymbolBuilder, arrow, line, polyline, rect, text};

use PinDirection::{Input, Passive};
use StrokeRole::{ChannelHeavy, Device};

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
    /// `true` when the PDK ships the device as a (binned) `.model` card instantiated by a
    /// SPICE `M` element (GF180MCU `sm141064`), `false` for a `.subckt` wrapper (`X`).
    native_model: bool,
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
    let prefix = if s.native_model { "M" } else { "X" };
    mos_pins(b, s.pol, true)
        .param("w", s.w, Some(s.unit), "Gate width (total)")
        .param("l", s.l, Some(s.unit), "Gate length")
        .param(f, "1", None, "Number of gate fingers")
        .param(m, "1", None, "Parallel multiplier")
        .netlist(
            &format!("{prefix}{{refdes}} {{D}} {{G}} {{S}} {{B}} {model} w={{w}} l={{l}} {f}={{{f}}} {m}={{{m}}}"),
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
    sized_netlist_cdl(b, pins, pins, model, extra)
}

/// Like [`sized_netlist`] but with a distinct CDL terminal list: the foundry simulation
/// subcircuit has an extra substrate terminal (`bn`) that LVS netlists do not carry.
fn sized_netlist_cdl(
    b: SymbolBuilder,
    pins: &str,
    cdl_pins: &str,
    model: &str,
    extra: &str,
) -> SymbolBuilder {
    let placeholders = |pins: &str| {
        pins.split_whitespace()
            .map(|p| format!("{{{p}}}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let (spice_pins, cdl_pins) = (placeholders(pins), placeholders(cdl_pins));
    b.netlist(
        &format!("X{{refdes}} {spice_pins} {model} {extra}"),
        &format!("{{refdes}} ({spice_pins}) {model} {extra}"),
        &format!("X{{refdes}} {cdl_pins} {model} {extra}"),
    )
}

/// Short auxiliary lead from the body to a left-hand substrate pin at `(-1, 0)`.
fn with_left_substrate_lead(mut art: Vec<SymbolPrimitive>, inner_x: i64) -> Vec<SymbolPrimitive> {
    art.push(line((-100, 0), (inner_x, 0), StrokeRole::Auxiliary));
    art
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
            native_model: false,
        })
    };
    // IHP `resistors_mod.lib`: `.subckt rhigh 1 2 bn` / `.subckt rppd 1 2 bn` (substrate `bn`).
    let res = |name: &str, display: &str, w: &str, l: &str| {
        let b = pdk_two_term(
            &format!("ihp:{name}"),
            IHP,
            display,
            "R",
            vec![
                ("us", with_left_substrate_lead(res_us_art(), -60)),
                ("iec", with_left_substrate_lead(res_iec_art(), -50)),
            ],
        )
        .bulk_pin("BN", -1, 0)
        .param("w", w, Some("m"), "Resistor width")
        .param("l", l, Some("m"), "Resistor length")
        .param("m", "1", None, "Parallel multiplier");
        sized_netlist_cdl(b, "P N BN", "P N", name, "w={w} l={l} m={m}").build()
    };
    // IHP `capacitors_mod.lib`: `.subckt cap_cmim PLUS MINUS` (parameters `w`, `l` only, no
    // `m`) and `.subckt cap_rfcmim PLUS MINUS bn` (substrate `bn`).
    let cap = |name: &str, model: &str, display: &str, wl: &str, substrate: bool| {
        let art = if substrate {
            with_left_substrate_lead(cap_mim_art(), -60)
        } else {
            cap_mim_art()
        };
        let mut b = pdk_two_term(
            &format!("ihp:{name}"),
            IHP,
            display,
            "C",
            vec![("mim", art)],
        );
        if substrate {
            b = b.bulk_pin("BN", -1, 0);
        }
        let b = b.param("w", wl, Some("m"), "MIM plate width").param(
            "l",
            wl,
            Some("m"),
            "MIM plate length",
        );
        let pins = if substrate { "P N BN" } else { "P N" };
        sized_netlist_cdl(b, pins, "P N", model, "w={w} l={l}").build()
    };
    let ind = |name: &str, display: &str, center_tap: bool| {
        let mut art = ind_art();
        if center_tap {
            art.push(line((0, 0), (-100, 0), Device));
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
    // IHP `sg13g2_hbt_mod.lib`: `.subckt npn13G2 c b e bn`, `npn13G2l` / `npn13G2v` (same
    // terminals) and the self-heating `<model>_5t c b e bn t` forms. Devices scale with `Nx`
    // (emitter count); `m` is the instance multiplier. `npn13G2l` / `npn13G2v` also scale with
    // the emitter length `le` (the `npn13G2` card has a fixed emitter, so `le`/`we` are not
    // emitted for it). CDL keeps the 3-terminal `C B E` form that RustRCX extracts and RustLVS
    // compares (the substrate `bn` and thermal `t` nodes have no layout terminal).
    let hbt = |model: &str, display: &str, sized: bool| {
        let mut art = bjt_art(true);
        art.push(polyline(
            &[(-100, -200), (-100, -130), (-40, -130)],
            StrokeRole::Auxiliary,
        ));
        let mut art_5t = art.clone();
        art_5t.push(line((130, 0), (200, 0), StrokeRole::Auxiliary));
        art_5t.push(text((160, 35), "T", BADGE_PT, StrokeRole::TextParam));
        let mut b = SymbolBuilder::new(&format!("ihp:{model}"), "pdk/ihp-sg13g2", display, "Q")
            .pdk(IHP)
            .variant("default", MOS_BBOX, art)
            .variant("5t", MOS_BBOX, art_5t)
            .pin("C", 1, 2, Passive)
            .pin("B", -2, 0, Input)
            .pin("E", 1, -2, Passive)
            .bulk_pin("BN", -1, -2)
            .variant_pin("5t", "DT", 2, 0, Passive)
            .param("Nx", "1", None, "Number of emitters (device scaling)");
        let extra = if sized {
            b = b.param("le", "2.5u", Some("m"), "Emitter length").param(
                "we",
                "0.12u",
                Some("m"),
                "Emitter width (fixed by the technology)",
            );
            "Nx={Nx} le={le} we={we} m={m}"
        } else {
            "Nx={Nx} m={m}"
        };
        let b = b.param("m", "1", None, "Parallel multiplier");
        sized_netlist_cdl(b, "C B E BN", "C B E", model, extra)
            .variant_netlist(
                "5t",
                &format!("X{{refdes}} {{C}} {{B}} {{E}} {{BN}} {{DT}} {model}_5t {extra}"),
                &format!("{{refdes}} ({{C}} {{B}} {{E}} {{BN}} {{DT}}) {model}_5t {extra}"),
                &format!("X{{refdes}} {{C}} {{B}} {{E}} {model} {extra}"),
            )
            .build()
    };
    // IHP `sg13g2_svaricaphv_mod.lib`: `.subckt sg13_hv_svaricap G1 W G2 bn` — two MOS
    // accumulation varactors (gates `G1`, `G2`) sharing the N-well terminal `W`.
    let mut var_art = vec![
        line((0, 200), (0, 116), Device),
        line((-80, 116), (80, 116), ChannelHeavy),
        line((-80, 84), (80, 84), ChannelHeavy),
        line((0, 84), (0, -84), Device),
        line((-80, -84), (80, -84), ChannelHeavy),
        line((-80, -116), (80, -116), ChannelHeavy),
        line((0, -116), (0, -200), Device),
        line((0, 0), (-100, 0), Device),
        line((60, 0), (100, 0), StrokeRole::Auxiliary),
        line((-70, 40), (60, 160), StrokeRole::Auxiliary),
        line((-70, -160), (60, -40), StrokeRole::Auxiliary),
    ];
    var_art.extend([
        arrow((-70, 40), (70, 169), 28, 12, StrokeRole::Auxiliary),
        arrow((-70, -160), (70, -31), 28, 12, StrokeRole::Auxiliary),
    ]);
    let svaricap = SymbolBuilder::new(
        "ihp:svaricap",
        "pdk/ihp-sg13g2",
        "IHP SG13G2 HV MOS accumulation varactor (sg13_hv_svaricap)",
        "C",
    )
    .pdk(IHP)
    .variant("default", TWO_TERM_BBOX, var_art)
    .pin("G1", 0, 2, Passive)
    .pin("W", -1, 0, Passive)
    .pin("G2", 0, -2, Passive)
    .bulk_pin("BN", 1, 0)
    .param("w", "3u", Some("m"), "Varactor gate width")
    .param("l", "0.6u", Some("m"), "Varactor gate length")
    .param("Nx", "1", None, "Number of gate fingers")
    .param("m", "1", None, "Parallel multiplier");
    let svaricap = sized_netlist_cdl(
        svaricap,
        "G1 W G2 BN",
        "G1 W G2",
        "sg13_hv_svaricap",
        "w={w} l={l} Nx={Nx} m={m}",
    )
    .build();
    // IHP `sg13g2_bondpad.lib`: `.subckt bondpad PAD` (`size`, `shape`, `padtype`). The PDK card
    // is a single-terminal placeholder, so `SUB` is drawn for substrate return but not netlisted.
    let mut pad_art = vec![
        rect((-80, -40), (80, 120), false, Device),
        rect((-55, -15), (55, 95), false, StrokeRole::Auxiliary),
        line((0, 200), (0, 120), Device),
        line((0, -40), (0, -200), StrokeRole::Auxiliary),
    ];
    pad_art.push(text((0, 40), "PAD", BADGE_PT, StrokeRole::TextParam));
    let bondpad = SymbolBuilder::new(
        "ihp:bondpad",
        "pdk/ihp-sg13g2",
        "IHP SG13G2 RF bondpad",
        "X",
    )
    .pdk(IHP)
    .variant("default", TWO_TERM_BBOX, pad_art)
    .pin("PAD", 0, 2, Passive)
    .bulk_pin("SUB", 0, -2)
    .param("size", "80u", Some("m"), "Pad edge length")
    .param(
        "shape",
        "0",
        None,
        "Pad shape (0 square, 1 octagon, 2 circle)",
    )
    .param("pad_type", "0", None, "Pad type (PDK `padtype`)");
    let bondpad = sized_netlist(
        bondpad,
        "PAD",
        "bondpad",
        "size={size} shape={shape} padtype={pad_type}",
    )
    .build();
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
        hbt("npn13G2", "SiGe HBT npn13G2", false),
        hbt("npn13G2l", "SiGe HBT npn13G2l (medium BV)", true),
        hbt("npn13G2v", "SiGe HBT npn13G2v (high BV)", true),
        svaricap,
        bondpad,
        res(
            "rhigh",
            "IHP SG13G2 high-resistance poly resistor",
            "0.5u",
            "0.96u",
        ),
        res("rppd", "IHP SG13G2 p+ poly resistor", "0.5u", "0.5u"),
        cap("cmim", "cap_cmim", "IHP SG13G2 MIM capacitor", "5u", false),
        cap(
            "rfcmim",
            "cap_rfcmim",
            "IHP SG13G2 RF MIM capacitor",
            "7u",
            true,
        ),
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
            native_model: false,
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
            // GF180MCU `sm141064`: binned `.model nfet_03v3.<bin> nmos` cards.
            native_model: true,
        })
    };
    vec![
        mos("nfet_03v3", "GF180MCU 3.3 V NFET", Mos::N),
        mos("pfet_03v3", "GF180MCU 3.3 V PFET", Mos::P),
    ]
}
