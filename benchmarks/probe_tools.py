#!/usr/bin/env python3
"""Black-box external tool & PDK probe for RustSchem benchmarks and cross-validation.

Discovers companion RustEDA binaries (via env vars, relative `.work/target`, or `$PATH`)
and external reference tools (`ngspice`, `qucs-s`, `xschem`) without any hardcoded
local-machine absolute paths.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys


REPO_ROOT = Path(__file__).resolve().parents[3]


def probe_tool(
    name: str,
    exe: str,
    env_var: str | None = None,
    work_rel: str | None = None,
    version_args: list[str] | None = None,
) -> dict:
    path: Path | None = None
    via: str | None = None

    if env_var and os.environ.get(env_var):
        cand = Path(os.environ[env_var])
        if cand.is_file():
            path = cand
            via = f"env:{env_var}"

    if path is None and work_rel:
        cand = REPO_ROOT / work_rel
        if cand.is_file():
            path = cand
            via = "workspace:.work/target"

    if path is None:
        found = shutil.which(exe)
        if found:
            path = Path(found)
            via = "PATH"

    version = None
    available = False
    if path is not None:
        try:
            proc = subprocess.run(
                [str(path), *(version_args or ["--version"])],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            combined = (proc.stdout + "\n" + proc.stderr).strip()
            available = proc.returncode == 0 or bool(combined)
            for line in combined.splitlines():
                stripped = line.strip().lstrip("*").strip()
                if stripped:
                    version = stripped[:120]
                    break
            if version is None and combined:
                version = combined.splitlines()[0].strip()[:120]
        except (OSError, subprocess.SubprocessError):
            available = False

    return {
        "name": name,
        "available": available,
        "resolved_via": via,
        "version": version,
    }


def probe_pdk(name: str, env_var: str, default_rel_home: str) -> dict:
    via = None
    root: Path | None = None
    if os.environ.get(env_var):
        cand = Path(os.environ[env_var])
        if cand.is_dir():
            root = cand
            via = f"env:{env_var}"
    if root is None:
        cand = Path.home() / default_rel_home
        if cand.is_dir():
            root = cand
            via = f"~/{default_rel_home}"
    return {
        "name": name,
        "available": root is not None,
        "resolved_via": via,
    }


def main() -> int:
    report = {
        "schema": "rustschem.probe.v1",
        "tools": [
            probe_tool("rustschem", "rustschem", "RUSTSCHEM_BIN", ".work/target/RustSchem/release/rustschem"),
            probe_tool("rustspice", "rustspice", "RUSTSCHEM_RUSTSPICE", ".work/target/RustSpice/release/rustspice"),
            probe_tool("rustems", "rustems", "RUSTSCHEM_RUSTEMS", ".work/target/RustEMS/release/rustems"),
            probe_tool("rustlvs", "rustlvs", "RUSTSCHEM_RUSTLVS", ".work/target/RustLVS/release/rustlvs"),
            probe_tool("rustlayout", "rustlayout", "RUSTSCHEM_RUSTLAYOUT", ".work/target/RustLayout/release/rustlayout"),
            probe_tool("rustsim", "rustsim", "RUSTSCHEM_RUSTSIM", ".work/target/RustSim/release/rustsim"),
            probe_tool("ngspice", "ngspice", "RUSTSCHEM_NGSPICE", None, ["--version"]),
            probe_tool("qucs-s", "qucs-s", "RUSTSCHEM_QUCS_S", None, ["--version"]),
            probe_tool("xschem", "xschem", "RUSTSCHEM_XSCHEM", None, ["--version"]),
        ],
        "pdks": [
            probe_pdk("ihp-sg13g2", "RUSTEDA_IHP_ROOT", "pdks/ihp-open-pdk"),
            probe_pdk("sky130A", "RUSTEDA_SKY130_ROOT", "pdks/sky130"),
            probe_pdk("gf180mcuD", "RUSTEDA_GF180_ROOT", "pdks/gf180mcu"),
        ],
    }
    json.dump(report, sys.stdout, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
