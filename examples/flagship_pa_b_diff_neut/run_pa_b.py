#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Flagship PA-B: 28 GHz IHP SG13G2 Differential Neutralized Class-AB PA (npn13G2 VBIC 5T).

Includes mandatory center-tap RC common-mode dampers on both base and collector bias feeds
(because cross-coupled neutralization capacitors Cneut cancel C_bc differentially but add in
common mode). Executes schematic/matching, large-signal RF/load-pull/2-tone/SOA/ngspice-47,
PCell layout, EM and cut-cell extraction, and symmetric adjoint re-centering with an
extracted center-tapped bias winding.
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

NAME = "pa_b_diff_neut"
SHEET = "pa_b_diff_neut.rschem"
F0_HZ = 28.0e9

NOMINAL = {
    "vcc": 1.6,
    "vb": 0.827436,
    "cim": 6.03813e-14,
    "rstab": 27.1593,
    "lim": 8.21439e-10,
    "cneut": 5.49570e-14,
    "lc": 1.44036e-10,
    "lom": 4.44007e-11,
    "com": 3.60616e-14,
}


def build_schematic() -> dict[str, object]:
    """Stage 1a: capture PA-B with rf_ems:balun, cross-coupled Cneut, and CM RC dampers."""
    p = NOMINAL
    devices = [
        ("P1", "rf_ems:rf_port", {"P": "rfin", "N": "0"},
         {"num": "1", "z0": "50", "freq": "28G", "pwr_dbm": "0"}),
        ("P2", "rf_ems:rf_port", {"P": "rfout", "N": "0"}, {"num": "2", "z0": "50"}),
        ("Vcc", "analog_basic:vdc", {"P": "vcc", "N": "0"}, {"dc": f"{p['vcc']}"}),
        ("Vb", "analog_basic:vdc", {"P": "vb", "N": "0"}, {"dc": f"{p['vb']:.6f}"}),
        ("Cdc_in", "analog_basic:cap", {"P": "rfin", "N": "in1"}, {"c": "5p"}),
        ("Cim", "analog_basic:cap", {"P": "in1", "N": "0"}, {"c": f"{p['cim']*1e15:.3f}f"}),
        ("Rstab", "analog_basic:res", {"P": "in1", "N": "in2"}, {"r": f"{p['rstab']:.4f}"}),
        ("Lim", "analog_basic:ind", {"P": "in2", "N": "in3"}, {"l": f"{p['lim']*1e12:.3f}p"}),
        ("B_in", "rf_ems:balun", {"P1": "in3", "P2": "bp", "P3": "bn", "REF": "0"}, {"z0": "50", "n": "0.6"}),
        ("Cin_p", "analog_basic:cap", {"P": "bp", "N": "bp2"}, {"c": "3p"}),
        ("Cin_n", "analog_basic:cap", {"P": "bn", "N": "bn2"}, {"c": "3p"}),
        ("Rbal", "analog_basic:res", {"P": "vb", "N": "vb_r"}, {"r": "100"}),
        ("Rcm_b", "analog_basic:res", {"P": "vb_r", "N": "vb_c"}, {"r": "150"}),
        ("Cb_rf", "analog_basic:cap", {"P": "vb_c", "N": "0"}, {"c": "20p"}),
        ("Lbp", "analog_basic:ind", {"P": "vb_r", "N": "bp2"}, {"l": "3n"}),
        ("Lbn", "analog_basic:ind", {"P": "vb_r", "N": "bn2"}, {"l": "3n"}),
        ("Qp", "ihp:npn13G2", {"C": "cp", "B": "bp2", "E": "0", "BN": "0"}, {"Nx": "8", "m": "4"}),
        ("Qn", "ihp:npn13G2", {"C": "cn", "B": "bn2", "E": "0", "BN": "0"}, {"Nx": "8", "m": "4"}),
        ("Cnp", "analog_basic:cap", {"P": "bp2", "N": "cn"}, {"c": f"{p['cneut']*1e15:.3f}f"}),
        ("Cnn", "analog_basic:cap", {"P": "bn2", "N": "cp"}, {"c": f"{p['cneut']*1e15:.3f}f"}),
        ("Lct", "analog_basic:ind", {"P": "vcc", "N": "vcc_ct"}, {"l": "0.25n"}),
        ("Rcm_c", "analog_basic:res", {"P": "vcc_ct", "N": "vcc_d"}, {"r": "15"}),
        ("Ccm_c", "analog_basic:cap", {"P": "vcc_d", "N": "0"}, {"c": "5p"}),
        ("Lcp", "analog_basic:ind", {"P": "vcc_ct", "N": "cp_i"}, {"l": f"{p['lc']*1e12:.3f}p"}),
        ("Rlp", "analog_basic:res", {"P": "cp_i", "N": "cp"}, {"r": "0.8"}),
        ("Lcn", "analog_basic:ind", {"P": "vcc_ct", "N": "cn_i"}, {"l": f"{p['lc']*1e12:.3f}p"}),
        ("Rln", "analog_basic:res", {"P": "cn_i", "N": "cn"}, {"r": "0.8"}),
        ("Cout_p", "analog_basic:cap", {"P": "cp", "N": "cp2"}, {"c": "3p"}),
        ("Cout_n", "analog_basic:cap", {"P": "cn", "N": "cn2"}, {"c": "3p"}),
        ("B_out", "rf_ems:balun", {"P1": "out1", "P2": "cp2", "P3": "cn2", "REF": "0"}, {"z0": "50", "n": "1.0"}),
        ("Lom", "analog_basic:ind", {"P": "out1", "N": "rfout"}, {"l": f"{p['lom']*1e12:.3f}p"}),
        ("Com", "analog_basic:cap", {"P": "rfout", "N": "0"}, {"c": f"{p['com']*1e15:.3f}f"}),
    ]
    analyses = {
        "op": {},
        "sp": {"sweep": "lin", "points": 119, "f_start": "1G", "f_stop": "60G", "noise": True},
        "hb": {"fund": "28G", "nharm": 7},
    }
    annotations = [
        {"op": "add_annotation", "id": "title", "style": "title",
         "pos": {"x": -480000, "y": 360000},
         "text": "PA-B: 28 GHz Differential Neutralized Class-AB PA"},
        {"op": "add_annotation", "id": "subtitle",
         "pos": {"x": -480000, "y": 310000},
         "text": "npn13G2 (Nx=8, m=4)   Cneut = 55.0 fF   CT RC CM dampers   Vcc = 1.6 V"},
    ]
    revs = build(SHEET, devices, analyses, annotations=annotations)
    erc_rep = erc(SHEET)
    figs = render("pa_b_schematic", SHEET, formats=("svg", "pdf", "png"))
    cdl_path = Path("pa_b_diff_neut.cdl")
    cli("netlist", SHEET, "--dialect", "cdl", "--out", str(cdl_path))
    return {"sheet": SHEET, "revisions": revs, "erc": erc_rep, "figures": figs, "cdl": cdl_path.name}


def deck_body(pdk: Path, p: dict[str, float]) -> str:
    return (
        "* PA-B 28 GHz IHP SG13G2 Differential Neutralized PA (CM-stabilized)\n"
        f'.lib "{pdk}/libs.tech/ngspice/models/cornerHBT.lib" hbt_typ\n'
        f"Vcc vcc 0 dc {p['vcc']:.12g}\n"
        f"Vb vb 0 dc {p['vb']:.15e}\n"
        "Cdc_in rfin in1 5p\n"
        f"Cim in1 0 {p['cim']:.15e}\n"
        f"Rstab in1 in2 {p['rstab']:.15e}\n"
        f"Lim in2 in3 {p['lim']:.15e}\n"
        "XB_in in3 bp bn 0 balun_ideal n=0.6\n"
        "Cin_p bp bp2 3p\nCin_n bn bn2 3p\n"
        "Rbal vb vb_r 100\nRcm_b vb_r vb_c 150\nCb_rf vb_c 0 20p\n"
        "Lbp vb_r bp2 3n\nLbn vb_r bn2 3n\n"
        "Xqp cp bp2 0 0 npn13G2 Nx=8 m=4\n"
        "Xqn cn bn2 0 0 npn13G2 Nx=8 m=4\n"
        f"Cnp bp2 cn {p['cneut']:.15e}\n"
        f"Cnn bn2 cp {p['cneut']:.15e}\n"
        "Lct vcc vcc_ct 0.25n\nRcm_c vcc_ct vcc_d 15\nCcm_c vcc_d 0 5p\n"
        f"Lcp vcc_ct cp_i {p['lc']:.15e}\nRlp cp_i cp 0.8\n"
        f"Lcn vcc_ct cn_i {p['lc']:.15e}\nRln cn_i cn 0.8\n"
        "Cout_p cp cp2 3p\nCout_n cn cn2 3p\n"
        "XB_out out1 cp2 cn2 0 balun_ideal n=1.0\n"
        f"Lom out1 rfout {p['lom']:.15e}\n"
        f"Com rfout 0 {p['com']:.15e}\n"
        ".subckt balun_ideal p1 p2 p3 ref params: n=1.0\n"
        "Rbleed_in p1 ref 1e9\nRbleed_vm vm ref 1e9\nRm1 m1 ref 1e9\n"
        "G1a p1 ref m1 ref {0.02*n*0.5}\nG1b m1 ref p1 ref {-0.02*n*0.5}\n"
        "G1c p2 vm m1 ref -0.02\nG1d m1 ref p2 vm 0.02\nRm2 m2 ref 1e9\n"
        "G2a p1 ref m2 ref {0.02*n*0.5}\nG2b m2 ref p1 ref {-0.02*n*0.5}\n"
        "G2c vm p3 m2 ref -0.02\nG2d m2 ref vm p3 0.02\n"
        ".ends balun_ideal\n"
    )


def run_large_signal(bins: dict[str, Path | None], threads: int, run_ngspice: bool) -> dict[str, object]:
    pdk = find_ihp_pdk()
    osdi = find_osdi("vbic_1p3_5t.osdi")
    rs = bins["rustspice"]
    require(rs is not None, "rustspice missing")
    body = deck_body(pdk, NOMINAL)

    # 1. Broadband .sp (1-60 GHz)
    sp_deck, sp_json = Path("pa_b_sp.sp"), Path("pa_b_sp.json")
    sp_deck.write_text(
        body + "P1 rfin 0 portnum=1 z0=50\nP2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.sp lin 119 1G 60G 1\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, sp_deck, sp_json=sp_json, threads=threads)
    sp = json.loads(sp_json.read_text(encoding="utf-8"))
    i28 = min(range(len(sp["frequencies"])), key=lambda i: abs(sp["frequencies"][i] - F0_HZ))
    m28 = sp_two_port_metrics(sp["s_matrices"][i28])
    m28["freq_ghz"] = sp["frequencies"][i28] / 1e9
    m28["nf_db"] = sp["nf_db"][i28]

    # 2. Load-pull (VSWR <= 2.5, 3 rings x 12 pts)
    lp_deck, lp_json = Path("pa_b_lp.sp"), Path("pa_b_lp.json")
    lp_deck.write_text(
        body + "P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm=0.0\nP2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.hb fund=28G nharm=7\n"
        + ".loadpull port=2 freq=28G vswr_max=2.5 rings=3 ring_pts=12\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, lp_deck, sweep_json=lp_json, threads=threads, hb_gmres_threshold=8000, soa_pdk="ihp-sg13g2")
    lp = json.loads(lp_json.read_text(encoding="utf-8"))
    lp_conv = sum(1 for pt in lp["points"] if pt["converged"])

    match_lp = cli(
        "match", "--from-loadpull", str(lp_json), "--lp-metric", "pae",
        "--z-load", "50", "--topology", "auto", "--pdk", "ihp-sg13g2",
        "--out-schem-edit", "pa_b_match_sch.json",
        "--out-layout-edit", "pa_b_match_lay.json",
    )

    # 3. Pin sweep (-14..+8 dBm, 2 dB step)
    sw_deck, sw_json = Path("pa_b_sweep.sp"), Path("pa_b_sweep.json")
    sw_deck.write_text(
        body + ".param PIN=0\nP1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm={PIN}\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.hb fund=28G nharm=7\n.step param PIN -14 8 2\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, sw_deck, sweep_json=sw_json, threads=threads, hb_gmres_threshold=8000, soa_pdk="ihp-sg13g2")
    sw = json.loads(sw_json.read_text(encoding="utf-8"))
    pts = [pt for pt in sw["points"] if pt["converged"]]
    psat = max(pt["pout_dbm"] for pt in pts)
    best_pae = max(pts, key=lambda pt: pt["pae_pct"])
    g_lin = pts[0]["gain_db"]
    op1db = next(
        (a["pout_dbm"] + (a["gain_db"] - (g_lin - 1.0)) / max(a["gain_db"] - b["gain_db"], 1e-12) * (b["pout_dbm"] - a["pout_dbm"])
         for a, b in zip(pts, pts[1:]) if a["gain_db"] >= g_lin - 1.0 >= b["gain_db"]),
        None,
    )

    # 4. Single-tone HB @ Pin = 0 dBm + dynamic load-line
    hb_deck, hb_json = Path("pa_b_hb0.sp"), Path("pa_b_hb0.json")
    hb_deck.write_text(
        body + "P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm=0.0\nP2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.hb fund=28G nharm=11\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, hb_deck, hb_json=hb_json, threads=threads, hb_gmres_threshold=8000, soa_pdk="ihp-sg13g2")
    hb_sum = json.loads(hb_json.read_text(encoding="utf-8"))["summary"]

    # 5. Two-tone HB (28.0 / 28.01 GHz @ -10 dBm/tone)
    tt_deck, tt_json = Path("pa_b_twotone.sp"), Path("pa_b_twotone.json")
    tt_deck.write_text(
        body + "P1 rfin 0 portnum=1 z0=50 type=twotone freq=28G dbm=-10 freq2=28.01G dbm2=-10\n"
        + "P2 rfout 0 portnum=2 z0=50\n"
        + f".control\npre_osdi {osdi}\n.endc\n.hb fund=(28G,28.01G) nharm=(3,3) maxorder=4\n.end\n",
        encoding="utf-8",
    )
    run_rustspice(rs, tt_deck, hb_json=tt_json, threads=threads, hb_gmres_threshold=12000)
    tt_sum = json.loads(tt_json.read_text(encoding="utf-8"))["summary"]

    # 6. ngspice-47 zero-RF (CM stability) + RF transient parity @ Pin = 0 dBm
    ng_rec: dict[str, object] = {"skipped": True}
    ng = bins["ngspice"]
    if run_ngspice and ng is not None:
        ng_z, ng_z_txt = Path("pa_b_ng_zero.sp"), Path("pa_b_ng_zero.txt")
        ng_z.write_text(
            body + "Rs rfin 0 50\nRl rfout 0 50\n.options method=gear reltol=1e-4 abstol=1e-12\n"
            + f".control\npre_osdi {osdi}\nset wr_singlescale\n"
            + f"tran 5p 20n 0 5p\nwrdata {ng_z_txt.name} v(cp) v(cn) i(Vcc)\nquit\n.endc\n.end\n",
            encoding="utf-8",
        )
        run_cmd([ng, "-b", ng_z], timeout=120)
        rz = parse_wrdata(ng_z_txt, singlescale=True)
        z_ripple = max(r[1] for r in rz) - min(r[1] for r in rz)

        vs_pk = math.sqrt(8.0 * 50.0 * 1e-3)
        ng_rf, ng_rf_txt = Path("pa_b_ng_rf.sp"), Path("pa_b_ng_rf.txt")
        ng_rf.write_text(
            body + f"V1 src 0 dc 0 sin(0 {vs_pk:.12f} 28G)\nRs src rfin 50\nRl rfout 0 50\n"
            + ".options method=trap reltol=1e-5 abstol=1e-13\n"
            + f".control\npre_osdi {osdi}\nset wr_singlescale\n"
            + f"tran 2.790178571428571e-13 60n 59.9n 2.790178571428571e-13\n"
            + f"wrdata {ng_rf_txt.name} v(rfout) i(Vcc) i(Vb) v(rfin) i(V1) v(xqp.t)\nquit\n.endc\n.end\n",
            encoding="utf-8",
        )
        run_cmd([ng, "-b", ng_rf], timeout=180)
        rr = parse_wrdata(ng_rf_txt, singlescale=True)
        _, vo = fourier_last_period(rr, F0_HZ, 1)
        ivcc, _ = fourier_last_period(rr, F0_HZ, 2)
        ivb, _ = fourier_last_period(rr, F0_HZ, 3)
        _, vr = fourier_last_period(rr, F0_HZ, 4)
        _, ii_neg = fourier_last_period(rr, F0_HZ, 5)
        dt_ng, _ = fourier_last_period(rr, F0_HZ, 6)
        pout_w = abs(vo) ** 2 / 100.0
        pout_dbm = 10.0 * math.log10(pout_w * 1e3)
        pin_del = 0.5 * (vr * (-ii_neg).conjugate()).real
        pdc_w = -(ivcc * NOMINAL["vcc"] + ivb * NOMINAL["vb"])
        pae_del = (pout_w - pin_del) / pdc_w * 100.0
        ng_rec = {
            "skipped": False,
            "zero_rf_ripple_v": z_ripple,
            "zero_rf_stable": z_ripple < 1e-3,
            "pin_dbm": 0.0,
            "ng_pout_dbm": pout_dbm,
            "hb_pout_dbm": hb_sum["pout_dbm"],
            "delta_pout_db": abs(pout_dbm - hb_sum["pout_dbm"]),
            "ng_pae_pct": pae_del,
            "hb_pae_pct": hb_sum["pae_pct"],
            "delta_pae_pp": abs(pae_del - hb_sum["pae_pct"]),
            "ng_dt_k": dt_ng,
            "hb_dt_k": hb_sum.get("max_dt_k"),
        }
        require(ng_rec["zero_rf_stable"], f"PA-B CM oscillation: ripple={z_ripple}")

    plots = {
        "load_pull": publish("pa_b_load_pull", "plot", str(lp_json), "--kind", "load_pull_smith"),
        "power_sweep": publish("pa_b_power_sweep", "plot", str(sw_json), "--kind", "pa_power_sweep"),
        "stability": publish("pa_b_stability", "plot", str(sp_json), "--kind", "stability_circles"),
        "dynamic_load_line": publish(
            "pa_b_load_line", "plot", str(hb_json), "--kind", "dynamic_load_line",
            "--expr", "v(cp)", "--expr", "i(Lcp)",
        ),
        "bode_s21": publish(
            "pa_b_bode", "plot", str(sp_json), "--kind", "bode",
            "--expr", "s21", "--expr", "s12",
        ),
    }

    return {
        "sp_28ghz": m28,
        "load_pull": {"converged": lp_conv, "total": len(lp["points"]), "optimum": lp.get("optimum")},
        "match_from_loadpull_top": match_lp["report"]["candidates"][0],
        "sweep": {
            "converged": len(pts),
            "total": len(sw["points"]),
            "g_lin_db": g_lin,
            "op1db_dbm": op1db,
            "psat_dbm": psat,
            "pae_peak_pct": best_pae["pae_pct"],
            "pae_peak_pin_dbm": best_pae["pin_dbm"],
            "dt_k_at_peak_pae": best_pae.get("max_dt_k"),
        },
        "twotone": {
            "pin_per_tone_dbm": -10.0,
            "imd3_dbc": tt_sum.get("imd3_dbc"),
            "oip3_dbm": tt_sum.get("oip3_dbm"),
            "iip3_dbm": tt_sum.get("iip3_dbm"),
        },
        "ngspice_47": ng_rec,
        "plots": plots,
        "soa_note": "Vcc=1.6 V relies on low-impedance-base BVcer RF swing above the static npn13G2 BVceo=1.7 V screening limit; lower Vcc or use differential cascode for strict static BVceo.",
    }


def run_symmetric_recenter(bins: dict[str, Path | None], threads: int) -> dict[str, object]:
    """Detune Lcp/Lcn by +15% and re-center symmetrically via native RustSpice adjoint."""
    pdk = find_ihp_pdk()
    osdi = find_osdi("vbic_1p3_5t.osdi")
    rusteda = bins["rusteda"]
    require(rusteda is not None, "rusteda missing")
    tpl = (
        "* PA-B symmetric adjoint re-centering\n"
        f'.lib "{pdk}/libs.tech/ngspice/models/cornerHBT.lib" hbt_typ\n'
        f"Vcc vcc 0 dc {NOMINAL['vcc']:.12g}\nVb vb 0 dc {{{{vb}}}}\n"
        "Cdc_in rfin in1 5p\nCim in1 0 {{cim}}\nRstab in1 in2 {{rstab}}\n"
        f"Lim in2 in3 {NOMINAL['lim']:.15e}\nXB_in in3 bp bn 0 balun_ideal n=0.6\n"
        "Cin_p bp bp2 3p\nCin_n bn bn2 3p\n"
        "Rbal vb vb_r 100\nRcm_b vb_r vb_c 150\nCb_rf vb_c 0 20p\n"
        "Lbp vb_r bp2 3n\nLbn vb_r bn2 3n\n"
        "Xqp cp bp2 0 0 npn13G2 Nx=8 m=4\nXqn cn bn2 0 0 npn13G2 Nx=8 m=4\n"
        "Cnp bp2 cn {{cneut}}\nCnn bn2 cp {{cneut}}\n"
        "Lct vcc vcc_ct 0.25n\nRcm_c vcc_ct vcc_d 15\nCcm_c vcc_d 0 5p\n"
        f"Lcp vcc_ct cp_i {NOMINAL['lc']*1.25:.15e}\nRlp cp_i cp 0.8\n"
        f"Lcn vcc_ct cn_i {NOMINAL['lc']*1.25:.15e}\nRln cn_i cn 0.8\n"
        "Cout_p cp cp2 3p\nCout_n cn cn2 3p\n"
        "XB_out out1 cp2 cn2 0 balun_ideal n=1.0\nLom out1 rfout {{lom}}\nCom rfout 0 {{com}}\n"
        ".subckt balun_ideal p1 p2 p3 ref params: n=1.0\n"
        "Rbleed_in p1 ref 1e9\nRbleed_vm vm ref 1e9\nRm1 m1 ref 1e9\n"
        "G1a p1 ref m1 ref {0.02*n*0.5}\nG1b m1 ref p1 ref {-0.02*n*0.5}\n"
        "G1c p2 vm m1 ref -0.02\nG1d m1 ref p2 vm 0.02\nRm2 m2 ref 1e9\n"
        "G2a p1 ref m2 ref {0.02*n*0.5}\nG2b m2 ref p1 ref {-0.02*n*0.5}\n"
        "G2c vm p3 m2 ref -0.02\nG2d m2 ref vm p3 0.02\n.ends balun_ideal\n"
    )
    hb_tpl, sp_tpl = Path("pa_b_opt_hb.tpl.sp"), Path("pa_b_opt_sp.tpl.sp")
    hb_tpl.write_text(tpl + f"P1 rfin 0 portnum=1 z0=50 type=sine freq=28G dbm=0.0\nP2 rfout 0 portnum=2 z0=50\n.control\npre_osdi {osdi}\n.endc\n.hb fund=28G nharm=7\n.end\n", encoding="utf-8")
    sp_tpl.write_text(tpl + f"P1 rfin 0 portnum=1 z0=50\nP2 rfout 0 portnum=2 z0=50\n.control\npre_osdi {osdi}\n.endc\n.sp lin 1 28G 28G 0\n.end\n", encoding="utf-8")
    rev = cli("inspect", SHEET)["rev"]
    spec = {
        "schema": "rusteda.rf-opt.v1",
        "design": NAME,
        "schematic_base_rev": rev,
        "config": {"max_outer_iters": 6, "max_inner_iters": 14, "grad_tol": 2e-2, "constraint_tol": 2e-2, "initial_rho": 6.0, "max_line_search": 8},
        "variables": [
            {"name": "vb", "initial": NOMINAL["vb"], "lower": 0.76, "upper": 0.84, "scale": 0.04,
             "bindings": [{"kind": "schematic_param", "refdes": "Vb", "key": "dc"}]},
            {"name": "cim", "initial": NOMINAL["cim"], "lower": 0.02e-12, "upper": 1.0e-12, "scale": 0.1e-12,
             "bindings": [{"kind": "schematic_param", "refdes": "Cim", "key": "c"}]},
            {"name": "rstab", "initial": NOMINAL["rstab"], "lower": 5.0, "upper": 45.0, "scale": 5.0,
             "bindings": [{"kind": "schematic_param", "refdes": "Rstab", "key": "r"}]},
            {"name": "cneut", "initial": NOMINAL["cneut"] * 0.75, "lower": 35e-15, "upper": 75e-15, "scale": 10e-15,
             "bindings": [
                 {"kind": "schematic_param", "refdes": "Cnp", "key": "c"},
                 {"kind": "schematic_param", "refdes": "Cnn", "key": "c"},
             ]},
            {"name": "lom", "initial": NOMINAL["lom"], "lower": 0.01e-9, "upper": 0.3e-9, "scale": 0.05e-9,
             "bindings": [{"kind": "schematic_param", "refdes": "Lom", "key": "l"}]},
            {"name": "com", "initial": NOMINAL["com"], "lower": 0.01e-12, "upper": 0.5e-12, "scale": 0.05e-12,
             "bindings": [{"kind": "schematic_param", "refdes": "Com", "key": "c"}]},
        ],
        "native_spice": {
            "hb_deck_template": str(hb_tpl.resolve()),
            "sp_deck_template": str(sp_tpl.resolve()),
            "sp_freq_hz": F0_HZ,
            "threads": threads,
            "hb_gmres_threshold": 8000,
            "objectives": [{"source": "hb", "metric": "pae_pct", "sense": "maximize", "weight": 0.1}],
            "constraints": [
                {"source": "sp", "metric": "rollett_k", "op": "ge", "limit": 1.3, "scale": 0.5},
                {"source": "sp", "metric": "s11_db", "op": "le", "limit": -10.0, "scale": 5.0},
                {"source": "sp", "metric": "s21_db", "op": "ge", "limit": 16.0, "scale": 3.0},
                {"source": "sp", "metric": "s12_db", "op": "le", "limit": -32.0, "scale": 5.0},
            ],
            "param_map": {
                "vb": [{"param": "Vb.dc"}],
                "cim": [{"param": "Cim.c"}],
                "rstab": [{"param": "Rstab.r"}],
                "cneut": [{"param": "Cnp.c"}, {"param": "Cnn.c"}],
                "lom": [{"param": "Lom.l"}],
                "com": [{"param": "Com.c"}],
            },
        },
    }
    write_json("pa_b_opt_spec.json", spec)
    out_dir = Path("opt_recenter")
    shutil.rmtree(out_dir, ignore_errors=True)
    run_rusteda(rusteda, "flow", "rf-opt", "--spec", "pa_b_opt_spec.json", "--output", out_dir, check=False)
    rec = json.loads((out_dir / "rf_opt_receipt.json").read_text(encoding="utf-8"))
    dry = cli("edit", SHEET, "--base-rev", rev, "--ops", str(out_dir / "schematic_edit.json"), "--dry-run")
    require(not dry["written"] and dry["prev_rev"] == rev, "dry-run failed")
    res = rec["result"]
    c = res["constraints"]
    e1_sp_path = out_dir / "evals" / "eval_0001_sp.json"
    e1_hb_path = out_dir / "evals" / "eval_0001_hb.json"
    before: dict[str, object] = {}
    if e1_sp_path.is_file():
        e1_sp = json.loads(e1_sp_path.read_text(encoding="utf-8"))
        m1 = sp_two_port_metrics(e1_sp["s_matrices"][0])
        before.update({
            "rollett_k": m1["rollett_k"],
            "s11_db": m1["s11_db"],
            "s21_db": m1["s21_db"],
            "s12_db": m1["s12_db"],
        })
    if e1_hb_path.is_file():
        e1_hb = json.loads(e1_hb_path.read_text(encoding="utf-8"))
        summ = e1_hb.get("summary", {})
        if "pae_pct" in summ:
            before["pae_pct"] = summ["pae_pct"]
    return {
        "detune": "+25% Lcp/Lcn, -25% initial Cnp/Cnn",
        "status": rec["status"],
        "evaluations": res["evaluations"],
        "before_detuned": before,
        "pae_pct": -10.0 * res["objective"],
        "max_violation": res["max_violation"],
        "recovered": {
            "rollett_k": 1.3 - 0.5 * c[0],
            "s11_db": -10.0 + 5.0 * c[1],
            "s21_db": 16.0 - 3.0 * c[2],
            "s12_db": -32.0 + 5.0 * c[3],
        },
        "schematic_batch_dry_run_ok": True,
    }


def main() -> None:
    from stage3_layouts import run_stage3_pa_b
    from stage456_ab import run_post_em

    args, bins = setup_pa(NAME)
    stage1 = build_schematic()
    stage2 = run_large_signal(bins, args.threads, not args.skip_referees)
    stage3 = run_stage3_pa_b(bins, run_referees=not args.skip_referees)
    stage6_opt = run_symmetric_recenter(bins, args.threads)
    stage4, stage5, post_opt = run_post_em(
        bins, args, stage3, SHEET, deck_body(find_ihp_pdk(), NOMINAL), NOMINAL, diff=True,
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
                "stage6_post_em_recenter": post_opt,
            },
        }),
    }
    write_json(f"{NAME}_receipt.json", sanitize_receipt_paths(receipt))
    require_complete(args, receipt)
    print(json.dumps({
        "flagship": NAME,
        "s21_db": round(stage2["sp_28ghz"]["s21_db"], 2),
        "s12_db": round(stage2["sp_28ghz"]["s12_db"], 2),
        "k_28g": round(stage2["sp_28ghz"]["rollett_k"], 3),
        "psat_dbm": round(stage2["sweep"]["psat_dbm"], 2),
        "pae_peak_pct": round(stage2["sweep"]["pae_peak_pct"], 2),
        "imd3_dbc": round(stage2["twotone"]["imd3_dbc"], 2),
        "ngspice_dpout_db": round(stage2["ngspice_47"].get("delta_pout_db", -1), 5),
        "opt_viol": round(stage6_opt["max_violation"], 4),
        "post_em_pae_pct": round(post_opt["recovered"]["pae_pct"], 2),
        "post_em_opt_status": post_opt["status"],
        "stages_pending": receipt["stages_pending"],
    }))


if __name__ == "__main__":
    main()
