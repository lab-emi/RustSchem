#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""PA-D, a 28 GHz symmetric Doherty PA in IHP SG13G2.

The reference changes only the peaking bias. Each amplifier's 6 dB output
backoff is measured relative to its own maximum over the same drive grid.

Stages 4-6 (`flagship_pa_common/stage456_cd.py`) solve the hybrid, Lcm and the
inverter sections in RustEMS, stitch four 300 um sections against a full-wave
1200 um line, extract Lcm with `rusteda flow rf-extract`, re-run the post-EM
power sweep, recenter the biases with `rf-opt`, and check the Lcm PCell Jacobian.
"""

from __future__ import annotations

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

NAME = "pa_d_doherty"
SHEET = NAME + ".rschem"
F0_HZ = 28e9
QUARTER = 1 / (4 * F0_HZ)
OFFSET = QUARTER / 90
HB = ".hb fund=28G nharm=5"
DIRECT_THRESHOLD = 12000
NOMINAL = dict(vbm=.78, vbp=.50, lc=.40e-9)
HYBRID = """\
.subckt coupler_90_ideal p1 p2 p3 p4 ref params: z0=50 td=8.928571428571429p
Rdc1 p1 p1_a 5e-5
Rdc2 p4 p4_a 5e-5
T12 p1_a ref p2 ref Z0={z0*0.7071067811865476} TD={td}
T43 p4_a ref p3 ref Z0={z0*0.7071067811865476} TD={td}
T14 p1 ref p4 ref Z0={z0} TD={td}
T23 p2 ref p3 ref Z0={z0} TD={td}
.ends coupler_90_ideal
"""


def components(p):
    """Use one connectivity table for both branches and both simulators."""
    yield part("Vcc", "vdc", "vcc", "0", dc="3.0")
    yield part("Vbm", "vdc", "vbm", "0", dc=str(p["vbm"]))
    yield part("Vbp", "vdc", "vbp", "0", dc=str(p["vbp"]))
    yield part("Vb2", "vdc", "vb2", "0", dc="1.80")
    yield ("Hyb", "rf_ems:coupler_90_ideal",
           {"P1": "rfin", "P2": "in_m", "P3": "in_p", "P4": "iso", "REF": "0"},
           {"z0": "50", "td": str(QUARTER)})
    yield part("Riso", "res", "iso", "0", r="50")
    for arm, line, delay in (("m", "inv", QUARTER), ("p", "off", OFFSET)):
        vb, vr, base = "vb" + arm, "vb" + arm + "_r", "b" + arm
        mid, upper, top = "c1" + arm, "b2" + arm, "c2" + arm
        launch = arm + "_out"
        yield part("Cin_" + arm, "cap", "in_" + arm, base, c="3p")
        yield part("Rbal_" + arm, "res", vb, vr, r="250")
        yield part("Cb" + arm, "cap", vr, "0", c="20p")
        yield part("Lb" + arm, "ind", vr, base, l="3n")
        yield ("Q1" + arm, "ihp:npn13G2", {"C": mid, "B": base, "E": "0", "BN": "0"},
               {"Nx": "8", "m": "4"})
        yield ("Q2" + arm, "ihp:npn13G2v", {"C": top, "B": upper, "E": mid, "BN": "0"},
               {"Nx": "8", "m": "4"})
        yield part("Rb2" + arm, "res", "vb2", upper, r="2.0")
        yield part("Cb2" + arm, "cap", upper, "0", c="3p")
        yield part("Lc" + arm, "ind", "vcc", top, l=str(p["lc"]))
        yield part("Rc" + arm, "res", "vcc", top, r="2k")
        yield part("Cout_" + arm, "cap", top, launch, c="3p")
        yield ("T" + line, "rf_ems:tline", {"P1": launch, "N1": "0", "P2": "sum", "N2": "0"},
               {"z0": "60", "td": str(delay)})
        yield part("R" + line + "_dc", "res", launch, "0", r="1e9")


def build_schematic():
    devices = [
        ("P1", "rf_ems:rf_port", {"P": "rfin", "N": "0"},
         {"num": "1", "z0": "50", "freq": "28G", "pwr_dbm": "0"}),
        ("P2", "rf_ems:rf_port", {"P": "sum", "N": "0"}, {"num": "2", "z0": "30"}),
        *components(NOMINAL),
    ]
    analyses = {
        "op": {}, "hb": {"fund": "28G", "nharm": 5},
        "sp": {"sweep": "lin", "points": 119, "f_start": "1G", "f_stop": "60G", "noise": True},
    }
    revs = build(SHEET, devices, analyses, annotations=[
        {"op": "add_annotation", "id": "title", "style": "title", "pos": {"x": -480000, "y": 400000},
         "text": "PA-D   28 GHz Doherty   IHP SG13G2"},
        {"op": "add_annotation", "id": "subtitle", "pos": {"x": -480000, "y": 350000},
         "text": "Class-AB main   Class-C peak   90 degree hybrid   60 ohm inverter   30 ohm load"},
    ])
    report = erc(SHEET)
    figs = render("pa_d_schematic", SHEET, formats=("svg", "pdf", "png"))
    cdl = NAME + ".cdl"
    cli("netlist", SHEET, "--dialect", "cdl", "--out", cdl)
    require(Path(cdl).stat().st_size > 100, "PA-D CDL export failed")
    return dict(sheet=SHEET, revisions=revs, erc=report, figures=figs, cdl=cdl,
                cdl_note="RustSchem omits ideal T lines in CDL. The sheet and simulator decks include both.")


def deck_body(p):
    lines = ["* PA-D 28 GHz symmetric cascode Doherty",
             f'.lib "{find_ihp_pdk()}/libs.tech/ngspice/models/cornerHBT.lib" hbt_typ']
    for ref, symbol, pins, params in components(p):
        if ref.startswith("Q"):
            # Measure the actual upper HBT terminal current with an ideal
            # zero-volt probe. This probe is a wire in the captured circuit.
            if ref.startswith("Q2"):
                arm = ref[-1]
                lines.append(f"Vic{arm} {pins['C']} c_ext{arm} 0")
                pins["C"] = "c_ext" + arm
            model = symbol.split(":")[1]
            lines.append(f"X{ref.lower()} {pins['C']} {pins['B']} {pins['E']} {pins['BN']} "
                         f"{model} Nx={params['Nx']} m={params['m']}")
        elif symbol == "rf_ems:coupler_90_ideal":
            lines.append(f"Xhyb {' '.join(pins.values())} coupler_90_ideal z0={params['z0']} td={params['td']}")
        elif symbol == "rf_ems:tline":
            lines.append(f"{ref} {pins['P1']} {pins['N1']} {pins['P2']} {pins['N2']} "
                         f"Z0={params['z0']} TD={params['td']}")
        else:
            value = "dc " + params["dc"] if ref.startswith("V") else params[ref[0].lower()]
            lines.append(f"{ref} {pins['P']} {pins['N']} {value}")
    return "\n".join(lines) + "\n" + HYBRID


def deck(p, analysis, pin=None):
    drive = "" if pin is None else f" type=sine freq=28G dbm={pin}"
    return (deck_body(p) + f"P1 rfin 0 portnum=1 z0=50{drive}\nP2 sum 0 portnum=2 z0=30\n"
            f".control\npre_osdi {find_osdi('vbic_1p3_5t.osdi')}\n.endc\n{analysis}\n.end\n")


def simulate(rs, threads, stem, text, kind):
    net, out = Path(stem + ".sp"), Path(stem + ".json")
    net.write_text(text)
    out.unlink(missing_ok=True)
    run_rustspice(rs, net, threads=threads, hb_gmres_threshold=DIRECT_THRESHOLD,
                  soa_pdk=None if kind == "sp" else "ihp-sg13g2", **{kind + "_json": out})
    data = json.loads(out.read_text())
    if kind == "hb":
        require(data["converged"] and data["solver_mode"] == "direct", f"{stem} requires direct HB")
    return data


def power_sweep(rs, threads, stem, p):
    text = deck(p, ".param PIN=0\n" + HB + "\n.step param PIN -10 10 1", "{PIN}")
    return summarize_sweep(simulate(rs, threads, stem, text, "sweep")["points"], stem)


def summarize_sweep(pts, stem):
    """Psat, peak PAE and the interpolated 6 dB OBO point of one -10..10 dBm sweep."""
    require(len(pts) == 21 and all(pt["converged"] for pt in pts), f"Incomplete {stem} sweep")
    sat = max(pts, key=lambda x: x["pout_dbm"])
    best = max(pts, key=lambda x: x["pae_pct"])
    target = sat["pout_dbm"] - 6
    # Use the first upward crossing, before any folded or saturated region.
    for a, b in zip(pts, pts[1:]):
        if a["pout_dbm"] <= target < b["pout_dbm"]:
            t = (target - a["pout_dbm"]) / (b["pout_dbm"] - a["pout_dbm"])
            pin = a["pin_dbm"] + t * (b["pin_dbm"] - a["pin_dbm"])
            pae = a["pae_pct"] + t * (b["pae_pct"] - a["pae_pct"])
            break
    else:
        raise RuntimeError(f"No 6 dB backoff bracket in {stem}")
    events = [v for pt in pts for v in pt["soa_violations"]]
    return dict(converged=len(pts), total=len(pts), psat_dbm=sat["pout_dbm"], psat_pin_dbm=sat["pin_dbm"],
                pae_peak_pct=best["pae_pct"], pae_peak_pin_dbm=best["pin_dbm"],
                de_peak_pct=max(pt["de_pct"] for pt in pts), max_dt_k=max(pt["max_dt_k"] for pt in pts),
                pout_6db_obo_dbm=target, pin_6db_obo_dbm=pin, pae_6db_obo_pct=pae,
                obo_bracket_dbm=[a["pin_dbm"], b["pin_dbm"]],
                soa_errors=sum(v["severity"] == "error" for v in events),
                soa_warnings=sum(v["severity"] == "warning" for v in events))


def load_modulation(rs, threads, sweep):
    """Monitor both collectors and the fundamental impedance looking into Tinv."""
    rows = []
    for tag, pin in (("low", -10), ("obo", sweep["pin_6db_obo_dbm"]), ("nominal", 0),
                     ("high", sweep["psat_pin_dbm"])):
        hb = simulate(rs, threads, "pa_d_hb_" + tag, deck(NOMINAL, HB, pin), "hb")
        current = hb["branch_phasors"]
        z = complex(*hb["node_phasors"]["m_out"][1]) / complex(*current["Tinv#p1"][1])
        rows.append(dict(pin_dbm=pin, pout_dbm=hb["summary"]["pout_dbm"],
                         main_ic_dc_a=current["Vicm"][0][0], peak_ic_dc_a=current["Vicp"][0][0],
                         main_ic_fund_pk_a=abs(complex(*current["Vicm"][1])),
                         peak_ic_fund_pk_a=abs(complex(*current["Vicp"][1])),
                         z_inverter_in_ohm=[z.real, z.imag]))
    return rows


def stitch_check(ems):
    """Join a 4-port ideal quadrature hybrid and 60-ohm inverter in 50-ohm waves.

    With H22=0, reflection into the hybrid contributes H_i2 * r * H_2j.
    The external arm transmits t * H_2j and reflects r. The hybrid is ideal
    across this test band. This checks junction algebra, not a physical layout.
    """
    through, coupled = -1j / math.sqrt(2), -1 / math.sqrt(2)
    hybrid = [[0, through, coupled, 0], [through, 0, 0, coupled],
              [coupled, 0, 0, through], [0, coupled, through, 0]]
    freqs = (24, 28, 32)
    inverters, expected = [], []
    for ghz in freqs:
        theta = 2 * math.pi * ghz * 1e9 * QUARTER
        z = 60 / 50
        den = 2 * math.cos(theta) + 1j * (z + 1/z) * math.sin(theta)
        r, t = 1j * (z - 1/z) * math.sin(theta) / den, 2 / den
        inverters.append([[r, t], [t, r]])
        cascade = [[hybrid[i][j] + hybrid[i][1]*r*hybrid[1][j] for j in range(4)] for i in range(4)]
        for i in (0, 2, 3):
            cascade[i][1] = cascade[1][i] = t * hybrid[i][1]
        cascade[1][1] = r
        expected.append(cascade)

    def write_snp(path, matrices):
        lines = ["# GHZ S RI R 50"]
        for f, matrix in zip(freqs, matrices, strict=True):
            # Touchstone v1 uses one column-major record for a two-port.
            if len(matrix) == 2:
                matrix = [[matrix[0][0], matrix[1][0], matrix[0][1], matrix[1][1]]]
            for i, row in enumerate(matrix):
                lines.append((str(f) if not i else " ") + " " +
                             " ".join(f"{v.real:.17g} {v.imag:.17g}" for v in row))
        Path(path).write_text("\n".join(lines) + "\n")

    write_snp("hybrid.s4p", [hybrid] * len(freqs))
    write_snp("inverter.s2p", inverters)
    topology = {
        "schema": "rustems.stitch.v1", "z0_ohm": 50,
        "blocks": [
            {"name": "hybrid", "file": "hybrid.s4p", "ports": ["in", "link", "peak", "iso"]},
            {"name": "inverter", "file": "inverter.s2p", "ports": ["link", "main"]},
        ],
        "external_ports": [{"net": n} for n in ("in", "main", "peak", "iso")],
    }
    write_json("stitch.json", topology)
    out = Path("pa_d_stitched.s4p")
    out.unlink(missing_ok=True)
    run_cmd([ems, "stitch", "--topology", "stitch.json", "--out", out, "--format", "json"])
    check = json.loads(run_cmd([ems, "verify", out, "--format", "json"]).stdout)["payload"]
    require(check["reciprocal"] and check["passive"], "Stitched network failed verification")
    check = {k: check[k] for k in ("passed", "reciprocal", "passive", "max_singular_value",
                                  "max_reciprocity_error")}
    rows = out.read_text().splitlines()
    require(any(line.upper().startswith("# GHZ S RI") for line in rows), "Unexpected Touchstone format")
    tokens = [float(t) for line in rows if not line.startswith(("#", "!")) for t in line.split()]
    require(len(tokens) == len(freqs) * 33, "Incomplete stitched 4-port result")
    errors = []
    for k, f in enumerate(freqs):
        offset = 33 * k
        require(tokens[offset] == f, "Unexpected stitch frequency grid")
        matrix = [z for row in expected[k] for z in row]
        errors.append(max(abs(complex(*tokens[offset+1+2*i:offset+3+2*i]) - z) for i, z in enumerate(matrix)))
    require(max(errors) <= 1e-12, f"Hybrid / inverter cascade error {max(errors)}")
    return dict(model="ideal hybrid and 60 ohm line", topology="stitch.json", touchstone=out.name,
                freq_ghz=list(freqs), max_abs_error=max(errors), error_by_frequency=errors, verify=check)


def transient_check(ng, hb):
    """Use the same six lossless lines, including the 1 degree peaking offset.

    REL and ABS on T specify breakpoint insertion thresholds. Avoid a chain
    of ever closer breakpoints on the 99 fs line. Limit the integration step
    explicitly and use tight global circuit tolerances on both transients.
    """
    if ng is None:
        return {"skipped": True}
    body = "".join(line + (" REL=10 ABS=10" if line.startswith("T") else "") + "\n"
                   for line in deck_body(NOMINAL).splitlines())
    osdi = find_osdi("vbic_1p3_5t.osdi")
    for zero in (True, False):
        name = "pa_d_ng_zero" if zero else "pa_d_ng_rf"
        net, data = Path(name + ".sp"), Path(name + ".txt")
        source = ("Rs rfin 0 50" if zero else
                  f"V1 src 0 dc 0 sin(0 {math.sqrt(8*50*1e-3)} 28G)\nRs src rfin 50")
        stop, method = (20, "gear") if zero else (50, "trap")
        probes = "v(c2m) v(c2p)" if zero else "v(sum) v(rfin) i(V1) i(Vcc) i(Vbm) i(Vbp) i(Vb2)"
        net.write_text(body + f"{source}\nRl sum 0 30\n.options method={method} reltol=1e-6 abstol=1e-14\n"
                       f".control\npre_osdi {osdi}\nset wr_singlescale\n"
                       f"tran 0.25p {stop}n {stop-.1}n 0.25p\nwrdata {data} {probes}\nquit\n.endc\n.end\n")
        data.unlink(missing_ok=True)
        proc = run_cmd([ng, "-b", net], timeout=300)
        require(data.is_file() and "aborted" not in proc.stderr, f"{name} failed: {proc.stderr[-500:]}")
        rows = parse_wrdata(data, singlescale=True)
        require(rows[-1][0] >= stop * 1e-9 - 1e-15, f"Short ngspice transient in {name}")
        if zero:
            ripple = [max(col) - min(col) for col in list(zip(*rows))[1:]]
        else:
            (_, vo), (_, vi), (_, i1), *rails = [fourier_last_period(rows, F0_HZ, col) for col in range(1, 8)]
    pout = abs(vo)**2 / (2 * 30)
    pin = -0.5 * (vi * i1.conjugate()).real
    supplies = (3.0, NOMINAL["vbm"], NOMINAL["vbp"], 1.80)
    pdc = -sum(i * v for (i, _), v in zip(rails, supplies, strict=True))
    pae = 100 * (pout - pin) / pdc
    dbm = 10 * math.log10(1000 * pout)
    s = hb["summary"]
    version = next(s.strip("* ") for s in run_cmd([ng, "--version"]).stdout.splitlines() if "ngspice-" in s)
    return dict(skipped=False, version=version, pin_dbm=0, zero_rf_ripple_v=max(ripple), zero_rf_stable=max(ripple) < 1e-3,
                zero_rf_main_vpp=ripple[0], zero_rf_peak_vpp=ripple[1], hb_nharm=len(hb["harmonics"])-1,
                tline_breakpoints={"rel": 10, "abs": 10}, reltol=1e-6, abstol=1e-14,
                ng_pout_dbm=dbm, hb_pout_dbm=s["pout_dbm"], delta_pout_db=abs(dbm - s["pout_dbm"]),
                ng_pae_pct=pae, hb_pae_pct=s["pae_pct"], delta_pae_pp=abs(pae - s["pae_pct"]),
                ng_pdc_w=pdc, hb_pdc_w=s["pdc_w"], delta_pdc_w=abs(pdc - s["pdc_w"]))


def run_large_signal(bins, threads, run_ngspice):
    rs = bins["rustspice"]
    sp = simulate(rs, threads, "pa_d_sp", deck(NOMINAL, ".sp lin 119 1G 60G 1"), "sp")
    i = sp["frequencies"].index(F0_HZ)
    m = sp_two_port_metrics(sp["s_matrices"][i])
    k, f = min(zip(sp["rollett_k"], sp["frequencies"]))
    m.update(freq_ghz=28, nf_db=sp["nf_db"][i], min_k_1_60g=k, min_k_freq_ghz=f / 1e9)
    match = cli("match", "--from-sp", "pa_d_sp.json", "--sp-port", "1", "--f0", "28G",
                "--z-load", "50", "--topology", "auto", "--pdk", "ihp-sg13g2")
    sweep = power_sweep(rs, threads, "pa_d_sweep", NOMINAL)
    reference = power_sweep(rs, threads, "pa_d_ab_sweep", dict(NOMINAL, vbp=NOMINAL["vbm"]))
    modulation = load_modulation(rs, threads, sweep)
    # Resolve two extra harmonics for transient parity and the load line.
    hb = simulate(rs, threads, "pa_d_hb_7", deck(NOMINAL, ".hb fund=28G nharm=7", 0), "hb")
    stitch = stitch_check(bins["rustems"])
    ng = transient_check(bins["ngspice"] if run_ngspice else None, hb)
    plots = {
        "power_sweep": publish("pa_d_power_sweep", "plot", "pa_d_sweep.json", "--kind", "pa_power_sweep",
                               "--title", "28 GHz Doherty   Class-AB main and Class-C peaking"),
        "reference_sweep": publish("pa_d_ab_power_sweep", "plot", "pa_d_ab_sweep.json",
                                   "--kind", "pa_power_sweep", "--title", "28 GHz dual Class-AB reference"),
        "stability": publish("pa_d_stability", "plot", "pa_d_sp.json", "--kind", "stability_circles"),
        "dynamic_load_line": publish("pa_d_load_line", "plot", "pa_d_hb_7.json",
                                     "--kind", "dynamic_load_line", "--expr", "v(c_extm)-v(c1m)",
                                     "--expr", "i(Vicm)", "--title", "PA-D   Main cascode at 0 dBm drive"),
        "bode_s21": publish("pa_d_bode", "plot", "pa_d_sp.json", "--kind", "bode",
                            "--expr", "s21", "--expr", "s11"),
    }
    return {
        "sp_28ghz": m, "match_from_sp_top": match["report"]["candidates"][0],
        "sweep": sweep, "class_ab_reference": reference,
        "obo_pae_gain_pp": sweep["pae_6db_obo_pct"] - reference["pae_6db_obo_pct"],
        "obo_method": "Linearly interpolate PAE and Pin at each sampled maximum Pout minus 6 dB.",
        "load_modulation": modulation, "stitch": stitch, "ngspice_47": ng, "plots": plots,
    }


def run_circuit_recenter_opt(bins, threads, nominal_sweep):
    """Fix the adjoint source drive at the measured nominal 6 dB OBO.
    Re-sweep both end points to measure the shift in their actual backoff.
    """
    detuned = dict(NOMINAL, lc=NOMINAL["lc"] * 1.2)
    pin = nominal_sweep["pin_6db_obo_dbm"]
    variables, param_map = [], {}
    # Preserve the measured peaking turn-on and limit main bias and Lc trim.
    # Wider excursions introduced high-drive Vbe and Vce errors in the re-sweep.
    for name, refs, key, lo, hi, scale in (
        ("vbm", ["Vbm"], "dc", .74, .785, .02),
        ("vbp", ["Vbp"], "dc", .50, .62, .045),
        ("lc", ["Lcm", "Lcp"], "l", 320e-12, 540e-12, 80e-12),
    ):
        variables.append(dict(name=name, initial=detuned[name], lower=lo, upper=hi, scale=scale,
                              bindings=[dict(kind="schematic_param", refdes=r, key=key) for r in refs]))
        # Both partials contribute to the derivative of the shared inductance.
        param_map[name] = [{"param": f"{r}.{key}"} for r in refs]
    template = {k: "{{" + k + "}}" for k in detuned}
    hb_tpl, sp_tpl = Path("pa_d_opt_hb.tpl.sp"), Path("pa_d_opt_sp.tpl.sp")
    sp_analysis = ".sp lin 1 28G 28G 0"
    hb_tpl.write_text(deck(template, HB, pin))
    sp_tpl.write_text(deck(template, sp_analysis))
    rev = cli("inspect", SHEET)["rev"]
    spec = {
        "schema": "rusteda.rf-opt.v1", "design": NAME, "schematic_base_rev": rev,
        "config": {"max_outer_iters": 5, "max_inner_iters": 10, "grad_tol": .02,
                   "constraint_tol": .02, "initial_rho": 6., "max_line_search": 8},
        "variables": variables,
        "native_spice": {
            "hb_deck_template": str(hb_tpl.resolve()), "sp_deck_template": str(sp_tpl.resolve()),
            "sp_freq_hz": F0_HZ, "threads": threads, "hb_gmres_threshold": DIRECT_THRESHOLD,
            "param_map": param_map,
            "objectives": [
                {"source": "hb", "metric": "pae_pct", "sense": "maximize", "weight": .1},
                {"source": "sp", "metric": "s21_db", "sense": "maximize", "weight": .025},
            ],
            "constraints": [
                {"source": "sp", "metric": "rollett_k", "op": "ge", "limit": 1.1, "scale": .5},
                {"source": "sp", "metric": "s21_db", "op": "ge", "limit": 6.8, "scale": 2.},
                {"source": "hb", "metric": "pout_dbm", "op": "ge",
                 "limit": nominal_sweep["pout_6db_obo_dbm"], "scale": 1.},
            ],
        },
    }
    spec_path, out = Path("pa_d_opt_spec.json"), Path("opt_recenter")
    write_json(spec_path, spec)
    shutil.rmtree(out, ignore_errors=True)
    result = run_rusteda(bins["rusteda"], "flow", "rf-opt", "--spec", spec_path,
                         "--output", out, check=False)
    rec_path, batch = out / "rf_opt_receipt.json", out / "schematic_edit.json"
    require(rec_path.is_file() and batch.is_file(), f"rf-opt failed: {result}")
    rec = json.loads(rec_path.read_text())
    res = rec["result"]
    ops = json.loads(batch.read_text())
    params = {op["refdes"]: op["value"] for op in ops["ops"]}
    require(ops["base_rev"] == rev and params["Lcm"] == params["Lcp"] and len(params) == 4,
            "Missing guard or asymmetric inductor updates")
    dry = cli("edit", SHEET, "--base-rev", rev, "--ops", str(batch), "--dry-run")
    require(not dry["written"] and dry["prev_rev"] == rev and cli("inspect", SHEET)["rev"] == rev,
            "PA-D dry run changed the schematic")
    first = out / "evals"
    sp0 = json.loads((first / "eval_0001_sp.json").read_text())
    hb0 = json.loads((first / "eval_0001_hb.json").read_text())
    adj0 = json.loads((first / "eval_0001_hb_adj.json").read_text())
    require(hb0["solver_mode"] == "direct" and sp0["metric_adjoints"] and res["evaluations"] > 1
            and {"Lcm.l", "Lcp.l"} <= adj0["metrics"]["pae_pct"]["d_params"].keys(),
            "Missing direct PA-D adjoint evaluations")
    recovered = {v["name"]: x for v, x in zip(variables, res["x"], strict=True)}
    rs = bins["rustspice"]
    sp1 = simulate(rs, threads, "pa_d_opt_sp", deck(recovered, sp_analysis), "sp")
    hb1 = simulate(rs, threads, "pa_d_opt_hb", deck(recovered, HB, pin), "hb")

    def metrics(p, sp, hb, tag):
        sweep = power_sweep(rs, threads, "pa_d_" + tag + "_sweep", p)
        return {**sp_two_port_metrics(sp["s_matrices"][0]),
                "pae_pct": hb["summary"]["pae_pct"], "pout_dbm": hb["summary"]["pout_dbm"],
                "pae_6db_obo_pct": sweep["pae_6db_obo_pct"], "sweep": sweep}

    before = metrics(detuned, sp0, hb0, "detuned")
    after = metrics(recovered, sp1, hb1, "recovered")
    return dict(detune="+20% Lcm and Lcp", status=rec["status"], reason=res["reason"],
                evaluations=res["evaluations"], max_violation=res["max_violation"],
                fixed_pin_dbm=pin, before_detuned=before, recovered=after, recovered_params=recovered,
                delta_obo_pae_pp=after["pae_6db_obo_pct"] - before["pae_6db_obo_pct"],
                schematic_batch_dry_run_ok=True, base_rev=rev)


def main():
    args, bins = setup_pa(NAME)
    require(not (args.skip_referees and args.require_referees), "Conflicting referee flags")
    from stage3_layouts import run_stage3_pa_d
    from stage456_cd import has_machine_paths, run_stage4_pa_d, run_stage5_pa_d, run_stage6_post_em_pa_d

    pa = sys.modules[__name__]
    stage1 = build_schematic()
    stage2 = run_large_signal(bins, args.threads, not args.skip_referees)
    stage3 = run_stage3_pa_d(bins, run_referees=not args.skip_referees)
    opt = run_circuit_recenter_opt(bins, args.threads, stage2["sweep"])
    layout = Path(NAME + ".rlayout")
    stage4 = run_stage4_pa_d(bins, stage3, layout)
    stage5 = run_stage5_pa_d(bins, args.threads, not args.skip_referees, pa, stage2)
    post = run_stage6_post_em_pa_d(bins, args.threads, pa, stage5, layout, stage3["top_cell"])
    stage5.pop("_blocks")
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
    stitch = stage4["tinv_stitch"]
    print(json.dumps({
        "flagship": NAME, "s21_db": round(stage2["sp_28ghz"]["s21_db"], 3),
        "psat_dbm": round(stage2["sweep"]["psat_dbm"], 3),
        "pae_peak_pct": round(stage2["sweep"]["pae_peak_pct"], 3),
        "pae_6db_obo_pct": round(stage2["sweep"]["pae_6db_obo_pct"], 3),
        "obo_pae_gain_pp": round(stage2["obo_pae_gain_pp"], 3),
        "ngspice_dpout_db": ng.get("delta_pout_db"), "opt_viol": opt["max_violation"],
        "tinv_stitched_s21_db": round(stitch["stitched_4x300_peec"]["s21_db"], 3),
        "tinv_fw_s21_db": round(stitch["continuous_1200_full_wave"]["s21_db"], 3),
        "s31_coupled_db": round(stage5["crosstalk_28ghz"]["s31_coupled_db"], 2),
        "post_em_pae_6db_obo_pct": round(stage5["power_sweep"]["post_em"]["pae_6db_obo_pct"], 3),
        "post_em_opt_pae_6db_obo_pct": round(post["after_post_em"]["pae_6db_obo_pct"], 3),
        "post_em_opt_viol": post["max_violation"],
        "jacobian_worst_rel_err": post["pcell_jacobian"]["worst_independent_rel_err"],
        "stages_pending": receipt["stages_pending"],
    }))


if __name__ == "__main__":
    main()
