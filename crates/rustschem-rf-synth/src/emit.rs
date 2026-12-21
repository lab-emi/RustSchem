// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! PDK physical PCell geometry estimation (clean-room Mohan-Yue spiral inductance, MIM plate
//! capacitance density, and CPW width/gap heuristics) plus `rustschem.edit.v2` and
//! `rustlayout.edit.v1` edit-batch builders.

use std::collections::BTreeMap;
use std::f64::consts::PI;

use serde_json::{Value, json};

use crate::{MatchCandidate, MatchElementKind};

const MU0: f64 = 4.0e-7 * PI;

fn snap_grid_um(val_um: f64, grid_um: f64) -> f64 {
    ((val_um / grid_um).round() * grid_um).max(grid_um)
}

fn fmt_si(value: f64) -> String {
    let abs = value.abs();
    if abs == 0.0 || !abs.is_finite() {
        return format!("{value}");
    }
    let (scale, suffix) = if abs >= 1.0e9 {
        (1.0e-9, "G")
    } else if abs >= 1.0e6 {
        (1.0e-6, "Meg")
    } else if abs >= 1.0e3 {
        (1.0e-3, "k")
    } else if abs >= 1.0 {
        (1.0, "")
    } else if abs >= 1.0e-3 {
        (1.0e3, "m")
    } else if abs >= 1.0e-6 {
        (1.0e6, "u")
    } else if abs >= 1.0e-9 {
        (1.0e9, "n")
    } else if abs >= 1.0e-12 {
        (1.0e12, "p")
    } else if abs >= 1.0e-15 {
        (1.0e15, "f")
    } else {
        return format!("{value:.6e}");
    };
    let s = format!("{:.4}", value * scale);
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}{suffix}")
}

/// Clean-room Mohan/Yue current-sheet approximation for a planar octagonal spiral inductor (H).
fn mohan_oct_inductance_h(n_turns: f64, d_out_m: f64, w_m: f64, s_m: f64) -> f64 {
    let d_in_m =
        (d_out_m - 2.0 * n_turns * w_m - 2.0 * (n_turns - 1.0).max(0.0) * s_m).max(0.15 * d_out_m);
    let d_avg = 0.5 * (d_out_m + d_in_m);
    let rho = ((d_out_m - d_in_m) / (d_out_m + d_in_m)).clamp(0.02, 0.85);
    // Octagonal coefficients: c1=1.07, c2=2.29, c3=0.0, c4=0.19 (Mohan et al., IEEE JSSC 1999).
    0.5 * MU0 * n_turns * n_turns * d_avg * 1.07 * ((2.29 / rho).ln() + 0.19 * rho * rho)
}

fn estimate_spiral(l_h: f64, pdk: &str) -> BTreeMap<String, String> {
    let (grid_um, w_um, s_um, metal) = if pdk.to_ascii_lowercase().contains("sky130") {
        (0.005, 6.0, 3.0, "met5")
    } else if pdk.to_ascii_lowercase().contains("gf180") {
        (0.005, 6.0, 3.0, "MetalTop")
    } else {
        (0.005, 8.0, 3.0, "TopMetal2")
    };
    let w_m = w_um * 1.0e-6;
    let s_m = s_um * 1.0e-6;
    let turns: f64 = if l_h < 0.35e-9 {
        1.0
    } else if l_h < 0.9e-9 {
        2.0
    } else if l_h < 2.2e-9 {
        3.0
    } else if l_h < 5.0e-9 {
        4.0
    } else {
        5.0
    };
    // Bisect outer diameter `d_out` in [40 um, 600 um] to hit target `l_h`.
    let mut lo = (2.0 * turns * (w_m + s_m) + 20.0e-6).max(40.0e-6);
    let mut hi = 600.0e-6;
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        if mohan_oct_inductance_h(turns, mid, w_m, s_m) < l_h {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let d_out_um = snap_grid_um(0.5 * (lo + hi) * 1.0e6, grid_um);
    BTreeMap::from([
        ("pcell".into(), "inductor2".into()),
        ("shape".into(), "oct".into()),
        ("metal".into(), metal.into()),
        ("turns".into(), format!("{turns:.0}")),
        ("w".into(), format!("{w_um:.3}u")),
        ("s".into(), format!("{s_um:.3}u")),
        ("d_out".into(), format!("{d_out_um:.3}u")),
    ])
}

fn estimate_mim(c_f: f64, pdk: &str) -> BTreeMap<String, String> {
    // Nominal area capacitance density (fF / um^2).
    let (c_dens_ff_um2, min_um, pcell) = if pdk.to_ascii_lowercase().contains("sky130") {
        (2.0, 1.0, "sky130_fd_pr__cap_mim_m3_1")
    } else if pdk.to_ascii_lowercase().contains("gf180") {
        (2.0, 2.0, "cap_mim_2f0fF")
    } else {
        (1.5, 1.14, "cap_rfcmim")
    };
    let area_um2 = (c_f * 1.0e15) / c_dens_ff_um2;
    let side_um = snap_grid_um(area_um2.max(min_um * min_um).sqrt(), 0.005);
    BTreeMap::from([
        ("pcell".into(), pcell.into()),
        ("w".into(), format!("{side_um:.3}u")),
        ("l".into(), format!("{side_um:.3}u")),
    ])
}

fn estimate_cpw(z0_ohm: f64, len_m: f64, variant: &str) -> BTreeMap<String, String> {
    // Simple monotone CPW impedance heuristic on IHP TopMetal2 (w=8u, gap=4.5u ~ 50 ohm).
    let ratio = (50.0 / z0_ohm.clamp(15.0, 120.0)).powf(1.2);
    let w_um = snap_grid_um((8.0 * ratio).clamp(2.5, 25.0), 0.005);
    let gap_um = snap_grid_um((4.5 / ratio).clamp(2.5, 15.0), 0.005);
    let len_um = snap_grid_um((len_m * 1.0e6).clamp(10.0, 5000.0), 0.005);
    BTreeMap::from([
        ("pcell".into(), "cpw".into()),
        ("variant".into(), variant.into()),
        ("metal".into(), "TopMetal2".into()),
        ("w".into(), format!("{w_um:.3}u")),
        ("gap".into(), format!("{gap_um:.3}u")),
        ("len".into(), format!("{len_um:.3}u")),
    ])
}

/// Estimates approximate PDK physical PCell parameters for one synthesized matching element.
#[must_use]
pub fn estimate_pdk_geometry(
    elem: &MatchElementKind,
    _f0_hz: f64,
    pdk: &str,
) -> BTreeMap<String, String> {
    match *elem {
        MatchElementKind::SeriesInd { l_h } | MatchElementKind::ShuntInd { l_h } => {
            estimate_spiral(l_h, pdk)
        }
        MatchElementKind::SeriesCap { c_f } | MatchElementKind::ShuntCap { c_f } => {
            estimate_mim(c_f, pdk)
        }
        MatchElementKind::SeriesTline { z0_ohm, len_m, .. } => {
            estimate_cpw(z0_ohm, len_m, "straight")
        }
        MatchElementKind::ShuntOpenStub { z0_ohm, len_m, .. } => {
            estimate_cpw(z0_ohm, len_m, "open_stub")
        }
        MatchElementKind::ShuntShortStub { z0_ohm, len_m, .. } => {
            estimate_cpw(z0_ohm, len_m, "short_stub")
        }
        MatchElementKind::ShuntSeriesLcTrap { l_h, c_f, .. } => {
            let mut m = estimate_spiral(l_h, pdk);
            let cm = estimate_mim(c_f, pdk);
            if let Some(cw) = cm.get("w") {
                m.insert("cap_w".into(), cw.clone());
                m.insert("cap_l".into(), cw.clone());
            }
            m
        }
        MatchElementKind::Transformer {
            turns_ratio,
            balun,
            l_pri_h,
            ..
        } => {
            let lp = l_pri_h.unwrap_or(0.25e-9);
            let mut m = estimate_spiral(lp, pdk);
            m.insert("pcell".into(), "xfmr_stacked".into());
            let ratio_str = if turns_ratio < 0.75 {
                "2:1"
            } else if turns_ratio > 1.35 {
                "1:2"
            } else {
                "1:1"
            };
            m.insert("ratio".into(), ratio_str.into());
            m.insert("balun".into(), balun.to_string());
            m
        }
    }
}

/// Emits a `rustschem.edit.v1` transactional batch (`op: "place"` + `op: "connect"`) placing
/// the synthesized elements of `cand` between nets `in_net` (source) and `out_net` (load),
/// referenced to `gnd_net`.
#[must_use]
pub fn build_schematic_edit_batch(
    cand: &MatchCandidate,
    base_rev: Option<&str>,
    in_net: &str,
    out_net: &str,
    gnd_net: &str,
) -> Value {
    let mut ops = Vec::new();
    let mut net_pins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut bind = |net: &str, refdes: &str, pin: &str| {
        net_pins
            .entry(net.to_owned())
            .or_default()
            .push(format!("{refdes}.{pin}"));
    };
    let series_count = cand
        .elements
        .iter()
        .filter(|e| {
            matches!(
                e.kind,
                MatchElementKind::SeriesInd { .. }
                    | MatchElementKind::SeriesCap { .. }
                    | MatchElementKind::SeriesTline { .. }
                    | MatchElementKind::Transformer { .. }
            )
        })
        .count();
    let mut series_seen = 0usize;
    let mut cur_net = in_net.to_owned();

    for (idx, elem) in cand.elements.iter().enumerate() {
        let x_mgu = (idx as i64) * 80_000;
        let next_series_net = |seen: &mut usize| -> String {
            *seen += 1;
            if *seen >= series_count {
                out_net.to_owned()
            } else {
                format!("mn_n{}", *seen)
            }
        };
        match elem.kind {
            MatchElementKind::SeriesInd { l_h } => {
                let nxt = next_series_net(&mut series_seen);
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "rf_ems:em_spiral_ind",
                    "origin": { "x": x_mgu, "y": 0 },
                    "params": { "l_nom": fmt_si(l_h) },
                }));
                bind(&cur_net, &elem.refdes, "P1");
                bind(&nxt, &elem.refdes, "P2");
                cur_net = nxt;
            }
            MatchElementKind::ShuntInd { l_h } => {
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "rf_ems:em_spiral_ind",
                    "origin": { "x": x_mgu, "y": -60_000 },
                    "params": { "l_nom": fmt_si(l_h) },
                }));
                bind(&cur_net, &elem.refdes, "P1");
                bind(gnd_net, &elem.refdes, "P2");
            }
            MatchElementKind::SeriesCap { c_f } => {
                let nxt = next_series_net(&mut series_seen);
                let mut params = serde_json::Map::new();
                params.insert("c".into(), json!(fmt_si(c_f)));
                if let (Some(w), Some(l)) = (elem.pdk_estimate.get("w"), elem.pdk_estimate.get("l"))
                {
                    params.insert("w".into(), json!(w));
                    params.insert("l".into(), json!(l));
                }
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "analog_basic:cap",
                    "origin": { "x": x_mgu, "y": 0 },
                    "params": params,
                }));
                bind(&cur_net, &elem.refdes, "P");
                bind(&nxt, &elem.refdes, "N");
                cur_net = nxt;
            }
            MatchElementKind::ShuntCap { c_f } => {
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "analog_basic:cap",
                    "origin": { "x": x_mgu, "y": -60_000 },
                    "params": { "c": fmt_si(c_f) },
                }));
                bind(&cur_net, &elem.refdes, "P");
                bind(gnd_net, &elem.refdes, "N");
            }
            MatchElementKind::SeriesTline {
                z0_ohm,
                len_m,
                eps_eff,
            } => {
                let nxt = next_series_net(&mut series_seen);
                let td = len_m * eps_eff.sqrt() / crate::C0;
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "rf_ems:tline",
                    "origin": { "x": x_mgu, "y": 0 },
                    "params": { "z0": fmt_si(z0_ohm), "td": fmt_si(td) },
                }));
                bind(&cur_net, &elem.refdes, "P1");
                bind(gnd_net, &elem.refdes, "N1");
                bind(&nxt, &elem.refdes, "P2");
                bind(gnd_net, &elem.refdes, "N2");
                cur_net = nxt;
            }
            MatchElementKind::ShuntOpenStub {
                z0_ohm,
                len_m,
                eps_eff,
            } => {
                let td = len_m * eps_eff.sqrt() / crate::C0;
                let open_net = format!("{}_open", elem.refdes);
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "rf_ems:tline",
                    "origin": { "x": x_mgu, "y": -60_000 },
                    "params": { "z0": fmt_si(z0_ohm), "td": fmt_si(td) },
                }));
                bind(&cur_net, &elem.refdes, "P1");
                bind(gnd_net, &elem.refdes, "N1");
                bind(&open_net, &elem.refdes, "P2");
                bind(gnd_net, &elem.refdes, "N2");
            }
            MatchElementKind::ShuntShortStub {
                z0_ohm,
                len_m,
                eps_eff,
            } => {
                let td = len_m * eps_eff.sqrt() / crate::C0;
                ops.push(json!({
                    "op": "place",
                    "refdes": elem.refdes,
                    "symbol": "rf_ems:tline",
                    "origin": { "x": x_mgu, "y": -60_000 },
                    "params": { "z0": fmt_si(z0_ohm), "td": fmt_si(td) },
                }));
                bind(&cur_net, &elem.refdes, "P1");
                bind(gnd_net, &elem.refdes, "N1");
                bind(gnd_net, &elem.refdes, "P2");
                bind(gnd_net, &elem.refdes, "N2");
            }
            MatchElementKind::ShuntSeriesLcTrap { l_h, c_f, .. } => {
                let mid = format!("{}_mid", elem.refdes);
                let l_ref = format!("L_{}", elem.refdes);
                let c_ref = format!("C_{}", elem.refdes);
                ops.push(json!({
                    "op": "place",
                    "refdes": l_ref,
                    "symbol": "rf_ems:em_spiral_ind",
                    "origin": { "x": x_mgu, "y": -50_000 },
                    "params": { "l_nom": fmt_si(l_h) },
                }));
                ops.push(json!({
                    "op": "place",
                    "refdes": c_ref,
                    "symbol": "analog_basic:cap",
                    "origin": { "x": x_mgu, "y": -110_000 },
                    "params": { "c": fmt_si(c_f) },
                }));
                bind(&cur_net, &l_ref, "P1");
                bind(&mid, &l_ref, "P2");
                bind(&mid, &c_ref, "P");
                bind(gnd_net, &c_ref, "N");
            }
            MatchElementKind::Transformer {
                turns_ratio, balun, ..
            } => {
                let nxt = next_series_net(&mut series_seen);
                if balun {
                    let nxt_n = format!("{nxt}_n");
                    ops.push(json!({
                        "op": "place",
                        "refdes": elem.refdes,
                        "symbol": "rf_ems:balun",
                        "origin": { "x": x_mgu, "y": 0 },
                        "params": { "n": format!("{turns_ratio:.4}"), "model": "balun_ideal" },
                    }));
                    bind(&cur_net, &elem.refdes, "P1");
                    bind(&nxt, &elem.refdes, "P2");
                    bind(&nxt_n, &elem.refdes, "P3");
                    bind(gnd_net, &elem.refdes, "REF");
                } else {
                    ops.push(json!({
                        "op": "place",
                        "refdes": elem.refdes,
                        "symbol": "rf_ems:em_xfmr",
                        "origin": { "x": x_mgu, "y": 0 },
                        "params": { "n": format!("{turns_ratio:.4}"), "model": "ideal_xfmr" },
                    }));
                    bind(&cur_net, &elem.refdes, "P1");
                    bind(gnd_net, &elem.refdes, "P2");
                    bind(&nxt, &elem.refdes, "P3");
                    bind(gnd_net, &elem.refdes, "P4");
                }
                cur_net = nxt;
            }
        }
    }
    for (net, pins) in net_pins {
        ops.push(json!({ "op": "connect", "net": net, "pins": pins }));
    }

    let mut obj = serde_json::Map::new();
    obj.insert("schema".into(), json!("rustschem.edit.v1"));
    if let Some(rev) = base_rev {
        obj.insert("base_rev".into(), json!(rev));
    }
    obj.insert("ops".into(), Value::Array(ops));
    Value::Object(obj)
}

/// Emits a `rustlayout.edit.v1` transactional batch placing the estimated RF PCells for `cand`.
#[must_use]
pub fn build_layout_edit_batch(cand: &MatchCandidate, base_rev: Option<&str>, cell: &str) -> Value {
    let mut ops = Vec::new();
    let mut cursor_x_nm = 0_i64;
    for elem in &cand.elements {
        let est = &elem.pdk_estimate;
        let kind = est
            .get("pcell")
            .cloned()
            .unwrap_or_else(|| "inductor2".into());
        let mut params = serde_json::Map::new();
        for (k, v) in est {
            if k != "pcell" && k != "cap_w" && k != "cap_l" {
                params.insert(k.clone(), json!(v));
            }
        }
        ops.push(json!({
            "op": "place_pcell",
            "cell": cell,
            "uid": format!("I_{}", elem.refdes),
            "name": elem.refdes,
            "kind": kind,
            "origin": [cursor_x_nm, 0],
            "params": params,
        }));
        cursor_x_nm += 180_000;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("schema".into(), json!("rustlayout.edit.v1"));
    if let Some(rev) = base_rev {
        obj.insert("base_rev".into(), json!(rev));
    }
    obj.insert("ops".into(), Value::Array(ops));
    Value::Object(obj)
}
