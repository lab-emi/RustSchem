// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 6 scientific plotting and layout cross-probe, exercised end to end through the
//! `rustschem` CLI (`plot`, `lvs`, `spef-annotate`, `sim`) against the real RustSpice, RustEMS,
//! and RustLVS engines, plus the headless `egui` Plot dock and click-to-probe API.
//!
//! Companion binaries are discovered from `$RUSTSCHEM_RUSTSPICE` / `$RUSTLVS_BIN`, else from
//! `.work/target/<Module>/release/` in an ancestor of this workspace, else from `$PATH`. A missing
//! tool fails the test unless `RUSTSCHEM_ALLOW_MISSING_TOOLS=1` is set explicitly, in which case
//! the test reports itself as skipped on stderr.
//!
//! Gate figures (`bode_rc.png`, `smith_28ghz.png`, ...) are copied to
//! `.work/rustschem-gates/phase6-plots/` at the RustEDA root for visual sign-off.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustschem_core::{PointI64, ResourceLimits};
use rustschem_formats::read_rschem_file;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------
// Tool discovery and CLI plumbing
// ---------------------------------------------------------------------------------------------

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|c| c.is_file())
}

/// `$env_keys[..]` override, else `.work/target/<module>/release/<bin>` in an ancestor of this
/// workspace, else `$PATH`.
fn find_tool(env_keys: &[&str], module: &str, bin: &str) -> Option<PathBuf> {
    for key in env_keys {
        if let Some(v) = std::env::var_os(key) {
            let p = PathBuf::from(v);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for ancestor in workspace_root().ancestors() {
        let c = ancestor
            .join(".work")
            .join("target")
            .join(module)
            .join("release")
            .join(bin);
        if c.is_file() {
            return Some(c);
        }
    }
    find_in_path(bin)
}

fn allow_missing() -> bool {
    std::env::var("RUSTSCHEM_ALLOW_MISSING_TOOLS").is_ok_and(|v| v == "1")
}

/// Locate a tool or fail loudly; returns `None` (test skipped) only when the caller opted in.
fn require_tool(env_keys: &[&str], module: &str, bin: &str) -> Option<PathBuf> {
    if let Some(p) = find_tool(env_keys, module, bin) {
        return Some(p);
    }
    assert!(
        allow_missing(),
        "required tool `{bin}` not found (set {env_keys:?}, build it into \
         .work/target/{module}/release, or put it on PATH); set \
         RUSTSCHEM_ALLOW_MISSING_TOOLS=1 to skip explicitly"
    );
    eprintln!("SKIPPED: `{bin}` not found and RUSTSCHEM_ALLOW_MISSING_TOOLS=1");
    None
}

fn rustspice_bin() -> Option<PathBuf> {
    require_tool(&["RUSTSCHEM_RUSTSPICE"], "RustSpice", "rustspice")
}

fn rustlvs_bin() -> Option<PathBuf> {
    require_tool(&["RUSTLVS_BIN"], "RustLVS", "rustlvs")
}

/// RustEMS-extracted 28 GHz LNA spiral `L_b` (sibling engine submodule example).
fn rustems_l_b_s2p() -> Option<PathBuf> {
    let path = workspace_root()
        .join("..")
        .join("RustEMS")
        .join("examples")
        .join("ihp_28ghz_lna_rsi")
        .join("evolved")
        .join("L_b.s2p");
    if let Ok(p) = path.canonicalize() {
        return Some(p);
    }
    assert!(
        allow_missing(),
        "RustEMS example L_b.s2p not found next to RustSchem"
    );
    eprintln!("SKIPPED: RustEMS L_b.s2p missing and RUSTSCHEM_ALLOW_MISSING_TOOLS=1");
    None
}

/// `.work/rustschem-gates/phase6-plots/` at the RustEDA root (created on demand).
fn gates_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("..")
        .join(".work")
        .join("rustschem-gates")
        .join("phase6-plots");
    std::fs::create_dir_all(&dir).expect("create gate dir");
    dir
}

fn publish_gate(src: &Path, name: &str) -> PathBuf {
    let dst = gates_dir().join(name);
    std::fs::copy(src, &dst).expect("copy gate figure");
    dst
}

/// Run `rustschem` in JSON mode inside `cwd` with an isolated user config dir; returns
/// `(exit code, rusteda.v1 envelope)`.
fn cli(cwd: &Path, envs: &[(&str, &Path)], args: &[&str]) -> (i32, Value) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustschem"));
    cmd.current_dir(cwd)
        .env("XDG_CONFIG_HOME", cwd.join(".xdg-config"))
        .args(args)
        .args(["--format", "json"]);
    for (k, v) in envs {
        cmd.env(k, OsString::from(v.as_os_str()));
    }
    let out = cmd.output().expect("spawn rustschem");
    let code = out.status.code().expect("exit code");
    let env: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "rustschem {args:?} emitted non-JSON stdout ({e}):\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(env["schema"], "rusteda.v1", "{args:?}: {env:#}");
    (code, env)
}

fn cli_ok(cwd: &Path, envs: &[(&str, &Path)], args: &[&str]) -> Value {
    let (code, env) = cli(cwd, envs, args);
    assert_eq!(code, 0, "{args:?} failed: {env:#}");
    assert_eq!(env["ok"], true, "{args:?}: {env:#}");
    env["payload"].clone()
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
}

fn f(v: &Value) -> f64 {
    v.as_f64()
        .unwrap_or_else(|| panic!("expected number, got {v}"))
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, text).expect("write file");
}

fn write_json(path: &Path, v: &Value) {
    write(path, &serde_json::to_string_pretty(v).expect("json"));
}

fn rel_err(got: f64, want: f64) -> f64 {
    ((got - want) / want).abs()
}

/// Structural check of an exported figure (`svg` / `pdf` / `png` with exact pixel size).
fn assert_figure(path: &Path, width: u32, height: u32) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    match path.extension().and_then(|e| e.to_str()) {
        Some("svg") => {
            let text = String::from_utf8(bytes).expect("utf8 svg");
            assert!(text.starts_with("<svg") || text.starts_with("<?xml"));
            assert!(text.trim_end().ends_with("</svg>"), "truncated svg");
            assert!(text.contains(&format!("viewBox=\"0 0 {width} {height}\"")));
        }
        Some("pdf") => {
            assert!(bytes.starts_with(b"%PDF-"), "not a PDF");
            let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(64)..]);
            assert!(tail.contains("%%EOF"), "truncated PDF");
            assert!(bytes.len() > 1_000);
        }
        Some("png") => {
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "not a PNG");
            let w = u32::from_be_bytes(bytes[16..20].try_into().expect("ihdr"));
            let h = u32::from_be_bytes(bytes[20..24].try_into().expect("ihdr"));
            assert_eq!((w, h), (width, height), "{}", path.display());
            assert!(bytes.len() > 4_000, "suspiciously small PNG");
        }
        other => panic!("unexpected figure extension {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Sheet builders
// ---------------------------------------------------------------------------------------------

fn inst(refdes: &str, symbol: &str, pins: &[(&str, &str)], params: &[(&str, &str)]) -> Value {
    let pins: BTreeMap<&str, &str> = pins.iter().copied().collect();
    let params: BTreeMap<&str, &str> = params.iter().copied().collect();
    json!({"refdes": refdes, "symbol": symbol, "pin_nets": pins, "params": params})
}

const R_OHM: f64 = 1_000.0;
const C_F: f64 = 1e-9;

/// RC low-pass: `R = 1 kΩ`, `C = 1 nF` (pole at 159.155 kHz), 100 kHz sine drive, dense AC.
fn rc_sheet() -> Value {
    json!({
        "schema": "rustschem.sheet.v1",
        "name": "rc_lowpass",
        "instances": [
            inst(
                "V1",
                "analog_basic:vsin",
                &[("P", "in"), ("N", "0")],
                &[
                    ("dc", "0.5"),
                    ("ac_mag", "1"),
                    ("ac_phase", "0"),
                    ("vo", "0.5"),
                    ("va", "0.5"),
                    ("freq", "100k"),
                    ("phase", "0"),
                ],
            ),
            inst("R1", "analog_basic:res", &[("P", "in"), ("N", "out")], &[("r", "1k")]),
            inst("C1", "analog_basic:cap", &[("P", "out"), ("N", "0")], &[("c", "1n")]),
        ],
        "analyses": [
            {"id": "op1", "kind": "op"},
            {"id": "ac1", "kind": "ac",
             "config": {"sweep": "dec", "points": 200, "f_start": "1k", "f_stop": "100meg"}},
            {"id": "tr1", "kind": "tran", "config": {"t_step": "10n", "t_stop": "40u"}}
        ],
    })
}

/// IHP SG13G2 5T OTA: NMOS input pair M1/M2, PMOS mirror load M3/M4, NMOS tail M5.
fn ota5_sheet() -> Value {
    let port = |name: &str, dir: &str, x: i64, y: i64| json!({"name": name, "direction": dir, "pos": {"x": x, "y": y}});
    let nmos = "ihp:sg13_lv_nmos";
    let pmos = "ihp:sg13_lv_pmos";
    json!({
        "schema": "rustschem.sheet.v1",
        "name": "ota5",
        "pdk": "ihp-sg13g2",
        "ports": [
            port("inp", "input", -200_000, 0),
            port("inn", "input", 200_000, 0),
            port("bias", "input", -200_000, -100_000),
            port("out", "output", 200_000, 60_000),
            port("VDD", "in_out", 0, 200_000),
            port("VSS", "in_out", 0, -200_000),
        ],
        "instances": [
            inst("M1", nmos, &[("D", "n1"), ("G", "inp"), ("S", "tail"), ("B", "VSS")],
                 &[("w", "10u"), ("l", "0.5u")]),
            inst("M2", nmos, &[("D", "out"), ("G", "inn"), ("S", "tail"), ("B", "VSS")],
                 &[("w", "10u"), ("l", "0.5u")]),
            inst("M3", pmos, &[("D", "n1"), ("G", "n1"), ("S", "VDD"), ("B", "VDD")],
                 &[("w", "6u"), ("l", "0.5u")]),
            inst("M4", pmos, &[("D", "out"), ("G", "n1"), ("S", "VDD"), ("B", "VDD")],
                 &[("w", "6u"), ("l", "0.5u")]),
            inst("M5", nmos, &[("D", "tail"), ("G", "bias"), ("S", "VSS"), ("B", "VSS")],
                 &[("w", "4u"), ("l", "1u")]),
        ],
    })
}

/// Hand-extracted layout netlist of the OTA (`{m1_w}` / `{m2_gate}` mutate it).
fn ota5_layout(m1_w: &str, m2_gate: &str) -> String {
    format!(
        "* extracted layout netlist (IHP SG13G2)\n\
         .subckt ota5 inp inn bias out VDD VSS\n\
         M1 n1 inp tail VSS sg13_lv_nmos W={m1_w} L=0.5u\n\
         M2 out {m2_gate} tail VSS sg13_lv_nmos W=10u L=0.5u\n\
         M3 n1 n1 VDD VDD sg13_lv_pmos W=6u L=0.5u\n\
         M4 out n1 VDD VDD sg13_lv_pmos W=6u L=0.5u\n\
         M5 tail bias VSS VSS sg13_lv_nmos W=4u L=1u\n\
         .ends ota5\n"
    )
}

/// RustRCX-style SPEF for the RC low-pass: `in` = 30 fF ground + 12.5 fF coupling, 18.2 Ω;
/// `out` = 100 pF + 50 pF, 12.5 Ω + 5.7 Ω.
const RC_SPEF: &str = "\
*SPEF \"IEEE 1481-1999\"
*DESIGN \"rc_lowpass\"
*DATE \"2026-12-12\"
*VENDOR \"RustEDA\"
*PROGRAM \"RustRCX\"
*VERSION \"0.1\"
*DESIGN_FLOW \"PIN_CAP NONE\"
*DIVIDER /
*DELIMITER :
*BUS_DELIMITER [ ]
*T_UNIT 1 NS
*C_UNIT 1 FF
*R_UNIT 1 OHM
*L_UNIT 1 HENRY

*NAME_MAP
*1 in
*2 out
*3 R1
*4 C1

*D_NET *1 42.5
*CONN
*I *3:P I
*CAP
1 *1:1 30.0
2 *1:1 *2:1 12.5
*RES
1 *1:1 *3:P 18.2
*END

*D_NET *2 150000
*CONN
*I *3:N O
*I *4:P I
*CAP
1 *2:1 100000
2 *2:2 50000
*RES
1 *3:N *2:1 12.5
2 *2:1 *2:2 5.7
*END
";

/// Run RustSpice on `sheet` (extra CLI args appended); returns the `.raw` path.
fn simulate(dir: &Path, rustspice: &Path, sheet: &str, out_dir: &str, extra: &[&str]) -> PathBuf {
    let mut args = vec!["sim", sheet, "--out-dir", out_dir];
    args.extend_from_slice(extra);
    let payload = cli_ok(dir, &[("RUSTSCHEM_RUSTSPICE", rustspice)], &args);
    let raw = PathBuf::from(payload["raw_path"].as_str().expect("raw_path"));
    let raw = if raw.is_absolute() {
        raw
    } else {
        dir.join(raw)
    };
    assert!(raw.is_file(), "missing {}", raw.display());
    raw
}

fn bode_bw(dir: &Path, raw: &Path, out: &str) -> f64 {
    let payload = cli_ok(
        dir,
        &[],
        &[
            "plot",
            s(raw),
            "--kind",
            "bode",
            "--expr",
            "v(out)",
            "--out",
            out,
        ],
    );
    f(&payload["summary"]["bode"]["bw_3db_hz"])
}

// ---------------------------------------------------------------------------------------------
// 1. `rustschem plot`: every mode from real RustSpice / RustEMS data
// ---------------------------------------------------------------------------------------------

#[test]
fn cli_plot_all_modes_from_real_rustspice_and_rustems() {
    let (Some(rustspice), Some(l_b)) = (rustspice_bin(), rustems_l_b_s2p()) else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    write_json(&dir.join("rc.rschem"), &rc_sheet());
    let raw = simulate(dir, &rustspice, "rc.rschem", "rc_run", &[]);
    let f_pole = 1.0 / (2.0 * PI * R_OHM * C_F);

    // --- Bode: SVG / PDF / PNG, -3 dB bandwidth vs. 1/(2 pi R C) ---------------------------
    for ext in ["svg", "pdf", "png"] {
        let out = format!("bode_rc.{ext}");
        let p = cli_ok(
            dir,
            &[],
            &[
                "plot",
                s(&raw),
                "--kind",
                "bode",
                "--expr",
                "v(out)",
                "--title",
                "RC low-pass (R = 1 kOhm, C = 1 nF)",
                "--out",
                &out,
            ],
        );
        assert_eq!(p["kind"], "bode");
        assert_eq!(p["out_format"], ext);
        assert_eq!(p["traces"][0]["name"], "v(out)");
        assert_eq!(p["traces"][0]["complex"], true);
        assert!(
            p["plot_name"]
                .as_str()
                .is_some_and(|n| n.to_ascii_lowercase().contains("ac")),
            "{p:#}"
        );
        let bode = &p["summary"]["bode"];
        let bw = f(&bode["bw_3db_hz"]);
        let err = rel_err(bw, f_pole);
        eprintln!("bode_rc.{ext}: BW = {bw:.3} Hz vs 1/(2 pi RC) = {f_pole:.3} Hz ({err:.2e})");
        assert!(err < 5e-3, "BW {bw} vs {f_pole}: {err}");
        assert!(f(&bode["dc_gain_db"]).abs() < 0.01, "{bode}");
        assert_figure(&dir.join(&out), 1200, 720);
    }
    let gate = publish_gate(&dir.join("bode_rc.png"), "bode_rc.png");
    eprintln!("gate figure: {}", gate.display());

    // --- Smith: RustEMS 28 GHz LNA spiral S11 / S22 ----------------------------------------
    let touchstone =
        rustschem_sim::parse_touchstone_file(&l_b, &ResourceLimits::default()).expect("s2p");
    for ext in ["svg", "pdf", "png"] {
        let out = format!("smith_28ghz.{ext}");
        let p = cli_ok(
            dir,
            &[],
            &[
                "plot",
                s(&l_b),
                "--kind",
                "smith",
                "--expr",
                "s11",
                "--expr",
                "s22",
                "--title",
                "RustEMS L_b spiral, IHP 28 GHz LNA",
                "--out",
                &out,
            ],
        );
        assert_eq!(p["format"], "touchstone");
        assert_eq!(p["kind"], "smith");
        let traces = p["traces"].as_array().expect("traces");
        assert_eq!(traces.len(), 2);
        for t in traces {
            assert_eq!(t["complex"], true);
            assert_eq!(
                t["points"].as_u64(),
                Some(touchstone.frequencies_hz.len() as u64)
            );
        }
        assert_figure(&dir.join(&out), 1200, 720);
    }
    let smith_svg = std::fs::read_to_string(dir.join("smith_28ghz.svg")).expect("svg");
    assert!(smith_svg.contains("RustEMS L_b spiral, IHP 28 GHz LNA"));
    let gate = publish_gate(&dir.join("smith_28ghz.png"), "smith_28ghz.png");
    eprintln!("gate figure: {}", gate.display());

    // --- Waveform with dual cursors over exactly one 100 kHz period --------------------------
    let p = cli_ok(
        dir,
        &[],
        &[
            "plot",
            s(&raw),
            "--kind",
            "waveform",
            "--expr",
            "v(out)",
            "--expr",
            "v(in)",
            "--x1",
            "10u",
            "--x2",
            "20u",
            "--out",
            "wave_cursors.png",
        ],
    );
    let cursors = p["summary"]["cursors"].as_array().expect("cursors");
    assert_eq!(cursors.len(), 2, "{p:#}");
    let (c_out, c_in) = (&cursors[0], &cursors[1]);
    assert_eq!(c_out["series_name"], "v(out)");
    assert!(rel_err(f(&c_out["dx"]), 10e-6) < 1e-9);
    assert!(rel_err(f(&c_out["inv_dx"]), 1e5) < 1e-9);
    // One full period of the 0.5 V +- 0.5 V drive: Avg = 0.5 V, RMS = sqrt(0.375) V.
    assert!((f(&c_in["avg"]) - 0.5).abs() < 1e-3, "{c_in}");
    assert!(rel_err(f(&c_in["rms"]), 0.375_f64.sqrt()) < 1e-3, "{c_in}");
    assert!((f(&c_out["avg"]) - 0.5).abs() < 5e-3, "{c_out}");
    assert!(
        f(&c_out["max"]) < f(&c_in["max"]),
        "RC output must be attenuated"
    );
    assert_figure(&dir.join("wave_cursors.png"), 1200, 720);
    publish_gate(&dir.join("wave_cursors.png"), "waveform_cursors.png");

    // --- FFT: 100 kHz fundamental at 20 log10(0.5 |H(100 kHz)|) dBV -------------------------
    let p = cli_ok(
        dir,
        &[],
        &[
            "plot",
            s(&raw),
            "--kind",
            "fft",
            "--expr",
            "v(out)",
            "--out",
            "fft.pdf",
        ],
    );
    let fft = &p["summary"]["fft"];
    let h = 1.0 / (1.0 + (100e3 / f_pole).powi(2)).sqrt();
    assert!(rel_err(f(&fft["fundamental_hz"]), 100e3) < 0.01, "{fft}");
    assert!(
        (f(&fft["fundamental_db"]) - 20.0 * (0.5 * h).log10()).abs() < 0.5,
        "{fft}"
    );
    assert_figure(&dir.join("fft.pdf"), 1200, 720);

    // --- Eye: 5 us unit interval (half period) ---------------------------------------------
    let p = cli_ok(
        dir,
        &[],
        &[
            "plot",
            s(&raw),
            "--kind",
            "eye",
            "--expr",
            "v(out)",
            "--ui",
            "5u",
            "--out",
            "eye.png",
        ],
    );
    let eye = &p["summary"]["eye"];
    assert!(rel_err(f(&eye["unit_interval_s"]), 5e-6) < 1e-12, "{eye}");
    assert!(
        eye["traces_folded"].as_u64().is_some_and(|n| n >= 4),
        "{eye}"
    );
    assert!(f(&eye["eye_height"]) > 0.0, "{eye}");
    assert_figure(&dir.join("eye.png"), 1200, 720);

    // --- Sweep family and Monte-Carlo-style histogram ---------------------------------------
    let p = cli_ok(
        dir,
        &[],
        &[
            "plot",
            s(&raw),
            "--kind",
            "sweep",
            "--expr",
            "v(out)",
            "--expr",
            "v(in)",
            "--out",
            "sweep.svg",
        ],
    );
    assert_eq!(p["traces"].as_array().map(Vec::len), Some(2));
    assert_figure(&dir.join("sweep.svg"), 1200, 720);
    let p = cli_ok(
        dir,
        &[],
        &[
            "plot",
            s(&raw),
            "--kind",
            "histogram",
            "--expr",
            "v(out)",
            "--bins",
            "32",
            "--spec-low",
            "0.1",
            "--spec-high",
            "0.9",
            "--out",
            "hist.svg",
        ],
    );
    let hist = &p["summary"]["histogram"];
    assert_eq!(hist["samples"], p["traces"][0]["points"]);
    assert!((f(&hist["mean"]) - 0.5).abs() < 0.02, "{hist}");
    let y = f(&hist["yield_pct"]);
    assert!(y > 50.0 && y < 100.0, "{hist}");
    assert_figure(&dir.join("hist.svg"), 1200, 720);

    // --- Invalid input is exit 2 --------------------------------------------------------------
    for bad in [
        vec![
            "plot",
            s(&raw),
            "--kind",
            "nonexistent_kind",
            "--out",
            "x.svg",
        ],
        vec!["plot", s(&raw), "--expr", "v(nope)", "--out", "x.svg"],
        vec!["plot", s(&raw), "--x1", "1u", "--out", "x.svg"],
        vec!["plot", s(&raw), "--out", "x.bmp"],
        vec!["plot", "missing.raw", "--out", "x.svg"],
    ] {
        let (code, env) = cli(dir, &[], &bad);
        assert_eq!(code, 2, "{bad:?}: {env:#}");
        assert_eq!(env["ok"], false);
    }
}

// ---------------------------------------------------------------------------------------------
// 2. `rustschem lvs`: real RustLVS, clean vs. injected mismatches
// ---------------------------------------------------------------------------------------------

fn origin_of(sheet: &Path, refdes: &str) -> PointI64 {
    let db = read_rschem_file(sheet, &ResourceLimits::default()).expect("read sheet");
    let id = db.find_instance(refdes).expect("instance");
    db.instances.get(id).expect("instance").origin
}

fn marker_fill(svg: &str, code: &str) -> String {
    let at = svg
        .find(&format!("<tspan>{code}</tspan>"))
        .unwrap_or_else(|| panic!("`{code}` not rendered"));
    let start = svg[..at].rfind("<text").expect("text element");
    let elem = &svg[start..at];
    let fill = elem.find("fill=\"#").expect("fill") + 7;
    elem[fill..fill + 6].to_owned()
}

fn is_crimson(hex: &str) -> bool {
    let c = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex");
    let (r, g, b) = (c(0), c(2), c(4));
    r >= 0x90 && g <= 0x50 && b <= 0x50
}

#[test]
fn rustlvs_clean_and_injected_mismatch_back_annotation() {
    let Some(rustlvs) = rustlvs_bin() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    write_json(&dir.join("ota5.rschem"), &ota5_sheet());
    cli_ok(
        dir,
        &[],
        &["auto-layout", "ota5.rschem", "--out", "ota5_placed.rschem"],
    );
    let placed = dir.join("ota5_placed.rschem");
    write(&dir.join("layout_clean.spice"), &ota5_layout("10u", "inn"));
    write(&dir.join("layout_m1_w.spice"), &ota5_layout("22u", "inn"));
    write(
        &dir.join("layout_m2_gate.spice"),
        &ota5_layout("10u", "inp"),
    );
    let env = [("RUSTLVS_BIN", rustlvs.as_path())];
    let lvs = |layout: &str, tag: &str| {
        cli(
            dir,
            &env,
            &[
                "lvs",
                "ota5_placed.rschem",
                "--layout",
                layout,
                "--pdk",
                "ihp-sg13g2",
                "--out-svg",
                &format!("{tag}.svg"),
                "--out-overlay",
                &format!("{tag}_overlay.json"),
            ],
        )
    };

    // --- Clean layout: exit 0, matched, no markers ------------------------------------------
    let (code, env_clean) = lvs("layout_clean.spice", "clean");
    assert_eq!(code, 0, "{env_clean:#}");
    let p = &env_clean["payload"];
    assert_eq!(env_clean["ok"], true);
    assert_eq!(p["matched"], true);
    assert_eq!(p["verdict"], "clean");
    assert_eq!(p["mismatch_count"], 0);
    assert_eq!(p["markers"].as_array().map(Vec::len), Some(0));
    assert_eq!(p["pdk"], "ihp-sg13g2");
    assert_eq!(p["top"], "ota5");
    assert_eq!(p["rustlvs"]["verdict"], "pass");
    let cdl = std::fs::read_to_string(dir.join(p["cdl"].as_str().expect("cdl"))).expect("cdl");
    assert!(
        cdl.contains("M1 n1 inp tail VSS sg13_lv_nmos W=10u L=0.5u"),
        "{cdl}"
    );
    assert_figure(&dir.join("clean.svg"), 1600, 1000);
    eprintln!("LVS clean: exit {code}, matched=true, 0 mismatches");

    // --- M1 drawn 22u wide: PropertyMismatch at M1's origin ---------------------------------
    let m1 = origin_of(&placed, "M1");
    let (code, env_w) = lvs("layout_m1_w.spice", "m1_w");
    assert_eq!(code, 1, "{env_w:#}");
    assert_eq!(env_w["ok"], false);
    assert_eq!(env_w["status"], "lvs_mismatch");
    let p = &env_w["payload"];
    assert_eq!(p["matched"], false);
    assert_eq!(p["verdict"], "mismatch");
    let mm = p["mismatches"].as_array().expect("mismatches");
    let prop = mm
        .iter()
        .find(|m| m["kind"] == "PropertyMismatch")
        .unwrap_or_else(|| panic!("no PropertyMismatch: {p:#}"));
    assert_eq!(prop["schematic_refdes"], "M1");
    assert_eq!(prop["location"], json!({"x": m1.x, "y": m1.y}));
    let markers = p["markers"].as_array().expect("markers");
    assert!(
        markers.contains(&json!({
            "pos": {"x": m1.x, "y": m1.y},
            "code": "LVS_PropertyMismatch",
            "is_error": true
        })),
        "{markers:#?}"
    );
    assert_eq!(p["overlay"]["device_ops"]["M1"]["warning"], true);
    let svg = std::fs::read_to_string(dir.join("m1_w.svg")).expect("svg");
    let fill = marker_fill(&svg, "LVS_PropertyMismatch");
    assert!(is_crimson(&fill), "marker fill #{fill} is not crimson");
    eprintln!(
        "LVS M1 W=22u: exit {code}, {} mismatch(es), LVS_PropertyMismatch @ ({}, {}) fill #{fill}",
        mm.len(),
        m1.x,
        m1.y
    );

    // The overlay JSON is `rustschem render --results` compatible.
    let render = cli_ok(
        dir,
        &[],
        &[
            "render",
            "ota5_placed.rschem",
            "--results",
            "m1_w_overlay.json",
            "--out",
            "m1_w_render.svg",
        ],
    );
    assert_eq!(render["format"], "svg");
    let rendered = std::fs::read_to_string(dir.join("m1_w_render.svg")).expect("svg");
    assert!(rendered.contains("LVS_PropertyMismatch"));

    // --- M2 gate wired to inp: net split / short at M2's origin -----------------------------
    let m2 = origin_of(&placed, "M2");
    let (code, env_g) = lvs("layout_m2_gate.spice", "m2_gate");
    assert_eq!(code, 1, "{env_g:#}");
    let p = &env_g["payload"];
    assert_eq!(p["matched"], false);
    let mm = p["mismatches"].as_array().expect("mismatches");
    assert!(!mm.is_empty());
    for m in mm.iter().filter(|m| m["schematic_refdes"] == "M2") {
        assert_eq!(m["location"], json!({"x": m2.x, "y": m2.y}), "{m}");
        assert_eq!(m["pin"], "G", "{m}");
    }
    let at_m2: Vec<&Value> = p["markers"]
        .as_array()
        .expect("markers")
        .iter()
        .filter(|m| m["pos"] == json!({"x": m2.x, "y": m2.y}))
        .collect();
    assert!(!at_m2.is_empty(), "{p:#}");
    for m in &at_m2 {
        assert!(m["code"].as_str().is_some_and(|c| c.starts_with("LVS_Net")));
        assert_eq!(m["is_error"], true);
    }
    let svg = std::fs::read_to_string(dir.join("m2_gate.svg")).expect("svg");
    let code_name = at_m2[0]["code"].as_str().expect("code");
    assert!(is_crimson(&marker_fill(&svg, code_name)));
    publish_gate(&dir.join("m2_gate.svg"), "lvs_ota5_m2_gate_mismatch.svg");
    eprintln!(
        "LVS M2 gate->inp: exit {code}, {} mismatch(es), {} crimson marker(s) @ ({}, {})",
        mm.len(),
        at_m2.len(),
        m2.x,
        m2.y
    );

    // --- Invalid input / missing binary: exit 2 ---------------------------------------------
    let missing = dir.join("no_such_rustlvs");
    let (code, env_missing) = cli(
        dir,
        &[("RUSTLVS_BIN", missing.as_path())],
        &[
            "lvs",
            "ota5_placed.rschem",
            "--layout",
            "layout_clean.spice",
        ],
    );
    assert_eq!(code, 2, "{env_missing:#}");
    assert_eq!(env_missing["ok"], false);
    let (code, _) = lvs("does_not_exist.spice", "nolayout");
    assert_eq!(code, 2);
    let (code, _) = cli(
        dir,
        &env,
        &[
            "lvs",
            "ota5_placed.rschem",
            "--layout",
            "layout_clean.spice",
            "--pdk",
            "tsmc7",
        ],
    );
    assert_eq!(code, 2);
}

// ---------------------------------------------------------------------------------------------
// 3. `rustschem spef-annotate`: pre- vs post-layout RC, cross-probe focus, click-to-probe
// ---------------------------------------------------------------------------------------------

#[test]
fn spef_rcx_pre_vs_post_layout_and_focus_and_probe() {
    let Some(rustspice) = rustspice_bin() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    write_json(&dir.join("rc.rschem"), &rc_sheet());
    cli_ok(
        dir,
        &[],
        &["auto-layout", "rc.rschem", "--out", "rc_placed.rschem"],
    );
    write(&dir.join("rc.spef"), RC_SPEF);

    // --- SPEF parse + badges -------------------------------------------------------------------
    let p = cli_ok(
        dir,
        &[],
        &[
            "spef-annotate",
            "rc_placed.rschem",
            "--spef",
            "rc.spef",
            "--out-svg",
            "rc_spef.svg",
            "--out-overlay",
            "rc_spef_overlay.json",
            "--out-rc",
            "rc_par.inc",
        ],
    );
    assert_eq!(p["design"], "rc_lowpass");
    assert_eq!(p["net_count"], 2);
    assert_eq!(p["annotated"], 2);
    let nets: BTreeMap<String, Value> = p["nets"]
        .as_array()
        .expect("nets")
        .iter()
        .map(|n| (n["net"].as_str().expect("net").to_owned(), n.clone()))
        .collect();
    let (n_in, n_out) = (&nets["in"], &nets["out"]);
    assert!(rel_err(f(&n_in["total_cap_f"]), 42.5e-15) < 1e-12, "{n_in}");
    assert!(rel_err(f(&n_in["total_res_ohm"]), 18.2) < 1e-12, "{n_in}");
    assert_eq!(
        (n_in["cap_count"].as_u64(), n_in["res_count"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(n_in["badge"], "Cpar=42.5 fF, Rpar=18.2 \u{3a9}");
    assert!(
        rel_err(f(&n_out["total_cap_f"]), 150e-12) < 1e-12,
        "{n_out}"
    );
    assert!(rel_err(f(&n_out["total_res_ohm"]), 18.2) < 1e-12, "{n_out}");
    assert_eq!(n_out["badge"], "Cpar=150 pF, Rpar=18.2 \u{3a9}");
    assert!(nets.values().all(|n| n["on_sheet"] == true));
    let svg = std::fs::read_to_string(dir.join("rc_spef.svg")).expect("svg");
    assert!(
        svg.contains("Cpar=42.5 fF, Rpar=18.2"),
        "badge missing from SVG"
    );
    assert!(
        svg.contains("Cpar=150 pF, Rpar=18.2"),
        "badge missing from SVG"
    );
    assert_figure(&dir.join("rc_spef.svg"), 1600, 1000);
    publish_gate(&dir.join("rc_spef.svg"), "spef_rc_badges.svg");
    let rc = std::fs::read_to_string(dir.join("rc_par.inc")).expect("rc snippet");
    assert!(rc.contains("C_par_out out 0 1.500000000e-10"), "{rc}");
    assert!(rc.contains("C_par_in in 0 4.250000000e-14"), "{rc}");
    let c_par = f(&n_out["total_cap_f"]);

    // --- Real RustSpice AC: pre- vs post-layout bandwidth -----------------------------------
    let pre = simulate(dir, &rustspice, "rc_placed.rschem", "pre", &[]);
    let post = simulate(
        dir,
        &rustspice,
        "rc_placed.rschem",
        "post",
        &["--include", "rc_par.inc"],
    );
    let bw_pre = bode_bw(dir, &pre, "bode_pre.svg");
    let bw_post = bode_bw(dir, &post, "bode_post.svg");
    let f_pre = 1.0 / (2.0 * PI * R_OHM * C_F);
    let f_post = 1.0 / (2.0 * PI * R_OHM * (C_F + c_par));
    let (e_pre, e_post) = (rel_err(bw_pre, f_pre), rel_err(bw_post, f_post));
    let drop_meas = bw_pre - bw_post;
    let drop_ana = f_pre - f_post;
    let e_drop = rel_err(drop_meas, drop_ana);
    let e_ratio = rel_err(bw_post / bw_pre, C_F / (C_F + c_par));
    eprintln!(
        "SPEF RC: BW pre {bw_pre:.2} Hz (analytic {f_pre:.2}, {e_pre:.2e}); post {bw_post:.2} Hz \
         (analytic {f_post:.2}, {e_post:.2e}); drop {drop_meas:.2} Hz vs {drop_ana:.2} Hz \
         ({e_drop:.2e}); ratio err {e_ratio:.2e}"
    );
    assert!(e_pre <= 1e-3 && e_post <= 1e-3, "{e_pre} / {e_post}");
    assert!(e_drop <= 1e-3, "BW drop {drop_meas} vs analytic {drop_ana}");
    assert!(e_ratio <= 1e-3);

    #[cfg(feature = "gui")]
    gui_focus_and_probe(dir, &post);
}

#[cfg(feature = "gui")]
fn gui_focus_and_probe(dir: &Path, raw: &Path) {
    use rustschem_app::cross_probe::{focus_for_schematic_item, write_focus_file};
    use rustschem_app::panels::probe_canvas_point;
    use rustschem_app::plot_panel::load_dataset_file;
    use rustschem_app::runner::{
        dock_with_active_tab, drive_headless_summary, drive_panels_frame_headless,
    };
    use rustschem_app::state::load_cross_probe_focus;
    use rustschem_app::{DockTab, LaunchConfig, PlotPanelState, WorkbenchState};
    use rustschem_core::GRID_STEP_MGU;

    let sheet = dir.join("rc_placed.rschem");
    let db = read_rschem_file(&sheet, &ResourceLimits::default()).expect("sheet");

    // --- RustLayout-compatible CrossProbeFocus JSON round-trip -------------------------------
    let focus = focus_for_schematic_item(&db, Some("C1"), Some("out"));
    let c1 = db
        .instances
        .get(db.find_instance("C1").expect("C1"))
        .expect("C1")
        .origin;
    let [x0, y0, x1, y1] = focus.bbox_dbu.expect("bbox");
    assert!(
        x0 <= c1.x && c1.x <= x1 && y0 <= c1.y && c1.y <= y1,
        "{focus:?}"
    );
    // Technology-independent sheet: no layer map, so RustLayout keeps every layer visible.
    assert!(focus.layers.is_empty(), "{focus:?}");
    let labels: Vec<&str> = focus.highlights.iter().map(|h| h.label.as_str()).collect();
    assert!(
        labels.contains(&"DEV: C1") && labels.contains(&"NET: out"),
        "{labels:?}"
    );
    let focus_path = dir.join("cross_probe").join("layout_focus.json");
    write_focus_file(&focus_path, &focus).expect("write focus");
    let raw_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&focus_path).expect("read")).expect("json");
    for key in ["bbox_dbu", "layers", "highlights", "message"] {
        assert!(raw_json.get(key).is_some(), "focus JSON lacks `{key}`");
    }
    assert_eq!(load_cross_probe_focus(&focus_path).expect("load"), focus);

    // PDK sheets map device + net focus onto the layout layers (IHP Activ, GatPoly, Metal1/2).
    write_json(&dir.join("ota5.rschem"), &ota5_sheet());
    cli_ok(
        dir,
        &[],
        &["auto-layout", "ota5.rschem", "--out", "ota5_placed.rschem"],
    );
    let ota =
        read_rschem_file(&dir.join("ota5_placed.rschem"), &ResourceLimits::default()).expect("ota");
    let ota_focus = focus_for_schematic_item(&ota, Some("m1"), Some("TAIL"));
    assert_eq!(
        ota_focus.layers,
        ["1/0", "5/0", "8/0", "10/0"],
        "{ota_focus:?}"
    );
    assert!(
        ota_focus
            .message
            .as_deref()
            .is_some_and(|m| m.contains("M1") && m.contains("tail")),
        "{ota_focus:?}"
    );

    // --- Click-to-probe: wire -> v(net), pin -> i(inst.pin) ------------------------------------
    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.load_file(&sheet).expect("load sheet");
    state.last_dataset = Some(load_dataset_file(raw).expect("dataset"));
    state.apply_cross_probe_focus(focus.clone(), 1600.0, 1000.0);
    assert_eq!(state.focus_state.as_ref(), Some(&focus));

    let pins: Vec<PointI64> = state
        .active_sheet()
        .instances
        .iter()
        .flat_map(|(_, inst)| {
            state
                .symbols
                .instance_pins_world(state.active_sheet(), inst)
                .expect("pins")
                .into_iter()
                .map(|(_, pos, _)| pos)
        })
        .collect();
    let wire_mid = state
        .active_sheet()
        .wires
        .iter()
        .filter(|(_, w)| w.net_hint.as_deref() == Some("out"))
        .map(|(_, w)| PointI64::new((w.p0.x + w.p1.x) / 2, (w.p0.y + w.p1.y) / 2))
        .find(|m| {
            pins.iter()
                .all(|p| p.manhattan_dist(*m) > u128::from(GRID_STEP_MGU.unsigned_abs()))
        })
        .expect("an `out` wire away from pins");
    let v1 = {
        let sheet = state.active_sheet();
        let inst = sheet
            .instances
            .get(sheet.find_instance("V1").expect("V1"))
            .expect("V1");
        state
            .symbols
            .instance_pins_world(sheet, inst)
            .expect("pins")
            .into_iter()
            .find(|(name, _, _)| name == "P")
            .map(|(_, pos, _)| pos)
            .expect("V1.P")
    };
    let mut plot = PlotPanelState::default();
    assert_eq!(
        probe_canvas_point(&state, &mut plot, wire_mid).as_deref(),
        Some("v(out)")
    );
    assert_eq!(
        probe_canvas_point(&state, &mut plot, v1).as_deref(),
        Some("i(V1.P)")
    );
    let far = PointI64::new(50_000_000, 50_000_000);
    assert_eq!(probe_canvas_point(&state, &mut plot, far), None);
    assert_eq!(plot.expressions, ["v(out)", "i(V1.P)"]);
    let spec = plot.build_plot_spec(&state, 900, 500);
    let names: Vec<&str> = spec.real_series.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["v(out)", "i(V1.P)"], "{spec:?}");
    assert!(spec.real_series.iter().all(|s| s.x.len() > 1000));
    eprintln!("probe: wire {wire_mid:?} -> v(out), pin V1.P {v1:?} -> i(V1.P)");

    // --- Headless egui Plot dock -----------------------------------------------------------------
    assert!(DockTab::ALL.contains(&DockTab::Plot));
    assert_eq!(DockTab::Plot.title(), "Plot");
    let mut dock = dock_with_active_tab(DockTab::Plot);
    let summary = drive_headless_summary(&mut state, &mut dock);
    assert!(summary.primitive_count > 0 && summary.vertex_count > 0);
    for needle in [
        "Plot",
        "+ Add Trace",
        "Dual Cursor",
        "Export SVG...",
        "Export PDF...",
        "Transient Analysis",
        "Focus Layout",
        "LVS Overlay",
        "SPEF Overlay",
    ] {
        assert!(summary.text.contains(needle), "`{needle}` not painted");
    }
    let output = drive_panels_frame_headless(&mut state);
    assert!(!output.shapes.is_empty());
}
