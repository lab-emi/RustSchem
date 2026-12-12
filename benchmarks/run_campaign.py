#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Quiet-host reproducible RustSchem benchmark campaign -> ``docs/benchmarks/receipt.json``.

Every number in the receipt is measured by this script on the host that runs it. Nothing is
copied from earlier receipts. Stages are tagged with the compute device that actually ran them,
taken from the ``device`` block of each ``rusteda.v1`` envelope (``gpu_used``), so CPU-only
stages (``CPU, 0% GPU``) are never conflated with Metal GPU stages.

Binary discovery never uses an absolute machine path:

* ``rustschem``: ``$RUSTSCHEM_BIN`` -> ``<RustEDA>/.work/target/RustSchem/release/rustschem`` -> ``$PATH``
* ``rustspice``: ``$RUSTSCHEM_RUSTSPICE`` -> ``.work/target/RustSpice/release/rustspice`` -> ``$PATH``
* ``ngspice`` / ``qucs-s`` / ``xschem``: ``$PATH`` (black-box reference tools only)

The official campaign measures the LLVM ``cargo build --release`` binary. The 10M-point plotter
and Interactive Tuner library benchmarks are compiled with ``cargo test --release --no-run``
into ``$CARGO_TARGET_DIR`` (default ``.work/target/RustSchem``) and executed directly.

Usage::

    python3 benchmarks/run_campaign.py              # full campaign + Paper & Ink doc assets
    python3 benchmarks/run_campaign.py --runs 3     # quicker smoke run
    python3 benchmarks/run_campaign.py --no-assets  # receipt only
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import math
import os
import platform
from pathlib import Path
import re
import shutil
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import zlib

MODULE_ROOT = Path(__file__).resolve().parents[1]
REPO_ROOT = MODULE_ROOT.parents[1]  # RustEDA superproject when vendored as modules/RustSchem
RECEIPT = MODULE_ROOT / "docs" / "benchmarks" / "receipt.json"
ASSETS = MODULE_ROOT / "docs" / "assets"
FIXTURES = MODULE_ROOT / "fixtures" / "canonical"
L_B_S2P = MODULE_ROOT.parent / "RustEMS" / "examples" / "ihp_28ghz_lna_rsi" / "evolved" / "L_b.s2p"

CPU_TAG = "CPU (0% GPU)"
RECEIPT_MAX_BYTES = 64 * 1024
NETLIST_SHEETS = ("diff_amp", "folded_cascode_ota", "lna_28ghz_em", "ring_osc")
NETLIST_DIALECTS = ("rustspice", "ngspice", "cdl", "spectre", "verilog")
RENDER_SHEETS = ("diff_amp", "lna_28ghz_em")
BENCH_DEVICES = (100, 1000, 10000, 25000)
R_OHM, C_F = 1_000.0, 1e-9
PARITY_TOL = 1e-4

# --------------------------------------------------------------------------------------------
# Small helpers
# --------------------------------------------------------------------------------------------


def log(msg: str) -> None:
    print(f"[campaign] {msg}", file=sys.stderr, flush=True)


def rel(path: Path) -> str:
    """Repository-relative spelling for the receipt (never an absolute machine path)."""
    for base, prefix in ((MODULE_ROOT, ""), (REPO_ROOT, "<RustEDA>/")):
        try:
            return prefix + path.resolve().relative_to(base.resolve()).as_posix()
        except ValueError:
            continue
    return f"<PATH>/{path.name}"


def find_tool(env_var: str | None, work_rel: str | None, exe: str) -> tuple[Path | None, str | None]:
    if env_var and os.environ.get(env_var):
        cand = Path(os.environ[env_var])
        if cand.is_file():
            return cand, f"env:{env_var}"
    if work_rel:
        cand = REPO_ROOT / work_rel
        if cand.is_file():
            return cand, f"workspace:{work_rel}"
    found = shutil.which(exe)
    if found:
        return Path(found), "PATH"
    return None, None


def run(argv: list[str], cwd: Path, env: dict | None = None, timeout: float = 600.0) -> tuple[float, subprocess.CompletedProcess]:
    """Run ``argv`` and return (wall-clock ms, completed process)."""
    t0 = time.perf_counter_ns()
    proc = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, timeout=timeout, check=False)
    return (time.perf_counter_ns() - t0) / 1e6, proc


def envelope(proc: subprocess.CompletedProcess, what: str) -> dict:
    try:
        env = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise SystemExit(f"{what}: non-JSON stdout ({exc}); stderr:\n{proc.stderr.decode(errors='replace')}")
    if env.get("schema") != "rusteda.v1" or not env.get("ok"):
        raise SystemExit(f"{what}: failed envelope (exit {proc.returncode}): {json.dumps(env)[:2000]}")
    return env


def device_tag(env: dict) -> str:
    dev = env.get("device") or {}
    return "GPU" if dev.get("gpu_used") else CPU_TAG


def stats(samples: list[float]) -> dict:
    s = sorted(samples)
    n = len(s)
    return {
        "runs": n,
        "median_ms": round(statistics.median(s), 3),
        "min_ms": round(s[0], 3),
        "max_ms": round(s[-1], 3),
        "p95_ms": round(s[min(n - 1, math.ceil(0.95 * n) - 1)], 3),
    }


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def png_size(path: Path) -> tuple[int, int]:
    head = path.read_bytes()[:24]
    assert head[:8] == b"\x89PNG\r\n\x1a\n", path
    return struct.unpack(">II", head[16:24])


def _png_rows(path: Path) -> tuple[int, int, int, list[bytes]]:
    """Decode an 8-bit RGB/RGBA non-interlaced PNG into unfiltered rows (stdlib only)."""
    data, pos, idat = path.read_bytes(), 8, b""
    width = height = bpp = 0
    while pos < len(data):
        (n,) = struct.unpack(">I", data[pos:pos + 4])
        kind, body = data[pos + 4:pos + 8], data[pos + 8:pos + 8 + n]
        pos += 12 + n
        if kind == b"IHDR":
            width, height, depth, color, _, _, interlace = struct.unpack(">IIBBBBB", body)
            assert depth == 8 and color in (2, 6) and interlace == 0, (path, depth, color, interlace)
            bpp = 4 if color == 6 else 3
        elif kind == b"IDAT":
            idat += body
    stride, raw = width * bpp, zlib.decompress(idat)
    rows, prev = [], bytearray(stride)
    for y in range(height):
        ftype = raw[y * (stride + 1)]
        line = bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        for i in range(stride if ftype else 0):
            a = line[i - bpp] if i >= bpp else 0
            b = prev[i]
            if ftype == 1:
                line[i] = (line[i] + a) & 255
            elif ftype == 2:
                line[i] = (line[i] + b) & 255
            elif ftype == 3:
                line[i] = (line[i] + (a + b) // 2) & 255
            elif ftype == 4:
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(bytes(line))
        prev = line
    return width, height, bpp, rows


def compact_png(path: Path) -> dict:
    """Losslessly re-encode a renderer PNG: drop a fully opaque alpha channel, zlib level 9.

    The decoded RGB pixels of the result are asserted identical to the renderer's output.
    """
    before = path.stat().st_size
    width, height, bpp, rows = _png_rows(path)
    if bpp == 4 and all(r[3::4] == b"\xff" * width for r in rows):
        rows = [bytes(b for i, b in enumerate(r) if i % 4 != 3) for r in rows]
        bpp = 3
    if bpp != 3:
        return {"reencoded": False, "renderer_bytes": before}

    def chunk(kind: bytes, body: bytes) -> bytes:
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body) & 0xFFFFFFFF)

    payload = zlib.compress(b"".join(b"\x00" + r for r in rows), 9)
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
           + chunk(b"IDAT", payload) + chunk(b"IEND", b""))
    tmp = path.with_suffix(".tmp.png")
    tmp.write_bytes(png)
    assert _png_rows(tmp)[3] == rows, f"{path.name}: lossless re-encode changed pixels"
    tmp.replace(path)
    return {"reencoded": "RGBA->RGB (alpha fully opaque), zlib level 9, pixels verified identical",
            "renderer_bytes": before}


def first_line(text: str) -> str | None:
    for line in text.splitlines():
        line = line.strip().lstrip("*").strip()
        if line and not line.startswith(("QGuiApplication", "Warning:")):
            return line[:160]
    return None


def write_json(path: Path, value: dict) -> None:
    path.write_text(json.dumps(value, indent=2) + "\n")


# --------------------------------------------------------------------------------------------
# SPICE raw reader (binary + ASCII, real + complex, multi-plot) for black-box parity
# --------------------------------------------------------------------------------------------


def parse_raw(path: Path) -> dict[str, dict]:
    data = path.read_bytes()
    pos, plots = 0, {}
    while pos < len(data):
        header: dict[str, str] = {}
        names: list[str] = []
        mode = None
        while pos < len(data):
            nl = data.find(b"\n", pos)
            nl = len(data) if nl < 0 else nl
            line = data[pos:nl].decode("latin-1").rstrip("\r")
            pos = nl + 1
            if not line.strip():
                continue
            key, _, val = line.partition(":")
            key = key.strip().lower()
            if key == "variables":
                for _ in range(int(header["no. variables"])):
                    nl = data.find(b"\n", pos)
                    names.append(data[pos:nl].decode("latin-1").split()[1].lower())
                    pos = nl + 1
                continue
            if key in ("binary", "values"):
                mode = key
                break
            header[key] = val.strip()
        if mode is None:
            break
        nvar, npts = int(header["no. variables"]), int(header["no. points"])
        cplx = "complex" in header.get("flags", "").lower()
        cols: list[list] = [[] for _ in range(nvar)]
        if mode == "binary":
            width = 2 if cplx else 1
            vals = struct.unpack_from(f"<{nvar * npts * width}d", data, pos)
            pos += 8 * nvar * npts * width
            for p in range(npts):
                for v in range(nvar):
                    k = (p * nvar + v) * width
                    cols[v].append(complex(vals[k], vals[k + 1]) if cplx else vals[k])
        else:
            tokens: list[str] = []
            need = npts * (nvar + 1)
            while len(tokens) < need and pos < len(data):
                nl = data.find(b"\n", pos)
                nl = len(data) if nl < 0 else nl
                tokens.extend(data[pos:nl].decode("latin-1").split())
                pos = nl + 1
            for p in range(npts):
                for v in range(nvar):
                    tok = tokens[p * (nvar + 1) + 1 + v]
                    if cplx:
                        re_, im_ = tok.split(",")
                        cols[v].append(complex(float(re_), float(im_)))
                    else:
                        cols[v].append(float(tok))
        plots[header.get("plotname", f"plot{len(plots)}").lower()] = dict(zip(names, cols))
    return plots


def find_plot(plots: dict, needle: str) -> dict:
    for name, cols in plots.items():
        if needle in name:
            return cols
    raise KeyError(f"plot {needle!r} not in {list(plots)}")


def norm_err(a: list[float], b: list[float]) -> float:
    scale = max(abs(x) for x in b) or 1.0
    return max(abs(x - y) for x, y in zip(a, b)) / scale


def interp(xs: list[float], ys: list[float], x: float) -> float:
    lo, hi = 0, len(xs) - 1
    if x <= xs[0]:
        return ys[0]
    if x >= xs[-1]:
        return ys[-1]
    while hi - lo > 1:
        mid = (lo + hi) // 2
        if xs[mid] <= x:
            lo = mid
        else:
            hi = mid
    t = (x - xs[lo]) / (xs[hi] - xs[lo]) if xs[hi] != xs[lo] else 0.0
    return ys[lo] + t * (ys[hi] - ys[lo])


# --------------------------------------------------------------------------------------------
# Test sheets (clean-room, textbook-trivial so analytic oracles exist)
# --------------------------------------------------------------------------------------------


def inst(refdes: str, symbol: str, pins: dict, params: dict) -> dict:
    return {"refdes": refdes, "symbol": symbol, "pin_nets": pins, "params": params}


RC_SHEET = {
    "schema": "rustschem.sheet.v1",
    "name": "rc_lowpass",
    "instances": [
        inst("V1", "analog_basic:vsin", {"P": "in", "N": "0"},
             {"dc": "0.5", "ac_mag": "1", "ac_phase": "0", "vo": "0.5", "va": "0.5", "freq": "100k", "phase": "0"}),
        inst("R1", "analog_basic:res", {"P": "in", "N": "out"}, {"r": "1k"}),
        inst("C1", "analog_basic:cap", {"P": "out", "N": "0"}, {"c": "1n"}),
    ],
    "analyses": [
        {"id": "op1", "kind": "op"},
        {"id": "ac1", "kind": "ac", "config": {"sweep": "dec", "points": 200, "f_start": "1k", "f_stop": "100meg"}},
        {"id": "tr1", "kind": "tran", "config": {"t_step": "10n", "t_stop": "40u"}},
    ],
}

DIVIDER_SHEET = {
    "schema": "rustschem.sheet.v1",
    "name": "divider",
    "instances": [
        inst("V1", "analog_basic:vdc", {"P": "in", "N": "0"}, {"dc": "2"}),
        inst("R1", "analog_basic:res", {"P": "in", "N": "out"}, {"r": "1k"}),
        inst("R2", "analog_basic:res", {"P": "out", "N": "0"}, {"r": "1k"}),
    ],
    "analyses": [{"id": "op1", "kind": "op"}],
}


# --------------------------------------------------------------------------------------------
# Campaign
# --------------------------------------------------------------------------------------------


class Campaign:
    def __init__(self, runs: int, tmp: Path, cargo_target: Path) -> None:
        self.runs = runs
        self.tmp = tmp
        self.cargo_target = cargo_target
        self.bin, self.bin_via = find_tool("RUSTSCHEM_BIN", ".work/target/RustSchem/release/rustschem", "rustschem")
        if self.bin is None:
            raise SystemExit("rustschem binary not found (build it with `cargo build --release --bin rustschem`)")
        self.rustspice, self.rustspice_via = find_tool(
            "RUSTSCHEM_RUSTSPICE", ".work/target/RustSpice/release/rustspice", "rustspice")
        self.rustems, self.rustems_via = find_tool(
            "RUSTSCHEM_RUSTEMS", ".work/target/RustEMS/release/rustems", "rustems")
        self.ngspice, self.ngspice_via = find_tool("RUSTSCHEM_NGSPICE", None, "ngspice")
        self.qucs, self.qucs_via = find_tool("RUSTSCHEM_QUCS_S", None, "qucs-s")
        self.xschem, self.xschem_via = find_tool("RUSTSCHEM_XSCHEM", None, "xschem")
        self.env = dict(os.environ)
        self.env["XDG_CONFIG_HOME"] = str(tmp / ".xdg-config")  # never pick up user TOML plugins
        if self.rustspice:
            self.env["RUSTSCHEM_RUSTSPICE"] = str(self.rustspice)
        if self.ngspice:
            self.env["RUSTSCHEM_NGSPICE"] = str(self.ngspice)

    # -- primitives ----------------------------------------------------------------------------

    def rs(self, args: list[str], cwd: Path | None = None, what: str | None = None) -> tuple[float, dict]:
        ms, proc = run([str(self.bin), *args, "--format", "json", "--timing"], cwd or MODULE_ROOT, self.env)
        return ms, envelope(proc, what or " ".join(args[:2]))

    def repeat(self, args: list[str], cwd: Path | None = None, out: Path | None = None) -> dict:
        samples, internal, hashes, env = [], [], set(), None
        for _ in range(self.runs):
            ms, env = self.rs(args, cwd)
            samples.append(ms)
            if env.get("wall_ms") is not None:
                internal.append(env["wall_ms"])
            if out is not None:
                hashes.add(sha256_file(out))
        row = stats(samples)
        if internal:
            row["internal_wall_ms_median"] = round(statistics.median(internal), 3)
        row["compute"] = device_tag(env)
        if out is not None:
            row["output_bytes"] = out.stat().st_size
            row["output_sha256"] = next(iter(hashes))
            row["output_sha256_stable_across_runs"] = len(hashes) == 1
        row["_envelope"] = env
        return row

    @staticmethod
    def strip(row: dict) -> dict:
        row.pop("_envelope", None)
        return row

    # -- 1. host + toolchain -------------------------------------------------------------------

    def host(self) -> dict:
        def sysctl(key: str) -> str | None:
            try:
                return subprocess.run(["sysctl", "-n", key], capture_output=True, text=True, check=True).stdout.strip()
            except (OSError, subprocess.CalledProcessError):
                return None

        def sw_vers(flag: str) -> str | None:
            try:
                return subprocess.run(["sw_vers", flag], capture_output=True, text=True, check=True).stdout.strip()
            except (OSError, subprocess.CalledProcessError):
                return None

        os_name = platform.platform()
        if sw_vers("-productName"):
            os_name = f"{sw_vers('-productName')} {sw_vers('-productVersion')} ({sw_vers('-buildVersion')})"
        perf_levels = []
        for i in range(int(sysctl("hw.nperflevels") or 0)):
            perf_levels.append({
                "name": sysctl(f"hw.perflevel{i}.name"),
                "logical_cpus": int(sysctl(f"hw.perflevel{i}.logicalcpu") or 0),
            })
        mem = sysctl("hw.memsize")
        builds = 0
        for name in ("rustc", "cargo", "forge", "clang", "ld"):
            proc = subprocess.run(["pgrep", "-x", name], capture_output=True, text=True, check=False)
            builds += len(proc.stdout.split())
        return {
            "cpu": sysctl("machdep.cpu.brand_string") or platform.processor(),
            "os": os_name,
            "arch": platform.machine(),
            "logical_cores": os.cpu_count(),
            "physical_cores": int(sysctl("hw.physicalcpu") or 0) or None,
            "core_clusters": perf_levels,
            "memory_gib": round(int(mem) / 2**30, 1) if mem else None,
            "load_avg_1m_at_start": round(os.getloadavg()[0], 2),
            "build_processes_running_at_start": builds,
        }

    def toolchain(self) -> dict:
        def ver(argv: list[str], cwd: Path = MODULE_ROOT) -> str | None:
            try:
                proc = subprocess.run(argv, cwd=cwd, capture_output=True, text=True, timeout=30, check=False)
            except (OSError, subprocess.SubprocessError):
                return None
            return first_line(proc.stdout + "\n" + proc.stderr)

        bin_bytes = self.bin.read_bytes()
        return {
            "rustc": ver(["rustc", "--version"]),
            "cargo": ver(["cargo", "--version"]),
            "rust_toolchain_toml_channel": re.search(
                r'channel\s*=\s*"([^"]+)"', (MODULE_ROOT / "rust-toolchain.toml").read_text()).group(1),
            "rustschem": {
                "version": ver([str(self.bin), "--version"]),
                "resolved_via": self.bin_via,
                "binary": rel(self.bin),
                "build": "LLVM `cargo build --release` (pinned 1.100.0; opt-level 3, thin LTO, codegen-units 1)",
                "bytes": len(bin_bytes),
                "sha256": hashlib.sha256(bin_bytes).hexdigest(),
            },
        }

    def tools(self) -> dict:
        def probe(path: Path | None, via: str | None, args: list[str], env: dict | None = None) -> dict:
            if path is None:
                return {"installed": False, "status": "not_installed_on_host", "version": None}
            try:
                proc = subprocess.run([str(path), *args], capture_output=True, text=True, timeout=20,
                                      check=False, env=env)
                version = first_line(proc.stdout) or first_line(proc.stderr)
            except (OSError, subprocess.SubprocessError) as exc:
                version = f"probe failed: {type(exc).__name__}"
            return {"installed": True, "resolved_via": via, "version": version}

        rs_bin = probe(self.rustspice, self.rustspice_via, ["--version"])
        ems_bin = probe(self.rustems, self.rustems_via, ["--version"])
        ng = probe(self.ngspice, self.ngspice_via, ["--version"])
        if self.ngspice:
            proc = subprocess.run([str(self.ngspice), "--version"], capture_output=True, text=True, timeout=20)
            m = re.search(r"ngspice-([0-9.]+)", proc.stdout + proc.stderr)
            ng["version"] = f"ngspice-{m.group(1)}" if m else ng["version"]
        qs = probe(self.qucs, self.qucs_via, ["--version"])
        if self.qucs:
            m = re.search(r"qucs s?[0-9][^\s]*(?: \([0-9a-f]+\))?", qs["version"] or "")
            qs["version"] = m.group(0) if m else qs["version"]
        xs = probe(self.xschem, self.xschem_via, ["--version"])
        return {"rustspice": rs_bin, "rustems": ems_bin, "ngspice": ng, "qucs_s": qs, "xschem": xs}

    # -- 2. CLI startup ------------------------------------------------------------------------

    def startup(self) -> dict:
        out = {}
        cases = {
            "version": [str(self.bin), "--version"],
            "inspect_diff_amp_json": [str(self.bin), "inspect", "fixtures/canonical/diff_amp.rschem", "--format", "json"],
        }
        for name, argv in cases.items():
            samples = []
            for _ in range(self.runs):
                ms, proc = run(argv, MODULE_ROOT, self.env)
                assert proc.returncode == 0, (name, proc.stderr)
                samples.append(ms)
            row = stats(samples)
            row["first_invocation_ms"] = round(samples[0], 3)
            row["compute"] = CPU_TAG
            out[name] = row
        return out

    # -- 3. netlist export ---------------------------------------------------------------------

    def netlists(self) -> dict:
        rows = {}
        for sheet in NETLIST_SHEETS:
            rows[sheet] = {}
            for dialect in NETLIST_DIALECTS:
                out = self.tmp / f"netlist_{sheet}.{dialect}"
                row = self.repeat(["netlist", f"fixtures/canonical/{sheet}.rschem", "--dialect", dialect,
                                   "--out", str(out)], out=out)
                payload = row["_envelope"]["payload"]
                assert payload["sha256"] == row["output_sha256"], (sheet, dialect)
                diag_codes = sorted({d.get("code") for d in payload.get("diagnostics") or []})
                rows[sheet][dialect] = {
                    "median_ms": row["median_ms"],
                    "p95_ms": row["p95_ms"],
                    "internal_wall_ms_median": row.get("internal_wall_ms_median"),
                    "devices": payload.get("device_count"),
                    "subcircuits": payload.get("subcircuit_count"),
                    "bytes": row["output_bytes"],
                    "sha256": payload["sha256"],
                    "sha256_stable_across_runs": row["output_sha256_stable_across_runs"],
                    "diagnostics": diag_codes,
                    "compute": row["compute"],
                }
        all_ms = [r["median_ms"] for s in rows.values() for r in s.values()]
        return {
            "runs_per_cell": self.runs,
            "cells": len(all_ms),
            "all_sha256_stable": all(r["sha256_stable_across_runs"] for s in rows.values() for r in s.values()),
            "median_of_medians_ms": round(statistics.median(all_ms), 3),
            "max_median_ms": round(max(all_ms), 3),
            "sheets": rows,
        }

    # -- 4. publication rendering --------------------------------------------------------------

    def renders(self) -> dict:
        rows = {}
        for sheet in RENDER_SHEETS:
            rows[sheet] = {}
            for fmt, extra in (("svg", []), ("pdf", []), ("png_4k", ["--width", "3840", "--height", "2160"])):
                ext = fmt.split("_")[0]
                out = self.tmp / f"render_{sheet}.{ext}"
                row = self.strip(self.repeat(["render", f"fixtures/canonical/{sheet}.rschem", "--out", str(out),
                                              "--device", "cpu", *extra], out=out))
                if ext == "png":
                    row["pixels"] = "x".join(map(str, png_size(out)))
                rows[sheet][fmt] = row
        return {"theme": "paper-light", "runs_per_cell": self.runs, "sheets": rows}

    # -- 5. GPU frame benchmark ----------------------------------------------------------------

    def gpu_bench(self) -> dict:
        ms, env = self.rs(["bench", "--devices", ",".join(map(str, BENCH_DEVICES)), "--frames", "600",
                           "--width", "3024", "--height", "1964"], what="bench")
        p = env["payload"]
        scales = {}
        for r in p["results"]:
            scales[str(r["devices"])] = {
                "instances": r["instances"],
                "hierarchical_blocks": r["hierarchical_blocks"],
                "primitives": r["primitives_count"],
                "build_ms": round(r["build_ms"], 3),
                "upload_ms": round(r["upload_ms"], 3),
                "p50_ms": round(r["p50_ms"], 4),
                "p95_ms": round(r["p95_ms"], 4),
                "mean_ms": round(r["mean_ms"], 4),
                "fps_p50": round(r["fps_p50"], 1),
            }
        return {
            "compute": f"{p['adapter_name']} {p['backend']} GPU" if env["device"]["gpu_used"] else CPU_TAG,
            "device_envelope": env["device"],
            "adapter": p["adapter_name"],
            "backend": p["backend"],
            "build_profile": p["build_profile"],
            "resolution": f"{p['width']}x{p['height']}",
            "frames_per_scale": p["frames"],
            "theme": p["theme"],
            "process_wall_ms": round(ms, 1),
            "scales": scales,
            "gates_p50_ms": {"1000": 4.0, "25000": 8.3},
        }

    # -- 6. scientific plotter -----------------------------------------------------------------

    def simulate_rc(self, out_dir: str, backend: str = "rustspice") -> tuple[float, dict]:
        return self.rs(["sim", "rc.rschem", "--backend", backend, "--out-dir", out_dir], cwd=self.tmp,
                       what=f"sim rc {backend}")

    def plots(self) -> dict:
        write_json(self.tmp / "rc.rschem", RC_SHEET)
        _, env = self.simulate_rc("plot_rc")
        raw = Path(env["payload"]["raw_path"])
        f_pole = 1.0 / (2.0 * math.pi * R_OHM * C_F)
        out: dict = {"bode_rc_rustspice": {}, "smith_28ghz_rustems_l_b": {}}
        for ext in ("svg", "pdf", "png"):
            dst = self.tmp / f"bode_rc.{ext}"
            row = self.repeat(["plot", str(raw), "--kind", "bode", "--expr", "v(out)", "--out", str(dst)], out=dst)
            bode = row["_envelope"]["payload"]["summary"]["bode"]
            out["bode_rc_rustspice"][ext] = self.strip(row)
            out["bode_rc_rustspice"]["bw_3db_hz"] = round(bode["bw_3db_hz"], 3)
            out["bode_rc_rustspice"]["dc_gain_db"] = round(bode["dc_gain_db"], 6)
        bw = out["bode_rc_rustspice"]["bw_3db_hz"]
        out["bode_rc_rustspice"]["analytic_pole_hz"] = round(f_pole, 3)
        out["bode_rc_rustspice"]["bw_rel_err_vs_analytic"] = float(f"{abs(bw - f_pole) / f_pole:.3e}")
        out["bode_rc_rustspice"]["dataset"] = "RustSpice .raw of R = 1 kOhm, C = 1 nF low-pass (200 pts/dec)"
        if L_B_S2P.is_file():
            for ext in ("svg", "pdf", "png"):
                dst = self.tmp / f"smith.{ext}"
                row = self.repeat(["plot", str(L_B_S2P), "--kind", "smith", "--expr", "s11", "--expr", "s22",
                                   "--out", str(dst)], out=dst)
                traces = row["_envelope"]["payload"]["traces"]
                out["smith_28ghz_rustems_l_b"][ext] = self.strip(row)
                out["smith_28ghz_rustems_l_b"]["points_per_trace"] = traces[0]["points"]
            out["smith_28ghz_rustems_l_b"]["dataset"] = "RustEMS examples/ihp_28ghz_lna_rsi/evolved/L_b.s2p (S11, S22)"
        else:
            out["smith_28ghz_rustems_l_b"] = {"status": "skipped: RustEMS L_b.s2p not found next to RustSchem"}
        out["figure_pixels"] = "1200x720"
        out["ten_million_point_mipmap"] = self.ten_million_points()
        return out

    def test_binary(self, package: str, test: str) -> Path | None:
        argv = ["cargo", "test", "--release", "-p", package, "--test", test, "--no-run", "--message-format=json"]
        env = dict(self.env, CARGO_TARGET_DIR=str(self.cargo_target))
        proc = subprocess.run(argv, cwd=MODULE_ROOT, env=env, capture_output=True, text=True, timeout=3600, check=False)
        exe = None
        for line in proc.stdout.splitlines():
            try:
                msg = json.loads(line)
            except json.JSONDecodeError:
                continue
            if msg.get("reason") == "compiler-artifact" and msg.get("executable") and msg["target"]["name"] == test:
                exe = Path(msg["executable"])
        if proc.returncode != 0 or exe is None:
            log(f"could not build {package}/{test}: {proc.stderr[-800:]}")
            return None
        return exe

    def ten_million_points(self) -> dict:
        name = "ten_million_point_waveform_first_frame_and_120fps_zoom"
        exe = self.test_binary("rustschem-render", "phase6_plot_engine")
        if exe is None:
            return {"status": "not_run: test binary failed to build"}
        pat = re.compile(r"10M build ([0-9.]+) ms, first SVG ([0-9.]+) ms, median query \+ SVG ([0-9.]+) ms \(([0-9.]+) FPS\)")
        build, first, median, fps = [], [], [], []
        for _ in range(3):
            proc = subprocess.run([str(exe), name, "--exact", "--nocapture", "--test-threads=1"],
                                  cwd=MODULE_ROOT / "crates" / "rustschem-render", env=self.env,
                                  capture_output=True, text=True, timeout=600, check=False)
            m = pat.search(proc.stderr + proc.stdout)
            if proc.returncode != 0 or not m:
                return {"status": f"failed (exit {proc.returncode})", "stderr_tail": proc.stderr[-400:]}
            for arr, val in zip((build, first, median, fps), m.groups()):
                arr.append(float(val))
        return {
            "compute": CPU_TAG,
            "source": f"crates/rustschem-render/tests/phase6_plot_engine.rs::{name} (cargo test --release, 3 invocations)",
            "points": 10_000_000,
            "zoom_pan_frames_per_invocation": 200,
            "viewport_columns": 1200,
            "mipmap_build_ms_median": round(statistics.median(build), 3),
            "first_frame_ms_median": round(statistics.median(first), 3),
            "zoom_pan_query_plus_svg_median_ms": round(statistics.median(median), 4),
            "zoom_pan_fps_median": round(statistics.median(fps), 1),
            "samples": {"build_ms": build, "first_frame_ms": first, "zoom_median_ms": median},
            "gates": {"first_frame_ms": 100.0, "zoom_fps": 120.0},
        }

    # -- 7. interactive tuner ------------------------------------------------------------------

    def tuner(self) -> dict:
        out: dict = {}
        name = "interactive_tuner_20_step_latency_under_50ms_and_cancel"
        exe = self.test_binary("rustschem-app", "phase5_state_tuner")
        if exe is not None and self.rustspice is not None:
            pat = re.compile(r"RustSpice 20 steps: P50 ([0-9.]+)(ms|µs|s), P95 ([0-9.]+)(ms|µs|s)")
            ui = re.compile(r"UI submissions: ([0-9.]+)(ms|µs|ns|s), ([0-9.]+)(ms|µs|ns|s)")
            scale = {"s": 1e3, "ms": 1.0, "µs": 1e-3, "ns": 1e-6}
            p50, p95, sub1, sub2 = [], [], [], []
            for _ in range(3):
                proc = subprocess.run([str(exe), name, "--exact", "--nocapture", "--test-threads=1"],
                                      cwd=MODULE_ROOT / "crates" / "rustschem-app", env=self.env,
                                      capture_output=True, text=True, timeout=600, check=False)
                text = proc.stderr + proc.stdout
                m, u = pat.search(text), ui.search(text)
                if proc.returncode != 0 or not m:
                    out["library_20_step"] = {"status": f"failed (exit {proc.returncode})"}
                    break
                p50.append(float(m.group(1)) * scale[m.group(2)])
                p95.append(float(m.group(3)) * scale[m.group(4)])
                if u:
                    sub1.append(float(u.group(1)) * scale[u.group(2)] * 1e3)
                    sub2.append(float(u.group(3)) * scale[u.group(4)] * 1e3)
            else:
                out["library_20_step"] = {
                    "compute": CPU_TAG,
                    "source": f"crates/rustschem-app/tests/phase5_state_tuner.rs::{name} (3 invocations)",
                    "what": "TunerSession::run_sync_step: param edit -> netlist -> real RustSpice OP -> raw parse",
                    "p50_ms_median": round(statistics.median(p50), 3),
                    "p95_ms_median": round(statistics.median(p95), 3),
                    "samples_p50_ms": p50,
                    "async_submit_us_median": round(statistics.median(sub1), 1) if sub1 else None,
                    "retrigger_cancel_submit_us_median": round(statistics.median(sub2), 1) if sub2 else None,
                    "gate_p50_ms": 50.0,
                }
        else:
            out["library_20_step"] = {"status": "not_run: test binary or RustSpice unavailable"}

        if self.rustspice is None:
            out["cli_20_step"] = {"status": "not_run: RustSpice unavailable"}
            return out
        write_json(self.tmp / "divider.rschem", DIVIDER_SHEET)
        samples, worst = [], 0.0
        for step in range(1, 21):
            r2 = 1000.0 + 100.0 * step
            ms, env = self.rs(["sim", "divider.rschem", "--param", f"R2.r={r2:g}", "--analysis", "op",
                               "--out-dir", f"tuner/{step:02d}"], cwd=self.tmp, what="sim divider")
            v_out = env["payload"]["op_nodes"]["out"]
            worst = max(worst, abs(v_out - 2.0 * r2 / (1000.0 + r2)))
            samples.append(ms)
        s = sorted(samples)
        out["cli_20_step"] = {
            "compute": CPU_TAG,
            "what": "20 sequential `rustschem sim divider.rschem --param R2.r=<1.1k..3k> --analysis op` processes (spawn + netlist + RustSpice + raw parse)",
            "p50_ms": round(s[9], 3),
            "p95_ms": round(s[18], 3),
            "max_ms": round(s[-1], 3),
            "max_abs_err_vs_analytic_v": float(f"{worst:.3e}"),
        }
        return out

    # -- 8. agent loop extras (ERC / auto-layout) ----------------------------------------------

    def agent_loop(self) -> dict:
        rows = {}
        for sheet in ("diff_amp", "folded_cascode_ota", "bandgap", "ring_osc", "lna_28ghz_em"):
            row = self.repeat(["erc", f"fixtures/canonical/{sheet}.rschem"])
            p = row["_envelope"]["payload"]
            rows[f"erc_{sheet}"] = dict(self.strip(row), errors=p.get("error_count", p.get("errors")),
                                        warnings=p.get("warning_count", p.get("warnings")))
        for sheet in ("diff_amp", "folded_cascode_ota"):
            dst = self.tmp / f"auto_{sheet}.rschem"
            row = self.strip(self.repeat(["auto-layout", f"fixtures/canonical/{sheet}.rschem", "--out", str(dst)]))
            rows[f"auto_layout_{sheet}"] = row
        return rows

    # -- 9. same-host black-box comparison -----------------------------------------------------

    def vs_ngspice(self) -> dict:
        if self.ngspice is None or self.rustspice is None:
            return {"status": "not_run: ngspice or RustSpice unavailable"}
        write_json(self.tmp / "rc.rschem", RC_SHEET)
        t_rs, t_ng, t_ng_direct, t_rs_direct = [], [], [], []
        raw_rs = raw_ng = None
        for i in range(self.runs):  # interleaved so drift affects every row equally
            ms, env = self.simulate_rc(f"vs/rs{i}", "rustspice")
            t_rs.append(ms)
            raw_rs, deck_rs = Path(env["payload"]["raw_path"]), Path(env["payload"]["netlist_path"])
            ms, env = self.simulate_rc(f"vs/ng{i}", "ngspice")
            t_ng.append(ms)
            raw_ng, deck_ng = Path(env["payload"]["raw_path"]), Path(env["payload"]["netlist_path"])
            ms, proc = run([str(self.ngspice), "-b", "-r", f"direct_ng{i}.raw", "-o", f"direct_ng{i}.log",
                            str(deck_ng)], self.tmp, self.env)
            assert proc.returncode == 0, proc.stderr
            t_ng_direct.append(ms)
            ms, proc = run([str(self.rustspice), "run", str(deck_rs), "--raw", f"direct_rs{i}.raw",
                            "--format", "json"], self.tmp, self.env)
            assert proc.returncode == 0, proc.stderr
            t_rs_direct.append(ms)

        rs, ng = parse_raw(raw_rs), parse_raw(raw_ng)
        op_rs, op_ng = find_plot(rs, "operating point"), find_plot(ng, "operating point")
        op_err = max(norm_err(op_rs[v], op_ng[v]) for v in ("v(in)", "v(out)"))
        ac_rs, ac_ng = find_plot(rs, "ac analysis"), find_plot(ng, "ac analysis")
        f_rs = [abs(f) for f in ac_rs["frequency"]]
        f_ng = [abs(f) for f in ac_ng["frequency"]]
        grid_err = max(abs(a - b) / b for a, b in zip(f_rs, f_ng))
        ac_err = max(abs(a - b) / abs(b) for a, b in zip(ac_rs["v(out)"], ac_ng["v(out)"]))
        ac_analytic = max(
            abs(a - 1 / complex(1.0, 2 * math.pi * f * R_OHM * C_F)) / abs(1 / complex(1.0, 2 * math.pi * f * R_OHM * C_F))
            for a, f in zip(ac_rs["v(out)"], f_rs))
        tr_rs, tr_ng = find_plot(rs, "transient"), find_plot(ng, "transient")
        tran_err = 0.0
        for node in ("v(in)", "v(out)"):
            on_grid = [interp(tr_ng["time"], tr_ng[node], t) for t in tr_rs["time"]]
            tran_err = max(tran_err, norm_err(tr_rs[node], on_grid))
        worst = max(op_err, ac_err, tran_err)
        return {
            "compute": CPU_TAG,
            "circuit": "RC low-pass R = 1 kOhm, C = 1 nF, 100 kHz sine: .op + .ac dec 200 1k-100meg + .tran 10n 40u",
            "points": {"ac": len(f_rs), "tran_rustspice": len(tr_rs["time"]), "tran_ngspice": len(tr_ng["time"])},
            "wall_ms": {
                "rustschem_sim_backend_rustspice": stats(t_rs),
                "rustschem_sim_backend_ngspice": stats(t_ng),
                "direct_ngspice_b": stats(t_ng_direct),
                "direct_rustspice_run": stats(t_rs_direct),
            },
            "agreement": {
                "op_max_rel_err": float(f"{op_err:.3e}"),
                "ac_grid_max_rel_err": float(f"{grid_err:.3e}"),
                "ac_vout_complex_max_rel_err": float(f"{ac_err:.3e}"),
                "ac_vout_rustspice_vs_analytic_max_rel_err": float(f"{ac_analytic:.3e}"),
                "tran_max_abs_err_over_max_ref": float(f"{tran_err:.3e}"),
                "tolerance": PARITY_TOL,
                "passed": worst <= PARITY_TOL,
            },
        }

    def vs_qucs(self) -> dict:
        if self.qucs is None:
            return {"installed": False, "status": "not_installed_on_host"}
        src = MODULE_ROOT / "fixtures" / "qucs_compat" / "rc_lowpass.sch"
        work = self.tmp / "qucs"
        work.mkdir(exist_ok=True)
        sch = work / "rc_lowpass.sch"
        shutil.copyfile(src, sch)

        def qucs(args: list[str], env: dict | None = None) -> tuple[float, subprocess.CompletedProcess]:
            return run([str(self.qucs), *args], work, env or self.env, timeout=60)

        _, help_proc = qucs(["--help"])
        help_text = (help_proc.stdout + help_proc.stderr).decode(errors="replace").lower()
        _, off = qucs(["--version"], dict(self.env, QT_QPA_PLATFORM="offscreen"))
        off_text = (off.stdout + off.stderr).decode(errors="replace").lower()

        t_q_net, t_q_svg, t_q_png, t_q_pdf = [], [], [], []
        t_r_imp, t_r_net, t_r_svg, t_r_png, t_r_pdf = [], [], [], [], []
        imp_env = None
        for _ in range(self.runs):
            ms, p = qucs(["-n", "-i", sch.name, "-o", "q.cir", "--ngspice"])
            assert p.returncode == 0 and (work / "q.cir").is_file(), p.stderr
            t_q_net.append(ms)
            for arr, ext in ((t_q_svg, "svg"), (t_q_png, "png"), (t_q_pdf, "pdf")):
                ms, p = qucs(["-p", "-i", sch.name, "-o", f"q.{ext}"])
                assert p.returncode == 0 and (work / f"q.{ext}").is_file(), p.stderr
                arr.append(ms)
            ms, imp_env = self.rs(["import", "--from", "qucs", sch.name, "--out", "r.rschem", "--force"], cwd=work)
            t_r_imp.append(ms)
            ms, _ = self.rs(["netlist", "r.rschem", "--dialect", "ngspice", "--out", "r.cir"], cwd=work)
            t_r_net.append(ms)
            for arr, ext in ((t_r_svg, "svg"), (t_r_png, "png"), (t_r_pdf, "pdf")):
                ms, _ = self.rs(["render", "r.rschem", "--out", f"r.{ext}", "--device", "cpu"], cwd=work)
                arr.append(ms)

        def elements(path: Path) -> dict[str, str]:
            """R/C/L/V element cards before any `.control` block (qucs-s appends one)."""
            out = {}
            for line in path.read_text(errors="replace").splitlines():
                tok = line.split()
                if tok and tok[0].lower() == ".control":
                    break
                if len(tok) >= 4 and re.fullmatch(r"[RCLV][A-Za-z0-9_]*", tok[0], re.IGNORECASE):
                    out[tok[0].upper()] = " ".join(tok[3:]).upper()
            return out

        def si(text: str) -> float | None:
            m = re.match(r"([-+0-9.eE]+)(MEG|[FPNUMKG])?", text)
            if not m:
                return None
            mult = {"F": 1e-15, "P": 1e-12, "N": 1e-9, "U": 1e-6, "M": 1e-3, "K": 1e3, "MEG": 1e6, "G": 1e9}
            return float(m.group(1)) * mult.get(m.group(2) or "", 1.0)

        q_el, r_el = elements(work / "q.cir"), elements(work / "r.cir")
        value_match = {}
        for ref in sorted(set(q_el) & set(r_el)):
            if ref[0] in "RC":
                value_match[ref] = si(q_el[ref].split()[0]) == si(r_el[ref].split()[0])
        diags = sorted({d["code"] for d in imp_env["payload"].get("diagnostics") or []})
        return {
            "installed": True,
            "version": self.tools_cache["qucs_s"]["version"],
            "compute": CPU_TAG,
            "fixture": "fixtures/qucs_compat/rc_lowpass.sch (Qucs-S 26.1.1 schematic)",
            "headless_notes": {
                "qt_offscreen_platform_plugin": "unavailable" if "could not find the qt platform plugin" in off_text else "available",
                "netlist_and_print_ran_without_window": True,
                "cli_help_mentions": {k: k in help_text for k in ("json", "layout", "adjoint", "erc")},
            },
            "wall_ms": {
                "qucs_s_netlist_ngspice": stats(t_q_net),
                "qucs_s_print_svg": stats(t_q_svg),
                "qucs_s_print_png": stats(t_q_png),
                "qucs_s_print_pdf": stats(t_q_pdf),
                "rustschem_import_qucs": stats(t_r_imp),
                "rustschem_netlist_ngspice": stats(t_r_net),
                "rustschem_render_svg": stats(t_r_svg),
                "rustschem_render_png": stats(t_r_png),
                "rustschem_render_pdf": stats(t_r_pdf),
            },
            "outputs": {
                "qucs_s_png_pixels": "x".join(map(str, png_size(work / "q.png"))),
                "rustschem_png_pixels": "x".join(map(str, png_size(work / "r.png"))),
                "qucs_s_svg_bytes": (work / "q.svg").stat().st_size,
                "rustschem_svg_bytes": (work / "r.svg").stat().st_size,
            },
            "netlist_crosscheck": {
                "qucs_s_elements": sorted(q_el),
                "rustschem_elements": sorted(r_el),
                "same_element_set": sorted(q_el) == sorted(r_el),
                "rc_values_equal": value_match,
                "source_cards": {ref: {"qucs_s": q_el.get(ref), "rustschem": r_el.get(ref)}
                                 for ref in sorted(set(q_el) | set(r_el)) if ref.startswith("V")},
                "rustschem_import_diagnostics": diags,
            },
        }

    def vs_xschem(self) -> dict:
        if self.xschem is None:
            return {"installed": False, "status": "not_installed_on_host", "comparison": None}
        return {"installed": True, "status": "installed but not benchmarked by this campaign",
                "version": self.tools_cache["xschem"]["version"]}

    # -- assets --------------------------------------------------------------------------------

    def assets(self) -> dict:
        """Paper & Ink light-theme showcase PNGs for README.md / docs (rendered by this binary)."""
        ASSETS.mkdir(parents=True, exist_ok=True)
        made: dict[str, dict] = {}
        for sheet in ("diff_amp", "lna_28ghz_em"):
            dst = ASSETS / f"{sheet}_paper_light.png"
            for width, height in ((1800, 1125), (1600, 1000)):  # largest size that stays < 200 KB
                self.rs(["render", f"fixtures/canonical/{sheet}.rschem", "--out", str(dst), "--theme",
                         "paper-light", "--device", "cpu", "--width", str(width), "--height", str(height)])
                info = compact_png(dst)
                if dst.stat().st_size < 200_000:
                    break
            made[dst.name] = dict(info, source=f"rustschem render fixtures/canonical/{sheet}.rschem --theme paper-light")
        _, env = self.simulate_rc("asset_rc")
        dst = ASSETS / "bode_paper_light.png"
        self.rs(["plot", env["payload"]["raw_path"], "--kind", "bode", "--expr", "v(out)", "--theme", "paper_light",
                 "--title", "RustSpice RC low-pass (R = 1 kOhm, C = 1 nF)", "--out", str(dst)])
        made[dst.name] = dict(compact_png(dst), source="rustschem plot <RustSpice rc_lowpass.raw> --kind bode")
        if L_B_S2P.is_file():
            dst = ASSETS / "smith_28ghz_paper_light.png"
            self.rs(["plot", str(L_B_S2P), "--kind", "smith", "--expr", "s11", "--expr", "s22", "--theme",
                     "paper_light", "--title", "RustEMS L_b spiral, IHP SG13G2 28 GHz LNA", "--out", str(dst)])
            made[dst.name] = dict(compact_png(dst), source="rustschem plot <RustEMS L_b.s2p> --kind smith")
        for name, info in made.items():
            path = ASSETS / name
            info.update(pixels="x".join(map(str, png_size(path))), bytes=path.stat().st_size,
                        sha256=sha256_file(path))
        return made


# Home, temp and redaction markers that must never reach the published receipt.
LOCAL_PATH_RE = re.compile(r"/(?:Users|home|private|var/folders)/|<redacted>")


def scrub(receipt: dict, tmp: Path) -> str:
    text = json.dumps(receipt, indent=2, ensure_ascii=False) + "\n"
    for needle in (str(tmp), str(Path.home()), str(REPO_ROOT)):
        text = text.replace(needle, "<redacted>")
    leak = LOCAL_PATH_RE.search(text)
    if leak:
        raise SystemExit(f"receipt would leak a local path ({leak.group(0)!r}); refusing to write it")
    return text


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--runs", type=int, default=7, help="repetitions per timed CLI cell (default 7)")
    ap.add_argument("--no-assets", action="store_true", help="do not re-render docs/assets/*_paper_light.png")
    ap.add_argument("--out", type=Path, default=RECEIPT, help="receipt path (default docs/benchmarks/receipt.json)")
    args = ap.parse_args()
    cargo_target = Path(os.environ.get("CARGO_TARGET_DIR") or REPO_ROOT / ".work" / "target" / "RustSchem")

    with tempfile.TemporaryDirectory(prefix="rustschem-campaign-") as tmp_name:
        tmp = Path(tmp_name)
        c = Campaign(args.runs, tmp, cargo_target)
        started = dt.datetime.now(dt.timezone.utc)
        log(f"rustschem: {rel(c.bin)} ({c.bin_via}); runs per cell: {args.runs}")
        host = c.host()
        toolchain = c.toolchain()
        c.tools_cache = c.tools()
        log("stage 1/8: CLI startup")
        startup = c.startup()
        log("stage 2/8: netlist export (4 sheets x 5 dialects)")
        netlists = c.netlists()
        log("stage 3/8: publication rendering")
        renders = c.renders()
        log("stage 4/8: Retina GPU frame benchmark (600 frames x 4 scales)")
        gpu = c.gpu_bench()
        log("stage 5/8: scientific plotter + 10M-point mipmap")
        plots = c.plots()
        log("stage 6/8: Interactive Tuner 20-step loop")
        tuner = c.tuner()
        log("stage 7/8: agent loop (ERC / auto-layout)")
        agent = c.agent_loop()
        log("stage 8/8: same-host black-box comparison (ngspice, qucs-s, xschem)")
        comparison = {"ngspice": c.vs_ngspice(), "qucs_s": c.vs_qucs(), "xschem": c.vs_xschem()}
        assets = {} if args.no_assets else c.assets()
        host["load_avg_1m_at_end"] = round(os.getloadavg()[0], 2)
        finished = dt.datetime.now(dt.timezone.utc)

        receipt = {
            "schema": "rustschem.benchmark-receipt.v1",
            "generated_by": "benchmarks/run_campaign.py",
            "date_utc": started.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "campaign_wall_s": round((finished - started).total_seconds(), 1),
            "host": host,
            "toolchain": toolchain,
            "tools": c.tools_cache,
            "methodology": {
                "timed_binary": "LLVM `cargo build --release` rustschem (see toolchain.rustschem.sha256)",
                "runs_per_cell": args.runs,
                "statistic": "median of process wall-clock (fork + exec + run + exit, measured from Python "
                             "time.perf_counter_ns); min / max / nearest-rank p95 also recorded",
                "internal_wall_ms": "the envelope `wall_ms` reported by `--timing` (in-process work only)",
                "cold_start_note": "`first_invocation_ms` is the first exec in this campaign; the OS file cache "
                                   "is not purged (no sudo), so it is a warm-cache first run, not a reboot-cold run",
                "compute_tagging": "each stage is tagged from the rusteda.v1 `device.gpu_used` field: "
                                   f"'{CPU_TAG}' for CPU-only stages, '<adapter> <backend> GPU' when the GPU ran",
                "gpu_participation": f"only `rustschem bench` uses the GPU; every other stage is {CPU_TAG}",
                "isolation": "XDG_CONFIG_HOME points at a throwaway directory so no user TOML plugins load; "
                             "all outputs go to a temporary directory",
                "quiet_host": "no compiler or other benchmark running (host.build_processes_running_at_start); "
                              "background desktop applications were not stopped; the 1-minute load average "
                              "recorded at start and end includes the campaign's own processes",
            },
            "cli_startup": startup,
            "netlist_export": netlists,
            "publication_render": renders,
            "gpu_retina_frame_bench": gpu,
            "scientific_plotter": plots,
            "interactive_tuner": tuner,
            "agent_loop": agent,
            "same_host_comparison": comparison,
            "doc_assets": assets,
        }
        text = scrub(receipt, tmp)
    if len(text.encode()) > RECEIPT_MAX_BYTES:
        raise SystemExit(f"receipt is {len(text.encode())} bytes (> {RECEIPT_MAX_BYTES})")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(text)
    log(f"wrote {rel(args.out)} ({len(text.encode())} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
