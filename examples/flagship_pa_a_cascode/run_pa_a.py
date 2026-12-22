#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Flagship PA-A: 28 GHz IHP SG13G2 Class-AB Cascode PA (npn13G2 + npn13G2v, VBIC 5T).

Executes the schematic/matching, large-signal RF/load-pull/2-tone/SOA/ngspice-47, and
adjoint re-centering + Paper & Ink plotting stages using real RustEDA engines and optional
black-box referees. Runs PCell layout, passive EM and cut-cell extraction, then checks
the chained diameter gradient and re-centers the extracted cascode under a DRC guard.
"""

from __future__ import annotations

import json
import math
from pathlib import Path
import shutil
import sys

sys.dont_write_bytecode = True
_COMMON_DIR = Path(__file__).resolve().parents[1] / "flagship_pa_common"
if str(_COMMON_DIR) not in sys.path:
    sys.path.insert(0, str(_COMMON_DIR))

from rf_pa_common import (  # noqa: E402
    build,
    cli,
    db,
    erc,
    find_ihp_pdk,
    find_osdi,
    fourier_last_period,
    ihp_pdk_snapshot,
    parse_wrdata,
    publish,
    render,
    require,
    require_complete,
    run_cmd,
    run_rusteda,
    run_rustspice,
    sanitize_receipt_paths,
    setup_pa,
    stage_records,
    sp_two_port_metrics,
    write_json,
)

NAME = "pa_a_cascode"
SHEET = "pa_a_cascode.rschem"
F0_HZ = 28.0e9

# Converged 50-ohm-matched Class-AB cascode baseline (Vcc = 3.0 V, npn13G2 + npn13G2v Nx=8 m=8).
NOMINAL = {
    "vcc": 3.0,
    "vb1": 0.7928143,
    "vb2": 1.80,
    "cim": 2.848251e-13,
    "rstab": 3.698220,
    "lim": 1.645402e-10,
    "rbal": 249.3999,
    "lc": 1.577585e-10,
    "rlc": 0.8,
    "com_s": 1.010421e-12,
    "com_p": 1.797504e-14,
    "lom": 6.580874e-11,
}


def build_schematic() -> dict[str, object]:
    """Stage 1a: capture PA-A in RustSchem, run auto-layout, strict ERC, and render Paper & Ink."""
    p = NOMINAL
    devices = [
        ("P1", "rf_ems:rf_port", {"P": "rfin", "N": "0"},
         {"num": "1", "z0": "50", "freq": "28G", "pwr_dbm": "-2"}),
        ("P2", "rf_ems:rf_port", {"P": "rfout", "N": "0"}, {"num": "2", "z0": "50"}),
        ("Vcc", "analog_basic:vdc", {"P": "vcc", "N": "0"}, {"dc": f"{p['vcc']}"}),
        ("Vb1", "analog_basic:vdc", {"P": "vb1", "N": "0"}, {"dc": f"{p['vb1']:.6f}"}),
        ("Vb2", "analog_basic:vdc", {"P": "vb2", "N": "0"}, {"dc": f"{p['vb2']}"}),
        ("Cdc_in", "analog_basic:cap", {"P": "rfin", "N": "in1"}, {"c": "5p"}),
        ("Cim", "analog_basic:cap", {"P": "in1", "N": "0"}, {"c": f"{p['cim']*1e15:.3f}f"}),
        ("Rstab", "analog_basic:res", {"P": "in1", "N": "in2"}, {"r": f"{p['rstab']:.4f}"}),
        ("Lim", "analog_basic:ind", {"P": "in2", "N": "b1"}, {"l": f"{p['lim']*1e12:.3f}p"}),
        ("Rbal", "analog_basic:res", {"P": "vb1", "N": "vb_r"}, {"r": f"{p['rbal']:.3f}"}),
        ("Cb_rf", "analog_basic:cap", {"P": "vb_r", "N": "0"}, {"c": "20p"}),
        ("Lb", "analog_basic:ind", {"P": "vb_r", "N": "b1"}, {"l": "3n"}),
        ("Q1", "ihp:npn13G2", {"C": "m", "B": "b1", "E": "0", "BN": "0"}, {"Nx": "8", "m": "8"}),
        ("Cb2", "analog_basic:cap", {"P": "vb2", "N": "0"}, {"c": "20p"}),
        ("Rb2", "analog_basic:res", {"P": "vb2", "N": "b2"}, {"r": "2"}),
        ("Q2", "ihp:npn13G2v", {"C": "c2", "B": "b2", "E": "m", "BN": "0"}, {"Nx": "8", "m": "8"}),
        ("Lc", "analog_basic:ind", {"P": "vcc", "N": "c2_i"}, {"l": f"{p['lc']*1e12:.3f}p"}),
        ("Rlc", "analog_basic:res", {"P": "c2_i", "N": "c2"}, {"r": f"{p['rlc']}"}),
        ("Cout_m", "analog_basic:cap", {"P": "c2", "N": "out1"}, {"c": f"{p['com_s']*1e12:.4f}p"}),
        ("Com_p", "analog_basic:cap", {"P": "out1", "N": "0"}, {"c": f"{p['com_p']*1e15:.3f}f"}),
        ("Lom", "analog_basic:ind", {"P": "out1", "N": "rfout"}, {"l": f"{p['lom']*1e12:.3f}p"}),
    ]
    analyses = {
        "op": {},
        "sp": {"sweep": "lin", "points": 120, "f_start": "1G", "f_stop": "60G", "noise": True},
        "hb": {"fund": "28G", "nharm": 7},
    }
    annotations = [
        {"op": "add_annotation", "id": "title", "style": "title",
         "pos": {"x": -400000, "y": 320000},
         "text": "PA-A: 28 GHz IHP SG13G2 Class-AB Cascode PA"},
        {"op": "add_annotation", "id": "subtitle",
         "pos": {"x": -400000, "y": 270000},
         "text": "npn13G2 + npn13G2v (Nx=8, m=8)   Vcc = 3.0 V   50 ohm IMN/OMN"},
    ]
    revs = build(SHEET, devices, analyses, annotations=annotations)
    erc_rep = erc(SHEET)
    figs = render("pa_a_schematic", SHEET, formats=("svg", "pdf", "png"))
    cdl_path = Path("pa_a_cascode.cdl")
    cli("netlist", SHEET, "--dialect", "cdl", "--out", str(cdl_path))
    require(cdl_path.is_file() and cdl_path.stat().st_size > 100, "CDL export failed")
    return {"sheet": SHEET, "revisions": revs, "erc": erc_rep, "figures": figs, "cdl": cdl_path.name}


def deck_body(pdk: Path, p: dict[str, float]) -> str:
    return (
        "* PA-A 28 GHz IHP SG13G2 Class-AB Cascode PA\n"
        f'.lib "{pdk}/libs.tech/ngspice/models/cornerHBT.lib" hbt_typ\n'
        f"Vcc vcc 0 dc {p['vcc']:.12g}\n"
        f"Vb1 vb1 0 dc {p['vb1']:.15e}\n"
        f"Vb2 vb2 0 dc {p['vb2']:.12g}\n"
        "Cdc_in rfin in1 5p\n"
        f"Cim in1 0 {p['cim']:.15e}\n"
        f"Rstab in1 in2 {p['rstab']:.15e}\n"
        f"Lim in2 b1 {p['lim']:.15e}\n"
        f"Rbal vb1 vb_r {p['rbal']:.15e}\n"
        "Cb_rf vb_r 0 20p\n"
        "Lb vb_r b1 3n\n"
        "Xq1 m b1 0 0 npn13G2 Nx=8 m=8\n"
        "Cb2 vb2 0 20p\n"
        "Rb2 vb2 b2 2.0\n"
        "Xq2 c2 b2 m 0 npn13G2v Nx=8 m=8\n"
        f"Lc vcc c2_i {p['lc']:.15e}\n"
        f"Rlc c2_i c2 {p['rlc']:.12g}\n"
        f"Cout_m c2 out1 {p['com_s']:.15e}\n"
        f"Com_p out1 0 {p['com_p']:.15e}\n"
        f"Lom out1 rfout {p['lom']:.15e}\n"
    )


def run_large_signal(bins: dict[str, Path | None], threads: int, run_ngspice: bool) -> dict[str, object]:
    """Stage 1b + 2: .sp, rustschem match, .hb Pin sweep, load-pull, 2-tone IMD3, DLL, ngspice."""
    pdk = find_ihp_pdk()
    osdi = find_osdi("vbic_1p3_5t.osdi")
    rs = bins["rustspice"]
    require(rs is not None, "rustspice missing")
    body = deck_body(pdk, NOMINAL)

    # 1. Broadband .sp (1-60 GHz) + noise
    sp_deck = Path("pa_a_sp.sp")
    sp_json = Path("pa_a_sp.json")
    sp_deck.write_text(
        body
        + "P1 rfin 0 portnum=1 z0=50\nP2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.sp lin 119 1G 60G 1\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, sp_deck, sp_json=sp_json, threads=threads)
    sp = json.loads(sp_json.read_text(encoding="utf-8"))
    i28 = min(range(len(sp["frequencies"])), key=lambda i: abs(sp["frequencies"][i] - F0_HZ))
    m28 = sp_two_port_metrics(sp["s_matrices"][i28])
    m28["freq_ghz"] = sp["frequencies"][i28] / 1e9
    m28["nf_db"] = sp["nf_db"][i28]
    min_k, min_k_f = min((k, f / 1e9) for k, f in zip(sp["rollett_k"], sp["frequencies"]))
    m28["min_k_1_60g"] = min_k
    m28["min_k_freq_ghz"] = min_k_f

    # 2. Load-pull at collector-matched 50-ohm port (VSWR <= 3.0, 3 rings x 12 pts + center = 37 pts)
    lp_deck = Path("pa_a_lp.sp")
    lp_json = Path("pa_a_lp.json")
    lp_deck.write_text(
        body
        + "P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm=-3.0\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n"
        + ".hb fund=28G nharm=7\n"
        + ".loadpull port=2 freq=28G vswr_max=3.0 rings=3 ring_pts=12\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, lp_deck, sweep_json=lp_json, threads=threads, hb_gmres_threshold=8000, soa_pdk="ihp-sg13g2")
    lp = json.loads(lp_json.read_text(encoding="utf-8"))
    lp_conv = sum(1 for pt in lp["points"] if pt["converged"])
    lp_tot = len(lp["points"])
    require(lp_conv == lp_tot and lp_tot > 1, f"Load-pull incomplete: {lp_conv}/{lp_tot}")

    # 3. Synthesize matching network from real --from-loadpull and --from-sp
    match_lp = cli(
        "match", "--from-loadpull", str(lp_json), "--lp-metric", "pae",
        "--z-load", "50", "--topology", "auto", "--pdk", "ihp-sg13g2",
        "--out-schem-edit", "pa_a_match_sch.json",
        "--out-layout-edit", "pa_a_match_lay.json",
    )
    match_sp = cli(
        "match", "--from-sp", str(sp_json), "--sp-port", "1",
        "--z-load", "50", "--f0", "28G", "--topology", "auto", "--pdk", "ihp-sg13g2",
    )

    # 4. Pin sweep (-12..+4 dBm, 1 dB step) + SOA + OP1dB / Psat / PAE_peak
    sw_deck = Path("pa_a_sweep.sp")
    sw_json = Path("pa_a_sweep.json")
    sw_deck.write_text(
        body
        + ".param PIN=-3\n"
        + "P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm={PIN}\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n"
        + ".hb fund=28G nharm=7\n.step param PIN -12 4 1\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, sw_deck, sweep_json=sw_json, threads=threads, hb_gmres_threshold=8000, soa_pdk="ihp-sg13g2")
    sw = json.loads(sw_json.read_text(encoding="utf-8"))
    pts = [pt for pt in sw["points"] if pt["converged"]]
    g_lin = pts[0]["gain_db"]
    op1db = None
    for a, b in zip(pts, pts[1:]):
        if a["gain_db"] >= g_lin - 1.0 >= b["gain_db"]:
            t = (a["gain_db"] - (g_lin - 1.0)) / max(a["gain_db"] - b["gain_db"], 1e-12)
            op1db = a["pout_dbm"] + t * (b["pout_dbm"] - a["pout_dbm"])
            break
    psat = max(pt["pout_dbm"] for pt in pts)
    best_pae_pt = max(pts, key=lambda pt: pt["pae_pct"])
    soa_errors = sum(
        1 for pt in pts for v in pt.get("soa_violations", []) if v.get("severity") == "error"
    )
    soa_warnings_at_peak = len(best_pae_pt.get("soa_violations", []))

    # 5. Single-tone HB at peak PAE (Pin = -3 dBm) for dynamic load-line + ngspice-47 parity
    hb_deck = Path("pa_a_hb_peak.sp")
    hb_json = Path("pa_a_hb_peak.json")
    hb_deck.write_text(
        body
        + "P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm=-3.0\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.hb fund=28G nharm=9\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, hb_deck, hb_json=hb_json, threads=threads, hb_gmres_threshold=8000, soa_pdk="ihp-sg13g2")
    hb_sum = json.loads(hb_json.read_text(encoding="utf-8"))["summary"]

    # 6. Two-tone HB (28.0 / 28.01 GHz @ -14 dBm/tone) for IMD3 / OIP3
    tt_deck = Path("pa_a_twotone.sp")
    tt_json = Path("pa_a_twotone.json")
    tt_deck.write_text(
        body
        + "P1 rfin 0 portnum=1 z0=50 type=twotone freq=28G dbm=-14 freq2=28.01G dbm2=-14\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n"
        + ".hb fund=(28G,28.01G) nharm=(3,3) maxorder=4\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, tt_deck, hb_json=tt_json, threads=threads, hb_gmres_threshold=12000)
    tt_sum = json.loads(tt_json.read_text(encoding="utf-8"))["summary"]

    # 7. Independent ngspice-47 transient cross-check at Pin = -3 dBm (zero-RF + RF steady state)
    ng_rec: dict[str, object] = {"skipped": True}
    ng = bins["ngspice"]
    if run_ngspice and ng is not None:
        ng_z = Path("pa_a_ng_zero.sp")
        ng_z_txt = Path("pa_a_ng_zero.txt")
        ng_z.write_text(
            body
            + "Rs rfin 0 50\nRl rfout 0 50\n.options method=gear reltol=1e-4 abstol=1e-12\n"
            + f".control\npre_osdi {osdi}\nset wr_singlescale\n"
            + f"tran 5p 20n 0 5p\nwrdata {ng_z_txt.name} v(c2) i(Vcc)\nquit\n.endc\n.end\n",
            encoding="utf-8",
        )
        run_cmd([ng, "-b", ng_z], timeout=120)
        rz = parse_wrdata(ng_z_txt, singlescale=True)
        z_ripple = max(r[1] for r in rz) - min(r[1] for r in rz)

        pav_w = 10.0 ** (-3.0 / 10.0) / 1000.0
        vs_pk = math.sqrt(8.0 * 50.0 * pav_w)
        ng_rf = Path("pa_a_ng_rf.sp")
        ng_rf_txt = Path("pa_a_ng_rf.txt")
        ng_rf.write_text(
            body
            + f"V1 src 0 dc 0 sin(0 {vs_pk:.12f} 28G)\nRs src rfin 50\nRl rfout 0 50\n"
            + ".options method=trap reltol=1e-5 abstol=1e-13\n"
            + f".control\npre_osdi {osdi}\nset wr_singlescale\n"
            + f"tran 2.790178571428571e-13 50n 49.9n 2.790178571428571e-13\n"
            + f"wrdata {ng_rf_txt.name} v(rfout) i(Vcc) i(Vb1) i(Vb2) v(rfin) i(V1)\nquit\n.endc\n.end\n",
            encoding="utf-8",
        )
        run_cmd([ng, "-b", ng_rf], timeout=180)
        rr = parse_wrdata(ng_rf_txt, singlescale=True)
        _, vo = fourier_last_period(rr, F0_HZ, 1)
        ivcc, _ = fourier_last_period(rr, F0_HZ, 2)
        ivb1, _ = fourier_last_period(rr, F0_HZ, 3)
        ivb2, _ = fourier_last_period(rr, F0_HZ, 4)
        _, vr = fourier_last_period(rr, F0_HZ, 5)
        _, ii_neg = fourier_last_period(rr, F0_HZ, 6)
        pout_w = abs(vo) ** 2 / 100.0
        pout_dbm = 10.0 * math.log10(pout_w * 1e3)
        pin_del_w = 0.5 * (vr * (-ii_neg).conjugate()).real
        pdc_w = -(ivcc * NOMINAL["vcc"] + ivb1 * NOMINAL["vb1"] + ivb2 * NOMINAL["vb2"])
        pae_del = (pout_w - pin_del_w) / pdc_w * 100.0
        ng_rec = {
            "skipped": False,
            "zero_rf_ripple_v": z_ripple,
            "zero_rf_stable": z_ripple < 1e-3,
            "pin_dbm": -3.0,
            "ng_pout_dbm": pout_dbm,
            "hb_pout_dbm": hb_sum["pout_dbm"],
            "delta_pout_db": abs(pout_dbm - hb_sum["pout_dbm"]),
            "ng_pae_pct": pae_del,
            "hb_pae_pct": hb_sum["pae_pct"],
            "delta_pae_pp": abs(pae_del - hb_sum["pae_pct"]),
            "ng_pdc_w": pdc_w,
            "hb_pdc_w": hb_sum["pdc_w"],
        }
        require(ng_rec["zero_rf_stable"], f"PA-A zero-RF ripple {z_ripple}")
        require(ng_rec["delta_pout_db"] <= 0.05, f"PA-A ngspice ΔPout={ng_rec['delta_pout_db']}")
        require(ng_rec["delta_pae_pp"] <= 0.25, f"PA-A ngspice ΔPAE={ng_rec['delta_pae_pp']}")

    # 8. Paper & Ink publication figures (SVG + PDF + PNG)
    plots = {
        "load_pull": publish("pa_a_load_pull", "plot", str(lp_json), "--kind", "load_pull_smith"),
        "power_sweep": publish("pa_a_power_sweep", "plot", str(sw_json), "--kind", "pa_power_sweep"),
        "stability": publish("pa_a_stability", "plot", str(sp_json), "--kind", "stability_circles"),
        "dynamic_load_line": publish(
            "pa_a_load_line", "plot", str(hb_json), "--kind", "dynamic_load_line",
            "--expr", "v(c2)", "--expr", "i(Lc)",
        ),
        "bode_s21": publish(
            "pa_a_bode", "plot", str(sp_json), "--kind", "bode",
            "--expr", "s21", "--expr", "s11",
        ),
    }

    return {
        "sp_28ghz": m28,
        "load_pull": {"converged": lp_conv, "total": lp_tot, "optimum": lp.get("optimum")},
        "match_from_loadpull_top": match_lp["report"]["candidates"][0],
        "match_from_sp_top": match_sp["report"]["candidates"][0],
        "sweep": {
            "converged": len(pts),
            "total": len(sw["points"]),
            "g_lin_db": g_lin,
            "op1db_dbm": op1db,
            "psat_dbm": psat,
            "pae_peak_pct": best_pae_pt["pae_pct"],
            "pae_peak_pin_dbm": best_pae_pt["pin_dbm"],
            "dt_k_at_peak_pae": best_pae_pt.get("max_dt_k"),
            "soa_errors": soa_errors,
            "soa_warnings_at_peak": soa_warnings_at_peak,
        },
        "twotone": {
            "pin_per_tone_dbm": -14.0,
            "imd3_dbc": tt_sum.get("imd3_dbc"),
            "oip3_dbm": tt_sum.get("oip3_dbm"),
            "iip3_dbm": tt_sum.get("iip3_dbm"),
        },
        "ngspice_47": ng_rec,
        "plots": plots,
    }


def run_circuit_recenter_opt(bins: dict[str, Path | None], threads: int) -> dict[str, object]:
    """Stage 6 (circuit): detune PA-A by +15% Lc/Lim and recover via native RustSpice adjoint."""
    pdk = find_ihp_pdk()
    osdi = find_osdi("vbic_1p3_5t.osdi")
    rusteda = bins["rusteda"]
    require(rusteda is not None, "rusteda missing")

    tpl_common = (
        "* PA-A native adjoint re-centering\n"
        f'.lib "{pdk}/libs.tech/ngspice/models/cornerHBT.lib" hbt_typ\n'
        f"Vcc vcc 0 dc {NOMINAL['vcc']:.12g}\n"
        "Vb1 vb1 0 dc {{vb1}}\n"
        f"Vb2 vb2 0 dc {NOMINAL['vb2']:.12g}\n"
        "Cdc_in rfin in1 5p\n"
        "Cim in1 0 {{cim}}\n"
        "Rstab in1 in2 {{rstab}}\n"
        f"Lim in2 b1 {NOMINAL['lim']*1.15:.15e}\n"
        f"Rbal vb1 vb_r {NOMINAL['rbal']:.15e}\n"
        "Cb_rf vb_r 0 20p\n"
        "Lb vb_r b1 3n\n"
        "Xq1 m b1 0 0 npn13G2 Nx=8 m=8\n"
        "Cb2 vb2 0 20p\n"
        "Rb2 vb2 b2 2.0\n"
        "Xq2 c2 b2 m 0 npn13G2v Nx=8 m=8\n"
        f"Lc vcc c2_i {NOMINAL['lc']*1.15:.15e}\n"
        f"Rlc c2_i c2 {NOMINAL['rlc']:.12g}\n"
        "Cout_m c2 out1 {{com_s}}\n"
        "Com_p out1 0 {{com_p}}\n"
        "Lom out1 rfout {{lom}}\n"
    )
    hb_tpl = Path("pa_a_opt_hb.tpl.sp")
    sp_tpl = Path("pa_a_opt_sp.tpl.sp")
    hb_tpl.write_text(
        tpl_common
        + "P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm=-2.0\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.hb fund=28G nharm=7\n.end\n",
        encoding="utf-8",
    )
    sp_tpl.write_text(
        tpl_common
        + "P1 rfin 0 portnum=1 z0=50\nP2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.sp lin 1 28G 28G 0\n.end\n",
        encoding="utf-8",
    )
    rev = cli("inspect", SHEET)["rev"]
    spec = {
        "schema": "rusteda.rf-opt.v1",
        "design": NAME,
        "schematic_base_rev": rev,
        "config": {
            "max_outer_iters": 6, "max_inner_iters": 14,
            "grad_tol": 2e-2, "constraint_tol": 2e-2,
            "initial_rho": 6.0, "max_line_search": 8,
        },
        "variables": [
            {"name": "vb1", "initial": NOMINAL["vb1"], "lower": 0.72, "upper": 0.85, "scale": 0.05,
             "bindings": [{"kind": "schematic_param", "refdes": "Vb1", "key": "dc"}]},
            {"name": "cim", "initial": NOMINAL["cim"], "lower": 0.05e-12, "upper": 1.5e-12, "scale": 0.2e-12,
             "bindings": [{"kind": "schematic_param", "refdes": "Cim", "key": "c"}]},
            {"name": "rstab", "initial": NOMINAL["rstab"], "lower": 1.5, "upper": 20.0, "scale": 4.0,
             "bindings": [{"kind": "schematic_param", "refdes": "Rstab", "key": "r"}]},
            {"name": "com_s", "initial": NOMINAL["com_s"], "lower": 0.15e-12, "upper": 4.0e-12, "scale": 0.4e-12,
             "bindings": [{"kind": "schematic_param", "refdes": "Cout_m", "key": "c"}]},
            {"name": "com_p", "initial": NOMINAL["com_p"], "lower": 0.01e-12, "upper": 0.6e-12, "scale": 0.08e-12,
             "bindings": [{"kind": "schematic_param", "refdes": "Com_p", "key": "c"}]},
            {"name": "lom", "initial": NOMINAL["lom"], "lower": 0.01e-9, "upper": 0.4e-9, "scale": 0.1e-9,
             "bindings": [{"kind": "schematic_param", "refdes": "Lom", "key": "l"}]},
        ],
        "native_spice": {
            "hb_deck_template": str(hb_tpl.resolve()),
            "sp_deck_template": str(sp_tpl.resolve()),
            "sp_freq_hz": F0_HZ,
            "threads": threads,
            "hb_gmres_threshold": 8000,
            "hb_peaks": ["Xq2.vce"],
            "objectives": [{"source": "hb", "metric": "pae_pct", "sense": "maximize", "weight": 0.1}],
            "constraints": [
                {"source": "sp", "metric": "rollett_k", "op": "ge", "limit": 1.15, "scale": 0.5},
                {"source": "sp", "metric": "s11_db", "op": "le", "limit": -10.0, "scale": 5.0},
                {"source": "sp", "metric": "s21_db", "op": "ge", "limit": 15.0, "scale": 3.0},
                {"source": "hb", "metric": "pout_dbm", "op": "ge", "limit": 14.6, "scale": 2.0},
                {"source": "hb", "metric": "vce_pk:Xq2", "op": "le", "limit": 3.85, "scale": 0.5},
            ],
            "param_map": {
                "vb1": [{"param": "Vb1.dc"}],
                "cim": [{"param": "Cim.c"}],
                "rstab": [{"param": "Rstab.r"}],
                "com_s": [{"param": "Cout_m.c"}],
                "com_p": [{"param": "Com_p.c"}],
                "lom": [{"param": "Lom.l"}],
            },
        },
    }
    spec_path = Path("pa_a_opt_spec.json")
    write_json(spec_path, spec)
    out_dir = Path("opt_recenter")
    shutil.rmtree(out_dir, ignore_errors=True)
    run_rusteda(rusteda, "flow", "rf-opt", "--spec", spec_path, "--output", out_dir, check=False)
    rec_path = out_dir / "rf_opt_receipt.json"
    require(rec_path.is_file(), "rf-opt did not emit receipt")
    rec = json.loads(rec_path.read_text(encoding="utf-8"))
    # Dry-run verify the emitted base_rev-guarded rustschem.edit.v1 batch!
    batch_path = out_dir / "schematic_edit.json"
    dry = cli("edit", SHEET, "--base-rev", rev, "--ops", str(batch_path), "--dry-run")
    require(not dry["written"] and dry["prev_rev"] == rev, "dry-run batch check failed")
    res = rec["result"]
    c = res["constraints"]
    e1_sp_path = out_dir / "evals" / "eval_0001_sp.json"
    e1_hb_path = out_dir / "evals" / "eval_0001_hb.json"
    before: dict[str, object] = {}
    if e1_sp_path.is_file():
        e1_sp = json.loads(e1_sp_path.read_text(encoding="utf-8"))
        m1 = sp_two_port_metrics(e1_sp["s_matrices"][0])
        before.update({"rollett_k": m1["rollett_k"], "s11_db": m1["s11_db"], "s21_db": m1["s21_db"]})
    if e1_hb_path.is_file():
        e1_hb = json.loads(e1_hb_path.read_text(encoding="utf-8"))
        summ = e1_hb.get("summary", {})
        if "pout_dbm" in summ:
            before["pout_dbm"] = summ["pout_dbm"]
        if "pae_pct" in summ:
            before["pae_pct"] = summ["pae_pct"]
    return {
        "detune": "+15% Lc and Lim",
        "status": rec["status"],
        "evaluations": res["evaluations"],
        "before_detuned": before,
        "pae_pct": -10.0 * res["objective"],
        "max_violation": res["max_violation"],
        "recovered": {
            "rollett_k": 1.15 - 0.5 * c[0],
            "s11_db": -10.0 + 5.0 * c[1],
            "s21_db": 15.0 - 3.0 * c[2],
            "pout_dbm": 14.6 - 2.0 * c[3],
            "vce_pk_v": 3.85 + 0.5 * c[4],
        },
        "schematic_batch_dry_run_ok": True,
    }


def main() -> None:
    from stage3_layouts import run_stage3_pa_a
    from stage456_ab import run_post_em

    args, bins = setup_pa(NAME)
    stage1 = build_schematic()
    stage2 = run_large_signal(bins, args.threads, not args.skip_referees)
    stage3 = run_stage3_pa_a(bins, run_referees=not args.skip_referees)
    stage6_opt = run_circuit_recenter_opt(bins, args.threads)
    stage4, stage5, post_opt = run_post_em(
        bins, args, stage3, SHEET, deck_body(find_ihp_pdk(), NOMINAL), NOMINAL, diff=False,
    )
    receipt = {
        "schema": "rusteda.rf-flagship-receipt.v1",
        "flagship": NAME,
        "pdk": "ihp-sg13g2",
        "pdk_snapshot": ihp_pdk_snapshot(find_ihp_pdk()),
        "freq_ghz": 28.0,
        **stage_records({
            "stage1_schematic_and_match": {"stage1": stage1},
            "stage2_large_signal_rf_and_ngspice": {"stage2": stage2},
            "stage3_rf_pcell_layout_drc_lvs": {"stage3_layout": stage3},
            "stage4_rustems_and_palace": {"stage4_em": stage4},
            "stage5_rf_extract_per_block_and_coupled": {"stage5_rf_extract": stage5},
            "stage6_plots_and_circuit_adjoint_recenter": {
                "stage6_recenter": stage6_opt,
                "stage6_post_em_pcell_opt": post_opt,
            },
        }),
    }
    write_json(f"{NAME}_receipt.json", sanitize_receipt_paths(receipt))
    require_complete(args, receipt)
    print(json.dumps({
        "flagship": NAME,
        "s21_db": round(stage2["sp_28ghz"]["s21_db"], 2),
        "s11_db": round(stage2["sp_28ghz"]["s11_db"], 2),
        "k_28g": round(stage2["sp_28ghz"]["rollett_k"], 3),
        "psat_dbm": round(stage2["sweep"]["psat_dbm"], 2),
        "pae_peak_pct": round(stage2["sweep"]["pae_peak_pct"], 2),
        "lp_conv": f"{stage2['load_pull']['converged']}/{stage2['load_pull']['total']}",
        "ngspice_dpout_db": round(stage2["ngspice_47"].get("delta_pout_db", -1), 5),
        "opt_viol": round(stage6_opt["max_violation"], 4),
        "post_em_pae_pct": round(post_opt["recovered"]["pae_pct"], 2),
        "post_em_opt_status": post_opt["status"],
        "stages_pending": receipt["stages_pending"],
    }))


if __name__ == "__main__":
    main()
