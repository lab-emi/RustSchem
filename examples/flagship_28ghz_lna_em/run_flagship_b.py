#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""28 GHz small-signal LNA with three GDS spirals and a terminated PCB filter."""

from bisect import bisect_left
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

# Keep the CLI, plotting and binary raw-file handling identical in both examples.
sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "flagship_ihp_ota_bandgap"))
from run_flagship_a import (ROOT, build, cli, db, edit, erc, part, publish, raw, relative,
                            render, require, setup, tool, write_json)

SHEET = "lna.rschem"
GRID = dict(f_start_ghz=20, f_stop_ghz=36, points=17)
FREQ_HZ = [i * 1e9 for i in range(20, 37)]
CENTER = FREQ_HZ.index(28e9)
EXAMPLES = ROOT.parent / "RustEMS/examples"
SPIRALS = EXAMPLES / "ihp_28ghz_lna_rsi/evolved"
PCB = EXAMPLES / "kicad_28ghz_bpf_rsi"
BLOCKS = ("L_b", "L_c", "L_e", "BPF1")


def spec(ref):
    pcb = ref == "BPF1"
    source = PCB / "bpf_28ghz_detuned.kicad_pcb" if pcb else SPIRALS / f"{ref}.gds"
    ports = PCB / "bpf_28ghz.ports.json" if pcb else SPIRALS / f"{ref}.ports.json"
    require(source.is_file() and ports.is_file(), f"Missing RustEMS example inputs for {ref}")
    return dict(source=os.path.relpath(source), ports=os.path.relpath(ports), tier="peec",
                stackup="ro4350b-2l" if pcb else "ihp-sg13g2", **GRID)


def spiral(ref, p, n):
    return ref, "rf_ems:em_spiral_ind", dict(P1=p, P2=n), {}, spec(ref)


def point(x, y):
    return dict(x=x * 10_000, y=y * 10_000)


def draw_rf(ops):
    """Keep the gain path horizontal and the shunt branches below it."""
    positions = {
        "Vrf": (-34, -9), "P1": (-34, -2), "BPF1": (-25, -16), "Rterm": (-17, -23),
        "Cin": (-25, 8), "Rbias": (-17, -3), "L_b": (-10, 5), "Rb": (-10, -5),
        "Cgs": (-2, -7), "Cgd": (-2, 8), "G1": (10, 0), "L_e": (10, -21),
        "Rs": (17, -21), "Rds": (17, 0), "L_c": (24, 8), "Rd": (31, 8),
        "Cds": (38, 8), "Cout": (45, 18), "Rmatch": (52, 18), "P2": (59, 8),
    }
    rotate = {"Cin": "R90", "Cout": "R90", "Cgd": "R180", "Rmatch": "R90"}
    for op in ops:
        if op["op"] == "place":
            ref = op["refdes"]
            op.update(origin=point(*positions[ref]), transform=rotate.get(ref, "R0"))

    def wire(net, *points):
        for p, q in zip(points, points[1:]):
            ops.append(dict(op="add_wire", net_hint=net, p0=point(*p), p1=point(*q)))

    def dot(*points):
        ops.extend(dict(op="add_junction", pos=point(*p)) for p in points)

    wire("src", (-34, -7), (-34, -4))
    wire("rfin", (-34, 0), (-34, 8), (-27, 8))
    wire("rfin", (-31, 8), (-31, -16), (-28, -16))
    wire("pad", (-22, -16), (-17, -16), (-17, -21))
    wire("input", (-23, 8), (-10, 8), (-10, 7))
    wire("input", (-17, 8), (-17, -1))
    wire("g", (-10, 3), (-10, -3))
    wire("g", (-10, 1), (8, 1))
    wire("g", (-2, 6), (-2, -5))
    wire("s", (-2, -9), (-2, -14), (17, -14), (17, -2))
    wire("s", (10, -2), (10, -19))
    wire("s", (8, -1), (5, -1), (5, -14))
    wire("s", (17, -14), (17, -19))
    wire("d", (-2, 10), (-2, 18), (43, 18))
    for x, y in [(10, 2), (17, 2), (24, 10), (31, 10), (38, 10)]:
        wire("d", (x, 18), (x, y))
        dot((x, 18))
    wire("load", (47, 18), (50, 18))
    wire("rfout", (54, 18), (59, 18), (59, 10))
    dot((-31, 8), (-17, 8), (-10, 1), (-2, 1), (5, -14), (10, -14), (17, -14))
    for ref in ("Vrf", "Rterm", "Rbias", "Rb", "L_e", "Rs", "L_c", "Rd", "Cds", "P2", "BPF1"):
        x, y = positions[ref]
        ground = point(x, y - (3 if ref == "BPF1" else 2))
        ops.append(dict(op="add_label", name="0", kind="ground", pos=ground))
    ops.extend([
        dict(op="add_label", name="rfin", pos=point(-34, 8)),
        dict(op="add_label", name="rfout", pos=point(59, 18)),
        dict(op="add_annotation", id="title", pos=point(-34, 23), style="title",
             text="28 GHz LNA with SG13G2 spirals and a KiCad filter"),
        dict(op="add_annotation", id="pcb", pos=point(-31, -23), text="RO4350B BPF"),
        dict(op="add_annotation", id="gm", pos=point(23, -10),
             text="Small-signal stage   gm = 70 mS"),
    ])


def create_lna():
    # A terminated shunt BPF loads the input in its passband. The deliberately
    # detuned board rejects 28 GHz in transmission, where we want through gain.
    devices = [
        part("Vrf", "vsin", "src", "0", dc="0", ac_mag="0", ac_phase="0",
             vo="0", va="10m", freq="28G", phase="0"),
        ("P1", "rf_ems:rf_port", dict(P="rfin", N="src"), dict(num="1", z0="50")),
        ("BPF1", "rf_ems:snp_nport", dict(P1="rfin", P2="pad", REF="0"),
         dict(ports="2"), spec("BPF1")),
        part("Rterm", "res", "pad", "0", r="50"),
        part("Cin", "cap", "rfin", "input", c="800f"),
        part("Rbias", "res", "input", "0", r="5k"),
        spiral("L_b", "input", "g"),
        part("Rb", "res", "g", "0", r="5k"),
        part("Cgs", "cap", "g", "s", c="43f"),
        part("Cgd", "cap", "g", "d", c="2f"),
        ("G1", "analog_basic:vccs", dict(P="d", N="s", CP="g", CN="s"), dict(gm="70m")),
        part("Rds", "res", "d", "s", r="2k"),
        spiral("L_e", "s", "0"),
        part("Rs", "res", "s", "0", r="10k"),
        spiral("L_c", "d", "0"),
        part("Rd", "res", "d", "0", r="1k"),
        part("Cds", "cap", "d", "0", c="60f"),
        part("Cout", "cap", "d", "load", c="55f"),
        part("Rmatch", "res", "load", "rfout", r="10"),
        ("P2", "rf_ems:rf_port", dict(P="rfout", N="0"), dict(num="2", z0="50")),
    ]
    analyses = dict(sp=dict(sweep="lin", noise=True, **GRID), tran=dict(t_step="0.1p", t_stop="1n"))
    revisions = build(SHEET, devices, analyses, drawing=draw_rf)
    # Exercise the unconstrained placer separately so it does not flatten the RF signal path.
    auto = cli("auto-layout", SHEET, "--out", "lna_auto.rschem", "--style", "razavi",
               "--symmetry", "auto", "--route", "astar")
    revisions["auto_layout"] = auto["new_rev"]
    erc("lna_auto.rschem")
    return revisions


def check_s2p(path):
    """Independently verify the 2x2 S matrix via the largest eigenvalue of S* S."""
    frequencies, sigma, residual = [], [], []
    for line in Path(path).read_text().splitlines():
        if line.startswith("!"):
            continue
        if line.startswith("#"):
            require(line.split()[:5] == ["#", "GHZ", "S", "RI", "R"], line)
            continue
        row = list(map(float, line.split()))
        require(len(row) == 9 and all(map(math.isfinite, row)), line)
        frequencies.append(row[0] * 1e9)
        a, c, b, d = [complex(*row[i:i+2]) for i in (1, 3, 5, 7)]
        x, y = abs(a)**2 + abs(c)**2, abs(b)**2 + abs(d)**2
        cross = a.conjugate() * b + c.conjugate() * d
        sigma.append(math.sqrt((x + y + math.hypot(x - y, 2 * abs(cross))) / 2))
        residual.append(abs(b - c))
    require(frequencies == FREQ_HZ and max(sigma) <= 1 + 1e-8 and max(residual) < 1e-8,
            f"Bad frequency grid, passivity or reciprocity in {path}")
    return dict(max_sigma=max(sigma), max_reciprocity_error=max(residual))


def validate_blocks(em, stage):
    blocks = {}
    for art in em["artifacts"]:
        ref = art["refdes"]
        touch, macro = Path(art["touchstone_path"]), Path(art["spice_subckt_path"])
        model = macro.read_text()
        peak = re.search(r"max broadband sigma\(S\): ([\d.eE+-]+)", model)
        require(art["passivity_ok"] and art["reciprocity_ok"] and ".subckt " in model
                and "hamiltonian_passive: true" in model and peak and float(peak[1]) <= 1.0 + 1e-7,
                f"Expected a passive Vector Fit for {ref}")
        blocks[ref] = dict(source=Path(spec(ref)["source"]).name,
                           ports=Path(spec(ref)["ports"]).name, cache_key=art["cache_key"],
                           passive=art["passivity_ok"], reciprocal=art["reciprocity_ok"],
                           touchstone=str(touch.relative_to(stage)), subckt=str(macro.relative_to(stage)),
                           fit_max_sigma=float(peak[1]),
                           **check_s2p(touch))
    require(set(blocks) == set(BLOCKS), "Missing EM blocks")
    return blocks


def simulate(tag, stage):
    return cli("sim", SHEET, "--backend", "rustspice", "--with-em", "--fit-passive-em",
               "--cache-dir", stage / "em_cache", "--out-dir", tag)


def characterize(sim, stage):
    blocks = validate_blocks(sim["em"], stage)
    sp_path = relative(sim["sp_json_path"])
    sp = json.loads(Path(sp_path).read_text())
    require(sim["sp"]["all_finite"] and sp["num_ports"] == 2 and sp["frequencies"] == FREQ_HZ
            and len(sp["s_matrices"]) == len(FREQ_HZ), "Incomplete two-port sweep")
    sweep = []
    for i, matrix in enumerate(sp["s_matrices"]):
        s11, s12, s21, s22 = [complex(*v) for v in matrix]
        delta = s11 * s22 - s12 * s21
        k = (1 - abs(s11)**2 - abs(s22)**2 + abs(delta)**2) / (2 * abs(s12*s21))
        point = dict(freq_hz=FREQ_HZ[i], s21_db=db(s21), s11_db=db(s11), s22_db=db(s22),
                     rollett_k=k, nf_db=sp["nf_db"][i])
        require(all(map(math.isfinite, point.values()))
                and math.isclose(k, sp["rollett_k"][i], rel_tol=1e-8), "Invalid RF metrics")
        sweep.append(point)
    require(sweep[CENTER]["s21_db"] > 0, "No forward gain at 28 GHz")

    main, tran = map(Path, sim["netlist_paths"])
    sp_deck, tran_deck = main.read_text(), tran.read_text()
    for ref in BLOCKS:
        require(f"Y{ref} " in sp_deck and f"X{ref} " in tran_deck,
                f"Missing split-deck instance {ref}")
    trace = relative(sim["raw_path"])
    signals = raw(trace)["Transient Analysis"]
    peak = max(abs(v) for node, seq in signals.items() if node.startswith("v(") for v in seq)
    # Compare peak amplitudes over two adjacent 100 ps windows at the end.
    load = signals["v(load)"]
    swing = max(load) - min(load)
    settled = math.isclose(max(load[-1000:]), max(load[-2000:-1000]), rel_tol=0.01)
    require(signals["time"][-1] >= 999.9e-12 and 1e-3 < swing and peak < 1 and settled,
            "Transient incomplete, undriven or unstable")
    return dict(blocks=blocks, at_28ghz=sweep[CENTER], sweep=sweep, sp_json=sp_path,
                tran=dict(peak_v=peak, load_vpp=swing, settled=settled,
                          samples=len(signals["time"]),
                          stop_s=signals["time"][-1], raw=trace, deck=relative(tran)))


def optimize(rev, before, stage):
    params = dict(name="sigma_tm2", kind="conductor_sigma", conductor="TopMetal2")
    write_json("params.json", {"schema": "rustems.params.v1", "parameters": [params]})
    adj = cli("adjoint", SHEET, "--target", "db(s21)", "--with-em", "--em-params",
              "L_b=params.json", "--cache-dir", stage / "em_cache", "--out-dir", stage / "adjoint")
    require(adj["mode"] == "em_chained_sp" and adj["frequencies_hz"] == FREQ_HZ,
            "Expected chained EM and circuit gradients on the simulation grid")
    row = adj["chained_em_gradients"][CENTER]
    grad = row["d_s21_db_dp"]
    require(row["em_block"] == "L_b" and row["freq_hz"] == 28e9 and math.isfinite(grad)
            and grad != 0 and math.isclose(db(complex(*row["s21"])), before["s21_db"],
                                          abs_tol=1e-4), "Invalid chained adjoint")
    for art in adj["em_artifacts"]:
        check_s2p(art["touchstone_path"])

    # Perturb only the L_b stackup in the example. Keep the actual GDS and ports.
    original = spec("L_b")
    subprocess.run([os.environ["RUSTSCHEM_RUSTEMS"], "inspect", original["source"],
                    "--stackup", original["stackup"], "--ports", original["ports"],
                    "--out-scene", "L_b.scene.json"], check=True, capture_output=True, timeout=30)
    stack = json.loads(Path("L_b.scene.json").read_text())["stackup"]
    metal = next(c for c in stack["conductors"] if c["name"] == "TopMetal2")
    sigma = metal["sigma_s_per_m"]
    step = math.copysign(sigma * 0.02, grad)
    metal["sigma_s_per_m"] = sigma + step
    write_json("L_b.stackup.json", stack)
    updated = dict(original, stackup="L_b.stackup.json")
    rev = edit(SHEET, rev, [dict(op="set_em_block", refdes="L_b", em_block=updated)], "update")
    return rev, dict(block="L_b", parameter="TopMetal2.sigma_s_per_m", before=sigma,
                     after=sigma + step, ds21_dp=row["ds21_dp"], d_s21_db_dp=grad,
                     predicted_delta_db=step * grad)


def scaled_macro(text):
    # ngspice-47 clips R < 1e-12 ohm. Substitute x' = 1e9 x at every internal
    # Vector-Fit state: multiply R by 1e9, divide C and gains sensing x by 1e9.
    # This leaves terminal voltages, currents, poles and residues unchanged.
    lines = []
    for line in text.splitlines():
        parts = line.split()
        if line.startswith(("R", "C")) and parts[1].startswith("x"):
            parts[-1] = str(float(parts[-1]) * (1e9 if line.startswith("R") else 1e-9))
        if line.startswith("G") and parts[3].startswith("x"):
            parts[-1] = str(float(parts[-1]) * 1e-9)
        lines.append(" ".join(parts))
    return "\n".join(lines)


def interpolate(xs, ys, t):
    i = bisect_left(xs, t)
    if i == 0:
        return ys[0]
    if i == len(xs):
        return ys[-1]
    return ys[i-1] + (ys[i]-ys[i-1]) * (t-xs[i-1]) / (xs[i]-xs[i-1])


def parity(tran_path):
    ng = os.getenv("RUSTSCHEM_NGSPICE") or os.getenv("NGSPICE") or "ngspice"
    version = subprocess.run([ng, "-v"], capture_output=True, text=True, check=True, timeout=10)
    require(re.search(r"ngspice-47\b", version.stdout + version.stderr), "Need ngspice-47")
    # In a transient deck RustSchem terminates each undriven rf_port with its z0 (Thevenin
    # port model), so the deck already carries the matched source/load terminations of the
    # independent, single-ended parity bench.
    path = Path(tran_path)
    deck = path.read_text()
    for card in ("RP1_z0 rfin src 50", "RP2_z0 rfout 0 50"):
        require(deck.count(card) == 1, f"Missing port termination {card}")
    for old, new in (("AC 0 0 SIN", "AC 1 0 SIN"), (".tran ", ".ac lin 17 20G 36G\n.tran ")):
        require(deck.count(old) == 1, f"Unexpected testbench card {old}")
        deck = deck.replace(old, new)
    # RustSpice runs the original unscaled macros. Only ngspice needs the change of units.
    Path("reference.sp").write_text(deck)
    for ref in BLOCKS:
        macro = path.with_name(f"em_{ref}.sp").resolve()
        include = f'.include "{macro}"'
        require(include in deck, f"Missing {ref} wrapper")
        deck = deck.replace(include, scaled_macro(macro.read_text()))
    Path("ngspice.sp").write_text(deck)
    for cmd in ([os.environ["RUSTSCHEM_RUSTSPICE"], "run", "reference.sp", "--raw", "reference.raw"],
                [ng, "-n", "-b", "-r", "ngspice.raw", "ngspice.sp"]):
        result = subprocess.run(cmd, text=True, capture_output=True, timeout=60)
        require(result.returncode == 0 and "too small, set to" not in result.stderr,
                result.stderr or result.stdout)
    rs, ng_data = raw("reference.raw"), raw("ngspice.raw")
    errors = {}
    for name, axis in (("AC Analysis", "frequency"), ("Transient Analysis", "time")):
        a, b = rs[name], ng_data[name]
        if axis == "time":
            require(min(a[axis][-1], b[axis][-1]) >= 999.9e-12, "Short transient")
        else:
            require([v.real for v in a[axis]] == [v.real for v in b[axis]] == FREQ_HZ,
                    "AC frequency grids differ")
        deltas = {}
        for node in ("rfin", "pad", "g", "d", "rfout"):
            signal = f"v({node})"
            ref = b[signal]
            if axis == "time":
                ref = [interpolate(b[axis], b[signal], t) for t in a[axis]]
            error = max(abs(x-y) for x, y in zip(a[signal], ref)) / max(map(abs, ref))
            require(error <= 0.005, f"ngspice-47 {name} {signal}: delta {error:.3%}")
            deltas[node] = error
        errors[axis] = deltas
    return dict(engine="ngspice-47", ac_max_relative=max(errors["frequency"].values()),
                tran_max_relative=max(errors["time"].values()), errors=errors)


def export_rf(path):
    # RustSpice JSON is row-major. Touchstone 1.x stores S21 before S12.
    data = json.loads(Path(path).read_text())
    with open("lna.s2p", "w") as stream:
        print("# HZ S RI R 50", file=stream)
        for freq, matrix in zip(data["frequencies"], data["s_matrices"]):
            print(freq, *(x for i in (0, 2, 1, 3) for x in matrix[i]), file=stream)
    figures = render("lna", SHEET)
    figures += publish("smith", "plot", "lna.s2p", "--kind", "smith",
                       "--expr", "s(1,1)", "--expr", "s(2,2)", "--title", "LNA port match")
    figures += publish("s21_s11", "plot", "lna.s2p", "--kind", "waveform",
                       "--expr", "db20(s(2,1))", "--expr", "db20(s(1,1))",
                       "--title", "LNA forward gain and input reflection (dB)")
    return figures


def cosim(stage):
    revisions = create_lna()
    initial_erc = erc(SHEET)
    cold = simulate("cold", stage)
    warm = simulate("warm", stage)
    require(cold["em"]["cache_misses"] == warm["em"]["cache_hits"] == 4
            and warm["em"]["cache_hit_rate"] == 1 and warm["em"]["cache_misses"] == 0
            and Path(cold["sp_json_path"]).read_bytes() == Path(warm["sp_json_path"]).read_bytes(),
            "Cold and cached sweeps disagree or warm cache missed")
    before = characterize(cold, stage)
    revisions["update"], adj = optimize(revisions["edit"], before["at_28ghz"], stage)
    final_erc = erc(SHEET)
    after = characterize(simulate("updated", stage), stage)
    delta = after["at_28ghz"]["s21_db"] - before["at_28ghz"]["s21_db"]
    require(delta > 0 and math.isclose(delta, adj["predicted_delta_db"], rel_tol=0.05),
            f"Re-solved gain change {delta} disagrees with adjoint")
    adj["measured_delta_db"] = delta
    # Archive all four solves and the adjoint, keeping their Y cards replayable
    # from each deck directory after the temporary solver workspace is removed.
    for folder in ("em_cache", "adjoint"):
        shutil.copytree(stage / folder, folder, dirs_exist_ok=True)
    for folder in ("cold", "warm", "updated", "adjoint"):
        filename = "lna_adjoint_sp.sp" if folder == "adjoint" else "lna.sp"
        deck = Path(folder) / filename
        deck.write_text(deck.read_text().replace(str(stage) + os.sep, "../"))
    cross_check = parity(after["tran"]["deck"])
    figures = export_rf(after["sp_json"])
    receipt = dict(schema="rustschem.flagship_b.v1", revisions=revisions,
                   initial_erc=initial_erc, erc=final_erc,
                   model="Small-signal VCCS, IHP spirals and terminated shunt KiCad BPF, PEEC",
                   cold_misses=cold["em"]["cache_misses"], warm_hits=warm["em"]["cache_hits"],
                   cache_hit_rate=warm["em"]["cache_hit_rate"], before=before, after=after,
                   adjoint=adj, ngspice=cross_check,
                   artifacts=[SHEET, "lna_auto.rschem", "lna.s2p", "L_b.stackup.json", "reference.sp",
                              "ngspice.sp", "reference.raw", "ngspice.raw", *figures])
    write_json("flagship_b_receipt.json", receipt)
    print(json.dumps({"after": after["at_28ghz"], "adjoint": adj, "ngspice": cross_check}))


def main():
    os.environ["RUSTSCHEM_RUSTEMS"] = str(tool("RUSTSCHEM_RUSTEMS", "RustEMS"))
    setup("flagship_b")
    # RustSpice splits Touchstone filenames on whitespace, even inside quotes.
    # A fresh cache also makes cold/warm checks independent of earlier runs.
    with TemporaryDirectory(prefix="rustschem-em-") as tmp:
        cosim(Path(tmp).resolve())


if __name__ == "__main__":
    main()
