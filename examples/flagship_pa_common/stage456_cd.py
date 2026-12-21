# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Stages 4, 5 and post-EM Stage 6 for the PA-C (Class-F) and PA-D (Doherty) flagships.

Stage 4 solves the physical RF passives of each Stage 3 layout with `rustlayout em solve`
(PEEC, passive Vector-Fit macro, multi-frequency per-layer current overlays) and attaches
the reused AWS Palace `3d-solid` order-2 FEM reference. PA-D also stitches four 300 um CPW
inverter sections with `rustems stitch` and compares them with one continuous 1200 um line
solved full-wave.

Stage 5 builds a two-passive coupon with distinct PCell masters, runs `rusteda flow
rf-extract` in `per_block` and `coupled_passive_network` modes, checks the double-count,
pin-bijection, noMetFiller and LVS receipts, measures the 28 GHz crosstalk, and
re-simulates the full PA with the extracted Touchstone `Y` blocks (and their Vector-Fit
macros where a time-domain solver needs them). A real ngspice-47 transient cross-checks
one extracted Vector-Fit macro.

The post-EM Stage 6 runs `rusteda flow rf-opt` on the post-EM deck, exports the PCell
Jacobian of a spiral, verifies it with `rustems adjoint --verify-fd` and with independent
direct solves, and dry-runs base-revision-guarded schematic and layout edit batches.

The PA runners pass their own module (`sys.modules[__name__]`) as `pa`, so the post-EM
decks reuse the same connectivity tables as the schematic decks of Stages 1, 2 and 6.
"""

from __future__ import annotations

import cmath
import json
import math
from pathlib import Path
import re
import shutil
import struct
import sys
from typing import Any

sys.dont_write_bytecode = True
from rf_pa_common import (  # noqa: E402
    REPO_ROOT,
    cli,
    fourier_last_period,
    parse_wrdata,
    raw,
    require,
    run_cmd,
    run_rusteda,
    run_rustlayout,
    run_rustspice,
    sha256_file,
    sp_two_port_metrics,
    write_json,
)
from stage3_layouts import _probe_pcell  # noqa: E402

F0_GHZ = 28.0
# A 2 GHz grid hits 28, 56 and 84 GHz exactly. The short-circuited GCPW stub fails the
# RustEMS causality invariant on coarser grids (24 points: metric 0.17), so every Stage 4
# and Stage 5 solve uses this 42-point grid.
SWEEP = ("2", "84", "42")
PALACE = REPO_ROOT / ".work" / "rfic-pa-audit" / "palace-oracle"
COUPON_GAP_UM = 40.0
GRID_NM = 5


# ---------------------------------------------------------------------------
# Small numeric and file helpers
# ---------------------------------------------------------------------------

def _rel(path: Path | str) -> str:
    """Path relative to the flagship output directory, else to the repository root."""
    p = Path(path).resolve()
    for base in (Path.cwd().resolve(), REPO_ROOT.resolve()):
        if p.is_relative_to(base):
            return str(p.relative_to(base))
    return p.name


def _db(z: complex) -> float:
    return 20.0 * math.log10(max(abs(z), 1e-15))


def _deg(z: complex) -> float:
    return math.degrees(cmath.phase(z))


def _clean(directory: Path) -> Path:
    shutil.rmtree(directory, ignore_errors=True)
    directory.mkdir(parents=True)
    return directory


def parse_snp(path: Path, n: int) -> list[tuple[float, list[list[complex]]]]:
    """Parse a Touchstone v1 RI file (2-port column order, N>2 row-major records)."""
    tokens: list[float] = []
    for line in Path(path).read_text(encoding="utf-8").splitlines():
        s = line.split("!", 1)[0].strip()
        if s and not s.startswith("#"):
            tokens.extend(float(t) for t in s.split())
    stride = 1 + 2 * n * n
    require(tokens and len(tokens) % stride == 0, f"Malformed Touchstone {path}")
    rows = []
    for off in range(0, len(tokens), stride):
        vals = [complex(tokens[off + 1 + 2 * k], tokens[off + 2 + 2 * k]) for k in range(n * n)]
        if n == 2:
            mat = [[vals[0], vals[2]], [vals[1], vals[3]]]
        else:
            mat = [vals[r * n:(r + 1) * n] for r in range(n)]
        rows.append((tokens[off], mat))
    return rows


def at_ghz(rows: list[tuple[float, list[list[complex]]]], f_ghz: float) -> list[list[complex]]:
    hit = [m for f, m in rows if abs(f - f_ghz) < 1e-6]
    require(len(hit) == 1, f"{f_ghz} GHz is not an exact Touchstone grid point")
    return hit[0]


def two_port_metrics(s: list[list[complex]], f_ghz: float) -> dict[str, float]:
    """|S| and phase plus differential-mode L, R and Q (the RustEMS `Zdd` convention)."""
    sdd = 0.5 * (s[0][0] - s[0][1] - s[1][0] + s[1][1])
    zdd = 100.0 * (1.0 + sdd) / (1.0 - sdd)
    w = 2.0 * math.pi * f_ghz * 1e9
    return {"s11_db": _db(s[0][0]), "s22_db": _db(s[1][1]), "s21_db": _db(s[1][0]),
            "s21_deg": _deg(s[1][0]), "l_ph": zdd.imag / w * 1e12, "r_ohm": zdd.real,
            "q": zdd.imag / zdd.real if zdd.real > 1e-12 else None}


def four_port_metrics(s: list[list[complex]]) -> dict[str, float]:
    return {"s11_db": _db(s[0][0]), "s21_db": _db(s[1][0]), "s21_deg": _deg(s[1][0]),
            "s31_db": _db(s[2][0]), "s31_deg": _deg(s[2][0]), "s41_db": _db(s[3][0]),
            "amplitude_imbalance_db": _db(s[1][0]) - _db(s[2][0]),
            "phase_difference_deg": (_deg(s[1][0]) - _deg(s[2][0]) + 180.0) % 360.0 - 180.0}


def gds_layers(path: Path) -> list[tuple[int, int]]:
    """List the (layer, datatype) pairs of a GDSII stream."""
    data, i, layer, out = Path(path).read_bytes(), 0, None, set()
    while i + 4 <= len(data):
        size, rtype = struct.unpack(">H", data[i:i + 2])[0], data[i + 2]
        if size < 4:
            break
        if rtype == 0x0D:
            layer = struct.unpack(">h", data[i + 4:i + 6])[0]
        elif rtype == 0x0E and layer is not None:
            out.add((layer, struct.unpack(">h", data[i + 4:i + 6])[0]))
        i += size
    return sorted(out)


def substitute(text: str, repl: dict[str, str | None]) -> str:
    """Replace (or drop with None) deck lines whose first token is a key. Every key must hit once."""
    out, seen = [], []
    for line in text.splitlines():
        token = line.split()[0] if line.strip() else ""
        if token in repl:
            seen.append(token)
            if repl[token] is not None:
                out.append(repl[token])
            continue
        out.append(line)
    require(sorted(seen) == sorted(repl), f"Deck substitution mismatch: {sorted(seen)} != {sorted(repl)}")
    return "\n".join(out) + "\n"


# ---------------------------------------------------------------------------
# Stage 4: RustLayout <-> RustEMS solves, overlays and the AWS Palace reference
# ---------------------------------------------------------------------------

def em_solve(bins: dict[str, Path | None], layout: Path, cell: str, out_dir: Path,
             overlay_freqs: str | None, *, tier: str = "peec",
             sweep: tuple[str, str, str] = SWEEP, fit: bool = True,
             report_ghz: tuple[float, ...] = (F0_GHZ,)) -> dict[str, Any]:
    """`rustlayout em solve` one cell and summarize invariants, the VF fit and S at `report_ghz`."""
    args: list[str | Path] = ["em", "solve", layout, "--cell", cell, "--tier", tier,
                              "--f-start-ghz", sweep[0], "--f-stop-ghz", sweep[1], "--points", sweep[2],
                              "--no-afs", "--report-freq-ghz", str(F0_GHZ), "--out-dir", out_dir]
    if fit:
        args.append("--fit-spice")
    if overlay_freqs:
        args += ["--overlay-freqs", overlay_freqs, "--per-layer"]
    res = run_rustlayout(bins["rustlayout"], *args, timeout=900)
    require(res.get("status") == "ok", f"em solve {cell} failed: {res.get('error')}")
    ems = res["rustems"]
    inv, n = ems["invariants"], len(res["ports"])
    snp = out_dir / f"model.s{n}p"
    rows = parse_snp(snp, n)
    out: dict[str, Any] = {
        "cell": cell, "tier": tier, "ports": res["ports"], "touchstone": _rel(snp),
        "sweep_ghz": [float(sweep[0]), float(sweep[1]), int(sweep[2])],
        "conductors": res.get("conductors"), "vias": res.get("vias"),
        "passive": inv["passive"], "reciprocal": inv["reciprocal"], "causal": inv.get("causal"),
        "max_singular_value": inv["max_singular_value"],
        "max_reciprocity_error": inv["max_reciprocity_error"],
        "l_low_freq_nh": ems.get("l_low_freq_nh"), "q_peak": ems.get("q_peak"),
        "q_peak_freq_ghz": ems.get("q_peak_freq_ghz"), "srf_ghz": ems.get("srf_ghz"),
    }
    if fit:
        vf = ems["vector_fit"]
        out["vector_fit"] = {k: vf[k] for k in ("poles", "rms_error_db", "passive",
                                                "hamiltonian_passive", "max_broadband_sv")}
        out["macro_spice"] = _rel(out_dir / "macro.sp")
    if n == 4:
        out["k_coupling"] = res["summary"].get("k_coupling")
    out["at_ghz"] = {}
    for f in report_ghz:
        s = at_ghz(rows, f)
        out["at_ghz"][f"{f:g}"] = two_port_metrics(s, f) if n == 2 else four_port_metrics(s)
    if overlay_freqs:
        frames = json.loads((out_dir / "overlay.json").read_text())["frames"]
        want = sorted(float(f) for f in overlay_freqs.split(","))
        require(sorted({fr["freq_ghz"] for fr in frames}) == want
                and all(any(fr["freq_ghz"] == f and fr.get("layer") is None for fr in frames) for f in want),
                f"Missing overlay frames for {cell}")
        out["overlay_frames"] = len(frames)
        out["overlay_layers"] = sorted({fr["layer"] for fr in frames if fr.get("layer")})
    return out


def overlay_png(bins: dict[str, Path | None], layout: Path, cell: str, solve_dir: Path,
                freq_ghz: float, png: str) -> dict[str, Any]:
    """Render one overlay frame with `em overlay`, plus a noMetFiller-free `render --overlay` preview."""
    res = run_rustlayout(bins["rustlayout"], "em", "overlay", layout, "--overlay", solve_dir / "overlay.json",
                         "--cell", cell, "--freq-ghz", f"{freq_ghz:g}", "--preset", "ihp-sg13g2",
                         "--width", "1400", "--out", png)
    out = Path(png)
    require(res.get("status") == "ok" and out.is_file() and out.stat().st_size > 4096, f"Empty overlay {png}")
    # `em overlay` paints the dt-23 noMetFiller keepout as its purple background. Also
    # render the same frame over the drawn conductor layers only, keeping the keepouts in the GDS.
    frames = json.loads((solve_dir / "overlay.json").read_text())
    frame = next(fr for fr in frames["frames"] if fr["freq_ghz"] == freq_ghz and fr.get("layer") is None)
    single = solve_dir / f"frame_{freq_ghz:g}ghz.overlay.json"
    write_json(single, {k: frames[k] for k in ("schema", "kind", "dbu_per_micron")}
               | {"title": f"{cell} current density @ {freq_ghz:g} GHz",
                  "heatmap": frame["heatmap"], "markers": frame.get("markers", [])})
    clean = out.with_name(out.stem + "_conductors.png")
    layers = [f"{l}/{d}" for l, d in gds_layers(solve_dir / "layout.gds") if d != 23 and l != 27]
    run_cmd([bins["rustlayout"], "render", solve_dir / "layout.gds", "--overlay", single, "--layers",
             ",".join(layers), "--preset", "ihp-sg13g2", "--width", "1400", "--out", clean, "--quiet"])
    require(clean.is_file() and clean.stat().st_size > 4096, f"Empty conductor overlay {clean}")
    return {"png": out.name, "png_bytes": out.stat().st_size, "tiles": res.get("tiles"),
            "freq_ghz": freq_ghz, "frame_freqs_ghz": res.get("frame_freqs_ghz"),
            "frame_layers": res.get("frame_layers"), "conductor_png": clean.name,
            "conductor_png_bytes": clean.stat().st_size, "conductor_layers": layers}


def _pct(a: float, b: float) -> float:
    return 100.0 * (a - b) / b


def palace_reference(flagship: str) -> dict[str, Any]:
    """Reuse the recorded AWS Palace FEM receipts. Palace is not re-run here (minutes per case)."""
    report = PALACE / "report"
    q_path, c_path, p_path = (report / "q_root_cause.json", report / "coupled_palace_comparison.json",
                              report / "palace_comparison.json")
    need = [q_path, c_path, PALACE / "ihp_ind_1turn_oct.scene.json",
            PALACE / "ihp_ind_1turn_oct.qcheck_3d-solid_o2.s2p",
            PALACE / "ihp_spiral_plus_feedline_tm2.scene.json",
            PALACE / "ihp_spiral_plus_feedline_tm2.palace_3dsolid_o2.s2p",
            PALACE / "ihp_cpw_50ohm_tm2.scene.json", PALACE / "ihp_cpw_50ohm_tm2.palace.s2p"]
    missing = [_rel(p) for p in need if not p.is_file()]
    if missing:
        return {"reused": False, "skipped": True, "missing": missing}
    q, c = json.loads(q_path.read_text()), json.loads(c_path.read_text())
    out: dict[str, Any] = {
        "reused": True, "skipped": False, "solver": "AWS Palace 3d-solid order 2 (volumetric Maxwell)",
        "reports": {_rel(p): sha256_file(p) for p in (q_path, c_path, p_path) if p.is_file()},
        "note": ("Palace metal_mode='3d' hollow SIBC under-predicts R by 22-27% versus 3d-solid; only "
                 "3d-solid order-2 points are used as the reference. FEM is not re-run by this script."),
    }
    if flagship == "pa_c":
        ref = q["palace"]["3d-solid_o2"]["points"]
        rows = []
        for r, peec, fw, hollow in zip(ref, q["peec_10_46"], q["full_wave_10_46"], q["palace"]["3d_o2"]["points"]):
            rows.append({"f_ghz": r["f_ghz"], "palace_l_nh": r["l_nh"], "palace_r_ohm": r["r_ohm"],
                         "palace_q": r["q"], "peec_dl_pct": _pct(peec["l_nh"], r["l_nh"]),
                         "peec_dr_pct": _pct(peec["r_ohm"], r["r_ohm"]), "peec_dq_pct": _pct(peec["q"], r["q"]),
                         "full_wave_dl_pct": _pct(fw["l_nh"], r["l_nh"]),
                         "full_wave_dr_pct": _pct(fw["r_ohm"], r["r_ohm"]),
                         "hollow_3d_dr_pct": _pct(hollow["r_ohm"], r["r_ohm"])})
        out["ihp_ind_1turn_oct"] = {"scene": "ihp_ind_1turn_oct.scene.json",
                                    "scene_sha256": q["scene_sha256"],
                                    "palace_wall_s": q["palace"]["3d-solid_o2"]["wall_s"], "points": rows}
    else:
        ref = q["feedline_palace_3dsolid_o2"]
        case = c["cases"]["ihp_spiral_plus_feedline_tm2"]
        rows = []
        for r, peec, fw in zip(ref, case["peec"]["points"], case["full-wave"]["points"]):
            rows.append({"f_ghz": r["f_ghz"], "palace_l_nh": r["l_nh"], "palace_r_ohm": r["r_ohm"],
                         "palace_q": r["q"], "palace_il_db": r["il_db"],
                         "peec_dil_db": peec["il_db"] - r["il_db"], "peec_dl_pct": _pct(peec["l_nh"], r["l_nh"]),
                         "peec_dq_pct": _pct(peec["q"], r["q"]),
                         "full_wave_dil_db": fw["il_db"] - r["il_db"], "full_wave_dl_pct": _pct(fw["l_nh"], r["l_nh"]),
                         "full_wave_dq_pct": _pct(fw["q"], r["q"])})
        out["ihp_spiral_plus_feedline_tm2"] = {"scene": "ihp_spiral_plus_feedline_tm2.scene.json", "points": rows}
        cp = q["coupled_2spiral_palace_3dsolid_o2_28g"]
        peec28 = next(p for p in c["cases"]["ihp_coupled_2spiral_tm2"]["peec"]["points"] if p["f_ghz"] == 28.0)
        out["ihp_coupled_2spiral_tm2_28ghz"] = {
            "palace_s31_db": cp["s31_db"], "palace_s31_deg": cp["s31_deg"], "palace_q": cp["q"],
            "peec_ds31_db": peec28["s31_db"] - cp["s31_db"],
            "peec_ds31_deg": (peec28["s31_deg"] - cp["s31_deg"] + 180.0) % 360.0 - 180.0}
    if p_path.is_file():
        cpw = json.loads(p_path.read_text())["cases"]["ihp_cpw_50ohm_tm2"]
        out["ihp_cpw_50ohm_tm2"] = {
            "reference": "AWS Palace (palace_comparison.json)",
            "peec_max_abs_ds21_db": cpw["peec"]["max_abs_delta_db"],
            "full_wave_max_abs_ds21_db": cpw["full-wave"]["max_abs_delta_db"],
            "points": [{"f_ghz": a["f_ghz"], "palace_s21_db": a["s21_palace_db"], "peec_s21_db": a["s21_ems_db"],
                        "full_wave_s21_db": b["s21_ems_db"], "peec_dl_pct": a["dl_pct"],
                        "full_wave_dl_pct": b["dl_pct"]}
                       for a, b in zip(cpw["peec"]["points"], cpw["full-wave"]["points"])]}
    else:
        out["ihp_cpw_50ohm_tm2"] = {"reused": False, "skipped": True}
    return out


def _stub_notch(solve_dir: Path) -> dict[str, float]:
    rows = parse_snp(solve_dir / "model.s2p", 2)
    f, s = min(rows, key=lambda r: abs(r[1][1][0]))
    return {"min_s21_ghz": f, "min_s21_db": _db(s[1][0])}


def run_stage4_pa_c(bins: dict[str, Path | None], stage3: dict[str, Any], layout: Path) -> dict[str, Any]:
    """PEEC + VF + 28/56/84 GHz per-layer overlays on the Class-F passives."""
    out = _clean(Path("stage4_em"))
    sizing = stage3["passive_em_sizing_28ghz"]
    blocks = {}
    for inst in ("STUB_2F0", "STUB_3F0", "Lc", "Lom"):
        master = sizing[inst]["master_cell"]
        res = em_solve(bins, layout, master, out / inst, "28,56,84", report_ghz=(28.0, 56.0, 84.0))
        require(res["passive"] and res["reciprocal"] and res["vector_fit"]["passive"],
                f"PA-C {inst} EM model is not passive and reciprocal")
        require(res["overlay_frames"] == 9, f"PA-C {inst} expected 9 overlay frames")
        res.update(instance=inst, params=sizing[inst]["params"], target=sizing[inst]["target"],
                   stage3_single_point_s21_db=sizing[inst]["s21_db"])
        if inst.startswith("STUB"):
            res["notch"] = _stub_notch(out / inst)
        blocks[inst] = res
    overlays = {
        "Lom_28ghz": overlay_png(bins, layout, sizing["Lom"]["master_cell"], out / "Lom", 28.0,
                                 "pa_c_lom_overlay_28g.png"),
        "STUB_2F0_56ghz": overlay_png(bins, layout, sizing["STUB_2F0"]["master_cell"], out / "STUB_2F0", 56.0,
                                      "pa_c_stub2_overlay_56g.png"),
    }
    return {"tool": "rustlayout em solve (RustEMS PEEC)", "layout": _rel(layout), "blocks": blocks,
            "overlays": overlays, "palace_reference": palace_reference("pa_c"),
            "note": ("Overlay frames are 28/56/84 GHz x {all, TopMetal1, TopMetal2}. `em overlay` paints the "
                     "dt-23 noMetFiller keepout as its purple background; *_conductors.png re-renders the same "
                     "frame over the drawn conductor layers only.")}


def _pa_d_tinv_stitch(bins: dict[str, Path | None], out: Path, tinv_dir: Path) -> dict[str, Any]:
    """Stitch four solved 300 um sections and compare with one 1200 um line solved full-wave."""
    ems, rl = bins["rustems"], bins["rustlayout"]
    seg = out / "tinv_seg1.s2p"
    shutil.copyfile(tinv_dir / "model.s2p", seg)
    topology = {"schema": "rustems.stitch.v1", "z0_ohm": 50,
                "blocks": [{"name": f"seg{i + 1}", "file": seg.name, "ports": [f"n{i}", f"n{i + 1}"]}
                           for i in range(4)],
                "external_ports": [{"net": "n0"}, {"net": "n4"}]}
    write_json(out / "tinv_stitch.json", topology)
    stitched = out / "tinv_stitched_4x300.s2p"
    run_cmd([ems, "stitch", "--topology", out / "tinv_stitch.json", "--out", stitched, "--format", "json"])
    ver = json.loads(run_cmd([ems, "verify", stitched, "--format", "json"], check=False).stdout)["payload"]

    # One continuous 1200 um line in its own coupon (not part of the PA-D layout).
    coupon = out / "tinv_1200.rlayout"
    run_cmd([rl, "new", coupon, "--top", "TINV_1200", "--pdk", "ihp-sg13g2", "--force"])
    write_json(out / "tinv_1200.ops.json", {"schema": "rustlayout.edit.v1", "ops": [
        {"op": "place_pcell", "cell": "TINV_1200", "name": "TINV", "kind": "cpw",
         "params": {"variant": "straight", "w": "8", "gap": "6", "len": "1200"}, "origin": [0, 0]}]})
    run_cmd([rl, "edit", coupon, "--ops", out / "tinv_1200.ops.json"])
    master = json.loads(coupon.read_text())["cells"]["TINV_1200"]["instances"][0]["cell"]
    fw_sweep = ("7", "84", "12")
    full = em_solve(bins, coupon, master, out / "tinv_1200_fw", None, tier="full_wave", sweep=fw_sweep, fit=False)
    peec = em_solve(bins, coupon, master, out / "tinv_1200_peec", None, sweep=fw_sweep, fit=False)
    shutil.copyfile(out / "tinv_1200_fw" / "model.s2p", out / "tinv_fw_1200.s2p")
    # Single-frequency PEEC on the same 1200 um geometry: the Stage 3 non-passivity check.
    single = run_cmd([ems, "solve", out / "tinv_1200_peec" / "layout.gds", "--stackup", "ihp-sg13g2",
                      "--ports", out / "tinv_1200_peec" / "ports.json", "--tier", "peec", "--f-start-ghz", "28",
                      "--f-stop-ghz", "28", "--points", "1", "--out", out / "tinv_1200_peec_28g.s2p",
                      "--format", "json"], check=False)
    single_inv = json.loads(single.stdout)["payload"]["invariants"]

    def row(s, passive, max_sv):
        return {"s21_db": _db(s[1][0]), "s21_deg": _deg(s[1][0]), "s11_db": _db(s[0][0]),
                "passive": passive, "max_singular_value": max_sv}

    st = at_ghz(parse_snp(stitched, 2), F0_GHZ)
    fw = at_ghz(parse_snp(out / "tinv_fw_1200.s2p", 2), F0_GHZ)
    pe = at_ghz(parse_snp(out / "tinv_1200_peec" / "model.s2p", 2), F0_GHZ)
    # Ideal 60 ohm quarter-wave inverter of the schematic, in 50 ohm ports.
    z = 60.0 / 50.0
    ideal = [[(z - 1 / z) / (z + 1 / z), -2j / (z + 1 / z)], [-2j / (z + 1 / z), (z - 1 / z) / (z + 1 / z)]]
    require(ver["passive"] and ver["reciprocal"] and full["passive"], "Stitched or full-wave inverter not passive")
    stitched_row = row(st, ver["passive"], ver["max_singular_value"])
    full_row = row(fw, full["passive"], full["max_singular_value"])
    return {
        "stitch_topology": _rel(out / "tinv_stitch.json"), "stitched_touchstone": _rel(stitched),
        "full_wave_touchstone": _rel(out / "tinv_fw_1200.s2p"), "full_wave_master": master,
        "stitched_4x300_peec": stitched_row,
        "continuous_1200_full_wave": full_row | {"sweep_ghz": full["sweep_ghz"], "causal": full["causal"]},
        "continuous_1200_peec_broadband": row(pe, peec["passive"], peec["max_singular_value"])
        | {"sweep_ghz": peec["sweep_ghz"]},
        "continuous_1200_peec_single_28ghz": {"exit_code": single.returncode, "passive": single_inv["passive"],
                                              "max_singular_value": single_inv["max_singular_value"]},
        "schematic_ideal_60ohm_quarter_wave": row(ideal, True, 1.0),
        "delta_stitched_minus_full_wave": {
            "s21_db": stitched_row["s21_db"] - full_row["s21_db"],
            "s21_deg": (stitched_row["s21_deg"] - full_row["s21_deg"] + 180.0) % 360.0 - 180.0,
            "s11_db": stitched_row["s11_db"] - full_row["s11_db"]},
        "note": ("A single-frequency 28 GHz PEEC solve of the unsegmented 1200 um line is non-passive "
                 "(see continuous_1200_peec_single_28ghz). The 300 um sections and the stitched cascade "
                 "are passive, and the continuous line is solved full-wave for the reference."),
    }


def run_stage4_pa_d(bins: dict[str, Path | None], stage3: dict[str, Any], layout: Path) -> dict[str, Any]:
    """PEEC + VF + 28/56 GHz overlays on the Doherty passives, the stitched inverter and the Palace reference."""
    out = _clean(Path("stage4_em"))
    sizing = stage3["passive_em_sizing_28ghz"]
    blocks = {}
    for inst in ("Hyb", "Lcm", "Tinv_seg1"):
        master = sizing[inst]["master_cell"]
        res = em_solve(bins, layout, master, out / inst, "28,56", report_ghz=(28.0, 56.0))
        require(res["passive"] and res["reciprocal"] and res["vector_fit"]["passive"],
                f"PA-D {inst} EM model is not passive and reciprocal")
        require(res["overlay_frames"] >= 4, f"PA-D {inst} expected at least 4 overlay frames")
        res.update(instance=inst, params=sizing[inst]["params"], target=sizing[inst]["target"],
                   stage3_single_point_s21_db=sizing[inst]["s21_db"])
        blocks[inst] = res
    require(sizing["Lcp"]["master_cell"] == sizing["Lcm"]["master_cell"], "Lcm and Lcp masters differ")
    blocks["Lcm"]["shared_with"] = "Lcp (same master, mirrored instance)"
    overlays = {
        "Hyb_28ghz": overlay_png(bins, layout, sizing["Hyb"]["master_cell"], out / "Hyb", 28.0,
                                 "pa_d_hyb_overlay_28g.png"),
        "Lcm_28ghz": overlay_png(bins, layout, sizing["Lcm"]["master_cell"], out / "Lcm", 28.0,
                                 "pa_d_lcm_overlay_28g.png"),
    }
    return {"tool": "rustlayout em solve (RustEMS PEEC)", "layout": _rel(layout), "blocks": blocks,
            "overlays": overlays, "tinv_stitch": _pa_d_tinv_stitch(bins, out, out / "Tinv_seg1"),
            "palace_reference": palace_reference("pa_d")}


# ---------------------------------------------------------------------------
# Stage 5: rf-extract coupon (per_block and coupled_passive_network)
# ---------------------------------------------------------------------------

def _snap(v: float) -> int:
    return int(round(v / GRID_NM) * GRID_NM)


def build_coupon(bins: dict[str, Path | None], work: Path, top: str,
                 items: list[tuple[str, str, dict[str, str], tuple[str, str]]]) -> dict[str, Any]:
    """Two RF passives, 40 um apart, with TEXT pin labels on the cut masters and top-level leads.

    RustRCX `--cut` reads GDS TEXT labels inside cut cells, so every master terminal gets an
    `add_pin` (purpose 2) on its own layer and rectangle.
    """
    rl, rs = bins["rustlayout"], bins["rustschem"]
    probe = work / "probe"
    probe.mkdir(parents=True, exist_ok=True)
    metas = [_probe_pcell(rl, probe, {}, kind, params) for _, kind, params, _ in items]
    masters = [m["master_cell"] for m in metas]
    require(len(set(masters)) == len(masters), f"Coupon masters must be distinct: {masters}")
    layout = work / f"{top.lower()}.rlayout"
    run_cmd([rl, "new", layout, "--top", top, "--pdk", "ihp-sg13g2", "--force"])
    ops: list[dict[str, Any]] = []
    origins, y = [], 0
    for idx, ((inst, kind, params, nets), meta) in enumerate(zip(items, metas)):
        if idx:
            prev = float(items[idx - 1][2]["d_out"]) if "d_out" in items[idx - 1][2] else 0.0
            # Octagonal spirals centred on their origins: edge-to-edge gap of 40 um.
            y += _snap(1000.0 * (0.5 * prev + COUPON_GAP_UM + 0.5 * float(params["d_out"])))
        origins.append(y)
        ops.append({"op": "place_pcell", "cell": top, "name": inst, "kind": kind, "params": params,
                    "origin": [0, y]})
        sides = dict(item.split("@")[0].split(":") for item in meta["em_ports"].split(",") if item)
        for tname, net in zip(("P1", "P2"), nets):
            t = meta["terminals"][tname]
            x0, y0, x1, y1 = t["rect"]
            ly = t["layer"]
            ops.append({"op": "add_pin", "cell": meta["master_cell"], "name": tname, "net": tname,
                        "layer": ly, "purpose": 2, "rect": [x0, y0, x1, y1]})
            if sides[tname] == "w":
                lead, label = [x0 - 20_000, y + y0, x1, y + y1], [x0 - 20_000, y + y0, x0 - 12_000, y + y1]
            else:
                lead, label = [x0, y + y0, x1 + 20_000, y + y1], [x1 + 12_000, y + y0, x1 + 20_000, y + y1]
            ops.append({"op": "add_rect", "cell": top, "layer": ly, "purpose": 0, "rect": lead, "net": net})
            ops.append({"op": "add_pin", "cell": top, "name": net, "net": net, "layer": ly, "purpose": 2,
                        "rect": label})
    bbs = [(m["bbox_dbu"][1] + oy, m["bbox_dbu"][3] + oy) for m, oy in zip(metas, origins)]
    require(all(a[1] <= b[0] for a, b in zip(bbs, bbs[1:])), "Coupon master bounding boxes overlap")
    write_json(work / "coupon.ops.json", {"schema": "rustlayout.edit.v1", "ops": ops})
    run_cmd([rl, "edit", layout, "--ops", work / "coupon.ops.json"])
    doc = json.loads(layout.read_text())
    placed = {i["name"]: i["cell"] for i in doc["cells"][top]["instances"]}
    require([placed[inst] for inst, *_ in items] == masters, "Coupon master names changed after add_pin")

    gds = work / f"{top.lower()}_passive.gds"
    run_cmd([rl, "em", "export-coupled-gds", layout, "--cell", top, "--regions", ",".join(i[0] for i in items),
             "--out-cell", f"{top}_PASSIVE", "--out", gds, "--out-ports", work / f"{top.lower()}_passive.ports.json"])
    contracts = {}
    for (inst, *_), master in zip(items, masters):
        run_cmd([rl, "em", "export-ports", layout, "--cell", master, "--out", work / f"{inst}.ports.json",
                 "--out-contract", work / f"{inst}.em-port.json"])
        contracts[inst] = json.loads((work / f"{inst}.em-port.json").read_text())

    sheet = work / f"{top.lower()}.rschem"
    run_cmd([rs, "new", sheet, "--pdk", "ihp-sg13g2", "--force"])
    sdoc = json.loads(sheet.read_text())
    sdoc["ports"] = [{"name": net, "direction": "in_out", "pos": {"x": (-100000 if k == 0 else 100000),
                                                                   "y": 100000 * i}, "bus_width": 1}
                     for i, (*_, nets) in enumerate(items) for k, net in enumerate(nets)]
    sheet.write_text(json.dumps(sdoc, indent=2))
    rev = cli("inspect", sheet)["rev"]
    sch_ops: list[dict[str, Any]] = []
    for (inst, *_, nets), master in zip(items, masters):
        sch_ops.append({"op": "place", "refdes": inst, "symbol": "rf_ems:em_spiral_ind",
                        "em_block": {"source": str(gds.resolve()),
                                     "ports": str((work / f"{inst}.ports.json").resolve()),
                                     "stackup": "ihp-sg13g2", "tier": "peec", "cdl_master": master}})
        sch_ops += [{"op": "connect", "net": net, "pins": [f"{inst}.{p}"]} for p, net in zip(("P1", "P2"), nets)]
    write_json(work / "coupon_sch.ops.json", {"schema": "rustschem.edit.v1", "ops": sch_ops})
    cli("edit", sheet, "--base-rev", rev, "--ops", work / "coupon_sch.ops.json")
    return {"layout": layout, "sheet": sheet, "masters": masters, "contracts": contracts, "top": top,
            "nets": [n for *_, nets in items for n in nets], "origins_dbu": origins,
            "instances": [i[0] for i in items]}


def _partition(coupon: dict[str, Any], mode: str) -> dict[str, Any]:
    regions = []
    for inst, master in zip(coupon["instances"], coupon["masters"]):
        ports = []
        for p in coupon["contracts"][inst]["ports"]:
            q = dict(p, region_id=inst, schematic_pin=p["name"])
            q.setdefault("reference_net", "0")
            ports.append(q)
        regions.append({"id": inst, "cell_name": master, "instance_names": [inst],
                        "geometry": {"kind": "cell_bounds"}, "cut_in_rcx": True, "tier": "peec",
                        "f_start_ghz": float(SWEEP[0]), "f_stop_ghz": float(SWEEP[1]), "points": int(SWEEP[2]),
                        "afs": False, "include_dc": True, "fill_policy": "exclude", "cdl_master": master,
                        "ports": ports})
    return {"schema": "rusteda.rf-partition.v1", "pdk": "ihp-sg13g2", "top_cell": coupon["top"], "mode": mode,
            "rcx_cut_cells": list(coupon["masters"]), "fill_exclusion_layers": ["134/23", "126/23"],
            "em_regions": regions}


def _coupon_sp(bins: dict[str, Path | None], work: Path, coupon: dict[str, Any], netlist: Path,
               tag: str) -> list[list[complex]]:
    """4-port S at 28 GHz of an extracted coupon netlist (with a grounded VSS for the Cp caps)."""
    pex = netlist.parent / ("active_pex_coupled.sp" if (netlist.parent / "active_pex_coupled.sp").is_file()
                            else "active_pex.sp")
    head = next(line for line in pex.read_text().splitlines()
                if line.lower().startswith(f".subckt {coupon['top'].lower()} "))
    ports = "".join(f"P{i + 1} {net} 0 portnum={i + 1} z0=50\n" for i, net in enumerate(coupon["nets"]))
    tb = work / f"tb_{tag}.sp"
    tb.write_text(f"* {tag}\n.include \"{netlist.resolve()}\"\nVss VSS 0 dc 0\n.global VSS\n{ports}"
                  f"XTOP {' '.join(head.split()[2:])} {coupon['top']}\n.sp lin 1 28G 28G\n.end\n")
    out = work / f"sp_{tag}.json"
    run_rustspice(bins["rustspice"], tb, sp_json=out, threads=1)
    flat = [complex(*v) for v in json.loads(out.read_text())["s_matrices"][0]]
    return [flat[4 * r:4 * r + 4] for r in range(4)]


def _extracted_blocks(directory: Path, coupon: dict[str, Any]) -> dict[str, dict[str, Any]]:
    """Map each region to its per-block Touchstone file and Vector-Fit macro."""
    text = (directory / "rf_extracted_freq.sp").read_text()
    blocks = {}
    for inst, master in zip(coupon["instances"], coupon["masters"]):
        seg = text.split(f".subckt {master} ", 1)[1].split(".ends", 1)[0]
        s2p = Path(seg.split('file="', 1)[1].split('"', 1)[0])
        local = directory.parent / f"{inst}.s2p"
        shutil.copyfile(s2p, local)
        vf = directory / f"em_{inst}_vf.sp"
        require(local.is_file() and vf.is_file() and f"{master}_vf_core" in vf.read_text(),
                f"Missing extracted EM block for {inst}")
        blocks[inst] = {"master": master, "s2p": local.resolve(), "vf": vf.resolve(), "core": f"{master}_vf_core"}
    return blocks


def run_rf_extract(bins: dict[str, Path | None], work: Path, coupon: dict[str, Any]) -> dict[str, Any]:
    """`rusteda flow rf-extract` in both modes with all double-count, pin and LVS receipts asserted."""
    modes, paths = {}, {}
    for mode, tag in (("per_block", "per_block"), ("coupled_passive_network", "coupled")):
        part = work / f"partition_{tag}.json"
        write_json(part, _partition(coupon, mode))
        od = work / f"extract_{tag}"
        shutil.rmtree(od, ignore_errors=True)
        # rf-extract runs its child engines in other directories: pass absolute paths only.
        proc = run_cmd([bins["rusteda"], "flow", "rf-extract", "--schematic", coupon["sheet"].resolve(),
                        "--layout", coupon["layout"].resolve(), "--partition", part.resolve(),
                        "--output", od.resolve(), "--cache-dir", (work / "em_cache").resolve(),
                        "--format", "json"], check=False, timeout=900)
        rec_path = od / "partition_receipt.json"
        require(proc.returncode == 0 and rec_path.is_file(), f"rf-extract {mode} failed: {proc.stderr[-800:]}")
        rec = json.loads(rec_path.read_text())
        dc, ex = rec["double_count_receipt"], rec["extract_receipt"]
        for key in ("cut_cells_verified", "pin_bijection_ok", "no_met_filler_ok"):
            require(dc.get(key) is True, f"rf-extract {mode}: {key} is not true ({dc.get('warnings')})")
        require(dc["overlapping_shapes"] == 0 and dc["excluded_rcx_shapes"] > 0 and ex["lvs_clean"] is True,
                f"rf-extract {mode}: double counting or LVS failure")
        modes[tag] = {"mode": mode, "partition": _rel(part), "receipt": _rel(rec_path),
                      "overlapping_shapes": dc["overlapping_shapes"], "excluded_rcx_shapes": dc["excluded_rcx_shapes"],
                      "cut_cells_verified": dc["cut_cells_verified"], "pin_bijection_ok": dc["pin_bijection_ok"],
                      "no_met_filler_ok": dc["no_met_filler_ok"], "lvs_clean": ex["lvs_clean"],
                      "bijections": len(dc.get("bijections", [])), "warnings": dc.get("warnings", []),
                      "em_cache_hits": ex.get("em_cache_hits"), "em_cache_misses": ex.get("em_cache_misses")}
        paths[tag] = od
    require("X_PASSIVE" in (paths["coupled"] / "active_pex_coupled.sp").read_text(),
            "Coupled active PEX lacks the X_PASSIVE network")
    s = {tag: {kind: _coupon_sp(bins, work, coupon, paths[tag] / f"rf_extracted_{kind}.sp", f"{tag}_{kind}")
               for kind in ("freq", "tran")} for tag in paths}
    s31 = {tag: abs(s[tag]["freq"][2][0]) for tag in s}
    parity = {tag: max(abs(a - b) for ra, rb in zip(s[tag]["freq"], s[tag]["tran"]) for a, b in zip(ra, rb))
              for tag in s}
    require(s31["per_block"] < 1e-3 and s31["coupled"] > 1e-4 and s31["coupled"] > 5 * max(s31["per_block"], 1e-12),
            f"Coupled crosstalk not resolved: {s31}")
    require(max(parity.values()) < 5e-3, f"Touchstone versus Vector-Fit parity failed: {parity}")
    i1, i2 = coupon["instances"]
    crosstalk = {
        "freq_ghz": F0_GHZ, "port_map": dict(zip(("P1", "P2", "P3", "P4"), coupon["nets"])),
        "s31_per_block": s31["per_block"], "s31_per_block_db": _db(s["per_block"]["freq"][2][0]),
        "s31_coupled": s31["coupled"], "s31_coupled_db": _db(s["coupled"]["freq"][2][0]),
        "s31_coupled_deg": _deg(s["coupled"]["freq"][2][0]),
        "s31_coupled_vf_db": _db(s["coupled"]["tran"][2][0]),
        f"{i1}_s21_db": {t: _db(s[t]["freq"][1][0]) for t in s},
        f"{i2}_s43_db": {t: _db(s[t]["freq"][3][2]) for t in s},
        "max_abs_ds_freq_vs_vf": parity,
    }
    return {"modes": modes, "crosstalk_28ghz": crosstalk, "blocks": _extracted_blocks(paths["per_block"], coupon)}


def vf_tran_parity(bins: dict[str, Path | None], work: Path, tag: str, block: dict[str, Any],
                   run_ngspice: bool) -> dict[str, Any]:
    """Drive one extracted VF macro at 28 GHz in RustSpice and ngspice-47 `.tran`; compare with Touchstone."""
    if not run_ngspice or bins.get("ngspice") is None:
        return {"skipped": True}
    period = 1.0 / (F0_GHZ * 1e9)
    step, stop = period / 128, 3e-9
    body = (f"* {tag} extracted VF macro, 1 V 28 GHz source, 50 ohm terminations\n"
            f".include \"{block['vf']}\"\nV1 src 0 dc 0 sin(0 1 28G)\nRs src p1 50\n"
            f"X1 p1 p2 0 {block['core']}\nRl p2 0 50\n")
    rs_net, rs_raw = work / f"{tag}_vf_rustspice.sp", work / f"{tag}_vf_rustspice.raw"
    rs_net.write_text(body + f".options method=trap reltol=1e-6 abstol=1e-12\n.tran {step} {stop} 0 {step}\n.end\n")
    run_rustspice(bins["rustspice"], rs_net, raw_path=rs_raw, threads=1)
    plot = next(iter(raw(rs_raw).values()))
    rows_rs = [list(r) for r in zip(plot["time"], plot["v(p2)"], plot["v(p1)"])]
    ng_net, ng_txt = work / f"{tag}_vf_ngspice.sp", work / f"{tag}_vf_ngspice.txt"
    ng_net.write_text(body + ".options method=trap reltol=1e-6 abstol=1e-12\n.control\nset wr_singlescale\n"
                      f"tran {step} {stop} 0 {step}\nwrdata {ng_txt} v(p2) v(p1)\nquit\n.endc\n.end\n")
    ng_txt.unlink(missing_ok=True)
    proc = run_cmd([bins["ngspice"], "-b", ng_net], timeout=300)
    require(ng_txt.is_file() and "aborted" not in proc.stderr, f"ngspice VF transient failed: {proc.stderr[-400:]}")
    rows_ng = parse_wrdata(ng_txt, singlescale=True)
    require(rows_ng[-1][0] >= stop - 1e-15 and rows_rs[-1][0] >= stop - 1e-15, "Short VF transient")
    (_, v2_rs), (_, v1_rs) = (fourier_last_period(rows_rs, F0_GHZ * 1e9, c) for c in (1, 2))
    (_, v2_ng), (_, v1_ng) = (fourier_last_period(rows_ng, F0_GHZ * 1e9, c) for c in (1, 2))
    s = at_ghz(parse_snp(block["s2p"], 2), F0_GHZ)
    h_ts = s[1][0] / (1 + s[0][0])
    version = next(x.strip("* ") for x in run_cmd([bins["ngspice"], "--version"]).stdout.splitlines()
                   if "ngspice-" in x)
    pout = {k: 10 * math.log10(1000 * abs(v) ** 2 / 100) for k, v in (("rustspice", v2_rs), ("ngspice", v2_ng))}
    return {"skipped": False, "version": version, "macro": Path(block["vf"]).name, "stop_ns": stop * 1e9,
            "v2_pk_rustspice_v": abs(v2_rs), "v2_pk_ngspice_v": abs(v2_ng),
            "delta_v2_abs_v": abs(v2_rs - v2_ng), "pout_rustspice_dbm": pout["rustspice"],
            "pout_ngspice_dbm": pout["ngspice"], "delta_pout_db": abs(pout["rustspice"] - pout["ngspice"]),
            "touchstone_v2_over_v1": [abs(h_ts), _deg(h_ts)],
            "rustspice_v2_over_v1": [abs(v2_rs / v1_rs), _deg(v2_rs / v1_rs)],
            "ngspice_v2_over_v1": [abs(v2_ng / v1_ng), _deg(v2_ng / v1_ng)],
            "max_abs_transfer_error_vs_touchstone": max(abs(v2_rs / v1_rs - h_ts), abs(v2_ng / v1_ng - h_ts))}


# ---------------------------------------------------------------------------
# Stage 6 (post-EM): PCell Jacobian, adjoint FD and guarded edit dry runs
# ---------------------------------------------------------------------------

def pcell_jacobian(bins: dict[str, Path | None], work: Path, layout: Path, top: str, inst: str,
                   target_l_nh: float) -> dict[str, Any]:
    """Export the PCell Jacobian of `inst`, verify the adjoint two ways, and propose a d_out step."""
    rl, ems = bins["rustlayout"], bins["rustems"]
    jdir = _clean(work / f"jac_{inst}")
    run_rustlayout(rl, "em", "export-jacobian", layout, "--cell", top, "--pcell", inst, "--out", jdir / "jac.json",
                   "--out-params", jdir / "params.json", "--out-scenes-dir", jdir / "scenes")
    proc = run_cmd([ems, "adjoint", jdir / "scenes" / "nominal.scene.json", "--tier", "peec", "--params",
                    jdir / "params.json", "--f-start-ghz", "28", "--f-stop-ghz", "28", "--points", "1",
                    "--verify-fd", "--fd-tol", "1e-4", "--out-touchstone", jdir / "nominal.s2p",
                    "--format", "json"], check=False)
    env = json.loads(proc.stdout)
    payload = env["payload"]
    require(proc.returncode == 0 and env["ok"], f"rustems adjoint --verify-fd failed for {inst}")
    grads = {g["name"]: g for g in payload["gradients"]}
    jac = json.loads((jdir / "jac.json").read_text())
    master = jac["cell_name"]
    builtin = {v["name"].split("__")[-2]: v["max_s_rel_err"] for v in payload["fd_verification"]}
    independent = {}
    for m in jac["mappings"]:
        if m["discrete_only"] or m["terms"][0]["adjoint_param_kind"]["kind"] != "scene_pair":
            continue
        term, name = m["terms"][0]["adjoint_param_kind"], m["pcell_param"]
        sides = []
        for side in ("plus_scene", "minus_scene"):
            snp = jdir / f"indep_{name}_{side.split('_')[0]}.s2p"
            run_cmd([ems, "solve", jdir / term[side], "--tier", "peec", "--f-start-ghz", "28", "--f-stop-ghz", "28",
                     "--points", "1", "--out", snp, "--quiet"], check=False)
            require(snp.is_file(), f"Independent solve of {term[side]} failed")
            sides.append(parse_snp(snp, 2)[0][1])
        fd = [(a - b) / (2.0 * float(term["delta"])) for ra, rb in zip(*sides) for a, b in zip(ra, rb)]
        adj = [complex(c["re"], c["im"]) for c in grads[f"{master}__{name}__t0"]["per_freq"][0]["ds_dp"]]
        # RustEMS lists dS/dp as S11, S12, S21, S22; the parsed matrices are row-major too.
        num = max(abs(a - b) for a, b in zip(adj, fd))
        den = max(max(abs(a), abs(b)) for a, b in zip(adj, fd))
        independent[name] = {"method": term["kind"], "delta_m": float(term["delta"]), "rel_err": num / den}
    require(independent and max(v["rel_err"] for v in independent.values()) <= 1e-4,
            f"Independent direct-solve FD disagrees with the adjoint: {independent}")
    s0 = parse_snp(jdir / "nominal.s2p", 2)[0][1]
    l_nh = two_port_metrics(s0, F0_GHZ)["l_ph"] / 1000.0
    dl_dd = grads[f"{master}__d_out__t0"]["per_freq"][0]["dl_nh_dp"] * 1e-6  # nH per um
    d_out = float(jac["params"]["d_out"])
    lo, hi = (b * 1e6 for b in next(m["bounds"] for m in jac["mappings"] if m["pcell_param"] == "d_out"))
    proposed = min(max(round((d_out + (target_l_nh - l_nh) / dl_dd) / 0.02) * 0.02, lo), hi)
    return {"pcell": inst, "master": master, "jacobian": _rel(jdir / "jac.json"),
            "mappings": {m["pcell_param"]: ("discrete_only" if m["discrete_only"] else
                                            m["terms"][0]["adjoint_param_kind"]["kind"]) for m in jac["mappings"]},
            "adjoint_verify_fd_ok": env["ok"], "fd_tol": 1e-4,
            "builtin_fd_max_s_rel_err": builtin, "worst_builtin_fd_rel_err": max(builtin.values()),
            "independent_direct_solve_fd": independent,
            "worst_independent_rel_err": max(v["rel_err"] for v in independent.values()),
            "l_dd_28ghz_nh": l_nh, "target_l_nh": target_l_nh, "dl_dd_out_nh_per_um": dl_dd,
            "d_out_um": d_out, "proposed_d_out_um": round(proposed, 2),
            "d_out_snap_um": 0.02}


def layout_edit_dry_run(bins: dict[str, Path | None], work: Path, layout: Path, top: str, inst: str,
                        d_out_um: float) -> dict[str, Any]:
    """A base-rev-guarded `set_pcell_params` dry run, a stale-rev negative control, and no file change."""
    rl = bins["rustlayout"]
    uid = next(i["uid"] for i in json.loads(layout.read_text())["cells"][top]["instances"] if i["name"] == inst)
    before = sha256_file(layout)
    batch = work / f"layout_edit_{inst}.json"
    write_json(batch, {"schema": "rustlayout.edit.v1", "ops": [
        {"op": "set_pcell_params", "cell": top, "uid": uid, "params": {"d_out": f"{d_out_um:.2f}"}}]})
    probe = run_rustlayout(rl, "edit", layout, "--ops", batch, "--dry-run")
    rev = probe["base_rev"]
    guarded = run_rustlayout(rl, "edit", layout, "--ops", batch, "--dry-run", "--base-rev", rev)
    stale = run_cmd([rl, "edit", layout, "--ops", batch, "--dry-run", "--base-rev", "sha256:" + "0" * 64,
                     "--format", "json"], check=False)
    require(guarded["status"] == "ok" and guarded["dry_run"] is True and stale.returncode == 2
            and sha256_file(layout) == before, f"Layout dry run of {inst} was not guarded or changed the file")
    return {"schema": "rustlayout.edit.v1", "op": "set_pcell_params", "instance": inst, "uid": uid,
            "params": {"d_out": f"{d_out_um:.2f}"}, "base_rev": rev, "dry_run_ok": True,
            "would_create": [c["cell"] for c in guarded.get("created", [])],
            "stale_base_rev_exit_code": stale.returncode, "layout_unchanged": True}


def run_rf_opt(bins: dict[str, Path | None], out: Path, spec: dict[str, Any]) -> tuple[dict[str, Any], Path]:
    spec_path = out.parent / f"{out.name}_spec.json"
    write_json(spec_path, spec)
    shutil.rmtree(out, ignore_errors=True)
    result = run_rusteda(bins["rusteda"], "flow", "rf-opt", "--spec", spec_path, "--output", out, check=False,
                         timeout=1800)
    rec_path, batch = out / "rf_opt_receipt.json", out / "schematic_edit.json"
    require(rec_path.is_file() and batch.is_file(), f"rf-opt failed: {str(result)[-800:]}")
    return json.loads(rec_path.read_text()), batch


def schematic_dry_run(sheet: str, rev: str, batch: Path, n_ops: int) -> bool:
    ops = json.loads(batch.read_text())
    require(ops["base_rev"] == rev and len(ops["ops"]) == n_ops, f"Invalid schematic batch {batch}")
    before = sha256_file(Path(sheet))
    dry = cli("edit", sheet, "--base-rev", rev, "--ops", str(batch), "--dry-run")
    require(not dry["written"] and dry["prev_rev"] == rev and cli("inspect", sheet)["rev"] == rev
            and sha256_file(Path(sheet)) == before, f"Schematic dry run changed {sheet}")
    return True


# ---------------------------------------------------------------------------
# PA-C (Class-F)
# ---------------------------------------------------------------------------

def _pa_c_repl(blocks: dict[str, Any], vf: bool) -> dict[str, str | None]:
    lc, lom = blocks["Lc"], blocks["Lom"]
    if vf:
        return {"Lc": f'.include "{lc["vf"]}"\nXLc vcc c1 0 {lc["core"]}', "Rlc": None,
                "Lom": f'.include "{lom["vf"]}"\nXLom out1 rfout 0 {lom["core"]}'}
    return {"Lc": f'YLc vcc c1 0 file="{lc["s2p"]}"', "Rlc": None,
            "Lom": f'YLom out1 rfout 0 file="{lom["s2p"]}"'}


def _hb_row(pa: Any, hb: dict[str, Any]) -> dict[str, float]:
    s = hb["summary"]
    return {"pout_dbm": s["pout_dbm"], "pae_pct": s["pae_pct"], "de_pct": s["de_pct"],
            "pdc_w": s["pdc_w"], "vce_pk_v": pa.collector_peak(hb),
            "soa_errors": sum(v["severity"] == "error" for v in hb["soa_violations"])}


def run_stage5_pa_c(bins: dict[str, Path | None], threads: int, run_ngspice: bool, pa: Any,
                    stage2: dict[str, Any], stage4: dict[str, Any]) -> dict[str, Any]:
    work = _clean(Path("stage5_rf_extract"))
    items = [("Lc", "inductor2", {"turns": "1.5", "w": "4", "s": "2.5", "d_out": "55"}, ("A1", "A2")),
             ("Lom", "inductor2", {"turns": "1.5", "w": "5", "s": "2.5", "d_out": "75"}, ("B1", "B2"))]
    coupon = build_coupon(bins, work, "PA_C_EMX", items)
    ext = run_rf_extract(bins, work, coupon)
    blocks = ext["blocks"]
    rs = bins["rustspice"]
    body = pa.deck_body(pa.NOMINAL)
    y, v = _pa_c_repl(blocks, False), _pa_c_repl(blocks, True)
    sp = pa.simulate(rs, threads, "pa_c_postem_sp", substitute(pa.deck(body, ".sp lin 179 1G 90G 1"), y), "sp")
    i = sp["frequencies"].index(F0_GHZ * 1e9)
    sp28 = sp_two_port_metrics(sp["s_matrices"][i])
    k, f = min(zip(sp["rollett_k"], sp["frequencies"]))
    sp28.update(min_k_1_90g=k, min_k_freq_ghz=f / 1e9)
    pin = 0
    hb_y = pa.simulate(rs, threads, "pa_c_postem_hb_0", substitute(pa.deck(body, pa.HB, pin), y), "hb")
    hb_v = pa.simulate(rs, threads, "pa_c_postem_hb_vf_0", substitute(pa.deck(body, pa.HB, pin), v), "hb")
    pss = pa.simulate(rs, threads, "pa_c_postem_pss_0",
                      substitute(pa.deck(body, ".pss fund=28G tstab=15n maxiter=40", pin), v), "pss")
    require(pss["solver_mode"] == "shooting", "Expected shooting PSS on the post-EM deck")
    sch_hb = json.loads(Path("pa_c_hb_0.json").read_text())
    rows = {"schematic_hb": _hb_row(pa, sch_hb), "post_em_hb_touchstone": _hb_row(pa, hb_y),
            "post_em_hb_vf": _hb_row(pa, hb_v), "post_em_pss_vf": _hb_row(pa, pss)}
    # Attribution: the lumped schematic with the EM L and R of Lc and Lom at 28 GHz.
    em = {k: stage4["blocks"][k]["at_ghz"]["28"] for k in ("Lc", "Lom")}
    lumped = dict(pa.NOMINAL, Lc=em["Lc"]["l_ph"] * 1e-12, Lom=em["Lom"]["l_ph"] * 1e-12)
    hb_l = pa.simulate(rs, threads, "pa_c_postem_lumped_hb_0",
                       substitute(pa.deck(pa.deck_body(lumped), pa.HB, pin),
                                  {"Rlc": f"Rlc c1_i c1 {em['Lc']['r_ohm']:.6g}"}), "hb")
    rows["lumped_em_equivalent_hb"] = _hb_row(pa, hb_l)
    hb_y4 = pa.simulate(rs, threads, "pa_c_postem_hb_4", substitute(pa.deck(body, pa.HB, 4), y), "hb")
    at4 = {"schematic_hb": _hb_row(pa, json.loads(Path("pa_c_hb_4.json").read_text())),
           "post_em_hb_touchstone": _hb_row(pa, hb_y4)}
    at4["post_em_minus_schematic"] = {
        "pout_db": at4["post_em_hb_touchstone"]["pout_dbm"] - at4["schematic_hb"]["pout_dbm"],
        "pae_pp": at4["post_em_hb_touchstone"]["pae_pct"] - at4["schematic_hb"]["pae_pct"]}

    post_hb = rows["post_em_hb_touchstone"]

    def delta(a, b):
        return {"delta_pout_db": abs(rows[a]["pout_dbm"] - rows[b]["pout_dbm"]),
                "delta_pae_pp": abs(rows[a]["pae_pct"] - rows[b]["pae_pct"])}

    traps = {k: stage4["blocks"][k]["notch"] | {"s21_db_at": {f: stage4["blocks"][k]["at_ghz"][f]["s21_db"]
                                                               for f in ("28", "56", "84")}}
             for k in ("STUB_2F0", "STUB_3F0")}
    return {
        "coupon": {"top": coupon["top"], "layout": _rel(coupon["layout"]), "sheet": _rel(coupon["sheet"]),
                   "masters": dict(zip(coupon["instances"], coupon["masters"])),
                   "edge_gap_um": COUPON_GAP_UM, "origins_dbu": coupon["origins_dbu"]},
        "rf_extract": ext["modes"], "crosstalk_28ghz": ext["crosstalk_28ghz"],
        "extracted_blocks": {k: {"master": b["master"], "touchstone": _rel(b["s2p"]), "vf_macro": _rel(b["vf"])}
                             for k, b in blocks.items()},
        "post_em_deck": {"Lc": "YLc vcc c1 0 (replaces ideal Lc and its 0.8 ohm Rlc)", "Lom": "YLom out1 rfout 0",
                         "touchstone_above_84ghz": ("RustSpice holds Y(84 GHz) for harmonics 4-9 of the HB "
                                                    "(nharm=9); the VF macro extrapolates its rational fit"),
                         "class_f_traps": ("STUB_2F0 / STUB_3F0 kept as the ideal lumped L2-C2 / L3-C3 traps. "
                                           "The GCPW stubs are 2-port through-line structures, not port-"
                                           "equivalent to the shunt and series lumped traps; their EM notch "
                                           "positions are reported below."),
                         "stub_em": traps},
        "sp_28ghz": {"schematic": stage2["sp_28ghz"], "post_em": sp28,
                     "delta_s21_db": sp28["s21_db"] - stage2["sp_28ghz"]["s21_db"],
                     "delta_s11_db": sp28["s11_db"] - stage2["sp_28ghz"]["s11_db"]},
        "large_signal_0dbm": {"pin_dbm": pin, "hb_nharm": 9, **rows,
                              "post_em_hb_touchstone_vs_pss_vf": delta("post_em_hb_touchstone", "post_em_pss_vf"),
                              "post_em_hb_vf_vs_pss_vf": delta("post_em_hb_vf", "post_em_pss_vf"),
                              "post_em_hb_touchstone_vs_hb_vf": delta("post_em_hb_touchstone", "post_em_hb_vf"),
                              "post_em_minus_schematic_hb": {
                                  "pout_db": post_hb["pout_dbm"] - rows["schematic_hb"]["pout_dbm"],
                                  "pae_pp": post_hb["pae_pct"] - rows["schematic_hb"]["pae_pct"]},
                              "lumped_em_equivalent": {
                                  "Lc_ph": em["Lc"]["l_ph"], "Rlc_ohm": em["Lc"]["r_ohm"], "Lom_ph": em["Lom"]["l_ph"],
                                  "note": ("The 0 dBm drive sits on the gain-expansion knee of this low-bias stage. "
                                           "The lumped deck with the EM 28 GHz L and R reproduces most of the "
                                           "post-EM drop, so it is the Lc detune (+26% L, 2.9x ESR), not a "
                                           "Touchstone artifact.")}},
        "large_signal_4dbm": at4,
        "ngspice_vf_transient": vf_tran_parity(bins, work, "pa_c_Lc", blocks["Lc"], run_ngspice),
        "_blocks": blocks,
    }


def run_stage6_post_em_pa_c(bins: dict[str, Path | None], threads: int, pa: Any, stage5_blocks: dict[str, Any],
                            layout: Path, top: str) -> dict[str, Any]:
    work = _clean(Path("stage6_post_em"))
    y = _pa_c_repl(stage5_blocks, False)
    # Lc and Lom are now fixed EM blocks. Lim (input match, still lumped here) stays tunable.
    params = [("Vb1", .64, .79, .014), ("Cim", 300e-15, 950e-15, 100e-15), ("Rstab", 1., 15., 3.),
              ("Lim", 60e-12, 160e-12, 20e-12), ("Cout", 600e-15, 1.25e-12, 100e-15),
              ("Com", 80e-15, 250e-15, 18e-15)]
    variables, param_map, template = [], {}, dict(pa.NOMINAL)
    for ref, lo, hi, scale in params:
        name, key = ref.lower(), pa.PARTS[ref[0]][1]
        variables.append(dict(name=name, initial=pa.NOMINAL[ref], lower=lo, upper=hi, scale=scale,
                              bindings=[dict(kind="schematic_param", refdes=ref, key=key)]))
        param_map[name] = [{"param": f"{ref}.{key}"}]
        template[ref] = "{{" + name + "}}"
    sp_analysis = ".sp lin 1 28G 28G 0"
    hb_tpl, sp_tpl = work / "pa_c_postem_hb.tpl.sp", work / "pa_c_postem_sp.tpl.sp"
    hb_tpl.write_text(substitute(pa.deck(pa.deck_body(template), pa.HB, 4), y))
    sp_tpl.write_text(substitute(pa.deck(pa.deck_body(template), sp_analysis), y))
    rev = cli("inspect", pa.SHEET)["rev"]
    spec = {
        "schema": "rusteda.rf-opt.v1", "design": pa.NAME + "_post_em", "schematic_base_rev": rev,
        "config": {"max_outer_iters": 6, "max_inner_iters": 10, "grad_tol": .02, "constraint_tol": .02,
                   "initial_rho": 6., "max_line_search": 8},
        "variables": variables,
        "native_spice": {
            "hb_deck_template": str(hb_tpl.resolve()), "sp_deck_template": str(sp_tpl.resolve()),
            "sp_freq_hz": F0_GHZ * 1e9, "threads": threads, "hb_gmres_threshold": 8000,
            "param_map": param_map, "hb_peaks": ["Xq1.vce"],
            "objectives": [{"source": "hb", "metric": "pae_pct", "sense": "maximize", "weight": .03},
                           {"source": "hb", "metric": "pout_dbm", "sense": "maximize", "weight": .1}],
            "constraints": [{"source": "sp", "metric": "rollett_k", "op": "ge", "limit": 1.11, "scale": .3},
                            {"source": "sp", "metric": "s11_db", "op": "le", "limit": -10.1, "scale": 4.},
                            {"source": "hb", "metric": "vce_pk:Xq1", "op": "le", "limit": 4.4, "scale": .4}],
        },
    }
    rec, batch = run_rf_opt(bins, work / "opt_post_em", spec)
    res = rec["result"]
    schematic_dry_run(pa.SHEET, rev, batch, len(params))
    evals = work / "opt_post_em" / "evals"
    sp0 = json.loads((evals / "eval_0001_sp.json").read_text())
    hb0 = json.loads((evals / "eval_0001_hb.json").read_text())
    require(sp0["metric_adjoints"] and res["evaluations"] > 1, "Missing post-EM PA-C adjoint evaluations")
    recovered = {ref: x for (ref, *_), x in zip(params, res["x"], strict=True)}
    body = pa.deck_body({**pa.NOMINAL, **recovered})
    rs = bins["rustspice"]
    sp1 = pa.simulate(rs, threads, "pa_c_postem_opt_sp", substitute(pa.deck(body, sp_analysis), y), "sp")
    hb1 = pa.simulate(rs, threads, "pa_c_postem_opt_hb", substitute(pa.deck(body, pa.HB, 4), y), "hb")

    def metrics(sp, hb):
        return {**sp_two_port_metrics(sp["s_matrices"][0]), "pout_dbm": hb["summary"]["pout_dbm"],
                "pae_pct": hb["summary"]["pae_pct"], "vce_pk_v": pa.collector_peak(hb)}

    before, after = metrics(sp0, hb0), metrics(sp1, hb1)
    jac = pcell_jacobian(bins, work, layout, top, "Lom", pa.NOMINAL["Lom"] * 1e9)
    lay = layout_edit_dry_run(bins, work, layout, top, "Lom", jac["proposed_d_out_um"])
    return {"deck": "post-EM PA-C with extracted YLc and YLom Touchstone blocks", "pin_dbm": 4,
            "tuned": [p[0] for p in params], "status": rec["status"], "reason": res["reason"],
            "evaluations": res["evaluations"], "max_violation": res["max_violation"],
            "before_post_em": before, "after_post_em": after, "recovered_params": recovered,
            "params_at_bounds": _at_bounds(recovered, {ref: (lo, hi) for ref, lo, hi, _ in params}),
            "meets_limits": after["rollett_k"] >= 1.1 and after["s11_db"] <= -10 and after["vce_pk_v"] <= 4.4,
            "schematic_batch": {"schema": "rustschem.edit.v1", "base_rev": rev, "dry_run_ok": True,
                                "ops": len(params)},
            "pcell_jacobian": jac, "layout_batch": lay}


# ---------------------------------------------------------------------------
# PA-D (Doherty)
# ---------------------------------------------------------------------------

def _pa_d_repl(blocks: dict[str, Any], vb2: Any = None) -> dict[str, str | None]:
    # The PA-D layout uses one shared master for Lcm and Lcp, so both arms use its extracted block.
    lcm = blocks["Lcm"]["s2p"]
    repl: dict[str, str | None] = {"Lcm": f'YLcm vcc c2m 0 file="{lcm}"', "Lcp": f'YLcp vcc c2p 0 file="{lcm}"'}
    if vb2 is not None:
        repl["Vb2"] = f"Vb2 vb2 0 dc {vb2}"
    return repl


def _pa_d_sweep(pa: Any, rs: Path, threads: int, stem: str, p: dict[str, Any],
                repl: dict[str, str | None]) -> dict[str, Any]:
    text = substitute(pa.deck(p, ".param PIN=0\n" + pa.HB + "\n.step param PIN -10 10 1", "{PIN}"), repl)
    return pa.summarize_sweep(pa.simulate(rs, threads, stem, text, "sweep")["points"], stem)


def run_stage5_pa_d(bins: dict[str, Path | None], threads: int, run_ngspice: bool, pa: Any,
                    stage2: dict[str, Any]) -> dict[str, Any]:
    work = _clean(Path("stage5_rf_extract"))
    # Lcp is +2 um only inside the coupon: RustRCX --cut needs distinct masters per EM region.
    items = [("Lcm", "inductor2", {"turns": "1.5", "w": "6", "s": "5", "d_out": "110"}, ("A1", "A2")),
             ("Lcp", "inductor2", {"turns": "1.5", "w": "6", "s": "5", "d_out": "112"}, ("B1", "B2"))]
    coupon = build_coupon(bins, work, "PA_D_EMX", items)
    ext = run_rf_extract(bins, work, coupon)
    blocks = ext["blocks"]
    rs = bins["rustspice"]
    y = _pa_d_repl(blocks)
    sp = pa.simulate(rs, threads, "pa_d_postem_sp", substitute(pa.deck(pa.NOMINAL, ".sp lin 119 1G 60G 1"), y), "sp")
    i = sp["frequencies"].index(F0_GHZ * 1e9)
    sp28 = sp_two_port_metrics(sp["s_matrices"][i])
    k, f = min(zip(sp["rollett_k"], sp["frequencies"]))
    sp28.update(min_k_1_60g=k, min_k_freq_ghz=f / 1e9)
    sweep = _pa_d_sweep(pa, rs, threads, "pa_d_postem_sweep", pa.NOMINAL, y)
    sch = stage2["sweep"]
    keys = ("psat_dbm", "pae_peak_pct", "pae_6db_obo_pct", "pout_6db_obo_dbm", "de_peak_pct", "soa_errors")
    lcp = at_ghz(parse_snp(blocks["Lcp"]["s2p"], 2), F0_GHZ)
    lcm = at_ghz(parse_snp(blocks["Lcm"]["s2p"], 2), F0_GHZ)
    return {
        "coupon": {"top": coupon["top"], "layout": _rel(coupon["layout"]), "sheet": _rel(coupon["sheet"]),
                   "masters": dict(zip(coupon["instances"], coupon["masters"])),
                   "edge_gap_um": COUPON_GAP_UM, "origins_dbu": coupon["origins_dbu"],
                   "note": ("Coupon Lcp uses d_out=112 um only to give RustRCX --cut a distinct master and a "
                            "coupled-mode aggressor. The PA-D layout's Lcm and Lcp share the d_out=110 um master, "
                            "so YLcm and YLcp both use the extracted d_out=110 um block.")},
        "rf_extract": ext["modes"], "crosstalk_28ghz": ext["crosstalk_28ghz"],
        "extracted_blocks": {k: {"master": b["master"], "touchstone": _rel(b["s2p"]), "vf_macro": _rel(b["vf"]),
                                 "l_dd_28ghz_ph": two_port_metrics(lcm if k == "Lcm" else lcp, F0_GHZ)["l_ph"],
                                 "q_28ghz": two_port_metrics(lcm if k == "Lcm" else lcp, F0_GHZ)["q"]}
                             for k, b in blocks.items()},
        "post_em_deck": {"Lcm": "YLcm vcc c2m 0 (d_out=110 um block)", "Lcp": "YLcp vcc c2p 0 (same block)",
                         "hybrid_and_inverter": ("Hyb and Tinv stay ideal in this deck; their EM S-parameters "
                                                 "and the stitched 4x300 um inverter are reported in Stage 4"),
                         "hb_gmres_threshold": pa.DIRECT_THRESHOLD},
        "sp_28ghz": {"schematic": stage2["sp_28ghz"], "post_em": sp28,
                     "delta_s21_db": sp28["s21_db"] - stage2["sp_28ghz"]["s21_db"]},
        "power_sweep": {"schematic": {k: sch[k] for k in keys}, "post_em": {k: sweep[k] for k in keys},
                        "post_em_full": sweep,
                        "delta": {k: sweep[k] - sch[k] for k in keys if k != "soa_errors"}},
        "ngspice_vf_transient": vf_tran_parity(bins, work, "pa_d_Lcm", blocks["Lcm"], run_ngspice),
        "_blocks": blocks,
    }


def run_stage6_post_em_pa_d(bins: dict[str, Path | None], threads: int, pa: Any, stage5: dict[str, Any],
                            layout: Path, top: str) -> dict[str, Any]:
    work = _clean(Path("stage6_post_em"))
    blocks = stage5["_blocks"]
    post = stage5["power_sweep"]["post_em_full"]
    pin = post["pin_6db_obo_dbm"]
    variables, param_map = [], {}
    for name, ref, lo, hi, scale, x0 in (("vbm", "Vbm", .74, .80, .02, pa.NOMINAL["vbm"]),
                                         ("vbp", "Vbp", .45, .62, .045, pa.NOMINAL["vbp"]),
                                         ("vb2", "Vb2", 1.7, 1.9, .05, 1.80)):
        variables.append(dict(name=name, initial=x0, lower=lo, upper=hi, scale=scale,
                              bindings=[dict(kind="schematic_param", refdes=ref, key="dc")]))
        param_map[name] = [{"param": f"{ref}.dc"}]
    template = dict(pa.NOMINAL, vbm="{{vbm}}", vbp="{{vbp}}")
    tpl_repl = _pa_d_repl(blocks, "{{vb2}}")
    sp_analysis = ".sp lin 1 28G 28G 0"
    hb_tpl, sp_tpl = work / "pa_d_postem_hb.tpl.sp", work / "pa_d_postem_sp.tpl.sp"
    hb_tpl.write_text(substitute(pa.deck(template, pa.HB, pin), tpl_repl))
    sp_tpl.write_text(substitute(pa.deck(template, sp_analysis), tpl_repl))
    rev = cli("inspect", pa.SHEET)["rev"]
    sp_post = stage5["sp_28ghz"]["post_em"]
    spec = {
        "schema": "rusteda.rf-opt.v1", "design": pa.NAME + "_post_em", "schematic_base_rev": rev,
        "config": {"max_outer_iters": 4, "max_inner_iters": 8, "grad_tol": .02, "constraint_tol": .02,
                   "initial_rho": 6., "max_line_search": 8},
        "variables": variables,
        "native_spice": {
            "hb_deck_template": str(hb_tpl.resolve()), "sp_deck_template": str(sp_tpl.resolve()),
            "sp_freq_hz": F0_GHZ * 1e9, "threads": threads, "hb_gmres_threshold": pa.DIRECT_THRESHOLD,
            "param_map": param_map,
            "objectives": [{"source": "hb", "metric": "pae_pct", "sense": "maximize", "weight": .1},
                           {"source": "sp", "metric": "s21_db", "sense": "maximize", "weight": .025}],
            "constraints": [{"source": "sp", "metric": "rollett_k", "op": "ge", "limit": 1.1, "scale": .5},
                            {"source": "sp", "metric": "s21_db", "op": "ge",
                             "limit": round(min(6.8, sp_post["s21_db"] - .2), 3), "scale": 2.},
                            {"source": "hb", "metric": "pout_dbm", "op": "ge",
                             "limit": post["pout_6db_obo_dbm"], "scale": 1.}],
        },
    }
    rec, batch = run_rf_opt(bins, work / "opt_post_em", spec)
    res = rec["result"]
    schematic_dry_run(pa.SHEET, rev, batch, 3)
    evals = work / "opt_post_em" / "evals"
    hb0 = json.loads((evals / "eval_0001_hb.json").read_text())
    require(hb0["solver_mode"] == "direct" and res["evaluations"] > 1, "Missing direct post-EM PA-D evaluations")
    recovered = {v["name"]: x for v, x in zip(variables, res["x"], strict=True)}
    rs = bins["rustspice"]
    p1 = dict(pa.NOMINAL, vbm=recovered["vbm"], vbp=recovered["vbp"])
    repl1 = _pa_d_repl(blocks, recovered["vb2"])
    sp1 = pa.simulate(rs, threads, "pa_d_postem_opt_sp", substitute(pa.deck(p1, sp_analysis), repl1), "sp")
    after = _pa_d_sweep(pa, rs, threads, "pa_d_postem_opt_sweep", p1, repl1)
    keys = ("psat_dbm", "pae_peak_pct", "pae_6db_obo_pct", "pout_6db_obo_dbm", "soa_errors")
    sp_before = stage5["sp_28ghz"]["post_em"]
    jac = pcell_jacobian(bins, work, layout, top, "Lcm", pa.NOMINAL["lc"] * 1e9)
    lay = layout_edit_dry_run(bins, work, layout, top, "Lcm", jac["proposed_d_out_um"])
    return {"deck": "post-EM PA-D with extracted YLcm and YLcp Touchstone blocks",
            "fixed_pin_dbm": pin, "tuned": ["Vbm", "Vbp", "Vb2"], "status": rec["status"],
            "reason": res["reason"], "evaluations": res["evaluations"], "max_violation": res["max_violation"],
            "before_post_em": {"s21_db": sp_before["s21_db"], "rollett_k": sp_before["rollett_k"],
                               **{k: post[k] for k in keys}},
            "after_post_em": {**{k: v for k, v in sp_two_port_metrics(sp1["s_matrices"][0]).items()
                                 if k in ("s21_db", "s11_db", "rollett_k")}, **{k: after[k] for k in keys}},
            "delta_pae_6db_obo_pp": after["pae_6db_obo_pct"] - post["pae_6db_obo_pct"],
            "recovered_params": recovered,
            "params_at_bounds": _at_bounds(recovered, {v["name"]: (v["lower"], v["upper"]) for v in variables}),
            "schematic_batch": {"schema": "rustschem.edit.v1", "base_rev": rev, "dry_run_ok": True, "ops": 3},
            "pcell_jacobian": jac, "layout_batch": lay}


def _at_bounds(recovered: dict[str, float], bounds: dict[str, tuple[float, float]]) -> dict[str, str]:
    """Name each recovered parameter that ended within 0.1% of span of a box bound."""
    out = {}
    for name, x in recovered.items():
        lo, hi = bounds[name]
        tol = 1e-3 * (hi - lo)
        if x <= lo + tol:
            out[name] = "lower"
        elif x >= hi - tol:
            out[name] = "upper"
    return out


def has_machine_paths(path: Path) -> bool:
    """True when a written receipt still carries an absolute home or user directory."""
    text = Path(path).read_text(encoding="utf-8")
    return str(Path.home()) in text or re.search(r"/(?:Users|home)/", text) is not None
