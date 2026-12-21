#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Live EM, cut-cell extraction and post-EM optimization for PA-A and PA-B."""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import re
import shutil
import struct
import sys

sys.dont_write_bytecode = True

from rf_pa_common import (  # noqa: E402
    REPO_ROOT, cli, db, find_osdi, fourier_last_period, parse_wrdata, require,
    run_cmd, run_rustlayout, run_rustspice, sha256_file, sp_two_port_metrics,
    write_json,
)

PDK = "ihp-sg13g2"
F0 = 28e9
POST = Path("post_em")
HB_GRID = ["--f-start-ghz", "28", "--f-stop-ghz", "84", "--points", "3"]
SP_CARD = ".sp lin 1 28G 28G 1"
HB_CARD = ".hb fund=28G nharm=3"


def read(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def ems(binary, *args):
    report = json.loads(run_cmd([binary, *args, "--format", "json"]).stdout)
    require(report["ok"], report)
    return report["payload"]


def export_ports(rl, layout, master, directory):
    ports, contract = directory / "ports.json", directory / "contract.json"
    run_rustlayout(rl, "em", "export-ports", layout, "--cell", master,
                   "--out", ports, "--out-contract", contract)
    return read(contract)["ports"]


def pin(cell, name, layer, rect):
    return {"op": "add_pin", "cell": cell, "name": name, "net": name,
            "layer": layer, "purpose": 2, "rect": rect}


def coupon_lead(top, master, terminal, net, y_offset):
    """Contact the cut cell with a 20 µm lead and label both ends for RCX."""
    x0, y0, x1, y1 = terminal["rect"]
    layer, name = terminal["layer"], terminal["name"]
    y0 += y_offset
    y1 += y_offset
    if name in ("P1", "P3"):
        lead = [x0 - 20000, y0, x1, y1]
        pad = [x0 - 20000, y0, x0 - 12000, y1]
    else:
        require(name in ("P2", "P4"), f"Unexpected pin {name}")
        lead = [x0, y0, x1 + 20000, y1]
        pad = [x1 + 12000, y0, x1 + 20000, y1]
    return [
        pin(master, name, layer, terminal["rect"]),
        {"op": "add_rect", "cell": top, "layer": layer, "purpose": 0, "rect": lead, "net": net},
        pin(top, net, layer, pad),
    ]


def make_coupon(bins, stage3, diff, directory):
    """Use separate CDL masters so each EM region is unambiguous in both stitched views."""
    top = "PA_B_COUPON" if diff else "PA_A_COUPON"
    rl = bins["rustlayout"]
    layout, sheet = directory / f"{top}.rlayout", directory / f"{top}.rschem"
    spiral = {"turns": "1.5", "w": "4", "s": "2.5", "d_out": "55"}
    pcell = {i["name"]: i for i in stage3["instances"]}
    if diff:
        # Isolate the same four-terminal winding used for Stage 3 sizing.
        winding = {k: v for k, v in pcell["B_in"]["params"].items() if k not in ("ct_s", "pgs")}
        cells = [("Ladj", "inductor2", spiral, 0),
                 ("B_in", "xfmr_stacked", winding, 130000)]
    else:
        cells = [("Lim", "inductor2", pcell["Lim"]["params"], 0),
                 ("Lc", "inductor2", dict(pcell["Lc"]["params"], d_out="56"), 85000)]
    run_cmd([rl, "new", layout, "--top", top, "--pdk", PDK, "--force"])
    ops = [{"op": "place_pcell", "cell": top, "name": name, "kind": kind,
            "params": params, "origin": [0, y]} for name, kind, params, y in cells]
    write_json(directory / "place.json", {"schema": "rustlayout.edit.v1", "ops": ops})
    run_rustlayout(rl, "edit", layout, "--ops", directory / "place.json")
    doc = read(layout)["cells"]
    masters = {i["name"]: i["cell"] for i in doc[top]["instances"]}
    require(len(set(masters.values())) == 2, "Ambiguous coupon master")
    regions, leads, sch_ops, ports = [], [], [], []
    coupled_gds = directory / "passives.gds"
    for prefix, (name, kind, _, y) in zip("AB", cells, strict=True):
        master = masters[name]
        block = directory / name
        block.mkdir()
        contract = export_ports(rl, layout, master, block)
        terminals = {t["name"]: t for t in doc[master]["terminals"]}
        require(set(terminals) == {p["name"] for p in contract}, f"Port mismatch on {master}")
        symbol = "em_xfmr" if kind == "xfmr_stacked" else "em_spiral_ind"
        sch_ops.append({"op": "place", "refdes": name, "symbol": f"rf_ems:{symbol}",
                        "em_block": {"source": str(coupled_gds.resolve()),
                                     "ports": str((block / "ports.json").resolve()),
                                     "stackup": PDK, "tier": "peec", "cdl_master": master}})
        for index, port in enumerate(contract, start=1):
            t = port["name"]
            net = f"{prefix}{index}"
            leads.extend(coupon_lead(top, master, terminals[t], net, y))
            ports.append({"name": net, "direction": "in_out", "bus_width": 1,
                          "pos": {"x": (index - 2) * 100000, "y": y}})
            sch_ops.append({"op": "connect", "net": net, "pins": [f"{name}.{t}"]})
            port.update(region_id=name, schematic_pin=t)
            port.setdefault("reference_net", "0")
        regions.append({
            "id": name, "cell_name": master, "instance_names": [name], "cdl_master": master,
            "geometry": {"kind": "cell_bounds"}, "cut_in_rcx": True, "tier": "peec",
            "f_start_ghz": 1.0, "f_stop_ghz": 46.0, "points": 16, "afs": False,
            "include_dc": True, "fill_policy": "exclude", "ports": contract,
        })
    write_json(directory / "leads.json", {"schema": "rustlayout.edit.v1", "ops": leads})
    run_rustlayout(rl, "edit", layout, "--ops", directory / "leads.json")
    run_rustlayout(rl, "em", "export-coupled-gds", layout, "--cell", top,
                   "--regions", ",".join(r["id"] for r in regions), "--out-cell", top + "_PASSIVE",
                   "--out", coupled_gds, "--out-ports", directory / "passives.ports.json")
    cli("new", sheet, "--pdk", PDK, "--force")
    sch = read(sheet)
    sch["ports"] = ports
    sch["analyses"] = [{"id": "sp1", "kind": "sp", "enabled": True,
                        "config": {"sweep": "lin", "points": 1, "f_start": "28G", "f_stop": "28G"}}]
    write_json(sheet, sch)
    write_json(directory / "schematic.json", {"schema": "rustschem.edit.v1", "ops": sch_ops})
    cli("edit", sheet, "--base-rev", cli("inspect", sheet)["rev"], "--ops", directory / "schematic.json")
    partition = {"schema": "rusteda.rf-partition.v1", "pdk": PDK, "top_cell": top,
                 "rcx_cut_cells": [r["cell_name"] for r in regions],
                 "fill_exclusion_layers": ["134/23", "126/23"], "em_regions": regions}
    return sheet, layout, partition, [p["name"] for p in ports]


def sp_matrix(path, n):
    result = read(path)
    require(result["frequencies"] == [F0] and result["num_ports"] == n, f"Bad .sp sweep in {path}")
    values = [complex(*v) for v in result["s_matrices"][0]]
    require(len(values) == n * n and all(math.isfinite(abs(v)) for v in values), f"Invalid S in {path}")
    return values


def max_delta(a, b):
    return max(abs(x - y) for x, y in zip(a, b, strict=True))


def extract_coupon(bins, stage3, diff, threads):
    directory = POST / "coupon"
    directory.mkdir()
    sheet, layout, partition, nets = make_coupon(bins, stage3, diff, directory)
    top, n = partition["top_cell"], len(nets)
    result = {"layout": str(layout), "schematic": str(sheet), "port_order": nets,
              "regions": [r["id"] for r in partition["em_regions"]]}
    for mode in ("per_block", "coupled_passive_network"):
        coupled = mode == "coupled_passive_network"
        spec, out = directory / f"{mode}.json", directory / mode
        write_json(spec, dict(partition, mode=mode))
        run_cmd([bins["rusteda"], "flow", "rf-extract", "--schematic", sheet.resolve(),
                 "--layout", layout.resolve(), "--partition", spec.resolve(), "--output", out.resolve(),
                 "--cache-dir", (directory / "cache").resolve(), "--format", "json"])
        receipt = read(out / "partition_receipt.json")
        checks = receipt["double_count_receipt"]
        lvs = receipt["extract_receipt"]["lvs_clean"]
        require(lvs and checks["overlapping_shapes"] == 0 and checks["excluded_rcx_shapes"] > 0
                and checks["cut_cells_verified"] and checks["pin_bijection_ok"]
                and checks["no_met_filler_ok"], f"{mode} cut/LVS failed: {receipt}")
        pex = out / ("active_pex_coupled.sp" if coupled else "active_pex.sp")
        text = pex.read_text()
        ports = next(line.split()[2:] for line in text.splitlines()
                     if line.lower().startswith(f".subckt {top.lower()} "))
        require(sorted(ports) == sorted(nets), f"Bad extracted port order {ports}")
        require(not coupled or "X_PASSIVE" in text, "Missing coupled passive")
        # Ground substrate capacitances explicitly. RustSchem supplies the analysis card,
        # while --include supplies the ports and instantiates the extracted subcircuit.
        bench = out / "testbench.inc"
        bench.write_text("Vss VSS 0 dc 0\n.global VSS\n"
                         + "".join(f"P{i} {net} 0 portnum={i} z0=50\n" for i, net in enumerate(nets, 1))
                         + f"XTOP {' '.join(ports)} {top}\n")
        matrices = {}
        for view in ("freq", "tran"):
            deck = out / f"tb_{view}.sp"
            deck.write_text(f'* {mode} {view}\n.include "{out.resolve()}/rf_extracted_{view}.sp"\n'
                            f'.include "{bench.resolve()}"\n.sp lin 1 28G 28G\n.end\n')
            run_rustspice(bins["rustspice"], deck, sp_json=deck.with_suffix(".json"), threads=threads)
            matrices[view] = sp_matrix(deck.with_suffix(".json"), n)
        sim = out / "rustschem"
        cli("sim", sheet, "--config", "rf_extracted", "--rf-extract-dir", out.resolve(),
            "--include", bench.resolve(), "--no-pdk-libs", "--out-dir", sim.resolve())
        sim_json, = sim.glob("*.sp.json")
        sim_delta = max_delta(matrices["freq"], sp_matrix(sim_json, n))
        ds = max_delta(matrices["freq"], matrices["tran"])
        s31 = abs(matrices["freq"][2 * n])
        require(sim_delta < 1e-9 and ds < 5e-3, f"{mode} parity {sim_delta}, {ds}")
        require(s31 > 1e-4 if coupled else s31 < 1e-8, f"{mode} |S31| = {s31}")
        result[mode] = {
            "receipt": str(out / "partition_receipt.json"), "lvs_clean": lvs, **checks,
            "pex_port_order": ports, "s31_mag": s31, "s31_vf_mag": abs(matrices["tran"][2 * n]),
            "max_ds_freq_vs_vf": ds, "rustschem_rf_extracted_max_ds": sim_delta,
        }
    return result


def touchstone(path):
    """Read RustEMS/Palace 50-ohm GHz RI data including wrapped multiport rows."""
    n = int(path.suffix[2:-1])
    tokens = []
    header = None
    for line in path.read_text().splitlines():
        line = line.partition("!")[0].strip()
        if line.startswith("#"):
            header = line.upper().split()
        else:
            tokens.extend(map(float, line.split()))
    stride = 1 + 2 * n * n
    require(header and header[:5] == ["#", "GHZ", "S", "RI", "R"] and float(header[5]) == 50
            and tokens and len(tokens) % stride == 0, f"Unexpected Touchstone format: {path}")
    rows = {}
    for i in range(0, len(tokens), stride):
        matrix = [complex(*tokens[k:k+2]) for k in range(i + 1, i + stride, 2)]
        if n == 2:  # Touchstone two-port order is S11 S21 S12 S22
            matrix[1], matrix[2] = matrix[2], matrix[1]
        rows[tokens[i]] = matrix
    return rows


def palace_reference(diff, enabled):
    """Compare reference fixtures only. These FEM data do not describe the PA floorplans."""
    root = REPO_ROOT / ".work/rfic-pa-audit/palace-oracle"
    if not enabled or not root.is_dir():
        return {"reused": False, "skipped": True}
    hashes = {}

    def record(name, expected=None):
        path = root / name
        digest = sha256_file(path)
        require(not expected or digest == "sha256:" + expected, f"Palace hash mismatch: {name}")
        hashes[name] = digest
        return path

    def at28(points):
        return next(p for p in points if p["f_ghz"] == 28)

    q = read(record("report/q_root_cause.json"))
    coupled = read(record("report/coupled_palace_comparison.json"))["cases"]["ihp_coupled_2spiral_tm2"]
    solid = q["palace"]["3d-solid_o2"]
    require(solid["ok"], "Missing solid conductor reference")
    record(q["scene"], q["scene_sha256"])
    record("ihp_ind_1turn_oct.qcheck_3d-solid_o2.s2p", solid["sha256"])
    record("ihp_ind_1turn_oct.qcheck_peec_rf.s2p")
    record("ihp_coupled_2spiral_tm2.palace_3dsolid_o2_28g.s4p")
    o2 = coupled["palace_o2"]
    record(coupled["scene"], o2["scene_sha256"])
    record(o2["out_snp"], o2["sha256"])
    peec = coupled["peec"]["threads"]["4"]
    record(peec["file"], peec["sha256"])
    fem_28, peec_28 = at28(solid["points"]), at28(q["peec_10_46"])
    result = {
        "reused": True, "skipped": False, "scope": "reference fixtures at 28 GHz",
        "root": str(root.relative_to(REPO_ROOT)), "sha256": hashes,
        "ihp_ind_1turn_oct": {
            "palace_3d_solid_o2": fem_28, "peec": peec_28,
            "delta_l_pct": 100 * (peec_28["l_nh"] / fem_28["l_nh"] - 1),
            "delta_q_pct": 100 * (peec_28["q"] / fem_28["q"] - 1),
        },
        "ihp_coupled_2spiral_tm2": {
            "palace_3d_solid_o2": q["coupled_2spiral_palace_3dsolid_o2_28g"],
            "palace_3d_o2": at28(o2["points"]), "peec": at28(coupled["peec"]["points"]),
        },
    }
    if diff:
        balun = {}
        matrices = []
        for engine in ("palace", "peec"):
            m = touchstone(record(f"ihp_xfmr_1to1_balun.{engine}.s4p"))[28]
            matrices.append(m)
            balun[engine] = {"s31_db": db(abs(m[8])), "s41_db": db(abs(m[12])),
                             "sdd21_db": db(abs(m[8] - m[9] - m[12] + m[13]) / 2)}
        balun["max_abs_ds"] = max_delta(*matrices)
        balun["delta_sdd21_db"] = balun["peec"]["sdd21_db"] - balun["palace"]["sdd21_db"]
        result["ihp_xfmr_1to1_balun"] = balun
    return result


def broadband_balun(bins, threads):
    fixture = REPO_ROOT / "modules/RustEMS/fixtures/ic/ihp_xfmr_1to1_balun"
    macro, snp = POST / "balun_fw.sp", POST / "balun_fw.s4p"
    solve = ems(bins["rustems"], "solve", fixture.with_suffix(".gds"), "--stackup", PDK,
                "--ports", fixture.with_suffix(".ports.json"), "--tier", "full-wave",
                "--f-start-ghz", "0.1", "--f-stop-ghz", "60", "--points", "121", "--afs",
                "--out", snp, "--out-spice", macro, "--threads", str(threads))
    write_json(POST / "balun_fw.json", solve)
    fit = solve["vector_fit"]
    require(solve["afs_used"] and solve["invariants"]["passed"] and fit["hamiltonian_passive"]
            and fit["rms_error_db"] <= -60, f"Broadband balun VF failed: {fit}")
    deck = POST / "balun_dc.sp"
    deck.write_text(f'* Balun DC isolation\n.include "{macro.resolve()}"\n'
                    "V1 p1 0 dc 1\nXxf p1 p2 p3 p4 0 ihp_xfmr_1to1_balun\n"
                    "R2 p2 0 10\nR3 p3 0 50\nR4 p4 0 50\n.op\n.end\n")
    raw = deck.with_suffix(".raw")
    run_rustspice(bins["rustspice"], deck, raw_path=raw, threads=threads)
    # stdout rounds sub-nanovolt values. Use the actual double-precision .op vector.
    header, samples = raw.read_bytes().split(b"Binary:\n", 1)
    names = [line.split()[1] for line in header.decode().split("Variables:\n")[1].splitlines()]
    op = dict(zip(names, struct.unpack(f"<{len(names)}d", samples), strict=True))
    require(op["v(p1)"] == 1 and 0.5 < op["v(p2)"] < 1, "Balun primary not driven")
    leakage = (abs(op["v(p3)"]) + abs(op["v(p4)"])) / 50
    require(leakage < 1e-9, f"Secondary leakage = {leakage} A/V")
    return {"fixture": fixture.name, "tier": solve["tier"], "afs_used": solve["afs_used"],
            "band_ghz": [0.1, 60], "points": solve["num_frequencies"],
            "actual_freq_solves": solve["actual_freq_solves"], "vector_fit": fit,
            "touchstone": str(snp), "op_deck": str(deck), "dc_leakage_a_per_v": leakage,
            "secondary_voltage_v": [op["v(p3)"], op["v(p4)"]]}


def render_overlay(rl, layout, master, directory, prefix):
    overlay = directory / "overlay.json"
    png = Path(f"{prefix}_overlay_28g.png")
    run_rustlayout(rl, "em", "overlay", layout, "--overlay", overlay, "--cell", master,
                   "--freq-ghz", "28", "--layer", "TopMetal2", "--preset", PDK, "--out", png)
    doc = read(overlay)
    frames = doc.pop("frames")
    frame, = [f for f in frames if f["freq_ghz"] == 28 and f.get("layer") == "TopMetal2"]
    require(frame["heatmap"]["tiles"], "Empty TopMetal2 frame")
    # 'render' uses the default frame, so select the exact 28 GHz slice first.
    doc.update(heatmap=frame["heatmap"], markers=frame["markers"], title=f"{master} TM2 @ 28 GHz")
    selected = directory / "tm2_28g.json"
    write_json(selected, doc)
    clean = Path(f"{prefix}_overlay_28g_clean.png")
    # Hide filler exclusions and the full-bounds recognition rectangles (27, 160).
    layers = sorted({(shape["layer"], shape.get("purpose", 0))
                     for shape in read(layout)["cells"][master]["shapes"]
                     if shape.get("purpose", 0) != 23 and shape["layer"] not in (27, 160)})
    run_cmd([rl, "render", layout, "--top", master, "--overlay", selected,
             "--layers", ",".join(f"{l}/{p}" for l, p in layers), "--preset", PDK, "--width", "1280",
             "--out", clean, "--quiet"])
    for image in (png, clean):
        require(image.stat().st_size > 2048 and image.read_bytes().startswith(b"\x89PNG"), image)
    return {"overlay": str(overlay), "frames": len(frames), "png": str(png), "clean_png": str(clean),
            "topmetal2_tiles_28ghz": len(frame["heatmap"]["tiles"])}


def solve_block(bins, layout, master, name, prefix, diff, threads):
    rl = bins["rustlayout"]
    directory = POST / name
    directory.mkdir()
    ports = export_ports(rl, layout, master, directory)
    report = run_rustlayout(
        rl, "em", "solve", layout, "--cell", master, "--tier", "peec",
        "--f-start-ghz", "1", "--f-stop-ghz", "60", "--points", "60", "--no-afs",
        "--fit-spice", "--overlay-freqs", "14,28" if diff else "14,28,56", "--per-layer",
        "--report-freq-ghz", "28", "--out-dir", directory, "--threads", str(threads),
    )
    write_json(directory / "solve.json", report)
    solve = report["rustems"]
    require(report["ports"] == [p["name"] for p in ports] and solve["invariants"]["passive"]
            and solve["invariants"]["reciprocal"] and solve["vector_fit"]["passive"], report)
    n = len(ports)
    snp = Path(report["touchstone"])
    result = {
        "master": master, "ports": report["ports"], "tier": report["tier"], "sweep": report["sweep"],
        "touchstone": str(snp), "sha256": sha256_file(snp), "vector_fit": solve["vector_fit"],
        "summary": report["summary"], "invariants": solve["invariants"],
        **render_overlay(rl, layout, master, directory, prefix),
    }
    if name in ("Lim", "Lct_bias", "Lom"):
        # A true DC point is especially important for the three-port CT bias winding.
        # The PEEC spirals cease to be passive at 112 GHz. Use exact 1f..3f solves
        # for the Y-block adjoints and the passive rational model for higher-order HB.
        base = ["--stackup", PDK, "--ports", directory / "ports.json", "--threads", str(threads)]
        harmonic = directory / f"harmonics.s{n}p"
        ems(bins["rustems"], "solve", directory / "layout.gds", *base, "--tier", "peec",
            *HB_GRID, "--out", harmonic)
        rows = touchstone(harmonic)
        require(list(rows) == [28, 56, 84], f"Harmonic grid mismatch on {master}")
        result["harmonic_vs_broadband_max_ds_28ghz"] = max_delta(rows[28], touchstone(snp)[28])
        rows[0] = [complex(v) for v in solve["dc_s"]]
        model = directory / f"post_em.s{n}p"
        with model.open("w") as stream:
            stream.write("# GHZ S RI R 50\n")
            for freq, row in sorted(rows.items()):
                if n == 2:
                    row = [row[0], row[2], row[1], row[3]]
                stream.write(f"{freq:g} " + " ".join(f"{z.real:.17g} {z.imag:.17g}" for z in row) + "\n")
        result["hb_model"] = str(model)
        fw_path = directory / f"full_wave.s{n}p"
        fw = ems(bins["rustems"], "solve", directory / "layout.gds", *base, "--tier", "full-wave",
                 "--f-start-ghz", "28", "--f-stop-ghz", "28", "--points", "1", "--out", fw_path)
        fw_m = touchstone(fw_path)[28]
        result["full_wave_28ghz"] = {"touchstone": str(fw_path), "invariants": fw["invariants"],
                                     "s21_db": db(abs(fw_m[n])), "max_ds_vs_peec": max_delta(rows[28], fw_m)}
    return result


def stage4(bins, stage3, diff, threads, referees):
    layout = Path(stage3["rlayout"])
    sizing = stage3["passive_em_sizing_28ghz"]
    result = {"palace": palace_reference(diff, referees)}
    if diff:
        master = sizing["B_in_B_out_winding"]["master_cell"]
        probe, = [path for path in Path("stage3_work").glob("probe_*_xfmr_stacked.rlayout")
                  if master in read(path)["cells"]]
        result["Lct_bias"] = solve_block(bins, layout, sizing["Lct_bias"]["master_cell"],
                                         "Lct_bias", "pa_b_lct", True, threads)
        result["xfmr_stacked"] = solve_block(bins, probe, master, "xfmr", "pa_b_xfmr", True, threads)
        result["xfmr_stacked"]["winding_layout"] = str(probe)
        result["xfmr_stacked"]["scope"] = "Four-port winding without center taps or PGS"
        result["balun_vf"] = broadband_balun(bins, threads)
    else:
        require(sizing["Lim"]["master_cell"] == sizing["Lc"]["master_cell"], "Unexpected PA-A chokes")
        for name in ("Lim", "Lom"):
            result[name] = solve_block(bins, layout, sizing[name]["master_cell"], name,
                                       "pa_a_" + name.lower(), False, threads)
        result["Lc"] = {"shared_master_with": "Lim", "master": result["Lim"]["master"],
                        "hb_model": result["Lim"]["hb_model"], "vector_fit": result["Lim"]["vector_fit"]}
    return result


def replace_device(body, device, card):
    updated, count = re.subn(rf"^{re.escape(device)} .*?$", lambda _: card, body, flags=re.MULTILINE)
    require(count == 1, f"Expected exactly one {device} in the PA deck")
    return updated


def extracted_body(body, diff, stage4_data, *, vf=False, with_cpw=False):
    """Reuse the actual PA circuit. Keep the Tellegen baluns on the differential testbench."""
    if diff:
        body = replace_device(body, "Lcn", "")
        devices = [("Lcp", "Lct_bias", "cp_i cn_i vcc_ct")]
    else:
        devices = [("Lim", "Lim", "in2 b1"), ("Lc", "Lc", "vcc c2_i")]
        if with_cpw:
            devices.append(("Lom", "Lom", "out1 rfout"))
    includes = set()
    for ref, name, nodes in devices:
        if vf:
            macro = Path(stage4_data[name]["vector_fit"]["out_spice"]).resolve()
            includes.add(f'.include "{macro}"\n')
            card = f'X{name} {nodes} 0 {stage4_data[name]["master"]}'
        else:
            model = Path(stage4_data[name]["hb_model"]).resolve()
            card = f'Y{name} {nodes} 0 file="{model}"'
        body = replace_device(body, ref, card)
    return body + "".join(sorted(includes))


def test_deck(body, diff, analysis, osdi):
    pin = 0 if diff else -3
    drive = f" type=sine freq=28G dbm={pin}" if analysis.startswith(".hb") else ""
    return (body + f"P1 rfin 0 portnum=1 z0=50{drive}\nP2 rfout 0 portnum=2 z0=50\n"
            f".control\npre_osdi {osdi}\n.endc\n{analysis}\n.end\n")


def simulate(rs, threads, body, diff, directory, *, params=None, vf=False):
    """Compute S/noise and driven HB, optionally requesting both adjoints."""
    directory.mkdir(exist_ok=True, parents=True)
    osdi = find_osdi("vbic_1p3_5t.osdi")
    sp = directory / "sp.sp"
    hb = directory / "hb.sp"
    extra = ["--adjoint-params", ",".join(params)] if params else []
    # VF realization resistors are numerical states, so use only the Y view for NF.
    sp.write_text(test_deck(body, diff, ".sp lin 1 28G 28G 0" if vf else SP_CARD, osdi))
    run_rustspice(rs, sp, sp_json=directory / "sp.json", threads=threads,
                  extra_args=extra + (["--sp-adjoint"] if params else []))
    harmonics = (11 if diff else 9) if vf else 3
    hb.write_text(test_deck(body, diff, f".hb fund=28G nharm={harmonics}", osdi))
    run_rustspice(rs, hb, hb_json=directory / "hb.json", threads=threads, hb_gmres_threshold=8000,
                  hb_adjoint_json=directory / "hb_adj.json" if params else None, soa_pdk=PDK,
                  extra_args=extra + (["--hb-adjoint-metrics", "pae_pct,pout_dbm"] if params else []))
    spectrum = read(directory / "hb.json")
    small = read(directory / "sp.json")
    require(spectrum["converged"] and small["frequencies"] == [F0], "Incomplete PA solution")
    summary = spectrum["summary"]
    metrics = {**sp_two_port_metrics(small["s_matrices"][0]),
               **{k: summary[k] for k in ("pout_dbm", "pae_pct", "pdc_w", "pin_dbm", "max_dt_k")}}
    if not vf:
        metrics["nf_db"] = small["nf_db"][0]
    require(all(math.isfinite(v) for v in metrics.values()), f"Invalid PA metrics {metrics}")
    errors = [v for v in spectrum["soa_violations"] if v["severity"] == "error"]
    return {**metrics, "harmonics": harmonics, "soa_errors": len(errors), "soa_error_details": errors,
            "sp_deck": str(sp), "hb_deck": str(hb)}


def ngspice_vf(ng, body, diff, nominal, hb):
    """Independently integrate delivered input, output and DC powers over the last RF period."""
    osdi = find_osdi("vbic_1p3_5t.osdi")
    directory = Path(hb["hb_deck"]).parent
    controls = f".control\npre_osdi {osdi}\nset wr_singlescale\nset numdgt=16\n"
    probes = "v(cp) v(cn)" if diff else "v(c2)"
    zero = directory / "zero.sp"
    zero.write_text(body + "Rs rfin 0 50\nRl rfout 0 50\n.options method=gear reltol=1e-4 abstol=1e-12\n"
                    + controls + f"tran 5p 20n 0 5p\nwrdata zero.txt {probes}\nquit\n.endc\n.end\n")
    run_cmd([ng, "-b", zero.name], cwd=directory)
    rows = parse_wrdata(directory / "zero.txt", singlescale=True)
    require(rows[-1][0] >= 19.99e-9, "Truncated zero-RF transient")
    ripple = max(max(col) - min(col) for col in list(zip(*rows, strict=True))[1:])
    require(ripple < 1e-3, f"Zero-RF collector ripple {ripple} V")
    supplies = ["vcc", "vb"] if diff else ["vcc", "vb1", "vb2"]
    currents = " ".join(f"i({v})" for v in supplies)
    amplitude = math.sqrt(8 * 50 * 1e-3 * 10 ** (hb["pin_dbm"] / 10))
    stop = 60 if diff else 50
    dt = 1 / (128 * F0)
    rf = directory / "rf.sp"
    rf.write_text(body + f"V1 src 0 dc 0 sin(0 {amplitude:.15g} 28G)\nRs src rfin 50\nRl rfout 0 50\n"
                  + ".options method=trap reltol=1e-5 abstol=1e-13\n" + controls
                  + f"tran {dt} {stop}n {stop - 0.1}n {dt}\n"
                  + f"wrdata rf.txt v(rfout) v(rfin) i(V1) {currents}\nquit\n.endc\n.end\n")
    run_cmd([ng, "-b", rf.name], cwd=directory)
    rows = parse_wrdata(directory / "rf.txt", singlescale=True)
    require(rows[-1][0] >= (stop - 0.001) * 1e-9, "Truncated RF transient")
    vo, vi, ii = (fourier_last_period(rows, F0, c)[1] for c in (1, 2, 3))
    pdc = -sum(nominal[v] * fourier_last_period(rows, F0, c)[0] for c, v in enumerate(supplies, 4))
    pout = abs(vo) ** 2 / 100
    pout_dbm = 10 * math.log10(pout * 1e3)
    pae = 100 * (pout + 0.5 * (vi * ii.conjugate()).real) / pdc
    dp, de = abs(pout_dbm - hb["pout_dbm"]), abs(pae - hb["pae_pct"])
    require(dp <= 0.05 and de <= 0.25, f"VF ngspice parity: ΔPout {dp} dB, ΔPAE {de} pp")
    return {"skipped": False, "zero_rf_stable": True, "zero_rf_ripple_v": ripple,
            "ng_pout_dbm": pout_dbm, "ng_pae_pct": pae, "ng_pdc_w": pdc,
            "hb_pout_dbm": hb["pout_dbm"], "hb_pae_pct": hb["pae_pct"],
            "delta_pout_db": dp, "delta_pae_pp": de, "rf_deck": str(rf), "zero_rf_deck": str(zero)}


def post_em_pa(bins, threads, diff, nominal, body, s4, referees):
    rs = bins["rustspice"]
    y = extracted_body(body, diff, s4)
    vf = extracted_body(body, diff, s4, vf=True)
    result = {"scope": ("Lct_bias replaces Lcp/Lcn, Tellegen baluns retained" if diff else
                        "EM Lim and Lc, tunable lumped Lom"),
              "touchstone": simulate(rs, threads, y, diff, POST / "y"),
              "vf": simulate(rs, threads, vf, diff, POST / "vf", vf=True)}
    if not diff:
        result["including_cpw"] = simulate(rs, threads, extracted_body(body, diff, s4, with_cpw=True),
                                            diff, POST / "with_cpw")
    result["ngspice_47"] = (ngspice_vf(bins["ngspice"], vf, diff, nominal, result["vf"])
                            if referees and bins["ngspice"] else {"skipped": True})
    return result, y


def export_geometry(rl, em, layout, top, instance, directory, *, verify=False):
    """Export the snapped PCell and ask RustEMS for only its diameter derivative."""
    directory.mkdir(parents=True, exist_ok=True)
    params = directory / "params.json"
    jac = directory / "jac.json"
    scenes = directory / "scenes"
    report = run_rustlayout(rl, "em", "export-jacobian", layout, "--cell", top,
                            "--pcell", instance, "--out", jac, "--out-params", params,
                            "--out-scenes-dir", scenes)
    write_json(directory / "export.json", report)
    methods = {p["param"]: p for p in report["params"]}
    mappings = {m["pcell_param"]: m for m in read(jac)["mappings"]}
    m = mappings["d_out"]
    require(m["unit"] == "m" and m["grid_snap_dbu"] == 20 and not m["discrete_only"], m)
    require(all(v["discrete_only"] for k, v in mappings.items() if k.startswith("turns") or k == "shape"),
            "Discrete PCell knobs leaked into Jacobian")
    (name, weight), = report["chains"]["d_out"]
    raw = read(params)
    pair, = [p for p in raw["parameters"] if p["name"] == name]
    require(pair["kind"] == "scene_pair" and weight == 1, pair)
    subset = directory / "diameter.json"
    write_json(subset, {**raw, "parameters": [pair]})
    n = report["nominal_counts"][2]
    grid = HB_GRID if n == 2 else ["--f-start-ghz", "28", "--f-stop-ghz", "28", "--points", "1"]
    snp = directory / f"nominal.s{n}p"
    adj = ems(em, "adjoint", scenes / "nominal.scene.json", "--params", subset, "--tier", "peec",
              *grid, "--out-touchstone", snp, *(["--verify-fd", "--fd-tol", "1e-4"] if verify else []))
    gradient, = adj["gradients"]
    require(gradient["name"] == name, "Wrong EM parameter")
    write_json(directory / "adjoint.json", adj)
    info = {"d_out_um": methods["d_out"]["nominal_nm"] / 1000, "grid_nm": m["grid_snap_dbu"],
            "method": methods["d_out"]["method"], "methods": {k: v["method"] for k, v in methods.items()},
            "jacobian": str(jac), "adjoint": str(directory / "adjoint.json"), "model": str(snp)}
    if verify:
        check, = adj["fd_verification"]
        require(check["passed"] and check["sign_match"], check)
        info["rustems_fd"] = check
        step_um = pair["delta"] * 1e6
        info["half_span_um"] = step_um
        for sign in ("plus", "minus"):
            path = directory / f"{sign}.s{n}p"
            ems(em, "solve", directory / pair[f"{sign}_scene"], "--tier", "peec", *grid, "--out", path)
        plus, minus = (touchstone(directory / f"{sign}.s{n}p") for sign in ("plus", "minus"))
        rel_errors = []
        for g in gradient["per_freq"]:
            f = g["freq_hz"] / 1e9
            fd = [(a - b) / (2 * step_um) for a, b in zip(plus[f], minus[f], strict=True)]
            analytic = [complex(z["re"], z["im"]) * 1e-6 for z in g["ds_dp"]]
            rel_errors.append(max_delta(fd, analytic) / max(map(abs, fd)))
        info["direct_s_fd_max_rel_err"] = max(rel_errors)
        require(max(rel_errors) <= 1e-4, info)
    write_json(directory / "geometry.json", info)
    return info


def dy_diameter(s, ds):
    """Row-major 2-port dY/dµm = -2 Y0 (I+S)^-1 (dS/dµm) (I+S)^-1."""
    a, b, c, d = s
    det = (1 + a) * (1 + d) - b * c
    inv = ((1 + d) / det, -b / det, -c / det, (1 + a) / det)
    return [(-2 / 50) * sum(inv[2*i+k] * ds[2*k+l] * inv[2*l+j]
                           for k in range(2) for l in range(2))
            for i in range(2) for j in range(2)]


def contract_y(block, dy):
    return sum(re_part * v.real + im_part * v.imag
               for (re_part, im_part), v in zip(block["d_phi_dy"], dy, strict=True))


A_PARAMS = {"vb1": "Vb1.dc", "cim": "Cim.c", "com_p": "Com_p.c", "lom": "Lom.l"}
A_METRICS = ("pae_pct", "pout_dbm", "s21_db", "s11_db", "rollett_k")


def chain_derivatives(geometry, directory):
    s = touchstone(Path(geometry["model"]))
    em = read(geometry["adjoint"])["gradients"][0]["per_freq"]
    require(list(s) == [28, 56, 84] and len(em) == 3, "Incomplete harmonic adjoint grid")
    dy = {g["freq_hz"]: dy_diameter(s[g["freq_hz"] / 1e9],
                                   [complex(v["re"], v["im"]) * 1e-6 for v in g["ds_dp"]])
          for g in em}
    sp = read(directory / "sp.json")["metric_adjoints"]["frequencies"][0]["metrics"]
    hb = read(directory / "hb_adj.json")["metrics"]
    gradients = {}
    for name in A_METRICS:
        if name in hb:
            block, = [b for b in hb[name]["d_em_y"] if b["name"] == "YLim"]
            # Lim is DC isolated by Cdc_in and Cim. Its DC series current is zero,
            # hence the DC conductance derivative contracts to zero.
            dc, *tones = block["harmonics"]
            require(dc["freq_hz"] == 0 and {t["freq_hz"] for t in tones} == set(dy), block)
            d = sum(contract_y(t, dy[t["freq_hz"]]) for t in tones)
            params = hb[name]["d_params"]
        else:
            block, = [b for b in sp[name]["d_phi_dy"] if b["name"] == "YLim"]
            d = contract_y(block, dy[F0])
            params = sp[name]["d_phi_dp"]
        gradients[name] = [d, *(params[p] for p in A_PARAMS.values())]
    return gradients


def lim_body(body, snp):
    return replace_device(body, "YLim", f'YLim in2 b1 0 file="{Path(snp).resolve()}"')


def verify_chain(bins, threads, stage3, body, layout, directory):
    geo = export_geometry(bins["rustlayout"], bins["rustems"], layout,
                          stage3["top_cell"], "Lim", directory, verify=True)
    require(geo["method"] == "scene_pair", "Central diameter check requires both adjacent PCells")
    values = {}
    for side in ("nominal", "plus", "minus"):
        y = lim_body(body, directory / f"{side}.s2p")
        values[side] = simulate(bins["rustspice"], threads, y, False, directory / side,
                                params=A_PARAMS.values() if side == "nominal" else None)
    grads = chain_derivatives(geo, directory / "nominal")
    metrics = {}
    for name in A_METRICS:
        adj = grads[name][0]
        fd = (values["plus"][name] - values["minus"][name]) / (2 * geo["half_span_um"])
        metrics[name] = {"adjoint_per_um": adj, "fd_per_um": fd, "sign_match": adj * fd > 0,
                         "rel_err": abs(adj - fd) / max(abs(fd), 1e-15)}
    write_json(directory / "chain.json", metrics)
    require(all(m["sign_match"] and m["rel_err"] <= 1e-3 for m in metrics.values()), metrics)
    return {**geo, "metrics": metrics}


def xfmr_fd(bins, s4):
    winding = s4["xfmr_stacked"]["winding_layout"]
    return export_geometry(bins["rustlayout"], bins["rustems"], winding, "T", "U",
                           POST / "winding_fd", verify=True)


def circuit_template(body, variables):
    """Reuse the schematic optimizer's bindings and exactly the Stage 5 device topology."""
    for variable in variables:
        for binding in variable["bindings"]:
            if binding["kind"] == "schematic_param":
                ref = binding["refdes"]
                line, = [l for l in body.splitlines() if l.startswith(ref + " ")]
                body = replace_device(body, ref, line.rsplit(" ", 1)[0] + " {{" + variable["name"] + "}}")
    return body


def substitute(template, values):
    for name, value in values.items():
        template = template.replace("{{" + name + "}}", f"{value:.15e}")
    require("{{" not in template, "Unbound circuit variable")
    return template


def layout_bindings(stage3, instances):
    top = stage3["top_cell"]
    placed = {i["name"]: i for i in read(stage3["rlayout"])["cells"][top]["instances"]}
    return [{"kind": "layout_pcell_param", "cell": top, "uid": placed[name]["uid"], "param": "d_out"}
            for name in instances]


def dry_runs(bins, sheet, stage3, sch_batch, lay_batch):
    layout = Path(stage3["rlayout"])
    sch_rev = cli("inspect", sheet)["rev"]
    lay_rev = stage3["layout_rev"]
    before = [sha256_file(p) for p in (sheet, layout)]
    for batch, schema, rev in ((sch_batch, "rustschem.edit.v1", sch_rev),
                               (lay_batch, "rustlayout.edit.v1", lay_rev)):
        doc = read(batch)
        require(doc["schema"] == schema and doc["base_rev"] == rev and doc["ops"], doc)
    sch = cli("edit", sheet, "--base-rev", sch_rev, "--ops", sch_batch, "--dry-run")
    rl = bins["rustlayout"]
    lay = run_rustlayout(rl, "edit", layout, "--base-rev", lay_rev, "--ops", lay_batch, "--dry-run")
    require(not sch["written"] and sch["prev_rev"] == sch_rev, sch)
    require(lay["dry_run"] and lay["base_rev"] == lay_rev and lay["ops_applied"] > 0, lay)
    after = [sha256_file(p) for p in (sheet, layout)]
    final_sch = cli("inspect", sheet)["rev"]
    final_lay = run_rustlayout(rl, "check", layout, "--drc")["layout_rev"]
    require(before == after and final_sch == sch_rev and final_lay == lay_rev, "Dry-run mutated source")
    return {"schematic_batch": str(sch_batch), "layout_batch": str(lay_batch),
            "schematic_rev_before": sch_rev, "schematic_rev_after": final_sch,
            "layout_rev_before": lay_rev, "layout_rev_after": final_lay, "byte_identical": True,
            "schematic_batch_dry_run_ok": True, "layout_batch_dry_run_ok": True}


def run_opt(bins, spec):
    opt = POST / "opt"
    spec_file = POST / "spec.json"
    write_json(spec_file, spec)
    process = run_cmd([bins["rusteda"], "flow", "rf-opt", "--spec", spec_file.resolve(),
                       "--output", opt.resolve()], check=False, timeout=600)
    receipt = opt / "rf_opt_receipt.json"
    require(receipt.is_file(), f"rf-opt failed: {process.stdout[-800:]} {process.stderr[-800:]}")
    report = read(receipt)
    res = report["result"]
    require(report["status"] in ("converged", "stopped") and res["evaluations"] > 1, report)
    values = {v["name"]: x for v, x in zip(spec["variables"], res["x"], strict=True)}
    return opt, values, {"status": report["status"], "reason": res["reason"], "variables": values,
                         "evaluations": res["evaluations"], "max_violation": res["max_violation"],
                         "receipt": str(receipt)}


def recenter_b(bins, threads, sheet, stage3, s4, body):
    # The native oracle ties both sides of Cneut. Reuse its -25% starting disturbance.
    spec = read("pa_b_opt_spec.json")
    spec["layout_base_rev"] = stage3["layout_rev"]
    spec["config"].update(max_inner_iters=10, max_outer_iters=4, max_line_search=10)
    scales = {"vb": 0.01, "cim": 20e-15, "rstab": 4.0, "cneut": 3e-15, "lom": 30e-12, "com": 30e-15}
    for v in spec["variables"]:
        v["scale"] = scales[v["name"]]
    template = circuit_template(body, spec["variables"])
    native = spec["native_spice"]
    limits = {"rollett_k": 1.2, "s12_db": -31.0}
    for constraint in native["constraints"]:
        if constraint["metric"] in limits:
            constraint["limit"] = limits[constraint["metric"]]
    for kind, card in (("hb", HB_CARD), ("sp", SP_CARD)):
        path = POST / f"{kind}.tpl.sp"
        path.write_text(test_deck(template, True, card, find_osdi("vbic_1p3_5t.osdi")))
        native[f"{kind}_deck_template"] = str(path.resolve())
    initial = {v["name"]: v["initial"] for v in spec["variables"]}
    before = simulate(bins["rustspice"], threads, substitute(template, initial), True, POST / "detuned")
    opt, values, report = run_opt(bins, spec)
    after = simulate(bins["rustspice"], threads, substitute(template, values), True, POST / "recovered")
    require(after["rollett_k"] >= 1.15 and after["s11_db"] <= -10 and after["s12_db"] <= -30,
            f"PA-B post-EM constraints failed: {after}")
    # The winding is an independent physical witness. The native circuit adjoint
    # optimizes the CT-loaded PA and has no sensitivity to the ideal baluns' geometry.
    fd = xfmr_fd(bins, s4)
    require(fd["method"] == "scene_pair_backward", fd)
    trial_um = fd["d_out_um"] - 2 * fd["half_span_um"]
    batch = POST / "winding_fd/layout_edit.json"
    ops = [{"op": "set_pcell_params", "cell": b["cell"], "uid": b["uid"],
            "params": {"d_out": f"{trial_um:.2f}"}} for b in layout_bindings(stage3, ["B_in", "B_out"])]
    write_json(batch, {"schema": "rustlayout.edit.v1", "base_rev": stage3["layout_rev"], "ops": ops})
    return {**report, "oracle": "native_spice", "detune": "-25% Cnp and Cnn with EM Lct_bias",
            "before_detuned": before, "recovered": after, "xfmr_d_out_fd": fd,
            "layout_batch_scope": "Independent winding FD endpoint on both Stage 3 transformers",
            **dry_runs(bins, sheet, stage3, opt / "schematic_edit.json", batch)}


# Inequalities are signed, scaled residuals <= 0. Each gradient is ordered
# [d_out (µm), Vb1 (V), Cim (F), Com_p (F), Lom (H)].
A_LIMITS = (("rollett_k", 1.2, -0.5), ("s11_db", -10.2, 5),
            ("s21_db", 15.0, -3), ("pout_dbm", 13.0, -2))


def oracle_a(context_path, request_path, response_path):
    """rf-opt calls this only after editing and DRC-checking its own snapped trial layout."""
    ctx = read(context_path)
    req = read(request_path)
    values = req["values"]
    stem = f'eval_{req["seq"]:04d}'
    scratch = request_path.parent
    trial = scratch / f"{stem}_drc.rlayout"
    diameter = float(read(scratch / f"{stem}_drc_ops.json")["ops"][0]["params"]["d_out"])
    require(abs(values["d_out"] - diameter) < 0.010001, "Trial snap exceeds half grid")
    # Cache only identical physical cells within this run. Every circuit trial
    # still gets fresh RustSpice operating points and harmonic adjoints.
    cache = scratch / f"Lim_{round(diameter * 1000)}nm"
    info = cache / "geometry.json"
    geo = (read(info) if info.is_file() else
           export_geometry(ctx["rustlayout"], ctx["rustems"], trial, ctx["top"], "Lim", cache))
    require(abs(geo["d_out_um"] - diameter) < 1e-8, "Unexpected PCell diameter")
    directory = scratch / stem
    body = lim_body(substitute(ctx["template"], values), geo["model"])
    metrics = simulate(ctx["rustspice"], ctx["threads"], body, False, directory, params=A_PARAMS.values())
    gradients = chain_derivatives(geo, directory)
    write_json(directory / "metrics.json", {"values": metrics, "gradients": gradients, "d_out_um": diameter})
    write_json(response_path, {
        "objective": -0.1 * metrics["pae_pct"], "grad_objective": [-0.1 * g for g in gradients["pae_pct"]],
        "constraints": [(metrics[k] - target) / scale for k, target, scale in A_LIMITS],
        "grad_constraints": [[g / scale for g in gradients[k]] for k, _, scale in A_LIMITS],
        "feasible_hard": True,
    })


def optimize_a(bins, threads, sheet, stage3, body):
    spec = read("pa_a_opt_spec.json")
    del spec["native_spice"]
    top = stage3["top_cell"]
    layout = POST / "guard.rlayout"
    shutil.copyfile(stage3["rlayout"], layout)
    variables = {v["name"]: v for v in spec["variables"]}
    spec["variables"] = [
        {"name": "d_out", "initial": 58, "lower": 52, "upper": 62, "grid_step": 0.02,
         "scale": 3.0, "bindings": layout_bindings(stage3, ["Lim"])},
        *(variables[k] for k in A_PARAMS),
    ]
    variables["vb1"]["scale"] = 0.012
    variables["cim"]["scale"] = 0.08e-12
    variables["com_p"]["scale"] = 0.025e-12
    variables["lom"]["scale"] = 0.05e-9
    spec["config"].update(max_outer_iters=4, max_inner_iters=7, max_line_search=6)
    template = circuit_template(body, spec["variables"])
    context = POST / "oracle.json"
    write_json(context, {"top": top, "template": template, "threads": threads,
                         **{k: str(bins[k]) for k in ("rustspice", "rustlayout", "rustems")}})
    spec.update(layout_base_rev=stage3["layout_rev"],
                drc_guard={"layout_path": str(layout.resolve()), "rustlayout_bin": str(bins["rustlayout"])},
                oracle_cmd=[sys.executable, "-B", str(Path(__file__).resolve()), "--context", str(context.resolve())])
    opt, values, report = run_opt(bins, spec)
    scratch = opt / "evals"
    trials = list(scratch.glob("eval_*_drc_ops.json"))
    responses = list(scratch.glob("eval_*_resp.json"))
    require(len(trials) == report["evaluations"] and len(responses) == len(list(scratch.glob("eval_*_req.json"))),
            "Missing guard or oracle evaluation")
    layout_batch = opt / "layout_edit.json"
    diameter = float(read(layout_batch)["ops"][0]["params"]["d_out"])
    require(math.isclose(diameter / 0.02, round(diameter / 0.02)), "Off-grid result")
    geo = read(scratch / f"Lim_{round(diameter * 1000)}nm/geometry.json")
    final_body = lim_body(substitute(template, values), geo["model"])
    after = simulate(bins["rustspice"], threads, final_body, False, POST / "recovered")
    before = read(scratch / "eval_0001/metrics.json")["values"]
    require(after["pae_pct"] > before["pae_pct"] and after["s21_db"] > before["s21_db"], after)
    for response in responses:
        check = read(scratch / response.name.replace("_resp.json", "_drc_check_log") / "stdout.log")
        require(check["drc"]["total"] == 0 and check["status"] == "pass", check)
    initial_fd = verify_chain(bins, threads, stage3, body, scratch / "eval_0001_drc.rlayout",
                              POST / "initial_fd")
    nominal_fd = verify_chain(bins, threads, stage3, body, stage3["rlayout"], POST / "nominal_fd")
    return {**report, "oracle": "oracle_cmd", "detune": "Lim diameter 58 µm",
            "chained_gradient_fd": initial_fd, "nominal_gradient_fd": nominal_fd,
            "drc_guard_trials": len(trials), "drc_guard_passed": len(responses),
            "unique_geometries": len(list(scratch.glob("Lim_*nm/geometry.json"))),
            "before_detuned": before, "recovered": after,
            **dry_runs(bins, sheet, stage3, opt / "schematic_edit.json", layout_batch)}


def post_em_sweeps(bins, threads, diff, body, y, vf):
    """Repeat the Stage 2 excitations on the extracted PA, including electrothermal SOA."""
    prefix = "pa_b" if diff else "pa_a"
    data = {}
    for kind in ("lp", "sweep", "twotone"):
        source = Path(f"{prefix}_{kind}.sp").read_text()
        require(source.startswith(body), f"Stage 2 circuit changed in {kind}")
        analysis = source[len(body):].replace(".hb fund=28G nharm=7", HB_CARD)
        deck = POST / f"{kind}.sp"
        # Intermodulation products are off the single-tone solver grid.
        two_tone = kind == "twotone"
        deck.write_text((vf if two_tone else y) + analysis)
        output = deck.with_suffix(".json")
        run_rustspice(bins["rustspice"], deck, threads=threads, hb_gmres_threshold=8000,
                      soa_pdk=PDK, hb_json=output if two_tone else None,
                      sweep_json=None if two_tone else output)
        data[kind] = read(output)
    result = {}
    for name in ("lp", "sweep"):
        points = data[name]["points"]
        require(len(points) > 1 and all(p["converged"] for p in points), f"Incomplete post-EM {name}")
        result["load_pull" if name == "lp" else name] = {
            "converged": len(points), "total": len(points),
            "soa_errors": sum(v["severity"] == "error" for p in points for v in p["soa_violations"]),
        }
    result["load_pull"]["optimum"] = data["lp"]["optimum"]
    points = data["sweep"]["points"]
    peak = max(points, key=lambda p: p["pae_pct"])
    result["sweep"].update(psat_dbm=max(p["pout_dbm"] for p in points), pae_peak_pct=peak["pae_pct"],
                           pae_peak_pin_dbm=peak["pin_dbm"], max_dt_k_at_peak=peak["max_dt_k"])
    require(data["twotone"]["converged"], "Post-EM two-tone HB failed")
    clean = [p for p in points if not any(v["severity"] == "error" for v in p["soa_violations"])]
    if clean:
        best = max(clean, key=lambda p: p["pout_dbm"])
        result["sweep"]["highest_output_without_soa_error"] = {
            k: best[k] for k in ("pin_dbm", "pout_dbm", "pae_pct")
        }
    result["twotone_vf"] = {k: data["twotone"]["summary"][k] for k in ("imd3_dbc", "iip3_dbm", "oip3_dbm")}
    return result


def verify_recovered(bins, threads, diff, s4, body, nominal, report, referees):
    """Check the selected solution with higher-order HB and a fresh time-domain solve."""
    directory = POST / "recovered"
    values = report["variables"]
    if not diff:
        # Refit the exact snapped cell accepted by rf-opt. Lc retains its original model.
        nm = round(values["d_out"] * 1000)
        scene = POST / f"opt/evals/Lim_{nm}nm/scenes/nominal.scene.json"
        fit = ems(bins["rustems"], "solve", scene, "--tier", "peec", "--threads", str(threads),
                  "--f-start-ghz", "1", "--f-stop-ghz", "60", "--points", "60",
                  "--out", directory / "Lim.s2p", "--out-spice", directory / "Lim.sp")
        require(fit["invariants"]["passed"] and fit["vector_fit"]["hamiltonian_passive"], fit)
        report["recovered_lim_fit"] = fit["vector_fit"]
        s4 = {**s4, "Lim": {"master": fit["scene_name"], "vector_fit": fit["vector_fit"]}}
    template = circuit_template(body, read(POST / "spec.json")["variables"])
    vf = extracted_body(substitute(template, values), diff, s4, vf=True)
    hb = simulate(bins["rustspice"], threads, vf, diff, directory / "vf", vf=True)
    report["recovered_vf"] = hb
    report["recovered_ngspice_47"] = (
        ngspice_vf(bins["ngspice"], vf, diff, {**nominal, **values}, hb)
        if referees and bins["ngspice"] else {"skipped": True}
    )


def run_post_em(bins, args, stage3, sheet, body, nominal, *, diff):
    """Regenerate the per-run artifacts so a stale solver result cannot satisfy a gate."""
    if POST.exists():
        shutil.rmtree(POST)
    POST.mkdir()
    threads = args.threads
    referees = not args.skip_referees
    s4 = stage4(bins, stage3, diff, threads, referees)
    s5 = extract_coupon(bins, stage3, diff, threads)
    pa, y = post_em_pa(bins, threads, diff, nominal, body, s4, referees)
    pa.update(post_em_sweeps(bins, threads, diff, body, y, extracted_body(body, diff, s4, vf=True)))
    pa["harmonic_scope"] = ("PEEC Y at 28/56/84 GHz for single-tone HB, load-pull and optimization. "
                            "Passive VF for high-order HB, two-tone HB and ngspice transient.")
    s5["full_pa"] = pa
    s6 = (recenter_b(bins, threads, sheet, stage3, s4, y) if diff else
          optimize_a(bins, threads, sheet, stage3, y))
    verify_recovered(bins, threads, diff, s4, body, nominal, s6, referees)
    return s4, s5, s6


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="PA-A EM and circuit adjoint oracle for rf-opt")
    for option in ("context", "input", "output"):
        parser.add_argument("--" + option, type=Path, required=True)
    args = parser.parse_args()
    oracle_a(args.context, args.input, args.output)
