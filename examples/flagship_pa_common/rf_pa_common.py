#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Shared helpers for the four 28 GHz IHP SG13G2 flagship PA pipelines (PA-A..PA-D).

All binaries, PDK snapshots, OSDI libraries, and optional black-box referee tools
(ngspice, klayout, palace) are resolved from environment variables or standard
repository-relative `.work/` locations with zero hardcoded machine paths.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from typing import Any

# Reuse the canonical RustSchem CLI and plotting wrappers from Flagship A.
sys.dont_write_bytecode = True
_FLAGSHIP_A_DIR = Path(__file__).resolve().parents[1] / "flagship_ihp_ota_bandgap"
if str(_FLAGSHIP_A_DIR) not in sys.path:
    sys.path.insert(0, str(_FLAGSHIP_A_DIR))

from run_flagship_a import (  # noqa: E402, F401
    FORMATS,
    ROOT,
    WORK,
    build,
    cli,
    db,
    edit,
    erc,
    part,
    publish,
    raw,
    relative,
    render,
    require,
    tool,
    write_json,
)

REPO_ROOT = ROOT.parents[1]
MODULES = REPO_ROOT / "modules"
OSDI_DIR_DEFAULT = WORK / "osdi"
SOA_IHP_REL = MODULES / "RustSpice" / "crates" / "rustspice-cli" / "soa" / "ihp-sg13g2.soa.toml"


def sha256_file(path: Path) -> str:
    """Return `sha256:<hex>` of a file."""
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return "sha256:" + h.hexdigest()


def optional_tool(env_var: str, module: str | None = None, exe_name: str | None = None) -> Path | None:
    """Resolve an optional binary from env, `.work/target/<Module>/release/`, or `PATH`."""
    val = os.getenv(env_var)
    if val:
        p = Path(val).expanduser()
        if p.is_file():
            return p.resolve()
        found = shutil.which(val)
        return Path(found).resolve() if found else None
    name = exe_name or (module.lower() if module else env_var.lower())
    if module:
        cand = WORK / "target" / module / "release" / name
        if cand.is_file():
            return cand.resolve()
    found = shutil.which(name)
    return Path(found).resolve() if found else None


def _hbt_subckt_shadows_m(pdk_root: Path) -> bool:
    """Return True if `.subckt npn13G2` declares a formal or `.param` `m=` that swallows `m=N`."""
    hbt_lib = pdk_root / "libs.tech" / "ngspice" / "models" / "sg13g2_hbt_mod.lib"
    if not hbt_lib.is_file():
        return False
    in_subckt = False
    in_decl = False
    assigns_m = re.compile(r"(?:^|[\s+])m\s*=")
    try:
        for line in hbt_lib.read_text(encoding="utf-8", errors="replace").splitlines():
            stripped = line.strip()
            if not stripped or stripped.startswith("*"):
                continue
            low = stripped.lower()
            if stripped.startswith("+"):
                if in_decl and assigns_m.search(low):
                    return True
                continue
            if not in_subckt:
                if re.match(r"^\.subckt\s+npn13g2(?:\s|$)", low):
                    in_subckt = True
                    in_decl = True
                    if assigns_m.search(low):
                        return True
                continue
            if low.startswith(".ends"):
                break
            if re.match(r"^\.params?(?:\s|$)", low):
                in_decl = True
                if assigns_m.search(low):
                    return True
            else:
                in_decl = False
    except OSError:
        return False
    return False


def ihp_pdk_snapshot(pdk_root: Path) -> str:
    """Return the content-addressed snapshot directory name (or basename) for an IHP PDK root."""
    resolved = pdk_root.resolve()
    if resolved.parent.name == "root" and resolved.parent.parent.name:
        return resolved.parent.parent.name
    return resolved.name


def _select_best_ihp_snapshot(candidates: list[Path]) -> Path | None:
    valid = [
        c.resolve()
        for c in candidates
        if (c / "libs.tech" / "ngspice" / "models" / "cornerHBT.lib").is_file()
    ]
    if not valid:
        return None

    def _key(c: Path) -> tuple[bool, bool, int, str]:
        hbt = c / "libs.tech" / "ngspice" / "models" / "sg13g2_hbt_mod.lib"
        drc = c / "libs.tech" / "klayout" / "tech" / "drc" / "ihp-sg13g2.drc"
        try:
            mtime_ns = hbt.stat().st_mtime_ns
        except OSError:
            mtime_ns = 0
        # Prefer snapshots that do NOT shadow `m=1`, ship the KLayout DRC deck, and are newest.
        return (_hbt_subckt_shadows_m(c), not drc.is_file(), -mtime_ns, ihp_pdk_snapshot(c))

    return min(valid, key=_key)


def find_ihp_pdk() -> Path:
    """Locate the IHP SG13G2 PDK root (directory containing `libs.tech/`).

    When scanning a directory of snapshots, prefers snapshots whose `.subckt npn13G2`
    does not declare a formal `+m=1` parameter (which silently swallows SPICE `m=N`
    multiplicity in both RustSpice and ngspice-47).
    """
    for env_var in ("RUSTEDA_IHP_PDK_ROOT", "IHP_PDK_ROOT", "PDK_ROOT"):
        raw_val = os.getenv(env_var)
        if not raw_val:
            continue
        base = Path(raw_val).expanduser()
        for cand in (base, base / "ihp-sg13g2", base / "root" / "ihp-sg13g2"):
            if (cand / "libs.tech" / "ngspice" / "models" / "cornerHBT.lib").is_file():
                return cand.resolve()
        if base.is_dir():
            best = _select_best_ihp_snapshot(list(base.glob("*/root/ihp-sg13g2")))
            if best is not None:
                return best
    # Fall back to the standard user-local cache directory used by `rusteda pdk`.
    cache_root = Path.home() / "pdks" / "ihp-open-pdk"
    if cache_root.is_dir():
        best = _select_best_ihp_snapshot(list(cache_root.glob("*/root/ihp-sg13g2")))
        if best is not None:
            return best
    raise RuntimeError(
        "IHP SG13G2 PDK not found; set RUSTEDA_IHP_PDK_ROOT, IHP_PDK_ROOT, or PDK_ROOT"
    )


def find_osdi(name: str) -> Path:
    """Locate a compiled `.osdi` compact model in `RUSTEDA_OSDI_DIR` or `.work/osdi/`."""
    search_dirs: list[Path] = []
    env_dir = os.getenv("RUSTEDA_OSDI_DIR")
    if env_dir:
        search_dirs.append(Path(env_dir).expanduser())
    search_dirs.append(OSDI_DIR_DEFAULT)
    for directory in search_dirs:
        cand = directory / name
        if cand.is_file():
            return cand.resolve()
    raise RuntimeError(f"Missing OSDI library {name}; checked {[str(d) for d in search_dirs]}")


def setup_pa(name: str, extra_args: Any = None) -> tuple[argparse.Namespace, dict[str, Path | None]]:
    """Parse CLI args, resolve RustEDA & referee tools, and chdir into `--out-dir`."""
    parser = argparse.ArgumentParser(description=f"Run 28 GHz IHP SG13G2 flagship {name}")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=WORK / "rustschem-gates" / "phase7-rfpa" / name,
    )
    parser.add_argument("--rustschem", default=None)
    parser.add_argument("--skip-referees", action="store_true", help="Skip optional external tools")
    parser.add_argument("--require-referees", action="store_true",
                        help="Fail if ngspice or klayout is missing, or if any check was skipped")
    parser.add_argument("--threads", type=int, default=4)
    if extra_args is not None:
        extra_args(parser)
    args = parser.parse_args()

    if args.rustschem:
        os.environ["RUSTSCHEM_BIN"] = args.rustschem

    bins: dict[str, Path | None] = {
        "rustschem": tool("RUSTSCHEM_BIN", "RustSchem"),
        "rustspice": tool("RUSTSCHEM_RUSTSPICE", "RustSpice"),
        "rustems": tool("RUSTSCHEM_RUSTEMS", "RustEMS"),
        "rustlayout": tool("RUSTLAYOUT_BIN", "RustLayout"),
        "rustdrc": tool("RUSTDRC_BIN", "RustDRC"),
        "rustlvs": tool("RUSTLVS_BIN", "RustLVS"),
        "rustrcx": tool("RUSTRCX_BIN", "RustRCX"),
        "rusteda": optional_tool("RUSTEDA_BIN", "RustEDA", "rusteda"),
        "ngspice": optional_tool("NGSPICE", exe_name="ngspice")
        or optional_tool("RUSTSCHEM_NGSPICE", exe_name="ngspice"),
        "klayout": optional_tool("KLAYOUT_BIN", exe_name="klayout"),
        "palace": optional_tool("PALACE_BIN", exe_name="palace")
        or (
            (WORK / "referee-tools" / "palace" / "bin" / "palace").resolve()
            if (WORK / "referee-tools" / "palace" / "bin" / "palace").is_file()
            else None
        ),
    }
    require(bins["rusteda"] is not None, "Build RustEDA CLI (`apps/`) or set RUSTEDA_BIN")
    if args.require_referees and not args.skip_referees:
        for ref in ("ngspice", "klayout"):
            require(bins[ref] is not None, f"Missing required referee `{ref}`")

    # Export canonical env vars so RustSchem / RustLayout / RustEDA subprocesses stay deterministic.
    os.environ["RUSTSCHEM_BIN"] = str(bins["rustschem"])
    os.environ["RUSTSCHEM_RUSTSPICE"] = str(bins["rustspice"])
    os.environ["RUSTSCHEM_RUSTEMS"] = str(bins["rustems"])
    os.environ["RUSTLAYOUT_BIN"] = str(bins["rustlayout"])
    os.environ["RUSTDRC_BIN"] = str(bins["rustdrc"])
    os.environ["RUSTLVS_BIN"] = str(bins["rustlvs"])
    os.environ["RUSTRCX_BIN"] = str(bins["rustrcx"])
    os.environ["RUSTEDA_BIN"] = str(bins["rusteda"])
    path_prefix = os.pathsep.join(
        str(p.parent) for k, p in bins.items() if p is not None and k.startswith("rust")
    )
    os.environ["PATH"] = path_prefix + os.pathsep + os.environ.get("PATH", "")

    pdk = find_ihp_pdk()
    os.environ["RUSTEDA_IHP_PDK_ROOT"] = str(pdk)
    os.environ["IHP_PDK_ROOT"] = str(pdk)
    if not os.getenv("RUSTEDA_OSDI_DIR") and OSDI_DIR_DEFAULT.is_dir():
        os.environ["RUSTEDA_OSDI_DIR"] = str(OSDI_DIR_DEFAULT.resolve())

    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    os.chdir(out_dir)
    os.environ["XDG_CONFIG_HOME"] = str(out_dir / ".config")
    Path(f"{name}_receipt.json").unlink(missing_ok=True)
    return args, bins


def skipped_checks(record: Any, path: str) -> list[str]:
    """Return the path of every check below `path` that did not run (`None` or `skipped: true`)."""
    if record is None:
        return [path]
    if isinstance(record, dict):
        if record.get("skipped"):
            return [path]
        return [p for key, value in record.items() if value is not None
                for p in skipped_checks(value, f"{path}.{key}")]
    if isinstance(record, list):
        return [p for i, value in enumerate(record) if value is not None
                for p in skipped_checks(value, f"{path}[{i}]")]
    return []


def stage_records(stages: dict[str, dict[str, Any]]) -> dict[str, Any]:
    """Return the receipt entries of all stages and which of the stages ran completely.

    `stages` maps the name of each stage to the receipt entries it produced. A stage is pending
    while an entry is missing or a check in it was skipped, for example because a referee is not
    installed; `checks_skipped` names those checks.
    """
    skipped = {
        name: [check for key, record in entries.items() for check in skipped_checks(record, key)]
        for name, entries in stages.items()
    }
    return {
        "stages_completed": [name for name, checks in skipped.items() if not checks],
        "stages_pending": [name for name, checks in skipped.items() if checks],
        "checks_skipped": [check for checks in skipped.values() for check in checks],
        **{key: record for entries in stages.values() for key, record in entries.items()},
    }


def require_complete(args: argparse.Namespace, receipt: dict[str, Any]) -> None:
    """With `--require-referees`, fail when any check of the finished run was skipped."""
    require(not (args.require_referees and receipt["stages_pending"]),
            f"--require-referees, but these checks did not run: {', '.join(receipt['checks_skipped'])}")


def run_cmd(
    cmd: list[str | Path],
    *,
    timeout: int = 300,
    check: bool = True,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run a subprocess with deterministic string arguments and clear diagnostics on failure."""
    str_cmd = [str(c) for c in cmd]
    proc = subprocess.run(
        str_cmd,
        cwd=str(cwd) if cwd else None,
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"Command failed (rc={proc.returncode}): {' '.join(str_cmd)}\n"
            f"--- stdout ---\n{proc.stdout[-2000:]}\n"
            f"--- stderr ---\n{proc.stderr[-2000:]}"
        )
    return proc


def run_rustspice(
    rustspice: Path,
    deck: Path,
    *,
    sp_json: Path | None = None,
    hb_json: Path | None = None,
    pss_json: Path | None = None,
    sweep_json: Path | None = None,
    hb_adjoint_json: Path | None = None,
    raw_path: Path | None = None,
    threads: int = 4,
    hb_gmres_threshold: int | None = None,
    soa_pdk: str | None = None,
    strict_soa: bool = False,
    extra_args: list[str] | None = None,
    timeout: int = 300,
) -> subprocess.CompletedProcess[str]:
    """Invoke `rustspice run` on `deck` with explicit structured output paths."""
    cmd: list[str | Path] = [rustspice, "run", deck, "--threads", str(threads)]
    if sp_json:
        cmd += ["--sp-json", sp_json]
    if hb_json:
        cmd += ["--hb-json", hb_json]
    if pss_json:
        cmd += ["--pss-json", pss_json]
    if sweep_json:
        cmd += ["--sweep-json", sweep_json]
    if hb_adjoint_json:
        cmd += ["--hb-adjoint-json", hb_adjoint_json]
    if raw_path:
        cmd += ["--raw", raw_path]
    if hb_gmres_threshold is not None:
        cmd += ["--hb-gmres-threshold", str(hb_gmres_threshold)]
    if soa_pdk:
        cmd += ["--soa-pdk", soa_pdk]
    if strict_soa:
        cmd += ["--strict-soa"]
    if extra_args:
        cmd += extra_args
    return run_cmd(cmd, timeout=timeout)


def run_rustlayout(rustlayout: Path, *args: str | Path, check: bool = True, timeout: int = 300) -> dict[str, Any]:
    """Invoke `rustlayout` with `--format json` and parse its output."""
    proc = run_cmd([rustlayout, *args, "--format", "json"], check=check, timeout=timeout)
    return json.loads(proc.stdout) if proc.stdout.strip() else {"returncode": proc.returncode}


def run_rusteda(rusteda: Path, *args: str | Path, check: bool = True, timeout: int = 600) -> dict[str, Any]:
    """Invoke `rusteda` CLI with `--format json` (if supported) and parse stdout."""
    proc = run_cmd([rusteda, *args], check=check, timeout=timeout)
    text = proc.stdout.strip()
    if text.startswith("{"):
        return json.loads(text)
    return {"returncode": proc.returncode, "stdout": text, "stderr": proc.stderr.strip()}


def parse_wrdata(path: Path, *, singlescale: bool = False) -> list[list[float]]:
    """Parse an ASCII `ngspice` `wrdata` file, collapsing duplicate time columns by default."""
    rows: list[list[float]] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if not parts:
            continue
        try:
            vals = [float(tok) for tok in parts]
        except ValueError:
            continue  # Skip optional `wr_vecnames` header row.
        if singlescale:
            rows.append(vals)
        else:
            # Default `ngspice wrdata` interleaves `(t, y1, t, y2, ...)`.
            require(len(vals) % 2 == 0, f"Unexpected interleaved wrdata width {len(vals)}")
            rows.append([vals[0], *vals[1::2]])
    require(len(rows) >= 2, f"Empty wrdata file {path}")
    return rows


def _interp_at(rows: list[list[float]], t_target: float) -> list[float]:
    if t_target <= rows[0][0]:
        return list(rows[0])
    if t_target >= rows[-1][0]:
        return list(rows[-1])
    lo, hi = 0, len(rows) - 1
    while hi - lo > 1:
        mid = (lo + hi) // 2
        if rows[mid][0] <= t_target:
            lo = mid
        else:
            hi = mid
    a, b = rows[lo], rows[hi]
    alpha = (t_target - a[0]) / (b[0] - a[0]) if b[0] > a[0] else 0.0
    return [a[i] + alpha * (b[i] - a[i]) for i in range(len(a))]


def fourier_last_period(
    rows: list[list[float]],
    freq_hz: float,
    col: int,
    harmonic: int = 1,
) -> tuple[float, complex]:
    """Compute exact DC average and peak complex phasor `V_pk * exp(j*phi)` over `[t_end - T, t_end]`.

    Uses linear endpoint interpolation so integration spans strictly one RF period `T = 1/freq_hz`
    even on adaptive transient grids.
    """
    period = 1.0 / freq_hz
    t_end = rows[-1][0]
    t_start = t_end - period
    require(rows[0][0] <= t_start + 1e-18, "Transient waveform shorter than one RF period")
    seg = [_interp_at(rows, t_start)]
    seg.extend(r for r in rows if t_start < r[0] < t_end)
    seg.append(list(rows[-1]))

    omega = 2.0 * math.pi * harmonic * freq_hz
    dc_acc = 0.0
    c_re = 0.0
    c_im = 0.0
    for a, b in zip(seg, seg[1:]):
        dt = b[0] - a[0]
        if dt <= 0.0:
            continue
        t0 = a[0] - t_start
        t1 = b[0] - t_start
        y0 = a[col]
        y1 = b[col]
        dc_acc += 0.5 * (y0 + y1) * dt
        # Simpson midpoint rule on the linearly interpolated segment is O(dt^3) and avoids leakage.
        tm = 0.5 * (t0 + t1)
        ym = 0.5 * (y0 + y1)
        c0, s0 = math.cos(omega * t0), -math.sin(omega * t0)
        cm, sm = math.cos(omega * tm), -math.sin(omega * tm)
        c1, s1 = math.cos(omega * t1), -math.sin(omega * t1)
        c_re += (y0 * c0 + 4.0 * ym * cm + y1 * c1) * (dt / 6.0)
        c_im += (y0 * s0 + 4.0 * ym * sm + y1 * s1) * (dt / 6.0)
    return dc_acc / period, complex(2.0 * c_re / period, 2.0 * c_im / period)


def run_klayout_drc(
    klayout: Path,
    pdk_root: Path,
    gds_path: Path,
    top_cell: str,
    report_path: Path,
    *,
    timeout: int = 300,
) -> dict[str, Any]:
    """Run the official IHP SG13G2 KLayout DRC deck and parse total violation items."""
    deck = pdk_root / "libs.tech" / "klayout" / "tech" / "drc" / "ihp-sg13g2.drc"
    require(deck.is_file(), f"Missing KLayout DRC deck at {deck}")
    run_cmd(
        [
            klayout,
            "-b",
            "-r",
            deck,
            "-rd",
            f"input={gds_path.resolve()}",
            "-rd",
            f"topcell={top_cell}",
            "-rd",
            f"report={report_path.resolve()}",
            "-rd",
            "feol=true",
            "-rd",
            "beol=true",
            "-rd",
            "density=false",
            "-rd",
            "offgrid=true",
            "-rd",
            "sanityRules=false",
            "-rd",
            "table_name=all",
        ],
        timeout=timeout,
    )
    text = report_path.read_text(encoding="utf-8") if report_path.is_file() else ""
    item_count = text.count("<item>")
    return {
        "tool": "klayout",
        "top_cell": top_cell,
        "report": relative(report_path) if report_path.is_relative_to(Path.cwd()) else str(report_path.name),
        "violations": item_count,
    }


def sp_two_port_metrics(s_mat: list[list[float]]) -> dict[str, float]:
    """Compute S-parameter dB magnitudes, Rollett K, mu_1, and Gmax (MAG/MSG) from 2x2 S."""
    s11, s12, s21, s22 = (complex(x[0], x[1]) for x in s_mat)
    delta = s11 * s22 - s12 * s21
    coupling = abs(s12 * s21)
    k = (1.0 - abs(s11) ** 2 - abs(s22) ** 2 + abs(delta) ** 2) / (2.0 * coupling) if coupling > 1e-30 else float("inf")
    mu1 = (1.0 - abs(s11) ** 2) / (abs(s22 - delta * s11.conjugate()) + coupling)
    if abs(s12) > 1e-30:
        msg = abs(s21) / abs(s12)
        gmax_lin = msg / (k + math.sqrt(max(0.0, (k - 1.0) * (k + 1.0)))) if (k >= 1.0 and math.isfinite(k)) else msg
    else:
        gmax_lin = abs(s21) ** 2 / max(1e-30, (1.0 - abs(s11) ** 2) * (1.0 - abs(s22) ** 2))
    return {
        "s11_db": db(max(abs(s11), 1e-15)),
        "s12_db": db(max(abs(s12), 1e-15)),
        "s21_db": db(max(abs(s21), 1e-15)),
        "s22_db": db(max(abs(s22), 1e-15)),
        "rollett_k": k,
        "mu_1": mu1,
        "gmax_db": 10.0 * math.log10(max(gmax_lin, 1e-30)),
    }


def sanitize_receipt_paths(obj: Any, work_root: Path | None = None) -> Any:
    """Recursively strip absolute machine-root prefixes from string values in receipts."""
    roots = [str(Path.cwd().resolve()) + "/", str(REPO_ROOT.resolve()) + "/"]
    if work_root is not None:
        roots.insert(0, str(work_root.resolve()) + "/")
    if isinstance(obj, dict):
        return {k: sanitize_receipt_paths(v, work_root) for k, v in obj.items()}
    if isinstance(obj, list):
        return [sanitize_receipt_paths(v, work_root) for v in obj]
    if isinstance(obj, str):
        out = obj
        for prefix in roots:
            if out.startswith(prefix):
                out = out[len(prefix):]
        home_prefix = str(Path.home().resolve()) + "/"
        if out.startswith(home_prefix):
            out = "~/" + out[len(home_prefix):]
        return out
    return obj
