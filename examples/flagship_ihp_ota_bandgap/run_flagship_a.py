#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Design, simulate, trim and publish an IHP SG13G2 folded-cascode OTA."""

import argparse
import json
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess

ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT.parents[1] / ".work"
FORMATS = ("svg", "pdf", "png")


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def tool(variable, module):
    name = module.lower()
    candidate = WORK / "target" / module / "release" / name
    binary = os.getenv(variable) or (candidate if candidate.is_file() else name)
    resolved = shutil.which(str(binary))
    require(resolved, f"Build {module} or set {variable}")
    return Path(resolved).resolve()


def setup(name):
    parser = argparse.ArgumentParser()
    parser.add_argument("--out-dir", type=Path,
                        default=WORK / "rustschem-gates" / "phase7-flagships" / name)
    parser.add_argument("--rustschem")
    args = parser.parse_args()
    if args.rustschem:
        os.environ["RUSTSCHEM_BIN"] = args.rustschem
    os.environ["RUSTSCHEM_BIN"] = str(tool("RUSTSCHEM_BIN", "RustSchem"))
    os.environ["RUSTSCHEM_RUSTSPICE"] = str(tool("RUSTSCHEM_RUSTSPICE", "RustSpice"))
    for key in ("RUSTLVS_BIN", "RUSTEDA_OSDI_DIR", "RUSTEDA_IHP_PDK_ROOT", "PDK_ROOT",
                "NGSPICE", "RUSTSCHEM_NGSPICE"):
        value = os.getenv(key)
        if value and Path(value).exists():
            os.environ[key] = str(Path(value).resolve())
    args.out_dir.mkdir(parents=True, exist_ok=True)
    os.chdir(args.out_dir)
    os.environ["XDG_CONFIG_HOME"] = str(Path.cwd() / ".config")
    Path(f"{name}_receipt.json").unlink(missing_ok=True)


def cli(*args):
    cmd = [os.environ["RUSTSCHEM_BIN"], *args, "--format", "json"]
    result = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
    require(result.returncode == 0, f"{args}: {result.stdout} {result.stderr}")
    envelope = json.loads(result.stdout)
    require(envelope["schema"] == "rusteda.v1" and envelope["ok"], envelope)
    return envelope["payload"]


def write_json(path, data):
    Path(path).write_text(json.dumps(data, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def relative(path):
    return str(Path(path).resolve().relative_to(Path.cwd()))


def part(ref, kind, p, n, **params):
    return ref, "analog_basic:" + kind, {"P": p, "N": n}, params


def edit(sheet, rev, ops, tag, route=False):
    batch = f"{tag}.edit.json"
    write_json(batch, {"schema": "rustschem.edit.v1", "ops": ops})
    result = cli("edit", sheet, "--base-rev", rev, "--ops", batch,
                 *(["--auto-route"] if route else []))
    require(result["written"] and result["prev_rev"] == rev and result["new_rev"] != rev,
            f"Edit did not advance revision for {tag}")
    return result["new_rev"]


def build(sheet, devices, analyses, drawing=None, annotations=()):
    revisions = {"new": cli("new", sheet, "--force", "--pdk", "ihp-sg13g2")["rev"]}
    ops, nets = [], {}
    for ref, symbol, pins, params, *em in devices:
        op = dict(op="place", refdes=ref, symbol=symbol, params=params)
        if em:
            op["em_block"] = em[0]
        ops.append(op)
        for pin, net in pins.items():
            nets.setdefault(net, []).append(f"{ref}.{pin}")
    ops.extend(dict(op="connect", net=net, pins=pins) for net, pins in nets.items())
    ops.extend(dict(op="upsert_analysis", kind=kind, id=kind + "1", config=config)
               for kind, config in analyses.items())
    ops.extend(annotations)
    if drawing:
        drawing(ops)
    revisions["edit"] = edit(sheet, revisions["new"], ops, "create", route=not drawing)
    if drawing:
        return revisions
    layout = cli("auto-layout", sheet, "--out", sheet, "--style", "razavi",
                 "--symmetry", "auto", "--route", "astar")
    require(layout["prev_rev"] == revisions["edit"] and layout["report"]["routed_nets"] > 0,
            "Expected a routed sheet")
    revisions["layout"] = layout["new_rev"]
    return revisions


def erc(sheet):
    report = cli("erc", sheet)
    require(report["ok"] and not report["error_count"], report)
    return {k: report[k] for k in ("ok", "error_count", "warning_count")}


def publish(stem, *args, formats=FORMATS):
    paths = []
    for ext in formats:
        path = f"{stem}.{ext}"
        cli(*args, "--theme", "paper_light", "--out", path)
        require(Path(path).stat().st_size > 512, f"Empty figure {path}")
        paths.append(path)
    return paths


def render(stem, sheet, *args, formats=FORMATS):
    return publish(stem, "render", sheet, "--no-grid", "--strict-symbols",
                   "--width", "2400", "--height", "1600", *args, formats=formats)


def raw(path):
    """Read native-double binary raw plots, including complex axes, from both simulators."""
    plots = {}
    with open(path, "rb") as stream:
        while line := stream.readline():
            if not line.strip():
                continue
            header = {}
            while line.strip() != b"Variables:":
                key, value = line.decode().split(":", 1)
                header[key] = value.strip()
                line = stream.readline()
            count = int(header["No. Variables"])
            points = int(header["No. Points"])
            require(0 < count <= 1024 and 0 < points <= 100000, "Invalid raw dimensions")
            names = [stream.readline().decode().split()[1].lower() for _ in range(count)]
            require(stream.readline().strip() == b"Binary:", "Expected a binary raw file")
            complex_data = "complex" in header["Flags"]
            fmt = struct.Struct("=" + ("dd" if complex_data else "d") * count)
            traces = {name: [] for name in names}
            for _ in range(points):
                row = fmt.unpack(stream.read(fmt.size))
                require(all(map(math.isfinite, row)), f"Nonfinite sample in {path}")
                for i, name in enumerate(names):
                    value = complex(row[2*i], row[2*i+1]) if complex_data else row[i]
                    traces[name].append(value)
            plots[header["Plotname"]] = traces
    return plots


def db(value):
    return 20 * math.log10(abs(value))


def mos(ref, kind, drain, gate, source, width):
    pins = dict(D=drain, G=gate, S=source, B="0" if kind == "n" else "vdd")
    return ref, f"ihp:sg13_lv_{kind}mos", pins, dict(w=width, l="0.5u", ng="1", m="1")


SHEET = "ota.rschem"
TARGET_V = 0.6
START_OHMS = 3_000_000


def create_ota():
    # M1/M2 steer tail current away from the M3/M4 common-gate branches.
    # M5/M6 and M9/M10 mirror the left branch into the single-ended output.
    devices = [
        part("Vdd", "vdc", "vdd", "0", dc="1.2"),
        part("Vin", "vsin", "vin", "0", dc="0.65", ac_mag="1", ac_phase="0",
             vo="0.65", va="100u", freq="100k", phase="0"),
        part("Vref", "vdc", "ref", "0", dc="0.65"),
        part("Vfold", "vdc", "fold", "0", dc="0.3"),
        part("Vbn", "vdc", "bn", "0", dc="0.38"),
        part("Vbp", "vdc", "bp", "0", dc="0.7"),
        part("Vcas", "vdc", "cas", "0", dc="0.5"),
        mos("M0", "n", "tail", "bn", "0", "4u"),
        mos("M1", "n", "f1", "vin", "tail", "8u"),
        mos("M2", "n", "f2", "ref", "tail", "8u"),
        mos("M3", "p", "mirror", "fold", "f1", "16u"),
        mos("M4", "p", "out", "fold", "f2", "16u"),
        mos("M5", "n", "a", "mirror", "0", "4u"),
        mos("M6", "n", "b", "mirror", "0", "4u"),
        mos("M7", "p", "f1", "bp", "vdd", "8u"),
        mos("M8", "p", "f2", "bp", "vdd", "8u"),
        mos("M9", "n", "mirror", "cas", "a", "4u"),
        mos("M10", "n", "out", "cas", "b", "4u"),
        part("Rtrim", "res", "vdd", "out", r=str(START_OHMS)),
        part("CL", "cap", "out", "0", c="1p"),
    ]
    sweep = dict(sweep="dec", points=40, f_start="10", f_stop="1G")
    return build(SHEET, devices, dict(
        op={}, ac=sweep, tran=dict(t_step="10n", t_stop="12u"),
        dc=dict(source="Vin", start="0.649", stop="0.651", step="0.0005"),
        noise=dict(output="v(out)", input_source="Vin", **sweep),
    ), annotations=[
        dict(op="add_annotation", id="title", style="title", pos=dict(x=-420000, y=320000),
             text="SG13G2 folded-cascode OTA"),
        dict(op="add_annotation", id="conditions", pos=dict(x=100000, y=-150000),
             text="1.2 V supply   1 pF load   TT corner"),
    ])


def simulate(tag):
    sim = cli("sim", SHEET, "--backend", "rustspice", "--include-pdk-libs",
              "--corner", "tt", "--out-dir", tag)
    deck = Path(sim["netlist_path"]).read_text()
    psp = next((Path(p) for p in sim["osdi"] if Path(p).name == "psp103.osdi"), None)
    require(psp and psp.is_file() and "cornerMOSlv.lib' mos_tt" in deck
            and deck.count(" sg13_lv_") == 11, "Expected real IHP MOS TT and PSP103")
    plots = raw(sim["raw_path"])
    op = plots["Operating Point"]
    dc = plots["DC transfer characteristic"]["v(out)"]
    freq = plots["AC Analysis"]["frequency"]
    bode = cli("plot", sim["raw_path"], "--plot", "ac", "--kind", "bode",
               "--expr", "v(out)", "--out", f"{tag}/bode.svg")["summary"]["bode"]
    require(all(math.isfinite(bode[key]) for key in
                ("dc_gain_db", "bw_3db_hz", "ugbw_hz", "phase_margin_deg")), "Invalid Bode data")
    tran = plots["Transient Analysis"]
    swing = max(tran["v(out)"]) - min(tran["v(out)"])
    noise = plots["Noise Spectral Density Curves"]["onoise_spectrum"]
    rms = plots["Integrated Noise"]["v(onoise_total)"][0]
    power = -op["v(vdd)"][0] * op["i(vdd)"][0] * 1000
    require(len(dc) == 5 and dc[-1] > dc[0] and 0 < op["v(out)"][0] < 1.2 and power > 0
            and swing > 1e-4 and tran["time"][-1] >= 11.99e-6 and min(noise) >= 0
            and rms > 0 and len(noise) == len(freq), "Incomplete OTA analysis")
    specs = dict(dc_gain_db=bode["dc_gain_db"], bandwidth_3db_hz=bode["bw_3db_hz"],
                 ugbw_hz=bode["ugbw_hz"], phase_margin_deg=bode["phase_margin_deg"],
                 vout_v=op["v(out)"][0], power_mw=power,
                 transient_vpp=swing, output_noise_v_rms=rms,
                 samples=dict(op=len(op["v(out)"]), dc=len(dc), ac=len(freq), tran=len(tran["time"]),
                              noise=len(noise)), raw=relative(sim["raw_path"]),
                 deck=relative(sim["netlist_path"]))
    return specs, sim["op_nodes"], psp


def optimize(revisions):
    before, _, psp = simulate("initial")
    current, ohms, rev = before, START_OHMS, revisions["layout"]
    steps = []
    # The DC adjoint adapter invokes RustSpice without --osdi. Load the identical
    # library via pre_osdi in the generated deck, relative to its working directory.
    Path("psp.inc").write_text(f".control\npre_osdi {os.path.relpath(psp, 'trim1')}\n.endc\n")
    for step in range(1, 4):
        tag = f"trim{step}"
        adj = cli("adjoint", SHEET, "--target", "out", "--include-pdk-libs",
                  "--include", "psp.inc", "--out-dir", tag)
        gradient = next(g["gradient"] for g in adj["dc_gradients"]
                        if g["device"].lower() == "rtrim" and g["param"] == "r")
        require(math.isfinite(gradient) and gradient != 0, "Invalid Rtrim adjoint")
        error = TARGET_V - current["vout_v"]
        updated = round(ohms + error / gradient)
        require(updated > 0, "Nonphysical trim step")
        rev = edit(SHEET, rev, [dict(op="set_param", refdes="Rtrim", key="r",
                                     value=str(updated))], tag)
        revisions[tag] = rev
        current, nodes, _ = simulate(tag)
        steps.append(dict(from_ohm=ohms, to_ohm=updated, dvout_dr_v_per_ohm=gradient,
                          vout_v=current["vout_v"], raw=current["raw"],
                          adjoint_deck=relative(adj["netlist_path"])))
        ohms = updated
        require(abs(current["vout_v"] - TARGET_V) < abs(error), "Trim did not improve bias")
        if abs(current["vout_v"] - TARGET_V) < 1e-6:
            break
    require(abs(current["vout_v"] - TARGET_V) < 1e-3, "Missed midrail target")
    return before, current, nodes, steps


def lvs(ohms):
    # Specify reference connectivity independently of both the sheet and exported CDL.
    Path("layout.spice").write_text(f"""* Reference layout connectivity, SG13G2
.subckt ota 0 vdd
M101 f1 vin tail 0 sg13_lv_nmos w=8u l=0.5u
M102 f2 ref tail 0 sg13_lv_nmos w=8u l=0.5u
M103 tail bn 0 0 sg13_lv_nmos w=4u l=0.5u
M201 f1 bp vdd vdd sg13_lv_pmos w=8u l=0.5u
M202 f2 bp vdd vdd sg13_lv_pmos w=8u l=0.5u
M203 mirror fold f1 vdd sg13_lv_pmos w=16u l=0.5u
M204 out fold f2 vdd sg13_lv_pmos w=16u l=0.5u
M301 mirror cas a 0 sg13_lv_nmos w=4u l=0.5u
M302 out cas b 0 sg13_lv_nmos w=4u l=0.5u
M303 a mirror 0 0 sg13_lv_nmos w=4u l=0.5u
M304 b mirror 0 0 sg13_lv_nmos w=4u l=0.5u
C101 out 0 1p
R101 out vdd {ohms}
.ends ota
""")
    result = cli("lvs", SHEET, "--layout", "layout.spice", "--work-dir", "lvs")
    engine = result["rustlvs"]
    require(result["matched"] and result["mismatch_count"] == 0 and engine["ok"]
            and engine["devices_layout"] == engine["devices_schematic"] == 13, result)
    return dict(verdict=result["verdict"], mismatch_count=result["mismatch_count"],
                rustlvs=engine["verdict"], devices=engine["devices_layout"])


def main():
    setup("flagship_a")
    revisions = create_ota()
    initial_erc = erc(SHEET)
    bandgap = ROOT / "fixtures/canonical/bandgap.rschem"
    bandgap_erc = erc(bandgap)
    cli("netlist", bandgap, "--dialect", "cdl", "--out", "bandgap.cdl")
    figures = render("bandgap", bandgap, formats=("svg", "pdf"))
    before, after, nodes, steps = optimize(revisions)
    final_erc = erc(SHEET)
    cli("netlist", SHEET, "--dialect", "cdl", "--out", "ota.cdl")
    comparison = lvs(steps[-1]["to_ohm"])
    # Limit the overlay to the two signal nodes to keep the device labels readable.
    write_json("op.json", {"node_voltages": {k: f"{nodes[k]:.4f} V" for k in ("out", "tail")}})
    figures += render("ota", SHEET, "--annotate", "op", "--results", "op.json")
    figures += publish("ota_bode", "plot", after["raw"], "--plot", "ac", "--kind", "bode",
                       "--expr", "v(out)", "--title", "SG13G2 folded-cascode OTA (1 pF load)")
    receipt = dict(schema="rustschem.flagship_a.v1", revisions=revisions,
                   initial_erc=initial_erc, erc=final_erc, bandgap_erc=bandgap_erc,
                   ihp=dict(status="passed", osdi="psp103.osdi", library="cornerMOSlv.lib",
                            corner="mos_tt", backend="rustspice"),
                   before=before, after=after, op_nodes_v=nodes, target_v=TARGET_V,
                   adjoint_steps=steps,
                   lvs=comparison, artifacts=[SHEET, "ota.cdl", "layout.spice", "bandgap.cdl",
                                              "op.json", *figures])
    write_json("flagship_a_receipt.json", receipt)
    print(json.dumps({"after": after, "lvs": comparison}))


if __name__ == "__main__":
    main()
