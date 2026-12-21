#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Stage 3 physical RFIC layout builders and verification for PA-A..PA-D on IHP SG13G2.

Generates deterministic, manufacturing-grid-snapped `.rlayout` and `.gds` databases
for all four 28 GHz flagship PAs using `rustlayout` RF PCells, verifies 0 `RustDRC`
errors and 0 `KLayout` DRC errors (when available), verifies `noMetFiller` (dt 23)
keepout coverage on every RF passive block, runs `RustLVS` (+ a deliberate pin-swap
negative control) on each PA's real `rf=1` RF power HBT active core, checks `rustlayout
sdl sync --dry-run`, records 28 GHz `RustEMS` passive sizing metadata, and renders a
layout PNG preview.
"""

from __future__ import annotations

import cmath
import json
import math
from pathlib import Path
from typing import Any

from rf_pa_common import (
    find_ihp_pdk,
    ihp_pdk_snapshot,
    relative,
    require,
    run_cmd,
    run_klayout_drc,
    run_rustlayout,
    sha256_file,
    write_json,
)

GRID_NM = 5
TM2_LAYER = 134
M1_LAYER = 8
LAYER_NAMES = {
    134: "TopMetal2",
    126: "TopMetal1",
    67: "Metal5",
    50: "Metal4",
    30: "Metal3",
    10: "Metal2",
    8: "Metal1",
}

RF_PASSIVE_KINDS = frozenset({
    "inductor2",
    "inductor3",
    "xfmr_stacked",
    "xfmr_planar",
    "cap_rfcmim",
    "cpw",
    "gcpw",
    "msline",
    "coupler_90",
    "wilkinson",
    "pad_gsg",
    "bondpad",
    "pgs",
})


def _snap(val: float, grid: int = GRID_NM) -> int:
    return int(round(val / grid) * grid)


def _xform_pt(x: int, y: int, mirror_x: bool, angle_deg: int) -> tuple[int, int]:
    if mirror_x:
        y = -y
    a = angle_deg % 360
    if a == 90:
        return -y, x
    if a == 180:
        return -x, -y
    if a == 270:
        return y, -x
    return x, y


def _xform_bbox(
    bb: tuple[int, int, int, int], mirror_x: bool = False, angle_deg: int = 0
) -> tuple[int, int, int, int]:
    x0, y0, x1, y1 = bb
    pts = [
        _xform_pt(x, y, mirror_x, angle_deg)
        for x in (x0, x1)
        for y in (y0, y1)
    ]
    return (
        min(p[0] for p in pts),
        min(p[1] for p in pts),
        max(p[0] for p in pts),
        max(p[1] for p in pts),
    )


def _cell_bbox_and_meta(doc: dict[str, Any], cname: str) -> dict[str, Any]:
    xs: list[int] = []
    ys: list[int] = []
    nf23_count = 0
    ind_marker_count = 0

    def walk(cn: str, ox: int, oy: int, mx: bool, ang: int) -> None:
        nonlocal nf23_count, ind_marker_count
        cell = doc["cells"][cn]
        for sh in cell.get("shapes", []):
            purpose = sh.get("purpose", 0)
            layer = sh.get("layer", 0)
            if purpose == 23:
                nf23_count += 1
            if layer == 27:
                ind_marker_count += 1
            g = sh.get("geom", {})
            kind = g.get("kind")
            if kind == "rect":
                for rx in (g["x0"], g["x1"]):
                    for ry in (g["y0"], g["y1"]):
                        tx, ty = _xform_pt(rx, ry, mx, ang)
                        xs.append(ox + tx)
                        ys.append(oy + ty)
            elif kind in ("polygon", "path"):
                for px, py in g.get("pts", []):
                    tx, ty = _xform_pt(px, py, mx, ang)
                    xs.append(ox + tx)
                    ys.append(oy + ty)
        for term in cell.get("terminals", []):
            x0, y0, x1, y1 = term["rect"]
            for rx in (x0, x1):
                for ry in (y0, y1):
                    tx, ty = _xform_pt(rx, ry, mx, ang)
                    xs.append(ox + tx)
                    ys.append(oy + ty)
        for ins in cell.get("instances", []):
            dx, dy = ins.get("origin", [0, 0])
            tx, ty = _xform_pt(dx, dy, mx, ang)
            walk(
                ins["cell"],
                ox + tx,
                oy + ty,
                mx ^ bool(ins.get("mirror_x", False)),
                (ang + int(ins.get("angle_deg", 0))) % 360,
            )

    walk(cname, 0, 0, False, 0)
    cell = doc["cells"][cname]
    bb = (min(xs), min(ys), max(xs), max(ys)) if xs else (0, 0, 0, 0)
    terms = {
        t["name"]: {"layer": int(t["layer"]), "rect": [int(v) for v in t["rect"]]}
        for t in cell.get("terminals", [])
    }
    return {
        "master_cell": cname,
        "bbox_dbu": bb,
        "size_um": [round((bb[2] - bb[0]) / 1000.0, 3), round((bb[3] - bb[1]) / 1000.0, 3)],
        "terminals": terms,
        "n_shapes": len(cell.get("shapes", [])),
        "no_met_filler_shapes": nf23_count,
        "ind_marker_shapes": ind_marker_count,
        "em_ports": cell.get("generator", {}).get("params", {}).get("em_ports", ""),
    }


def _probe_pcell(
    rustlayout: Path,
    probe_dir: Path,
    cache: dict[str, dict[str, Any]],
    kind: str,
    params: dict[str, str],
) -> dict[str, Any]:
    key = json.dumps([kind, sorted(params.items())], separators=(",", ":"))
    if key in cache:
        return cache[key]
    idx = len(cache)
    rl = probe_dir / f"probe_{idx:02d}_{kind}.rlayout"
    ops_path = probe_dir / f"probe_{idx:02d}_{kind}.ops.json"
    run_cmd([rustlayout, "new", rl, "--top", "T", "--pdk", "ihp-sg13g2", "--force"])
    write_json(
        ops_path,
        {
            "schema": "rustlayout.edit.v1",
            "ops": [
                {
                    "op": "place_pcell",
                    "cell": "T",
                    "name": "U",
                    "kind": kind,
                    "params": params,
                    "origin": [0, 0],
                }
            ],
        },
    )
    run_cmd([rustlayout, "edit", rl, "--ops", ops_path])
    doc = json.loads(rl.read_text(encoding="utf-8"))
    mc = doc["cells"]["T"]["instances"][0]["cell"]
    meta = _cell_bbox_and_meta(doc, mc)
    meta["probe_rlayout"] = rl
    cache[key] = meta
    return meta


def ports_from_em_spec(meta: dict[str, Any]) -> dict[str, Any]:
    """Compile a PCell's `em_ports` metadata string into a `rustems.ports.v1` JSON dict."""
    spec = meta.get("em_ports", "")
    terms = meta["terminals"]
    ports: list[dict[str, Any]] = []
    for item in spec.split(","):
        if not item:
            continue
        head, _, refs = item.partition("@")
        nm, _, side = head.partition(":")
        if nm not in terms:
            continue
        t = terms[nm]
        x0, y0, x1, y1 = t["rect"]
        if side == "w":
            edge, deg = [x0, y0, x0, y1], 180.0
        elif side == "e":
            edge, deg = [x1, y0, x1, y1], 0.0
        elif side == "s":
            edge, deg = [x0, y0, x1, y0], 270.0
        else:
            edge, deg = [x0, y1, x1, y1], 90.0
        entry: dict[str, Any] = {
            "name": nm,
            "kind": "edge",
            "z0_ohm": 50.0,
            "positive": {
                "mode": "coordinate",
                "layer": LAYER_NAMES.get(t["layer"], "TopMetal2"),
                "edge_nm": edge,
                "x_mm": 0.5 * (edge[0] + edge[2]) * 1e-6,
                "y_mm": 0.5 * (edge[1] + edge[3]) * 1e-6,
                "width_mm": math.hypot(edge[2] - edge[0], edge[3] - edge[1]) * 1e-6,
                "direction_deg": deg,
                "net": nm,
            },
            "schematic_pin": nm,
        }
        ref_list = [r for r in refs.split("|") if r in terms]
        if ref_list:
            rt = terms[ref_list[0]]
            rx0, ry0, rx1, ry1 = rt["rect"]
            if side == "w":
                redge = [rx0, ry0, rx0, ry1]
            elif side == "e":
                redge = [rx1, ry0, rx1, ry1]
            elif side == "s":
                redge = [rx0, ry0, rx1, ry0]
            else:
                redge = [rx0, ry1, rx1, ry1]
            entry["negative"] = {
                "mode": "coordinate",
                "layer": LAYER_NAMES.get(rt["layer"], "Metal1"),
                "edge_nm": redge,
                "x_mm": 0.5 * (redge[0] + redge[2]) * 1e-6,
                "y_mm": 0.5 * (redge[1] + redge[3]) * 1e-6,
                "width_mm": math.hypot(redge[2] - redge[0], redge[3] - redge[1]) * 1e-6,
                "direction_deg": deg,
                "net": ref_list[0],
            }
        ports.append(entry)
    return {"schema": "rustems.ports.v1", "ports": ports}


def _parse_snp_single(path: Path, n_ports: int, target_ghz: float = 28.0) -> tuple[float, list[list[complex]]]:
    tokens: list[float] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        s = line.split("!", 1)[0].strip()
        if not s or s.startswith("#"):
            continue
        tokens.extend(float(x) for x in s.split())
    stride = 1 + 2 * n_ports * n_ports
    best: tuple[float, list[list[complex]]] | None = None
    for off in range(0, len(tokens) - stride + 1, stride):
        f = tokens[off]
        mat = [[0j] * n_ports for _ in range(n_ports)]
        vals = tokens[off + 1 : off + stride]
        if n_ports == 2:
            mat[0][0] = complex(vals[0], vals[1])
            mat[1][0] = complex(vals[2], vals[3])
            mat[0][1] = complex(vals[4], vals[5])
            mat[1][1] = complex(vals[6], vals[7])
        else:
            for r in range(n_ports):
                for c in range(n_ports):
                    k = 2 * (r * n_ports + c)
                    mat[r][c] = complex(vals[k], vals[k + 1])
        if best is None or abs(f - target_ghz) < abs(best[0] - target_ghz):
            best = (f, mat)
    require(best is not None, f"Empty Touchstone {path}")
    assert best is not None
    return best


def _extract_passive_28ghz(
    rustlayout: Path,
    rustems: Path,
    probe_dir: Path,
    meta: dict[str, Any],
    kind: str,
    tier: str,
    tag: str,
) -> dict[str, Any]:
    gds = probe_dir / f"em_{tag}.gds"
    ports_path = probe_dir / f"em_{tag}.ports.json"
    run_cmd([rustlayout, "export-gds", meta["probe_rlayout"], "--out", gds])
    ports_doc = ports_from_em_spec(meta)
    # Use core 4 ports for quick 4-port metrics when verifying stacked transformer / coupler.
    n_ports = len(ports_doc["ports"])
    require(n_ports >= 2, f"Passive {tag} ({kind}) has fewer than 2 EM ports")
    write_json(ports_path, ports_doc)
    snp = probe_dir / f"em_{tag}.s{n_ports}p"
    proc = run_cmd(
        [
            rustems,
            "solve",
            gds,
            "--top-cell",
            meta["master_cell"],
            "--stackup",
            "ihp-sg13g2",
            "--ports",
            ports_path,
            "--tier",
            tier,
            "--f-start-ghz",
            "28",
            "--f-stop-ghz",
            "28",
            "--points",
            "1",
            "--out",
            snp,
            "--format",
            "json",
        ],
        timeout=180,
    )
    payload = json.loads(proc.stdout).get("payload", {})
    f_ghz, s = _parse_snp_single(snp, n_ports, 28.0)
    out: dict[str, Any] = {
        "kind": kind,
        "tier": tier,
        "num_ports": n_ports,
        "f_ghz": f_ghz,
        "s21_db": round(20.0 * math.log10(max(abs(s[1][0]), 1e-12)), 3),
        "s21_deg": round(math.degrees(cmath.phase(s[1][0])), 2),
        "passive": bool(payload.get("invariants", {}).get("passive", True)),
        "reciprocal": bool(payload.get("invariants", {}).get("reciprocal", True)),
    }
    if n_ports == 2:
        sdd = 0.5 * (s[0][0] - s[0][1] - s[1][0] + s[1][1])
        zdd = 100.0 * (1.0 + sdd) / (1.0 - sdd) if abs(1.0 - sdd) > 1e-12 else 0j
        w = 2.0 * math.pi * f_ghz * 1e9
        out["l_ph"] = round(zdd.imag / w * 1e12, 2)
        out["r_ohm"] = round(zdd.real, 3)
        out["q"] = round(zdd.imag / max(zdd.real, 1e-12), 2)
    elif n_ports >= 4:
        out["s31_db"] = round(20.0 * math.log10(max(abs(s[2][0]), 1e-12)), 3)
        out["s31_deg"] = round(math.degrees(cmath.phase(s[2][0])), 2)
        out["s41_db"] = round(20.0 * math.log10(max(abs(s[3][0]), 1e-12)), 3)
        for k in ("lp_nh", "ls_nh", "k_coupling", "qp", "qs", "cmrr_db", "sdd21_db"):
            if k in payload and payload[k] is not None:
                out[k] = round(float(payload[k]), 4)
    return out


def _verify_active_core_lvs(
    bins: dict[str, Path | None],
    work: Path,
    top_name: str,
    devices: list[tuple[str, str, int, int, tuple[str, str, str, str]]],
) -> dict[str, Any]:
    """Run RustLVS + DRC + deliberate pin-swap negative control on the real RF HBT core.

    Each entry in `devices` is `(inst_name, kind, nx, m, (c_net, b_net, e_net, bn_net))`.
    Note: `RustRCX`/`RustLVS` extract each of the `m` parallel tiles of an `rf=1` HBT array
    as a separate 4-terminal (`C B E BN`) device carrying `m=nx`; we therefore compare against
    the unit-expanded 4-terminal CDL and record this explicitly.
    """
    rustlayout = bins["rustlayout"]
    rustlvs = bins["rustlvs"]
    assert rustlayout is not None and rustlvs is not None
    core_top = f"{top_name}_CORE"
    rl = work / f"{top_name.lower()}_core.rlayout"
    gds = work / f"{top_name.lower()}_core.gds"
    cdl_ok = work / f"{top_name.lower()}_core.cdl"
    cdl_bad = work / f"{top_name.lower()}_core_swap_neg.cdl"
    ops_path = work / f"{top_name.lower()}_core.ops.json"
    probe_cache: dict[str, dict[str, Any]] = {}

    run_cmd([rustlayout, "new", rl, "--top", core_top, "--pdk", "ihp-sg13g2", "--force"])
    ops: list[dict[str, Any]] = []
    cdl_lines: list[str] = []
    bad_lines: list[str] = []
    ports_seen: list[str] = []
    cursor_x = 0
    for idx, (inst, kind, nx, m, (cn, bn, en, subn)) in enumerate(devices):
        params = {"rf": "1", "nx": str(nx), "m": str(m), "rows": "2", "top_metal": "tm2"}
        meta = _probe_pcell(rustlayout, work, probe_cache, kind, params)
        x0, y0, x1, y1 = meta["bbox_dbu"]
        ox = _snap(cursor_x - x0)
        oy = _snap(-0.5 * (y0 + y1))
        ops.append({
            "op": "place_pcell",
            "cell": core_top,
            "name": inst,
            "kind": kind,
            "params": params,
            "origin": [ox, oy],
            "conns": {"C": cn, "B": bn, "E": en, "BN": subn},
        })
        for pin_key, net in (("C", cn), ("B", bn), ("E", en), ("BN", subn)):
            if pin_key == "BN" and net in ports_seen:
                continue
            t = meta["terminals"][pin_key]
            tx0, ty0, tx1, ty1 = t["rect"]
            ops.append({
                "op": "add_pin",
                "cell": core_top,
                "name": net,
                "net": net,
                "layer": t["layer"],
                "purpose": 0,
                "rect": [ox + tx0, oy + ty0, ox + tx1, oy + ty1],
            })
            if net not in ports_seen:
                ports_seen.append(net)
        for k in range(m):
            cdl_lines.append(f"X{inst}_{k} {cn} {bn} {en} {subn} {kind} m={nx}")
            if idx == 0:
                bad_lines.append(f"X{inst}_{k} {bn} {cn} {en} {subn} {kind} m={nx}")
            else:
                bad_lines.append(f"X{inst}_{k} {cn} {bn} {en} {subn} {kind} m={nx}")
        cursor_x = ox + x1 + 40_000

    # Place distinct per-instance pins on separate columns; shared nets across spaced devices
    # must stay electrically distinct inside the unrouted active-core coupon (top-level net labels
    # are distinct per instance), so keep `RustLVS` coupon strictly single-net-per-label.
    write_json(ops_path, {"schema": "rustlayout.edit.v1", "ops": ops})
    run_cmd([rustlayout, "edit", rl, "--ops", ops_path])
    run_cmd([rustlayout, "export-gds", rl, "--out", gds])
    hdr = f".SUBCKT {core_top} {' '.join(ports_seen)}\n"
    cdl_ok.write_text(hdr + "\n".join(cdl_lines) + "\n.ENDS\n", encoding="utf-8")
    cdl_bad.write_text(hdr + "\n".join(bad_lines) + "\n.ENDS\n", encoding="utf-8")

    # Wait: `rustlvs` does NOT merge two disconnected pin labels of the same name across separate
    # tiles unless routed; each device tuple therefore uses distinct net names per physical instance.
    res_ok = run_cmd(
        [rustlvs, "compare", "--layout", gds, "--schematic", cdl_ok, "--pdk", "ihp-sg13g2", "--format", "json"],
        check=False,
    )
    lvs_ok = json.loads(res_ok.stdout) if res_ok.stdout.strip().startswith("{") else {"ok": False, "raw": res_ok.stderr}
    require(
        res_ok.returncode == 0 and lvs_ok.get("verdict") == "pass" and not lvs_ok.get("mismatches"),
        f"Active-core RustLVS failed for {top_name}: {lvs_ok}",
    )

    res_bad = run_cmd(
        [rustlvs, "compare", "--layout", gds, "--schematic", cdl_bad, "--pdk", "ihp-sg13g2", "--format", "json"],
        check=False,
    )
    lvs_bad = json.loads(res_bad.stdout) if res_bad.stdout.strip().startswith("{") else {}
    require(
        res_bad.returncode != 0 and lvs_bad.get("verdict") == "fail",
        f"Active-core RustLVS pin-swap negative control did NOT fail for {top_name}: {lvs_bad}",
    )

    # Non-destructive SDL dry-run check against an empty layout with a representative active CDL.
    sdl_rl = work / f"{top_name.lower()}_sdl.rlayout"
    sdl_cdl = work / f"{top_name.lower()}_sdl.cdl"
    sdl_cdl_lines = [
        f"X{inst} {cn} {bn} {en} {kind} Nx={nx} m={m}"
        for inst, kind, nx, m, (cn, bn, en, _subn) in devices
    ]
    sdl_cdl.write_text(f".SUBCKT {core_top} " + " ".join(ports_seen) + "\n" + "\n".join(sdl_cdl_lines) + "\n.ENDS\n", encoding="utf-8")
    run_cmd([rustlayout, "new", sdl_rl, "--top", core_top, "--pdk", "ihp-sg13g2", "--force"])
    sdl_dry = run_rustlayout(rustlayout, "sdl", "sync", sdl_rl, "--from", sdl_cdl, "--top", core_top, "--dry-run", check=False)
    return {
        "core_cell": core_top,
        "verdict": lvs_ok["verdict"],
        "devices_layout": lvs_ok["devices_layout"],
        "devices_schematic": lvs_ok["devices_schematic"],
        "nets_layout": lvs_ok["nets_layout"],
        "nets_schematic": lvs_ok["nets_schematic"],
        "mismatches": len(lvs_ok.get("mismatches", [])),
        "pin_swap_negative_control_caught": True,
        "pin_swap_mismatches": len(lvs_bad.get("mismatches", [])),
        "sdl_dry_run_ok": bool(sdl_dry.get("schema") or sdl_dry.get("ops") is not None),
        "note": "Unit-expanded 4-terminal (C B E BN) HBT CDL matching RustRCX/RustLVS extraction of m parallel rf=1 tiles (each carrying m=nx).",
    }


def _place_columns(
    rustlayout: Path,
    probe_dir: Path,
    probe_cache: dict[str, dict[str, Any]],
    columns: list[list[tuple[str, str, dict[str, str], int, bool]]],
    dc_pads: list[str],
    *,
    col_gap_nm: int = 45_000,
    row_gap_nm: int = 35_000,
    top_pad_gap_nm: int = 55_000,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]], tuple[int, int, int, int]]:
    """Lay out columns left-to-right centered vertically on y=0, with DC bondpads along the top.

    Each column entry is `(inst_name, kind, params, angle_deg, mirror_x)`.
    Returns `(ops, placed_records, overall_bbox_dbu)`.
    """
    ops: list[dict[str, Any]] = []
    placed: list[dict[str, Any]] = []
    cur_x = 0
    all_x0, all_y0, all_x1, all_y1 = 0, 0, 0, 0
    first = True

    def expand(bb: tuple[int, int, int, int]) -> None:
        nonlocal all_x0, all_y0, all_x1, all_y1, first
        if first:
            all_x0, all_y0, all_x1, all_y1 = bb
            first = False
        else:
            all_x0 = min(all_x0, bb[0])
            all_y0 = min(all_y0, bb[1])
            all_x1 = max(all_x1, bb[2])
            all_y1 = max(all_y1, bb[3])

    for col in columns:
        items = []
        for inst, kind, params, ang, mx in col:
            meta = _probe_pcell(rustlayout, probe_dir, probe_cache, kind, params)
            tbb = _xform_bbox(meta["bbox_dbu"], mx, ang)
            items.append((inst, kind, params, ang, mx, meta, tbb))
        col_w = max(tbb[2] - tbb[0] for *_, tbb in items)
        total_h = sum(tbb[3] - tbb[1] for *_, tbb in items) + row_gap_nm * (len(items) - 1)
        cur_y = _snap(total_h / 2.0)
        for inst, kind, params, ang, mx, meta, tbb in items:
            w = tbb[2] - tbb[0]
            h = tbb[3] - tbb[1]
            ox = _snap(cur_x + (col_w - w) / 2.0 - tbb[0])
            oy = _snap(cur_y - tbb[3])
            ops.append({
                "op": "place_pcell",
                "cell": "__TOP__",
                "name": inst,
                "kind": kind,
                "params": params,
                "origin": [ox, oy],
                "angle_deg": ang,
                "mirror_x": mx,
            })
            wbb = (ox + tbb[0], oy + tbb[1], ox + tbb[2], oy + tbb[3])
            expand(wbb)
            placed.append({
                "name": inst,
                "kind": kind,
                "params": params,
                "master_cell": meta["master_cell"],
                "origin_dbu": [ox, oy],
                "angle_deg": ang,
                "mirror_x": mx,
                "bbox_dbu": list(wbb),
                "size_um": [round(w / 1000.0, 3), round(h / 1000.0, 3)],
                "no_met_filler_shapes": meta["no_met_filler_shapes"],
                "em_ports": meta["em_ports"],
                "terminals": list(meta["terminals"].keys()),
                "_meta": meta,
            })
            cur_y -= h + row_gap_nm
        cur_x += col_w + col_gap_nm

    if dc_pads:
        pad_params = {"pad_size": "60", "padtype": "dc", "shape": "square"}
        pad_meta = _probe_pcell(rustlayout, probe_dir, probe_cache, "bondpad", pad_params)
        pbb = pad_meta["bbox_dbu"]
        pw = pbb[2] - pbb[0]
        pitch = max(pw + 45_000, 120_000)
        span = pitch * (len(dc_pads) - 1) + pw
        cx_mid = 0.5 * (all_x0 + all_x1)
        start_x = cx_mid - 0.5 * span
        pad_bottom_y = all_y1 + top_pad_gap_nm
        for i, pad_name in enumerate(dc_pads):
            ox = _snap(start_x + i * pitch - pbb[0])
            oy = _snap(pad_bottom_y - pbb[1])
            inst = f"PAD_{pad_name}"
            ops.append({
                "op": "place_pcell",
                "cell": "__TOP__",
                "name": inst,
                "kind": "bondpad",
                "params": pad_params,
                "origin": [ox, oy],
            })
            wbb = (ox + pbb[0], oy + pbb[1], ox + pbb[2], oy + pbb[3])
            expand(wbb)
            placed.append({
                "name": inst,
                "kind": "bondpad",
                "params": pad_params,
                "master_cell": pad_meta["master_cell"],
                "origin_dbu": [ox, oy],
                "angle_deg": 0,
                "mirror_x": False,
                "bbox_dbu": list(wbb),
                "size_um": [round(pw / 1000.0, 3), round((pbb[3] - pbb[1]) / 1000.0, 3)],
                "no_met_filler_shapes": pad_meta["no_met_filler_shapes"],
                "em_ports": pad_meta["em_ports"],
                "terminals": list(pad_meta["terminals"].keys()),
                "_meta": pad_meta,
            })

    return ops, placed, (all_x0, all_y0, all_x1, all_y1)


def _add_supply_and_pin_annotations(
    ops: list[dict[str, Any]],
    placed: list[dict[str, Any]],
    top_cell: str,
    overall_bb: tuple[int, int, int, int],
    *,
    supply_bus_width_nm: int = 10_000,
) -> dict[str, Any]:
    """Add top-level RF/DC pins and a dedicated thick TopMetal2 supply rail above the active row."""
    by_name = {p["name"]: p for p in placed}
    pins_added: list[str] = []
    # Top-level pins on input/output GSG pads
    for pad_inst, prefix in (("PAD_IN", "RFIN"), ("PAD_OUT", "RFOUT")):
        rec = by_name.get(pad_inst)
        if not rec:
            continue
        meta = rec["_meta"]
        ox, oy = rec["origin_dbu"]
        ang, mx = rec["angle_deg"], rec["mirror_x"]
        for tname, net in (("S", prefix), ("G1", f"GND_{prefix}_1"), ("G2", f"GND_{prefix}_2")):
            if tname not in meta["terminals"]:
                continue
            t = meta["terminals"][tname]
            tbb = _xform_bbox(tuple(t["rect"]), mx, ang)
            ops.append({
                "op": "add_pin",
                "cell": top_cell,
                "name": net,
                "net": net,
                "layer": t["layer"],
                "purpose": 0,
                "rect": [ox + tbb[0], oy + tbb[1], ox + tbb[2], oy + tbb[3]],
            })
            pins_added.append(net)

    # Top-level pins on DC bondpads
    for rec in placed:
        if rec["kind"] != "bondpad":
            continue
        net = rec["name"].removeprefix("PAD_")
        meta = rec["_meta"]
        t = meta["terminals"].get("PAD")
        if t:
            ox, oy = rec["origin_dbu"]
            x0, y0, x1, y1 = t["rect"]
            ops.append({
                "op": "add_pin",
                "cell": top_cell,
                "name": net,
                "net": net,
                "layer": t["layer"],
                "purpose": 0,
                "rect": [ox + x0, oy + y0, ox + x1, oy + y1],
            })
            pins_added.append(net)

    # Dedicated clean thick-metal TopMetal2 VCC rail centered in the channel between the RF row
    # and the top DC bondpad row (or above the RF row if no DC pads are present).
    non_pad_y1 = max((p["bbox_dbu"][3] for p in placed if p["kind"] != "bondpad"), default=overall_bb[3])
    pad_y0 = min((p["bbox_dbu"][1] for p in placed if p["kind"] == "bondpad"), default=non_pad_y1 + 60_000)
    bus_y = _snap(0.5 * (non_pad_y1 + pad_y0))
    bus_x0 = _snap(overall_bb[0] + 60_000)
    bus_x1 = _snap(overall_bb[2] - 60_000)
    if bus_x1 > bus_x0 + 40_000:
        ops.append({
            "op": "add_route",
            "cell": top_cell,
            "net": "VCC_BUS",
            "layer": TM2_LAYER,
            "purpose": 0,
            "width": supply_bus_width_nm,
            "pts": [[bus_x0, bus_y], [bus_x1, bus_y]],
        })
    return {
        "pins": pins_added,
        "vcc_bus_layer": "TopMetal2",
        "vcc_bus_width_um": supply_bus_width_nm / 1000.0,
    }


def _assert_zero_bbox_overlaps(placed: list[dict[str, Any]]) -> None:
    for i in range(len(placed)):
        a = placed[i]["bbox_dbu"]
        for j in range(i + 1, len(placed)):
            b = placed[j]["bbox_dbu"]
            overlap = (a[0] < b[2]) and (b[0] < a[2]) and (a[1] < b[3]) and (b[1] < a[3])
            require(
                not overlap,
                f"Placed PCell bbox overlap between {placed[i]['name']} {a} and {placed[j]['name']} {b}",
            )


def _run_stage3_spec(
    name: str,
    top_cell: str,
    bins: dict[str, Path | None],
    columns: list[list[tuple[str, str, dict[str, str], int, bool]]],
    dc_pads: list[str],
    active_core: list[tuple[str, str, int, int, tuple[str, str, str, str]]],
    em_sizing_targets: list[tuple[str, str, str]],
    *,
    run_referees: bool,
    supply_bus_width_nm: int = 10_000,
    col_gap_nm: int = 45_000,
    row_gap_nm: int = 35_000,
) -> dict[str, Any]:
    rustlayout = bins["rustlayout"]
    rustems = bins["rustems"]
    assert rustlayout is not None and rustems is not None

    work = Path("stage3_work")
    work.mkdir(parents=True, exist_ok=True)
    probe_cache: dict[str, dict[str, Any]] = {}

    ops, placed, bb = _place_columns(
        rustlayout,
        work,
        probe_cache,
        columns,
        dc_pads,
        col_gap_nm=col_gap_nm,
        row_gap_nm=row_gap_nm,
        top_pad_gap_nm=70_000,
    )
    _assert_zero_bbox_overlaps(placed)
    for op in ops:
        if op.get("cell") == "__TOP__":
            op["cell"] = top_cell
    routing_meta = _add_supply_and_pin_annotations(
        ops, placed, top_cell, bb, supply_bus_width_nm=supply_bus_width_nm
    )

    rl_path = Path(f"{name}.rlayout")
    gds_path = Path(f"{name}.gds")
    ops_path = work / f"{name}_layout.ops.json"
    png_path = Path(f"{name}_layout.png")
    lyrdb_path = work / f"{name}_klayout.lyrdb"

    run_cmd([rustlayout, "new", rl_path, "--top", top_cell, "--pdk", "ihp-sg13g2", "--force"])
    write_json(ops_path, {"schema": "rustlayout.edit.v1", "ops": ops})
    edit_res = run_rustlayout(rustlayout, "edit", rl_path, "--ops", ops_path)
    run_cmd([rustlayout, "export-gds", rl_path, "--out", gds_path])

    # Verify RustDRC == 0
    drc_res = run_rustlayout(rustlayout, "check", rl_path, "--drc", "--pdk", "ihp-sg13g2", check=False)
    drc_total = int(drc_res.get("drc", {}).get("total", -1))
    require(drc_total == 0, f"RustDRC failed for {name}: {drc_res.get('drc')}")

    # Verify KLayout 0.30.13 IHP SG13G2 DRC == 0
    klayout = bins.get("klayout")
    pdk_root = find_ihp_pdk()
    if run_referees and klayout is not None:
        kl_res = run_klayout_drc(klayout, pdk_root, gds_path, top_cell, lyrdb_path)
        require(
            kl_res["violations"] == 0,
            f"KLayout DRC failed for {name}: {kl_res['violations']} violations ({lyrdb_path})",
        )
        kl_res["skipped"] = False
    else:
        kl_res = {"skipped": True, "violations": None}

    # Verify every RF passive PCell emits `noMetFiller` (datatype 23) keepout
    passive_recs = [p for p in placed if p["kind"] in RF_PASSIVE_KINDS]
    missing_nf = [p["name"] for p in passive_recs if p["no_met_filler_shapes"] == 0]
    require(not missing_nf, f"RF passives missing noMetFiller (dt 23): {missing_nf}")

    # Render PNG preview showing physical drawing/pin layers (hiding opaque dt-23 noMetFiller
    # and layer-27 IND recognition boxes so spirals, couplers, pads and HBTs remain legible;
    # all keepout shapes stay intact inside `.rlayout` and `.gds`).
    rl_doc = json.loads(rl_path.read_text(encoding="utf-8"))
    vis_layers = sorted({
        (int(sh["layer"]), int(sh.get("purpose", 0)))
        for cell in rl_doc["cells"].values()
        for sh in cell.get("shapes", [])
        if int(sh.get("purpose", 0)) != 23 and int(sh["layer"]) != 27
    })
    render_cmd: list[str | Path] = [
        rustlayout,
        "render",
        rl_path,
        "--out",
        png_path,
        "--preset",
        "ihp-sg13g2",
        "--width",
        "1920",
        "--margin",
        "0.05",
        "--quiet",
    ]
    if vis_layers:
        render_cmd += ["--layers", ",".join(f"{l}/{p}" for l, p in vis_layers)]
    run_cmd(render_cmd)
    require(png_path.is_file() and png_path.stat().st_size > 4096, f"Missing/tiny render {png_path}")

    # Verify real RustLVS + negative control on the RF HBT active core
    lvs_res = _verify_active_core_lvs(bins, work, top_cell, active_core)

    # 28 GHz RustEMS sizing verification on key inductive/TL/transformer passives
    by_name = {p["name"]: p for p in placed}
    em_sizing: dict[str, Any] = {}
    for inst_name, tier, target_note in em_sizing_targets:
        rec = by_name[inst_name]
        em_res = _extract_passive_28ghz(
            rustlayout, rustems, work, rec["_meta"], rec["kind"], tier, f"{name}_{inst_name}"
        )
        em_res["target"] = target_note
        em_res["master_cell"] = rec["master_cell"]
        em_res["params"] = rec["params"]
        em_sizing[inst_name] = em_res

    die_w_um = round((bb[2] - bb[0]) / 1000.0, 2)
    die_h_um = round((bb[3] - bb[1]) / 1000.0, 2)
    clean_instances = [{k: v for k, v in p.items() if k != "_meta"} for p in placed]
    return {
        "top_cell": top_cell,
        "pdk": "ihp-sg13g2",
        "pdk_snapshot": ihp_pdk_snapshot(pdk_root),
        "rlayout": relative(rl_path),
        "gds": relative(gds_path),
        "gds_sha256": sha256_file(gds_path),
        "gds_bytes": gds_path.stat().st_size,
        "layout_rev": edit_res.get("new_rev") or edit_res.get("rev") or drc_res.get("layout_rev"),
        "layout_png": relative(png_path),
        "layout_png_bytes": png_path.stat().st_size,
        "die_bbox_um": [die_w_um, die_h_um],
        "instance_count": len(clean_instances),
        "bbox_overlaps": 0,
        "rf_passive_count": len(passive_recs),
        "no_met_filler_all_passives_covered": True,
        "routing": routing_meta,
        "rustdrc_violations": drc_total,
        "rustdrc_status": drc_res.get("drc", {}).get("status", "clean"),
        "klayout_drc": kl_res,
        "klayout_drc_violations": kl_res.get("violations"),
        "active_core_lvs": lvs_res,
        "passive_em_sizing_28ghz": em_sizing,
        "instances": clean_instances,
    }


def run_stage3_pa_a(bins: dict[str, Path | None], *, run_referees: bool) -> dict[str, Any]:
    """Build and verify PA-A (28 GHz single-ended Class-AB cascode) physical layout."""
    columns = [
        [("PAD_IN", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 270, False)],
        [
            ("Cdc_in", "cap_rfcmim", {"w": "58", "l": "58", "bottom_shield": "1"}, 0, False),
            ("Cim", "cap_rfcmim", {"w": "14", "l": "14", "bottom_shield": "1"}, 0, False),
            ("Rstab", "rsil", {"w": "2u", "l": "2u"}, 0, False),
        ],
        [
            ("Lim", "inductor2", {"turns": "1.5", "w": "4", "s": "2.5", "d_out": "55"}, 0, False),
        ],
        [
            ("Q2", "npn13G2v", {"rf": "1", "nx": "8", "m": "8", "rows": "2", "top_metal": "tm2"}, 0, False),
            ("Q1", "npn13G2", {"rf": "1", "nx": "8", "m": "8", "rows": "2", "top_metal": "tm2"}, 0, False),
        ],
        [
            ("Lc", "inductor2", {"turns": "1.5", "w": "4", "s": "2.5", "d_out": "55"}, 0, False),
        ],
        [
            ("Cout_m", "cap_rfcmim", {"w": "26", "l": "26", "bottom_shield": "1"}, 0, False),
            ("Com_p", "cap_mom", {"c": "18f", "l": "6u"}, 0, False),
        ],
        [
            ("Lom", "cpw", {"variant": "straight", "w": "10", "gap": "5", "len": "150"}, 0, False),
        ],
        [("PAD_OUT", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 90, False)],
    ]
    active_core = [
        ("Q1", "npn13G2", 8, 8, ("q1_c", "q1_b", "q1_e", "sub")),
        ("Q2", "npn13G2v", 8, 8, ("q2_c", "q2_b", "q2_e", "sub")),
    ]
    em_targets = [
        ("Lim", "peec", "164.5 pH IMN series inductor"),
        ("Lc", "peec", "157.8 pH collector shunt choke"),
        ("Lom", "peec", "65.8 pH OMN series inductance (short CPW)"),
    ]
    return _run_stage3_spec(
        "pa_a_cascode",
        "PA_A_CASCODE",
        bins,
        columns,
        ["VB1", "VB2", "VCC", "GND"],
        active_core,
        em_targets,
        run_referees=run_referees,
        supply_bus_width_nm=12_000,
    )


def run_stage3_pa_b(bins: dict[str, Path | None], *, run_referees: bool) -> dict[str, Any]:
    """Build and verify PA-B (28 GHz differential neutralized Class-AB) physical layout."""
    columns = [
        [("PAD_IN", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 270, False)],
        [
            ("Cim", "cap_rfcmim", {"w": "6", "l": "6", "bottom_shield": "1"}, 0, False),
            ("Rstab", "rsil", {"w": "2u", "l": "7.5u"}, 0, False),
        ],
        [
            ("B_in", "xfmr_stacked", {"turns_p": "1.5", "turns_s": "1.5", "w_p": "5", "w_s": "5", "s": "2.5", "d_out": "140", "ct_s": "1", "pgs": "1"}, 0, False),
        ],
        [
            ("Cin_p", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, False),
            ("Cin_n", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, True),
        ],
        [
            ("Qp", "npn13G2", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, False),
            ("Cnp", "cap_mom", {"c": "55f", "l": "10u"}, 0, False),
            ("Cnn", "cap_mom", {"c": "55f", "l": "10u"}, 0, True),
            ("Qn", "npn13G2", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, True),
        ],
        [
            ("Cout_p", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, False),
            ("Lct_bias", "inductor3", {"turns": "1", "w": "5", "s": "2.5", "d_out": "110"}, 0, False),
            ("Cout_n", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, True),
        ],
        [
            ("B_out", "xfmr_stacked", {"turns_p": "1.5", "turns_s": "1.5", "w_p": "5", "w_s": "5", "s": "2.5", "d_out": "140", "ct_p": "1", "pgs": "1"}, 0, False),
        ],
        [
            ("Com", "cap_rfcmim", {"w": "6", "l": "4", "bottom_shield": "1"}, 0, False),
        ],
        [("PAD_OUT", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 90, False)],
    ]
    active_core = [
        ("Qp", "npn13G2", 8, 4, ("qp_c", "qp_b", "qp_e", "sub")),
        ("Qn", "npn13G2", 8, 4, ("qn_c", "qn_b", "qn_e", "sub")),
    ]
    # Also probe a standalone no-PGS transformer matching B_in/B_out winding dimensions so 28 GHz
    # PEEC sizing stays fast while B_in/B_out layouts carry full CT + PGS shields.
    em_targets = [
        ("Lct_bias", "peec", "144 pH symmetric CT collector choke"),
    ]
    res = _run_stage3_spec(
        "pa_b_diff_neut",
        "PA_B_DIFF_NEUT",
        bins,
        columns,
        ["VB", "VCC", "GND"],
        active_core,
        em_targets,
        run_referees=run_referees,
        supply_bus_width_nm=12_000,
    )
    # Extract the exact 4-port stacked winding core (matching B_in/B_out turns/width/d_out,
    # without the ~300-slot PGS mesh) at 28 GHz so transformer metrics stay fast and passive.
    rustlayout = bins["rustlayout"]
    rustems = bins["rustems"]
    assert rustlayout is not None and rustems is not None
    xfmr_meta = _probe_pcell(
        rustlayout,
        Path("stage3_work"),
        {},
        "xfmr_stacked",
        {"turns_p": "1.5", "turns_s": "1.5", "w_p": "5", "w_s": "5", "s": "2.5", "d_out": "140"},
    )
    xfmr_em = _extract_passive_28ghz(
        rustlayout, rustems, Path("stage3_work"), xfmr_meta, "xfmr_stacked", "peec", "pa_b_xfmr_core"
    )
    xfmr_em["target"] = "28 GHz stacked TM2/TM1 1.5:1.5 balun winding (PGS omitted in fast Stage-3 check)"
    xfmr_em["master_cell"] = xfmr_meta["master_cell"]
    res["passive_em_sizing_28ghz"]["B_in_B_out_winding"] = xfmr_em
    return res


def run_stage3_pa_c(bins: dict[str, Path | None], *, run_referees: bool) -> dict[str, Any]:
    """Build and verify PA-C (28 GHz Class-F harmonic-terminated) physical layout."""
    columns = [
        [("PAD_IN", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 270, False)],
        [
            ("Cdc_in", "cap_rfcmim", {"w": "58", "l": "58", "bottom_shield": "1"}, 0, False),
            ("Cim", "cap_rfcmim", {"w": "21", "l": "21", "bottom_shield": "1"}, 0, False),
            ("Rstab", "rsil", {"w": "2u", "l": "2u"}, 0, False),
        ],
        [
            ("Lim", "cpw", {"variant": "straight", "w": "10", "gap": "5", "len": "175"}, 0, False),
        ],
        [
            ("Q1", "npn13G2v", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, False),
        ],
        [
            ("Lc", "inductor2", {"turns": "1.5", "w": "4", "s": "2.5", "d_out": "55"}, 0, False),
        ],
        [
            ("STUB_2F0", "gcpw", {"variant": "short_stub", "w": "8", "gap": "5", "len": "120", "stub_len": "260", "ref_metal": "tm1", "via_fence_pitch": "60"}, 0, False),
            ("STUB_3F0", "gcpw", {"variant": "open_stub", "w": "8", "gap": "5", "len": "120", "stub_len": "180", "ref_metal": "tm1", "via_fence_pitch": "60"}, 0, True),
        ],
        [
            ("Cout", "cap_rfcmim", {"w": "24", "l": "24", "bottom_shield": "1"}, 0, False),
            ("Lom", "inductor2", {"turns": "1.5", "w": "5", "s": "2.5", "d_out": "75"}, 0, False),
            ("Com", "cap_rfcmim", {"w": "10", "l": "10", "bottom_shield": "1"}, 0, False),
        ],
        [("PAD_OUT", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 90, False)],
    ]
    active_core = [
        ("Q1", "npn13G2v", 8, 4, ("q1_c", "q1_b", "q1_e", "sub")),
    ]
    em_targets = [
        ("Lim", "peec", "81.4 pH IMN series inductor (short CPW)"),
        ("Lc", "peec", "139.1 pH collector choke"),
        ("STUB_2F0", "peec", "56 GHz 2nd-harmonic short GCPW stub (TM1 ref + via fence)"),
        ("STUB_3F0", "peec", "84 GHz 3rd-harmonic open GCPW stub (TM1 ref + via fence)"),
        ("Lom", "peec", "262.6 pH OMN series inductor"),
    ]
    return _run_stage3_spec(
        "pa_c_class_f",
        "PA_C_CLASS_F",
        bins,
        columns,
        ["VB1", "VCC", "GND"],
        active_core,
        em_targets,
        run_referees=run_referees,
        supply_bus_width_nm=10_000,
    )


def run_stage3_pa_d(bins: dict[str, Path | None], *, run_referees: bool) -> dict[str, Any]:
    """Build and verify PA-D (28 GHz Doherty) physical layout."""
    columns = [
        [("PAD_IN", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 270, False)],
        [
            ("Hyb", "coupler_90", {"style": "broadside", "w": "5", "s": "2.5", "len": "280"}, 0, False),
            ("Riso", "rsil", {"w": "2u", "l": "14u"}, 0, False),
        ],
        [
            ("Cin_m", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, False),
            ("Cin_p", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, True),
        ],
        [
            ("Q2m", "npn13G2v", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, False),
            ("Q1m", "npn13G2", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, False),
            ("Q1p", "npn13G2", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, True),
            ("Q2p", "npn13G2v", {"rf": "1", "nx": "8", "m": "4", "rows": "2", "top_metal": "tm2"}, 0, True),
        ],
        [
            ("Lcm", "inductor2", {"turns": "1.5", "w": "6", "s": "5", "d_out": "110"}, 0, False),
            ("Cout_m", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, False),
            ("Cout_p", "cap_rfcmim", {"w": "45", "l": "45", "bottom_shield": "1"}, 0, True),
            ("Lcp", "inductor2", {"turns": "1.5", "w": "6", "s": "5", "d_out": "110"}, 0, True),
        ],
        [
            ("Tinv_seg1", "cpw", {"variant": "straight", "w": "8", "gap": "6", "len": "300"}, 0, False),
            ("Toff", "cpw", {"variant": "straight", "w": "8", "gap": "6", "len": "150"}, 0, True),
        ],
        [
            ("Tinv_seg2", "cpw", {"variant": "straight", "w": "8", "gap": "6", "len": "300"}, 0, False),
        ],
        [
            ("Tinv_seg3", "cpw", {"variant": "straight", "w": "8", "gap": "6", "len": "300"}, 0, False),
        ],
        [
            ("Tinv_seg4", "cpw", {"variant": "straight", "w": "8", "gap": "6", "len": "300"}, 0, False),
        ],
        [("PAD_OUT", "pad_gsg", {"pitch": "100", "pad_size": "55"}, 90, False)],
    ]
    active_core = [
        ("Q1m", "npn13G2", 8, 4, ("q1m_c", "q1m_b", "q1m_e", "sub")),
        ("Q2m", "npn13G2v", 8, 4, ("q2m_c", "q2m_b", "q2m_e", "sub")),
        ("Q1p", "npn13G2", 8, 4, ("q1p_c", "q1p_b", "q1p_e", "sub")),
        ("Q2p", "npn13G2v", 8, 4, ("q2p_c", "q2p_b", "q2p_e", "sub")),
    ]
    em_targets = [
        ("Hyb", "peec", "28 GHz 90-deg broadside coupler"),
        ("Lcm", "peec", "400 pH main collector choke"),
        ("Lcp", "peec", "400 pH peaking collector choke"),
        ("Tinv_seg1", "peec", "1/4 of 1.2 mm CPW inverter (stitched via rustems stitch in Stage 4-5)"),
        ("Toff", "peec", "Peaking offset CPW line"),
    ]
    return _run_stage3_spec(
        "pa_d_doherty",
        "PA_D_DOHERTY",
        bins,
        columns,
        ["VBM", "VBP", "VB2", "VCC", "GND"],
        active_core,
        em_targets,
        run_referees=run_referees,
        supply_bus_width_nm=12_000,
    )
