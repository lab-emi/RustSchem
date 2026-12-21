#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""PA-C, a 28 GHz IHP SG13G2 Class-F stage with physical 2f/3f terminations.

The same components drive capture, HB, shooting PSS and the transient referee.
The sweep deliberately continues past the screened operating point. Its maximum
output is a sampled Psat estimate, not a reliability rating.

Stages 4-6 (`flagship_pa_common/stage456_cd.py`) solve the stubs and inductors in
RustEMS, extract Lc/Lom with `rusteda flow rf-extract` in both modes, re-simulate
the post-EM deck with HB and PSS, recenter it with `rf-opt`, and check the Lom
PCell Jacobian against finite differences.
"""

from __future__ import annotations

import cmath
import json
import math
from pathlib import Path
import shutil
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "flagship_pa_common"))
from rf_pa_common import (  # noqa: E402
    build, cli, erc, find_ihp_pdk, find_osdi, fourier_last_period, ihp_pdk_snapshot,
    parse_wrdata, part, publish, render, require, run_cmd, run_rusteda, run_rustspice,
    sanitize_receipt_paths, setup_pa, sp_two_port_metrics, write_json,
)

NAME = "pa_c_class_f"
SHEET = NAME + ".rschem"
F0_HZ = 28e9
HB = ".hb fund=28G nharm=9"
PRIMARY = "npn13G2v"
# Separate 50-ohm matches from the matched SG13G2 scouting runs. Matching
# changes with device choice. Only the trap ablation holds all other parts fixed.
MATCHES = {
    PRIMARY: dict(Vcc=2.6, Vb1=0.6721023583677264, Cim=6.668937980469371e-13,
                  Rstab=1.0, Lim=8.143021895270577e-11, Rbal=208.75997157300998,
                  Lc=1.391072732357512e-10, Cout=8.975137458744362e-13,
                  Lom=2.6255926172835236e-10, Com=1.5029357477020737e-13),
    "npn13G2l": dict(Vcc=1.8, Vb1=0.694552679345222, Cim=5.232192616148003e-13,
                     Rstab=2.692454284910265, Lim=9.07150635294355e-11, Rbal=243.3981880932351,
                     Lc=1.166624297637293e-10, Cout=8.375752560226177e-13,
                     Lom=1.725053343647012e-10, Com=2.865191038450969e-13),
    "npn13G2": dict(Vcc=1.6, Vb1=0.6822513865688307, Cim=2.476889282250798e-13,
                    Rstab=3.26936844405084, Lim=2.109268456986607e-10, Rbal=247.71069498042868,
                    Lc=1.472265104641448e-10, Cout=8.806024517491959e-13,
                    Lom=2.2478653738785529e-10, Com=1.187402710066835e-13),
}
NOMINAL = MATCHES[PRIMARY]
PARTS = {"V": ("vdc", "dc"), "R": ("res", "r"), "L": ("ind", "l"), "C": ("cap", "c")}


def components(p, traps=True):
    """Vic is a zero-volt probe into Q1, excluding the trap and matching currents."""
    yield from [
        ("Vcc", "vcc", "0", p["Vcc"]), ("Vb1", "vb1", "0", p["Vb1"]),
        ("Cdc_in", "rfin", "in1", "5p"), ("Cim", "in1", "0", p["Cim"]),
        ("Rstab", "in1", "in2", p["Rstab"]), ("Lim", "in2", "b1", p["Lim"]),
        ("Rbal", "vb1", "vb_r", p["Rbal"]), ("Cb_rf", "vb_r", "0", "20p"),
        ("Lb", "vb_r", "b1", "3n"), ("Vic", "c1", "c_ext", "0"),
        ("Lc", "vcc", "c1_i", p["Lc"]), ("Rlc", "c1_i", "c1", "0.8"),
    ]
    if traps:
        yield from [
            ("L2", "c1", "t2", "50p"), ("R2", "t2", "t2b", "0.35"),
            ("C2", "t2b", "0", "161.55f"), ("Rdc_t2", "t2b", "0", "1e9"),
            ("L3", "c1", "c1_o", "40p"), ("C3", "c1", "c1_o", "89.75f"),
            ("R3", "c1", "c1_o", "1000"),
        ]
    yield from [
        ("Cout", "c1_o" if traps else "c1", "out1", p["Cout"]),
        ("Lom", "out1", "rfout", p["Lom"]), ("Com", "rfout", "0", p["Com"]),
    ]


def build_schematic():
    devices = [
        ("P1", "rf_ems:rf_port", {"P": "rfin", "N": "0"},
         {"num": "1", "freq": "28G", "z0": "50", "pwr_dbm": "4"}),
        ("P2", "rf_ems:rf_port", {"P": "rfout", "N": "0"}, {"num": "2", "z0": "50"}),
    ]
    for ref, pos, neg, value in components(NOMINAL):
        if ref == "Vic":
            # The simulation-only ammeter is a short. CDL omits voltage sources.
            devices.append(("Q1", "ihp:" + PRIMARY, {"C": pos, "B": "b1", "E": "0", "BN": "0"},
                            {"Nx": "8", "m": "4"}))
            continue
        kind, key = PARTS[ref[0]]
        devices.append(part(ref, kind, pos, neg, **{key: str(value)}))
    analyses = {
        "op": {}, "hb": {"fund": "28G", "nharm": 9},
        "sp": {"sweep": "lin", "points": 179, "f_start": "1G", "f_stop": "90G", "noise": True},
    }
    revs = build(SHEET, devices, analyses, annotations=[
        {"op": "add_annotation", "id": "title", "style": "title", "pos": {"x": -400000, "y": 320000},
         "text": "PA-C   28 GHz Class-F   IHP SG13G2"},
        {"op": "add_annotation", "id": "subtitle", "pos": {"x": -400000, "y": 270000},
         "text": "npn13G2v   Nx=8   m=4   Vcc=2.6 V   56 GHz short   84 GHz open"},
    ])
    report = erc(SHEET)
    figs = render("pa_c_schematic", SHEET, formats=("svg", "pdf", "png"))
    cdl = NAME + ".cdl"
    cli("netlist", SHEET, "--dialect", "cdl", "--out", cdl)
    require(Path(cdl).stat().st_size > 100, "PA-C CDL export failed")
    return dict(sheet=SHEET, revisions=revs, erc=report, figures=figs, cdl=cdl)


def deck_body(p, model=PRIMARY, traps=True):
    lines = ["* PA-C 28 GHz IHP SG13G2",
             f'.lib "{find_ihp_pdk()}/libs.tech/ngspice/models/cornerHBT.lib" hbt_typ']
    for ref, pos, neg, value in components(p, traps):
        dc = "dc " if ref in ("Vcc", "Vb1") else ""
        lines.append(f"{ref} {pos} {neg} {dc}{value}")
        if ref == "Vic":
            lines.append(f"Xq1 {neg} b1 0 0 {model} Nx=8 m=4")
    return "\n".join(lines) + "\n"


def deck(body, analysis, pin=None):
    drive = "" if pin is None else f" type=sine freq=28G dbm={pin}"
    return (body + f"P1 rfin 0 portnum=1 z0=50{drive}\nP2 rfout 0 portnum=2 z0=50\n"
            f".control\npre_osdi {find_osdi('vbic_1p3_5t.osdi')}\n.endc\n{analysis}\n.end\n")


def simulate(rs, threads, stem, text, kind, strict=False):
    net, out = Path(stem + ".sp"), Path(stem + ".json")
    net.write_text(text)
    out.unlink(missing_ok=True)
    run_rustspice(rs, net, threads=threads, hb_gmres_threshold=8000, strict_soa=strict,
                  soa_pdk=None if kind == "sp" else "ihp-sg13g2", **{kind + "_json": out})
    result = json.loads(out.read_text())
    if kind == "sweep":
        require(all(p["converged"] for p in result["points"]), f"{stem} has unconverged points")
    elif kind != "sp":
        require(result["converged"], f"{stem} did not converge")
    return result


def collector_peak(hb):
    """Peak external Vce over a full period, using RustSpice peak phasors."""
    coeff = [complex(*v) for v in hb["node_phasors"]["c_ext"]]
    return max(sum(v * cmath.exp(2j * math.pi * h * j / 4096) for h, v in enumerate(coeff)).real
               for j in range(4096))


def compression(pts, reference_db):
    for a, b in zip(pts, pts[1:]):
        if a["gain_db"] >= reference_db - 1 > b["gain_db"]:
            t = (a["gain_db"] - reference_db + 1) / (a["gain_db"] - b["gain_db"])
            return a["pout_dbm"] + t * (b["pout_dbm"] - a["pout_dbm"])
    return None


def characterize(rs, threads, stem, model=PRIMARY):
    body = deck_body(MATCHES[model], model)
    # Match the scout drive range on the lower-breakdown comparison devices.
    end = 10 if model == PRIMARY else 8
    text = deck(body + ".param PIN=0\n", HB + f"\n.step param PIN -12 {end} 1", "{PIN}")
    pts = simulate(rs, threads, stem + "_sweep", text, "sweep")["points"]
    require(len(pts) == 13 + end, f"Incomplete {stem} Pin sweep")
    sat = max(pts, key=lambda p: p["pout_dbm"])
    peak = max(pts, key=lambda p: p["pae_pct"])
    gain = max(pts, key=lambda p: p["gain_db"])
    violations = [v for p in pts for v in p["soa_violations"]]
    safe = [p for p in pts if not any(v["severity"] == "error" for v in p["soa_violations"])]
    # SOA only emits threshold crossings. Obtain the actual phasors at each
    # reported drive, including points below both screening thresholds.
    hbs = {}
    for pt in (next(p for p in pts if math.isclose(p["pin_dbm"], 4)), peak, sat):
        pin = round(pt["pin_dbm"])
        if pin not in hbs:
            hbs[pin] = simulate(rs, threads, f"{stem}_hb_{pin}", deck(body, HB, pin), "hb",
                                strict=model == PRIMARY and pin == 4)
    detail = {}
    for pin, hb in hbs.items():
        harmonics = next(p for p in pts if math.isclose(p["pin_dbm"], pin, abs_tol=1e-8))["harmonics"]
        powers = {h["order"]: h["pout_dbm"] for h in harmonics}
        coeff = hb["node_phasors"]["c_ext"]
        detail[str(pin)] = {
            "vce_pk_v": collector_peak(hb), "soa_violations": hb["soa_violations"],
            **{k: hb["summary"][k] for k in ("pout_dbm", "pae_pct", "de_pct", "max_dt_k")},
            **{f"h{n}_dbc": powers[n] - powers[1] for n in (2, 3)},
            **{f"collector_h{n}_dbc": 20 * math.log10(abs(complex(*coeff[n]) / complex(*coeff[1])))
               for n in (2, 3)},
        }
    # The low quiescent bias produces gain expansion. Report both conventions
    # so a missing 1 dB crossing relative to the small-signal gain stays visible.
    report = {
        "model": model, "vcc_v": MATCHES[model]["Vcc"], "traps": True,
        "pin_range_dbm": [-12, end], "converged": len(pts), "total": len(pts), "g_lin_db": pts[0]["gain_db"],
        "peak_gain_db": gain["gain_db"], "op1db_reference": "falling side of peak gain",
        "op1db_dbm": compression(pts[pts.index(gain):], gain["gain_db"]),
        "op1db_small_signal_dbm": compression(pts, pts[0]["gain_db"]),
        "psat_dbm": sat["pout_dbm"], "psat_pin_dbm": sat["pin_dbm"],
        "max_pout_no_soa_errors_dbm": max((p["pout_dbm"] for p in safe), default=None),
        "pae_peak_pct": peak["pae_pct"], "pae_peak_pin_dbm": peak["pin_dbm"],
        "de_peak_pct": max(p["de_pct"] for p in pts), "max_dt_k": max(p["max_dt_k"] for p in pts),
        "dt_k_at_peak_pae": peak["max_dt_k"], "vce_pk_v": detail[str(round(sat["pin_dbm"]))]["vce_pk_v"],
        "vce_pk_4dbm_v": detail["4"]["vce_pk_v"], "at_pin_dbm": detail,
        "soa_errors": sum(v["severity"] == "error" for v in violations),
        "soa_warnings": sum(v["severity"] == "warning" for v in violations),
    }
    return report, hbs[4]


def shooting_check(rs, threads, body, hb4):
    rows = []
    for pin in (-12, 0, 4):
        hb = hb4 if pin == 4 else simulate(rs, threads, f"pa_c_hb_{pin}", deck(body, HB, pin), "hb")
        pss = simulate(rs, threads, f"pa_c_pss_{pin}",
                       deck(body, ".pss fund=28G tstab=15n maxiter=40", pin), "pss")
        require(pss["solver_mode"] == "shooting", "Expected shooting PSS")
        a, b = hb["summary"], pss["summary"]
        delta = abs(a["pae_pct"] - b["pae_pct"])
        rows.append(dict(pin_dbm=pin, hb_pout_dbm=a["pout_dbm"], pss_pout_dbm=b["pout_dbm"],
                         hb_pae_pct=a["pae_pct"], pss_pae_pct=b["pae_pct"],
                         delta_pout_db=abs(a["pout_dbm"] - b["pout_dbm"]),
                         delta_pae_pp=delta, meets_0p5_pp=delta <= .5))
    return rows


def trap_ablation(rs, threads):
    """Use shooting on both circuits. The untrapped high-drive HB branch
    fails Newton continuation. Compare identical drives and terminations."""
    result = {"solver": "shooting", "pin_dbm": [-12, 0, 2, 4, 6, 8, 10]}
    for traps, label in ((True, "class_f"), (False, "no_traps")):
        body = deck_body(NOMINAL, traps=traps)
        rows = {}
        for pin in result["pin_dbm"]:
            if traps and pin in (-12, 0, 4):
                # Produced and validated by shooting_check in this same run.
                data = json.loads(Path(f"pa_c_pss_{pin}.json").read_text())
            else:
                data = simulate(rs, threads, f"pa_c_{label}_pss_{pin}",
                                deck(body, ".pss fund=28G tstab=15n maxiter=40", pin), "pss")
            require(data["solver_mode"] == "shooting", "Expected PSS for both ablation arms")
            out = data["node_phasors"]["rfout"]
            col = data["node_phasors"]["c_ext"]
            rows[str(pin)] = {
                "pin_dbm": pin, "vce_pk_v": collector_peak(data),
                **{k: data["summary"][k] for k in ("pout_dbm", "pae_pct", "de_pct", "max_dt_k")},
                **{f"h{n}_dbc": 20 * math.log10(abs(complex(*out[n])/complex(*out[1]))) for n in (2, 3)},
                **{f"collector_h{n}_dbc": 20 * math.log10(abs(complex(*col[n])/complex(*col[1])))
                   for n in (2, 3)},
                "soa_violations": data["soa_violations"],
            }
        sat = max(rows.values(), key=lambda p: p["pout_dbm"])
        peak = max(rows.values(), key=lambda p: p["pae_pct"])
        result[label] = dict(psat_dbm=sat["pout_dbm"], psat_pin_dbm=sat["pin_dbm"],
                             vce_pk_v=sat["vce_pk_v"], pae_peak_pct=peak["pae_pct"],
                             pae_peak_pin_dbm=peak["pin_dbm"], at_pin_dbm=rows,
                             de_peak_pct=max(p["de_pct"] for p in rows.values()))
    result["delta_pae_peak_pp"] = result["class_f"]["pae_peak_pct"] - result["no_traps"]["pae_peak_pct"]
    return result


def transient_check(ng, body, hb):
    """Use delivered fundamental input power and include both DC sources."""
    if ng is None:
        return {"skipped": True}
    osdi = find_osdi("vbic_1p3_5t.osdi")
    amplitude = math.sqrt(8 * 50 * 1e-3 * 10**0.4)
    for zero in (True, False):
        name = "pa_c_ng_zero" if zero else "pa_c_ng_rf"
        net, data = Path(name + ".sp"), Path(name + ".txt")
        source = ("Rs rfin 0 50" if zero else
                  f"V1 src 0 dc 0 sin(0 {amplitude} 28G)\nRs src rfin 50")
        step = 1e-12 if zero else 1 / F0_HZ / 128
        stop = 20 if zero else 50
        probes = "v(c1)" if zero else "v(rfout) v(rfin) i(V1) i(Vcc) i(Vb1)"
        net.write_text(body + f"{source}\nRl rfout 0 50\n.options method=trap reltol=1e-5 abstol=1e-13\n"
                       f".control\npre_osdi {osdi}\nset wr_singlescale\n"
                       f"tran {step} {stop}n {stop-.1}n {step}\nwrdata {data} {probes}\nquit\n.endc\n.end\n")
        data.unlink(missing_ok=True)
        proc = run_cmd([ng, "-b", net], timeout=180)
        require(data.is_file() and "aborted" not in proc.stderr, f"{name} failed: {proc.stderr[-500:]}")
        rows = parse_wrdata(data, singlescale=True)
        require(rows[-1][0] >= stop * 1e-9 - 1e-15, f"Short ngspice transient in {name}")
        if zero:
            wave = [r[1] for r in rows]
            ripple = max(wave) - min(wave)
        else:
            (_, vo), (_, vi), (_, i1), (icc, _), (ib, _) = [
                fourier_last_period(rows, F0_HZ, col) for col in range(1, 6)
            ]
    pout = abs(vo)**2 / 100
    pin = -0.5 * (vi * i1.conjugate()).real
    pdc = -(icc * NOMINAL["Vcc"] + ib * NOMINAL["Vb1"])
    pae = 100 * (pout - pin) / pdc
    dbm = 10 * math.log10(1000 * pout)
    s = hb["summary"]
    version = next(s.strip("* ") for s in run_cmd([ng, "--version"]).stdout.splitlines() if "ngspice-" in s)
    return dict(skipped=False, version=version, pin_dbm=4, zero_rf_ripple_v=ripple, zero_rf_stable=ripple < 1e-3,
                ng_pout_dbm=dbm, hb_pout_dbm=s["pout_dbm"], delta_pout_db=abs(dbm - s["pout_dbm"]),
                ng_pae_pct=pae, hb_pae_pct=s["pae_pct"], delta_pae_pp=abs(pae - s["pae_pct"]),
                ng_pdc_w=pdc, hb_pdc_w=s["pdc_w"], delta_pdc_w=abs(pdc - s["pdc_w"]))


def run_large_signal(bins, threads, run_ngspice):
    rs = bins["rustspice"]
    body = deck_body(NOMINAL)
    sp = simulate(rs, threads, "pa_c_sp", deck(body, ".sp lin 179 1G 90G 1"), "sp")
    i = sp["frequencies"].index(F0_HZ)
    m = sp_two_port_metrics(sp["s_matrices"][i])
    k, f = min(zip(sp["rollett_k"], sp["frequencies"]))
    m.update(freq_ghz=28, nf_db=sp["nf_db"][i], min_k_1_90g=k, min_k_freq_ghz=f / 1e9)
    lp = simulate(rs, threads, "pa_c_lp", deck(body, HB + "\n.loadpull port=2 freq=28G "
                  "vswr_max=3.0 rings=3 ring_pts=12", 2), "sweep")
    require(len(lp["points"]) == 37, "Expected 37 load-pull points")
    match_args = ("--z-load", "50", "--topology", "auto", "--pdk", "ihp-sg13g2")
    match_sp = cli("match", "--from-sp", "pa_c_sp.json", "--sp-port", "1", "--f0", "28G", *match_args)
    match_lp = cli("match", "--from-loadpull", "pa_c_lp.json", "--lp-metric", "pae", *match_args,
                   "--out-schem-edit", "pa_c_match_sch.json", "--out-layout-edit", "pa_c_match_lay.json")
    sweep, hb4 = characterize(rs, threads, "pa_c")
    parity = shooting_check(rs, threads, body, hb4)
    ablation = trap_ablation(rs, threads)
    tradeoff = {PRIMARY: sweep}
    for model in ("npn13G2l", "npn13G2"):
        tradeoff[model], _ = characterize(rs, threads, "pa_c_" + model, model)
    ng = transient_check(bins["ngspice"] if run_ngspice else None, body, hb4)
    plots = {
        "load_pull": publish("pa_c_load_pull", "plot", "pa_c_lp.json", "--kind", "load_pull_smith"),
        "power_sweep": publish("pa_c_power_sweep", "plot", "pa_c_sweep.json", "--kind", "pa_power_sweep"),
        "stability": publish("pa_c_stability", "plot", "pa_c_sp.json", "--kind", "stability_circles"),
        "dynamic_load_line": publish("pa_c_load_line", "plot", "pa_c_hb_4.json", "--kind", "dynamic_load_line",
                                     "--expr", "v(c_ext)", "--expr", "i(Vic)",
                                     "--title", "PA-C   Class-F collector at +4 dBm drive"),
        "bode_s21": publish("pa_c_bode", "plot", "pa_c_sp.json", "--kind", "bode",
                            "--expr", "s21", "--expr", "s11"),
    }
    return {
        "sp_28ghz": m, "sweep": sweep,
        "load_pull": {"pin_dbm": 2, "converged": sum(pt["converged"] for pt in lp["points"]),
                      "total": len(lp["points"]), "optimum": lp.get("optimum")},
        "match_from_loadpull_top": match_lp["report"]["candidates"][0],
        "match_from_sp_top": match_sp["report"]["candidates"][0],
        "pss_vs_hb": parity, "strict_soa_pin_dbm": 4,
        "vce_method": "Peak external Vce over 4096 phases. SOA retains the native solver grid.",
        "trap_ablation": ablation,
        "hbt_ft_tradeoff": tradeoff,
        "hbt_note": ("Each device has its own bias and match. Psat is the maximum sampled output. "
                     "Vce_pk is at that drive. The npn13G2 high-fT row can exceed BVceo screening. "
                     "A finite base return may raise breakdown toward BVcer, but no BVcer margin "
                     "is established here. All SOA errors remain reported."),
        "ngspice_47": ng, "plots": plots,
    }


def run_circuit_recenter_opt(bins, threads):
    """Tune the detuned inductances and their matching networks at +4 dBm."""
    detuned = dict(NOMINAL, Lc=1.2*NOMINAL["Lc"], Lim=1.2*NOMINAL["Lim"])
    params = [
        ("Vb1", .66, .79, .014), ("Cim", 300e-15, 950e-15, 100e-15), ("Rstab", 1., 15., 3.),
        ("Lim", 60e-12, 160e-12, 20e-12), ("Lc", 110e-12, 210e-12, 22e-12),
        ("Lom", 190e-12, 300e-12, 25e-12), ("Com", 115e-15, 180e-15, 18e-15),
    ]
    variables, param_map, template = [], {}, dict(detuned)
    for ref, lower, upper, scale in params:
        name, key = ref.lower(), PARTS[ref[0]][1]
        variables.append(dict(name=name, initial=detuned[ref], lower=lower, upper=upper, scale=scale,
                              bindings=[dict(kind="schematic_param", refdes=ref, key=key)]))
        param_map[name] = [{"param": f"{ref}.{key}"}]
        template[ref] = "{{" + name + "}}"
    hb_tpl, sp_tpl = Path("pa_c_opt_hb.tpl.sp"), Path("pa_c_opt_sp.tpl.sp")
    sp_analysis = ".sp lin 1 28G 28G 0"
    hb_tpl.write_text(deck(deck_body(template), HB, 4))
    sp_tpl.write_text(deck(deck_body(template), sp_analysis))
    rev = cli("inspect", SHEET)["rev"]
    spec = {
        "schema": "rusteda.rf-opt.v1", "design": NAME, "schematic_base_rev": rev,
        "config": {"max_outer_iters": 6, "max_inner_iters": 14, "grad_tol": .02,
                   "constraint_tol": .02, "initial_rho": 6., "max_line_search": 8},
        "variables": variables,
        "native_spice": {
            "hb_deck_template": str(hb_tpl.resolve()), "sp_deck_template": str(sp_tpl.resolve()),
            "sp_freq_hz": F0_HZ, "threads": threads, "hb_gmres_threshold": 8000,
            "param_map": param_map, "hb_peaks": ["Xq1.vce"],
            # Weight useful output as well as efficiency at the compressed drive.
            "objectives": [
                {"source": "hb", "metric": "pae_pct", "sense": "maximize", "weight": .03},
                {"source": "hb", "metric": "pout_dbm", "sense": "maximize", "weight": .1},
            ],
            # Leave margin for the solver's normalized constraint tolerance.
            "constraints": [
                {"source": "sp", "metric": "rollett_k", "op": "ge", "limit": 1.11, "scale": .3},
                {"source": "sp", "metric": "s11_db", "op": "le", "limit": -10.1, "scale": 4.},
                {"source": "hb", "metric": "vce_pk:Xq1", "op": "le", "limit": 4.4, "scale": .4},
            ],
        },
    }
    spec_path, out = Path("pa_c_opt_spec.json"), Path("opt_recenter")
    write_json(spec_path, spec)
    shutil.rmtree(out, ignore_errors=True)
    result = run_rusteda(bins["rusteda"], "flow", "rf-opt", "--spec", spec_path,
                         "--output", out, check=False)
    rec_path, batch = out / "rf_opt_receipt.json", out / "schematic_edit.json"
    require(rec_path.is_file() and batch.is_file(), f"rf-opt failed: {result}")
    rec = json.loads(rec_path.read_text())
    res = rec["result"]
    ops = json.loads(batch.read_text())
    require(ops["base_rev"] == rev and len(ops["ops"]) == len(params), "Invalid PA-C edit batch")
    dry = cli("edit", SHEET, "--base-rev", rev, "--ops", str(batch), "--dry-run")
    require(not dry["written"] and dry["prev_rev"] == rev and cli("inspect", SHEET)["rev"] == rev,
            "PA-C dry run changed the schematic")
    first = out / "evals"
    sp0 = json.loads((first / "eval_0001_sp.json").read_text())
    hb0 = json.loads((first / "eval_0001_hb.json").read_text())
    adj0 = json.loads((first / "eval_0001_hb_adj.json").read_text())
    require("vce_pk:Xq1" in adj0["metrics"] and sp0["metric_adjoints"] and res["evaluations"] > 1,
            "Missing PA-C adjoint evaluations")
    # Re-simulate the returned point. The last line-search trial may be rejected.
    recovered = {ref: x for (ref, *_), x in zip(params, res["x"], strict=True)}
    body = deck_body({**NOMINAL, **recovered})
    sp1 = simulate(bins["rustspice"], threads, "pa_c_opt_sp", deck(body, sp_analysis), "sp")
    hb1 = simulate(bins["rustspice"], threads, "pa_c_opt_hb", deck(body, HB, 4), "hb")

    def metrics(sp, hb):
        m = sp_two_port_metrics(sp["s_matrices"][0])
        return {**m, "pout_dbm": hb["summary"]["pout_dbm"], "pae_pct": hb["summary"]["pae_pct"],
                "vce_pk_v": collector_peak(hb)}

    after = metrics(sp1, hb1)
    return dict(detune="+20% Lc and Lim", pin_dbm=4, status=rec["status"], reason=res["reason"],
                evaluations=res["evaluations"], max_violation=res["max_violation"],
                before_detuned=metrics(sp0, hb0), recovered=after, recovered_params=recovered,
                meets_limits=after["rollett_k"] >= 1.1 and after["s11_db"] <= -10 and after["vce_pk_v"] <= 4.4,
                pae_pct=after["pae_pct"], schematic_batch_dry_run_ok=True, base_rev=rev)


def main():
    args, bins = setup_pa(NAME)
    require(not (args.skip_referees and args.require_referees), "Conflicting referee flags")
    from stage3_layouts import run_stage3_pa_c
    from stage456_cd import has_machine_paths, run_stage4_pa_c, run_stage5_pa_c, run_stage6_post_em_pa_c

    pa = sys.modules[__name__]
    stage1 = build_schematic()
    stage2 = run_large_signal(bins, args.threads, not args.skip_referees)
    stage3 = run_stage3_pa_c(bins, run_referees=not args.skip_referees)
    opt = run_circuit_recenter_opt(bins, args.threads)
    layout = Path(NAME + ".rlayout")
    stage4 = run_stage4_pa_c(bins, stage3, layout)
    stage5 = run_stage5_pa_c(bins, args.threads, not args.skip_referees, pa, stage2, stage4)
    post = run_stage6_post_em_pa_c(bins, args.threads, pa, stage5.pop("_blocks"), layout, stage3["top_cell"])
    ng = stage2["ngspice_47"]
    receipt = {
        "schema": "rusteda.rf-flagship-receipt.v1", "flagship": NAME, "pdk": "ihp-sg13g2",
        "pdk_snapshot": ihp_pdk_snapshot(find_ihp_pdk()), "freq_ghz": 28.0,
        "stages_completed": [
            "stage1_schematic_and_match",
            "stage2_large_signal_rf" if ng["skipped"] else "stage2_large_signal_rf_and_ngspice",
            "stage3_rf_pcell_layout_drc_lvs",
            "stage4_rustems_and_palace",
            "stage5_rf_extract_per_block_and_coupled",
            "stage6_plots_and_circuit_adjoint_recenter",
            "stage6_post_em_recenter_and_pcell_jacobian",
        ],
        "stages_pending": [],
        "stage1": stage1, "stage2": stage2, "stage3_layout": stage3, "stage4_em": stage4,
        "stage5_rf_extract": stage5, "stage6_recenter": opt, "stage6_post_em_recenter": post,
    }
    write_json(f"{NAME}_receipt.json", sanitize_receipt_paths(receipt))
    require(not has_machine_paths(Path(f"{NAME}_receipt.json")), "Receipt carries machine paths")
    ls = stage5["large_signal_0dbm"]
    print(json.dumps({
        "flagship": NAME, "s21_db": round(stage2["sp_28ghz"]["s21_db"], 3),
        "psat_dbm": round(stage2["sweep"]["psat_dbm"], 3),
        "pae_peak_pct": round(stage2["sweep"]["pae_peak_pct"], 3),
        "soa_errors": stage2["sweep"]["soa_errors"], "lp_conv": stage2["load_pull"]["converged"],
        "pss_max_dpae_pp": round(max(r["delta_pae_pp"] for r in stage2["pss_vs_hb"]), 6),
        "ngspice_dpout_db": ng.get("delta_pout_db"), "opt_viol": opt["max_violation"],
        "s31_coupled_db": round(stage5["crosstalk_28ghz"]["s31_coupled_db"], 2),
        "post_em_s21_db": round(stage5["sp_28ghz"]["post_em"]["s21_db"], 3),
        "post_em_hb_vs_pss_dpae_pp": round(ls["post_em_hb_vf_vs_pss_vf"]["delta_pae_pp"], 4),
        "post_em_opt_viol": post["max_violation"],
        "jacobian_worst_rel_err": post["pcell_jacobian"]["worst_independent_rel_err"],
        "stages_pending": receipt["stages_pending"],
    }))


if __name__ == "__main__":
    main()
