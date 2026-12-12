// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `analog_basic:*` — clean-room Razavi-style analog primitives, sources, amplifiers, and
//! connectivity symbols. Pin geometry follows `docs/visual-style.md` §5 exactly.

use rustschem_core::{PinDirection, RectI64, StrokeRole, SymbolDoc, SymbolPrimitive};

use crate::art::{
    CDL_IDEAL, PARAM_PT, PRIMARY_PT, SymbolBuilder, arc, arrow, bbox, circle, dashed, line, minus,
    plus, polygon, polyline, rect, text, tilde,
};

use PinDirection::{InOut, Input, Output, Passive, Power};
use StrokeRole::{Auxiliary, ChannelHeavy, Device};

// ---------------------------------------------------------------------------------------------
// Shared artwork (re-used by the PDK and RF/EM packs)
// ---------------------------------------------------------------------------------------------

/// MOSFET channel polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mos {
    N,
    P,
}

/// `[-2,2]×[-2,2]` body bounding box shared by MOSFETs, JFETs, and BJTs.
pub(crate) const MOS_BBOX: RectI64 = bbox((-200, -200), (200, 200));
/// `[-1,1]×[-2,2]` body bounding box shared by vertical two-terminal symbols.
pub(crate) const TWO_TERM_BBOX: RectI64 = bbox((-100, -200), (100, 200));

/// Gate lead, gate plate (`x = -0.60G`), channel (`x = -0.25G`, 0.35G gap) and D/S lead column.
fn mos_frame(gate_lead_end_x: i64) -> Vec<SymbolPrimitive> {
    vec![
        line((-200, 0), (gate_lead_end_x, 0), Device),
        line((-60, -100), (-60, 100), ChannelHeavy),
        line((-25, -120), (-25, 120), ChannelHeavy),
        polyline(&[(-25, 100), (100, 100), (100, 200)], Device),
        polyline(&[(-25, -100), (100, -100), (100, -200)], Device),
    ]
}

/// 4T IC style: bulk lead to `B(2,0)` with the polarity arrow (NMOS in, PMOS out).
pub(crate) fn mos_art_4t(pol: Mos) -> Vec<SymbolPrimitive> {
    let mut v = mos_frame(-60);
    v.push(line((-25, 0), (200, 0), Device));
    v.push(match pol {
        Mos::N => arrow((200, 0), (-12, 0), 38, 15, Auxiliary),
        Mos::P => arrow((-25, 0), (50, 0), 38, 15, Auxiliary),
    });
    v
}

/// 3T teaching style: filled source arrow (NMOS outward, PMOS inward).
pub(crate) fn mos_art_3t(pol: Mos, bulk_lead: bool) -> Vec<SymbolPrimitive> {
    let mut v = mos_frame(-60);
    v.push(match pol {
        Mos::N => arrow((20, -100), (72, -100), 38, 15, Device),
        Mos::P => arrow((100, 100), (15, 100), 38, 15, Device),
    });
    if bulk_lead {
        v.push(line((-25, 0), (200, 0), Device));
    }
    v
}

/// Gate-bubble PMOS style (no polarity arrow).
pub(crate) fn mos_art_bubble(bulk_lead: bool) -> Vec<SymbolPrimitive> {
    let mut v = mos_frame(-100);
    v.push(circle((-82, 0), 18, false, Device));
    if bulk_lead {
        v.push(line((-25, 0), (200, 0), Device));
    }
    v
}

/// Add normative MOS pins in SPICE order `D G S [B]` (NMOS drain on top, PMOS source on top).
pub(crate) fn mos_pins(b: SymbolBuilder, pol: Mos, with_bulk: bool) -> SymbolBuilder {
    let (d_y, s_y) = match pol {
        Mos::N => (2, -2),
        Mos::P => (-2, 2),
    };
    let b = b
        .pin("D", 1, d_y, Passive)
        .pin("G", -2, 0, Input)
        .pin("S", 1, s_y, Passive);
    if with_bulk {
        b.pin("B", 2, 0, Passive)
    } else {
        b
    }
}

/// The 4T-device variant set: `4t` (default), `3t`, and for PMOS `bubble`.
pub(crate) fn mos_4t_variant_set(pol: Mos) -> Vec<(&'static str, Vec<SymbolPrimitive>)> {
    let mut v = vec![("4t", mos_art_4t(pol)), ("3t", mos_art_3t(pol, true))];
    if pol == Mos::P {
        v.push(("bubble", mos_art_bubble(true)));
    }
    v
}

/// Add the 4T-device variant set to a builder.
pub(crate) fn mos_4t_variants(b: SymbolBuilder, pol: Mos) -> SymbolBuilder {
    mos_4t_variant_set(pol)
        .into_iter()
        .fold(b, |b, (name, art)| b.variant(name, MOS_BBOX, art))
}

/// Bipolar artwork: base bar, diagonal collector/emitter, filled emitter arrow.
pub(crate) fn bjt_art(npn: bool) -> Vec<SymbolPrimitive> {
    vec![
        line((-200, 0), (-40, 0), Device),
        line((-40, -90), (-40, 90), ChannelHeavy),
        polyline(&[(-40, 40), (100, 110), (100, 200)], Device),
        polyline(&[(-40, -40), (100, -110), (100, -200)], Device),
        if npn {
            arrow((-40, -40), (72, -96), 36, 14, Device)
        } else {
            arrow((100, 110), (2, 61), 36, 14, Device)
        },
    ]
}

/// US 3-peak zigzag resistor (6 segments over the 2G body, ±0.45G amplitude).
pub(crate) fn res_us_art() -> Vec<SymbolPrimitive> {
    vec![polyline(
        &[
            (0, 200),
            (0, 100),
            (45, 80),
            (-45, 40),
            (45, 0),
            (-45, -40),
            (45, -80),
            (0, -100),
            (0, -200),
        ],
        Device,
    )]
}

/// IEC rectangle resistor.
pub(crate) fn res_iec_art() -> Vec<SymbolPrimitive> {
    vec![
        line((0, 200), (0, 90), Device),
        rect((-30, -90), (30, 90), false, Device),
        line((0, -90), (0, -200), Device),
    ]
}

/// Generic capacitor: two 1.6G heavy plates with a 0.32G gap.
pub(crate) fn cap_generic_art() -> Vec<SymbolPrimitive> {
    vec![
        line((0, 200), (0, 16), Device),
        line((-80, 16), (80, 16), ChannelHeavy),
        line((-80, -16), (80, -16), ChannelHeavy),
        line((0, -16), (0, -200), Device),
    ]
}

/// MIM capacitor: heavier (filled) bottom plate.
pub(crate) fn cap_mim_art() -> Vec<SymbolPrimitive> {
    vec![
        line((0, 200), (0, 16), Device),
        line((-80, 16), (80, 16), ChannelHeavy),
        rect((-80, -26), (80, -16), true, ChannelHeavy),
        line((0, -26), (0, -200), Device),
    ]
}

fn cap_pol_art() -> Vec<SymbolPrimitive> {
    let mut v = vec![
        line((0, 200), (0, 16), Device),
        line((-80, 16), (80, 16), ChannelHeavy),
        // Curved negative plate: R = 2.4G through (0,-0.16G) and (±0.8G,-0.297G).
        arc((0, -256), 240, 70.529, 38.942, ChannelHeavy),
        line((0, -16), (0, -200), Device),
    ];
    v.extend(plus((55, 48), 12));
    v
}

fn cap_var_art() -> Vec<SymbolPrimitive> {
    let mut v = cap_generic_art();
    v.push(line((-70, -70), (55, 55), Auxiliary));
    v.push(arrow((-70, -70), (75, 75), 28, 12, Auxiliary));
    v
}

/// Four equal-radius tangent semicircles on the axis `x`, spanning `y ∈ [-1G, 1G]`.
pub(crate) fn coil(axis_x: i64, bulge_right: bool) -> Vec<SymbolPrimitive> {
    let (start, sweep) = if bulge_right {
        (-90.0, 180.0)
    } else {
        (90.0, 180.0)
    };
    [75, 25, -25, -75]
        .into_iter()
        .map(|cy| arc((axis_x, cy), 25, start, sweep, Device))
        .collect()
}

/// Vertical inductor with leads to `P(0,2)` / `N(0,-2)`.
pub(crate) fn ind_art() -> Vec<SymbolPrimitive> {
    let mut v = vec![line((0, 200), (0, 100), Device)];
    v.extend(coil(0, true));
    v.push(line((0, -100), (0, -200), Device));
    v
}

/// Coupled transformer: two coils, dashed double-line core, same-polarity dot markers.
pub(crate) fn xfmr_art() -> Vec<SymbolPrimitive> {
    let mut v = vec![
        line((-100, 200), (-100, 100), Device),
        line((-100, -100), (-100, -200), Device),
        line((100, 200), (100, 100), Device),
        line((100, -100), (100, -200), Device),
    ];
    v.extend(coil(-100, true));
    v.extend(coil(100, false));
    v.push(dashed((-15, -110), (-15, 110), Auxiliary));
    v.push(dashed((15, -110), (15, 110), Auxiliary));
    v.push(circle((-130, 85), 10, true, Device));
    v.push(circle((130, 85), 10, true, Device));
    v
}

/// `[-1.5,1.5]×[-2,2]` transformer body.
pub(crate) const XFMR_BBOX: RectI64 = bbox((-150, -200), (150, 200));

/// Op-amp triangle (`x = -2G` to apex `+2G`) with 1G stubs and `+` on top.
fn amp_frame() -> Vec<SymbolPrimitive> {
    let mut v = vec![
        polygon(&[(-200, 200), (200, 0), (-200, -200)], false, Device),
        line((-300, 100), (-200, 100), Device),
        line((-300, -100), (-200, -100), Device),
        line((200, 0), (300, 0), Device),
    ];
    v.extend(plus((-155, 100), 12));
    v.push(minus((-155, -100), 12));
    v
}

const AMP_BBOX: RectI64 = bbox((-300, -200), (300, 200));

fn amp_pins(b: SymbolBuilder) -> SymbolBuilder {
    b.pin("INP", -3, 1, Input)
        .pin("INN", -3, -1, Input)
        .pin("OUT", 3, 0, Output)
}

/// Source circle (0.8G radius) with leads to `P(0,2)` / `N(0,-2)`.
pub(crate) fn source_ring() -> Vec<SymbolPrimitive> {
    vec![
        circle((0, 0), 80, false, Device),
        line((0, 200), (0, 80), Device),
        line((0, -80), (0, -200), Device),
    ]
}

fn with(
    mut base: Vec<SymbolPrimitive>,
    extra: impl IntoIterator<Item = SymbolPrimitive>,
) -> Vec<SymbolPrimitive> {
    base.extend(extra);
    base
}

fn pm_marks(y: i64, h: i64) -> Vec<SymbolPrimitive> {
    let mut v = plus((0, y), h).to_vec();
    v.push(minus((0, -y), h));
    v
}

fn diamond_frame() -> Vec<SymbolPrimitive> {
    vec![
        polygon(&[(0, 80), (80, 0), (0, -80), (-80, 0)], false, Device),
        line((0, 200), (0, 80), Device),
        line((0, -80), (0, -200), Device),
    ]
}

fn ctrl_voltage() -> Vec<SymbolPrimitive> {
    let mut v = vec![
        line((-200, 100), (-130, 100), Device),
        line((-200, -100), (-130, -100), Device),
    ];
    v.extend(plus((-150, 62), 10));
    v.push(minus((-150, -62), 10));
    v
}

fn ctrl_current() -> Vec<SymbolPrimitive> {
    vec![
        polyline(
            &[(-200, 100), (-130, 100), (-130, -100), (-200, -100)],
            Device,
        ),
        arrow((-130, 40), (-130, -25), 30, 13, Device),
    ]
}

fn out_current_arrow() -> Vec<SymbolPrimitive> {
    vec![
        line((0, 40), (0, -15), Device),
        arrow((0, 40), (0, -45), 30, 13, Device),
    ]
}

const CTRL_BBOX: RectI64 = bbox((-200, -200), (100, 200));

fn two_term(b: SymbolBuilder) -> SymbolBuilder {
    b.pin("P", 0, 2, Passive).pin("N", 0, -2, Passive)
}

fn diode_head() -> Vec<SymbolPrimitive> {
    vec![
        line((0, 200), (0, 35), Device),
        polygon(&[(-45, 35), (45, 35), (0, -35)], true, Device),
    ]
}

// ---------------------------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------------------------

/// Build every `analog_basic:*` symbol.
#[must_use]
pub fn symbols() -> Vec<SymbolDoc> {
    let mut v = transistors();
    v.extend(passives());
    v.extend(amplifiers());
    v.extend(sources());
    v.extend(connectivity());
    v
}

fn mos_params(b: SymbolBuilder, model: &str) -> SymbolBuilder {
    b.param("w", "1u", Some("m"), "Channel width")
        .param("l", "0.18u", Some("m"), "Channel length")
        .param("m", "1", None, "Parallel multiplier")
        .hidden("model", model, None, "SPICE model name")
}

const MOS4_SPICE: &str = "{refdes} {D} {G} {S} {B} {model} w={w} l={l} m={m}";
const MOS4_SPECTRE: &str = "{refdes} ({D} {G} {S} {B}) {model} w={w} l={l} m={m}";
const MOS4_CDL: &str = "{refdes} {D} {G} {S} {B} {model} W={w} L={l} m={m}";
const MOS3_SPICE: &str = "{refdes} {D} {G} {S} {S} {model} w={w} l={l} m={m}";
const MOS3_SPECTRE: &str = "{refdes} ({D} {G} {S} {S}) {model} w={w} l={l} m={m}";
const MOS3_CDL: &str = "{refdes} {D} {G} {S} {S} {model} W={w} L={l} m={m}";

fn transistors() -> Vec<SymbolDoc> {
    let cat = "analog_basic/transistor";
    let mos3 = |id: &str, name: &str, pol: Mos, model: &str| {
        let b = SymbolBuilder::new(id, cat, name, "M");
        let b = match (id.ends_with("bubble"), pol) {
            (true, _) => b.variant("bubble", MOS_BBOX, mos_art_bubble(false)),
            (false, Mos::N) => b.variant("3t", MOS_BBOX, mos_art_3t(pol, false)),
            (false, Mos::P) => b.variant("3t", MOS_BBOX, mos_art_3t(pol, false)).variant(
                "bubble",
                MOS_BBOX,
                mos_art_bubble(false),
            ),
        };
        mos_params(mos_pins(b, pol, false), model)
            .netlist(MOS3_SPICE, MOS3_SPECTRE, MOS3_CDL)
            .build()
    };
    let mos4 = |id: &str, name: &str, pol: Mos, model: &str| {
        let b = mos_4t_variants(SymbolBuilder::new(id, cat, name, "M"), pol);
        mos_params(mos_pins(b, pol, true), model)
            .netlist(MOS4_SPICE, MOS4_SPECTRE, MOS4_CDL)
            .build()
    };
    let bjt = |id: &str, name: &str, npn: bool, model: &str| {
        let (c_y, e_y) = if npn { (2, -2) } else { (-2, 2) };
        SymbolBuilder::new(id, cat, name, "Q")
            .variant("default", MOS_BBOX, bjt_art(npn))
            .pin("C", 1, c_y, Passive)
            .pin("B", -2, 0, Input)
            .pin("E", 1, e_y, Passive)
            .param("area", "1", None, "Emitter area multiplier")
            .hidden("model", model, None, "SPICE model name")
            .netlist(
                "{refdes} {C} {B} {E} {model} area={area}",
                "{refdes} ({C} {B} {E}) {model} area={area}",
                "{refdes} {C} {B} {E} {model} area={area}",
            )
            .build()
    };
    let jfet = |id: &str, name: &str, n: bool, model: &str| {
        let (d_y, s_y) = if n { (2, -2) } else { (-2, 2) };
        let mut art = vec![
            line((-200, 0), (-25, 0), Device),
            line((-25, -120), (-25, 120), ChannelHeavy),
            polyline(&[(-25, 100), (100, 100), (100, 200)], Device),
            polyline(&[(-25, -100), (100, -100), (100, -200)], Device),
        ];
        art.push(if n {
            arrow((-200, 0), (-36, 0), 36, 14, Device)
        } else {
            arrow((-25, 0), (-110, 0), 36, 14, Device)
        });
        SymbolBuilder::new(id, cat, name, "J")
            .variant("default", MOS_BBOX, art)
            .pin("D", 1, d_y, Passive)
            .pin("G", -2, 0, Input)
            .pin("S", 1, s_y, Passive)
            .param("area", "1", None, "Area multiplier")
            .hidden("model", model, None, "SPICE model name")
            .netlist(
                "{refdes} {D} {G} {S} {model} area={area}",
                "{refdes} ({D} {G} {S}) {model} area={area}",
                "{refdes} {D} {G} {S} {model} area={area}",
            )
            .build()
    };
    vec![
        mos3("analog_basic:nmos_3t", "NMOS (3-terminal)", Mos::N, "nmos"),
        mos4("analog_basic:nmos_4t", "NMOS (4-terminal)", Mos::N, "nmos"),
        mos3("analog_basic:pmos_3t", "PMOS (3-terminal)", Mos::P, "pmos"),
        mos4("analog_basic:pmos_4t", "PMOS (4-terminal)", Mos::P, "pmos"),
        mos3(
            "analog_basic:pmos_bubble",
            "PMOS (gate bubble)",
            Mos::P,
            "pmos",
        ),
        bjt("analog_basic:npn", "NPN BJT", true, "npn"),
        bjt("analog_basic:pnp", "PNP BJT", false, "pnp"),
        jfet("analog_basic:jfet_n", "N-channel JFET", true, "njf"),
        jfet("analog_basic:jfet_p", "P-channel JFET", false, "pjf"),
    ]
}

fn passives() -> Vec<SymbolDoc> {
    let cat = "analog_basic/passive";
    let diode = |id: &str, name: &str, tail: Vec<SymbolPrimitive>, model: &str| {
        SymbolBuilder::new(id, cat, name, "D")
            .variant("default", TWO_TERM_BBOX, with(diode_head(), tail))
            .pin("A", 0, 2, Passive)
            .pin("K", 0, -2, Passive)
            .param("area", "1", None, "Junction area multiplier")
            .hidden("model", model, None, "SPICE model name")
            .netlist(
                "{refdes} {A} {K} {model} area={area}",
                "{refdes} ({A} {K}) {model} area={area}",
                "{refdes} {A} {K} {model} area={area}",
            )
            .build()
    };
    let bar = line((-45, -35), (45, -35), ChannelHeavy);
    vec![
        diode(
            "analog_basic:diode",
            "Diode",
            vec![bar.clone(), line((0, -35), (0, -200), Device)],
            "dmod",
        ),
        diode(
            "analog_basic:schottky",
            "Schottky diode",
            vec![
                polyline(
                    &[(-30, -52), (-45, -52), (-45, -35), (45, -35), (45, -18), (30, -18)],
                    ChannelHeavy,
                ),
                line((0, -35), (0, -200), Device),
            ],
            "sbd",
        ),
        diode(
            "analog_basic:varactor",
            "Varactor diode",
            vec![
                bar,
                line((-45, -57), (45, -57), ChannelHeavy),
                line((0, -57), (0, -200), Device),
            ],
            "varmod",
        ),
        two_term(SymbolBuilder::new("analog_basic:res", cat, "Resistor", "R"))
            .variant("us", TWO_TERM_BBOX, res_us_art())
            .variant("iec", TWO_TERM_BBOX, res_iec_art())
            .param("r", "1k", Some("Ω"), "Resistance")
            .netlist(
                "{refdes} {P} {N} {r}",
                "{refdes} ({P} {N}) resistor r={r}",
                "{refdes} {P} {N} {r}",
            )
            .build(),
        two_term(SymbolBuilder::new("analog_basic:cap", cat, "Capacitor", "C"))
            .variant("generic", TWO_TERM_BBOX, cap_generic_art())
            .variant("mim", TWO_TERM_BBOX, cap_mim_art())
            .variant("pol", TWO_TERM_BBOX, cap_pol_art())
            .variant("var", TWO_TERM_BBOX, cap_var_art())
            .param("c", "1p", Some("F"), "Capacitance")
            .netlist(
                "{refdes} {P} {N} {c}",
                "{refdes} ({P} {N}) capacitor c={c}",
                "{refdes} {P} {N} {c}",
            )
            .build(),
        two_term(SymbolBuilder::new("analog_basic:ind", cat, "Inductor", "L"))
            .variant("default", TWO_TERM_BBOX, ind_art())
            .param("l", "1n", Some("H"), "Inductance")
            .netlist(
                "{refdes} {P} {N} {l}",
                "{refdes} ({P} {N}) inductor l={l}",
                "{refdes} {P} {N} {l}",
            )
            .build(),
        SymbolBuilder::new("analog_basic:xfmr", cat, "Coupled transformer", "K")
            .variant("default", XFMR_BBOX, xfmr_art())
            .pin("P1", -1, 2, Passive)
            .pin("P2", -1, -2, Passive)
            .pin("S1", 1, 2, Passive)
            .pin("S2", 1, -2, Passive)
            .param("lp", "1n", Some("H"), "Primary inductance")
            .param("ls", "1n", Some("H"), "Secondary inductance")
            .param("k", "0.9", None, "Coupling coefficient")
            .netlist(
                "L{refdes}_p {P1} {P2} {lp}\nL{refdes}_s {S1} {S2} {ls}\nK{refdes} L{refdes}_p L{refdes}_s {k}",
                "{refdes}_p ({P1} {P2}) inductor l={lp}\n{refdes}_s ({S1} {S2}) inductor l={ls}\n{refdes}_k mutual_inductor coupling={k} ind1={refdes}_p ind2={refdes}_s",
                "L{refdes}_p {P1} {P2} {lp}\nL{refdes}_s {S1} {S2} {ls}\nK{refdes} L{refdes}_p L{refdes}_s {k}",
            )
            .build(),
    ]
}

fn amplifiers() -> Vec<SymbolDoc> {
    let cat = "analog_basic/amplifier";
    vec![
        amp_pins(SymbolBuilder::new(
            "analog_basic:opamp",
            cat,
            "Op-amp (ideal)",
            "A",
        ))
        .variant("default", AMP_BBOX, amp_frame())
        .param("a0", "100k", None, "Open-loop DC gain (V/V)")
        .netlist(
            "E{refdes} {OUT} 0 {INP} {INN} {a0}",
            "{refdes} ({OUT} 0 {INP} {INN}) vcvs gain={a0}",
            CDL_IDEAL,
        )
        .build(),
        amp_pins(SymbolBuilder::new(
            "analog_basic:ota",
            cat,
            "OTA (ideal gm)",
            "A",
        ))
        .variant(
            "default",
            AMP_BBOX,
            with(
                amp_frame(),
                [text((-60, 0), "gm", PARAM_PT, StrokeRole::TextParam)],
            ),
        )
        .param("gm", "1m", Some("S"), "Transconductance")
        .netlist(
            "G{refdes} 0 {OUT} {INP} {INN} {gm}",
            "{refdes} (0 {OUT} {INP} {INN}) vccs gm={gm}",
            CDL_IDEAL,
        )
        .build(),
        amp_pins(SymbolBuilder::new(
            "analog_basic:comp",
            cat,
            "Comparator (ideal)",
            "A",
        ))
        .variant(
            "default",
            AMP_BBOX,
            with(
                amp_frame(),
                [polyline(
                    &[(-110, -28), (-60, -28), (-60, 28), (-10, 28)],
                    Auxiliary,
                )],
            ),
        )
        .param("voh", "1.2", Some("V"), "Output high level")
        .param("vol", "0", Some("V"), "Output low level")
        .netlist(
            "B{refdes} {OUT} 0 V=(V({INP})>V({INN})) ? {voh} : {vol}",
            "{refdes} ({OUT} 0) bsource v=(V({INP})>V({INN})) ? {voh} : {vol}",
            CDL_IDEAL,
        )
        .build(),
    ]
}

fn sources() -> Vec<SymbolDoc> {
    let cat = "analog_basic/source";
    let src = |id: &str, name: &str, prefix: &str, art: Vec<SymbolPrimitive>| {
        two_term(SymbolBuilder::new(id, cat, name, prefix)).variant("default", TWO_TERM_BBOX, art)
    };
    let ctrl = |id: &str, name: &str, prefix: &str, out_v: bool, ctrl_v: bool| {
        let mut art = diamond_frame();
        art.extend(if out_v {
            pm_marks(35, 11)
        } else {
            out_current_arrow()
        });
        art.extend(if ctrl_v {
            ctrl_voltage()
        } else {
            ctrl_current()
        });
        SymbolBuilder::new(id, cat, name, prefix)
            .variant("default", CTRL_BBOX, art)
            .pin("P", 0, 2, Passive)
            .pin("N", 0, -2, Passive)
            .pin("CP", -2, 1, Input)
            .pin("CN", -2, -1, Input)
    };
    vec![
        src("analog_basic:vdc", "DC voltage source", "V", with(source_ring(), pm_marks(40, 14)))
            .param("dc", "0", Some("V"), "DC voltage")
            .netlist(
                "{refdes} {P} {N} DC {dc}",
                "{refdes} ({P} {N}) vsource dc={dc}",
                CDL_IDEAL,
            )
            .build(),
        src("analog_basic:vac", "AC voltage source", "V", with(source_ring(), tilde((0, 0), 20)))
            .param("dc", "0", Some("V"), "DC offset")
            .param("ac_mag", "1", Some("V"), "Small-signal AC magnitude")
            .param("ac_phase", "0", Some("deg"), "Small-signal AC phase")
            .netlist(
                "{refdes} {P} {N} DC {dc} AC {ac_mag} {ac_phase}",
                "{refdes} ({P} {N}) vsource dc={dc} mag={ac_mag} phase={ac_phase}",
                CDL_IDEAL,
            )
            .build(),
        src(
            "analog_basic:vsin",
            "Sine voltage source",
            "V",
            with(with(source_ring(), tilde((0, 0), 18)), pm_marks(50, 11)),
        )
        .param("dc", "0", Some("V"), "DC operating-point value")
        .param("ac_mag", "0", Some("V"), "Small-signal AC magnitude")
        .param("ac_phase", "0", Some("deg"), "Small-signal AC phase")
        .param("vo", "0", Some("V"), "Sine offset")
        .param("va", "1", Some("V"), "Sine amplitude")
        .param("freq", "1k", Some("Hz"), "Sine frequency")
        .param("phase", "0", Some("deg"), "Sine phase")
        .netlist(
            "{refdes} {P} {N} DC {dc} AC {ac_mag} {ac_phase} SIN({vo} {va} {freq} 0 0 {phase})",
            "{refdes} ({P} {N}) vsource type=sine dc={dc} sinedc={vo} ampl={va} freq={freq} sinephase={phase} mag={ac_mag} phase={ac_phase}",
            CDL_IDEAL,
        )
        .build(),
        src(
            "analog_basic:vpulse",
            "Pulse voltage source",
            "V",
            with(
                with(
                    source_ring(),
                    [polyline(
                        &[(-45, -22), (-18, -22), (-18, 22), (18, 22), (18, -22), (45, -22)],
                        Auxiliary,
                    )],
                ),
                pm_marks(52, 11),
            ),
        )
        .param("v1", "0", Some("V"), "Initial value")
        .param("v2", "1", Some("V"), "Pulsed value")
        .param("td", "0", Some("s"), "Delay")
        .param("tr", "10p", Some("s"), "Rise time")
        .param("tf", "10p", Some("s"), "Fall time")
        .param("pw", "1n", Some("s"), "Pulse width")
        .param("per", "2n", Some("s"), "Period")
        .netlist(
            "{refdes} {P} {N} PULSE({v1} {v2} {td} {tr} {tf} {pw} {per})",
            "{refdes} ({P} {N}) vsource type=pulse val0={v1} val1={v2} delay={td} rise={tr} fall={tf} width={pw} period={per}",
            CDL_IDEAL,
        )
        .build(),
        src(
            "analog_basic:vpwl",
            "Piecewise-linear voltage source",
            "V",
            with(
                with(
                    source_ring(),
                    [polyline(&[(-45, -25), (-15, 20), (12, -8), (45, 28)], Auxiliary)],
                ),
                pm_marks(52, 11),
            ),
        )
        .param("points", "0 0 1n 1", None, "Time/value pairs")
        .netlist(
            "{refdes} {P} {N} PWL({points})",
            "{refdes} ({P} {N}) vsource type=pwl wave=[{points}]",
            CDL_IDEAL,
        )
        .build(),
        src("analog_basic:idc", "DC current source", "I", with(source_ring(), out_current_arrow()))
            .param("dc", "1u", Some("A"), "DC current (flows P → N through the source)")
            .netlist(
                "{refdes} {P} {N} DC {dc}",
                "{refdes} ({P} {N}) isource dc={dc}",
                CDL_IDEAL,
            )
            .build(),
        ctrl("analog_basic:vcvs", "VCVS", "E", true, true)
            .param("gain", "1", None, "Voltage gain (V/V)")
            .netlist(
                "{refdes} {P} {N} {CP} {CN} {gain}",
                "{refdes} ({P} {N} {CP} {CN}) vcvs gain={gain}",
                CDL_IDEAL,
            )
            .build(),
        ctrl("analog_basic:vccs", "VCCS", "G", false, true)
            .param("gm", "1m", Some("S"), "Transconductance")
            .netlist(
                "{refdes} {P} {N} {CP} {CN} {gm}",
                "{refdes} ({P} {N} {CP} {CN}) vccs gm={gm}",
                CDL_IDEAL,
            )
            .build(),
        ctrl("analog_basic:ccvs", "CCVS", "H", true, false)
            .param("rm", "1k", Some("Ω"), "Transresistance")
            .netlist(
                "V{refdes}_sense {CP} {CN} DC 0\n{refdes} {P} {N} V{refdes}_sense {rm}",
                "{refdes}_sense ({CP} {CN}) vsource dc=0\n{refdes} ({P} {N}) ccvs probe={refdes}_sense rm={rm}",
                CDL_IDEAL,
            )
            .build(),
        ctrl("analog_basic:cccs", "CCCS", "F", false, false)
            .param("gain", "1", None, "Current gain (A/A)")
            .netlist(
                "V{refdes}_sense {CP} {CN} DC 0\n{refdes} {P} {N} V{refdes}_sense {gain}",
                "{refdes}_sense ({CP} {CN}) vsource dc=0\n{refdes} ({P} {N}) cccs probe={refdes}_sense gain={gain}",
                CDL_IDEAL,
            )
            .build(),
        src(
            "analog_basic:b_source",
            "Behavioral source",
            "B",
            with(source_ring(), [text((0, 0), "B", PRIMARY_PT, StrokeRole::TextPrimary)]),
        )
        .param("expr", "V=0", None, "Behavioral expression (`V=...` or `I=...`)")
        .netlist(
            "{refdes} {P} {N} {expr}",
            "{refdes} ({P} {N}) bsource {expr}",
            CDL_IDEAL,
        )
        .build(),
    ]
}

/// Net-only connectivity symbols (`category = "analog_basic/connectivity"`). They name or join
/// nets and therefore carry no netlist templates.
fn connectivity() -> Vec<SymbolDoc> {
    let cat = "analog_basic/connectivity";
    let port_box = |sign: i64| bbox((0, -50), (200 * sign, 50));
    vec![
        SymbolBuilder::new(
            "analog_basic:gnd",
            cat,
            "Ground (simulator reference 0)",
            "#GND",
        )
        .variant(
            "default",
            bbox((-100, -100), (100, 0)),
            vec![
                line((0, 0), (0, -50), Device),
                line((-60, -50), (60, -50), Device),
                line((-38, -68), (38, -68), Device),
                line((-16, -86), (16, -86), Device),
            ],
        )
        .pin("GND", 0, 0, Power)
        .build(),
        SymbolBuilder::new("analog_basic:vdd", cat, "Supply rail (VDD)", "#PWR")
            .variant(
                "default",
                bbox((-100, 0), (100, 100)),
                vec![
                    line((0, 0), (0, 60), Device),
                    line((-60, 60), (60, 60), Device),
                    text((0, 92), "VDD", 7.0, StrokeRole::TextPrimary),
                ],
            )
            .pin("VDD", 0, 0, Power)
            .build(),
        SymbolBuilder::new(
            "analog_basic:vss",
            cat,
            "Negative / ground rail (VSS)",
            "#PWR",
        )
        .variant(
            "default",
            bbox((-100, -100), (100, 0)),
            vec![
                line((0, 0), (0, -60), Device),
                line((-60, -60), (60, -60), Device),
                text((0, -92), "VSS", 7.0, StrokeRole::TextPrimary),
            ],
        )
        .pin("VSS", 0, 0, Power)
        .build(),
        SymbolBuilder::new("analog_basic:port_in", cat, "Input port", "#PORT")
            .variant(
                "default",
                port_box(-1),
                vec![polygon(
                    &[(-160, 35), (-40, 35), (0, 0), (-40, -35), (-160, -35)],
                    false,
                    Device,
                )],
            )
            .pin("P", 0, 0, Input)
            .build(),
        SymbolBuilder::new("analog_basic:port_out", cat, "Output port", "#PORT")
            .variant(
                "default",
                port_box(1),
                vec![polygon(
                    &[(0, 35), (120, 35), (160, 0), (120, -35), (0, -35)],
                    false,
                    Device,
                )],
            )
            .pin("P", 0, 0, Output)
            .build(),
        SymbolBuilder::new(
            "analog_basic:port_inout",
            cat,
            "Bidirectional port",
            "#PORT",
        )
        .variant(
            "default",
            port_box(1),
            vec![polygon(
                &[(0, 0), (40, 35), (120, 35), (160, 0), (120, -35), (40, -35)],
                false,
                Device,
            )],
        )
        .pin("P", 0, 0, InOut)
        .build(),
        SymbolBuilder::new("analog_basic:net_label", cat, "Net label anchor", "#LBL")
            .variant(
                "default",
                bbox((0, -50), (200, 50)),
                vec![polyline(&[(0, 0), (20, 20), (150, 20)], Auxiliary)],
            )
            .pin("P", 0, 0, Passive)
            .build(),
        SymbolBuilder::new("analog_basic:bus_ripper", cat, "45° bus ripper", "#RIP")
            .variant(
                "default",
                bbox((0, 0), (100, 100)),
                vec![line((0, 0), (100, 100), StrokeRole::Bus)],
            )
            .pin("BUS", 0, 0, InOut)
            .pin("BIT", 1, 1, InOut)
            .build(),
    ]
}
