// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 4 simulation bus and EM/circuit co-simulation, exercised end to end through the
//! `rustschem` CLI (`sim`, `em-extract`, `adjoint`, `measure`, `simulators`) plus the
//! `rustschem_sim` library API (sweeps, cancellation).
//!
//! Companion binaries are discovered from `$RUSTSCHEM_RUSTSPICE` / `$RUSTSCHEM_RUSTEMS` /
//! `$NGSPICE`, else from `.work/target/<Module>/release/` in an ancestor of this workspace, else
//! from `$PATH`. A missing tool fails the test unless `RUSTSCHEM_ALLOW_MISSING_TOOLS=1` is set
//! explicitly, in which case the test reports itself as skipped on stderr.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rustschem_core::ResourceLimits;
use rustschem_formats::{NetlistOptions, read_rschem_file};
use rustschem_sim::rustspice::{MonteCarloParam, is_cancelled_error, linear_sweep_points};
use rustschem_sim::{
    PlotBlock, RustSpiceAdapter, RustSpiceRunOptions, SimDataset, SimRequest, SimulationBus,
    TunerCancellation, parse_raw_file, parse_touchstone_file,
};
use rustschem_symbols::SymbolLibrary;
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
fn find_tool(env_keys: &[&str], module: Option<&str>, bin: &str) -> Option<PathBuf> {
    for key in env_keys {
        if let Some(v) = std::env::var_os(key) {
            let p = PathBuf::from(v);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Some(module) = module {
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
    }
    find_in_path(bin)
}

/// Locate a tool or fail loudly; returns `None` (test skipped) only when the caller opted in.
fn require_tool(env_keys: &[&str], module: Option<&str>, bin: &str) -> Option<PathBuf> {
    if let Some(p) = find_tool(env_keys, module, bin) {
        return Some(p);
    }
    let allow = std::env::var("RUSTSCHEM_ALLOW_MISSING_TOOLS").is_ok_and(|v| v == "1");
    assert!(
        allow,
        "required tool `{bin}` not found (set {env_keys:?}, build it into .work/target/{}/release, \
         or put it on PATH); set RUSTSCHEM_ALLOW_MISSING_TOOLS=1 to skip explicitly",
        module.unwrap_or("<module>")
    );
    eprintln!("SKIPPED: `{bin}` not found and RUSTSCHEM_ALLOW_MISSING_TOOLS=1");
    None
}

fn rustspice_bin() -> Option<PathBuf> {
    require_tool(&["RUSTSCHEM_RUSTSPICE"], Some("RustSpice"), "rustspice")
}

fn rustems_bin() -> Option<PathBuf> {
    require_tool(&["RUSTSCHEM_RUSTEMS"], Some("RustEMS"), "rustems")
}

fn ngspice_bin() -> Option<PathBuf> {
    require_tool(&["RUSTSCHEM_NGSPICE", "NGSPICE"], None, "ngspice")
}

/// RustEMS evolved 28 GHz LNA spiral examples (sibling engine submodule).
fn rustems_lna_examples() -> Option<PathBuf> {
    let dir = workspace_root()
        .join("..")
        .join("RustEMS")
        .join("examples")
        .join("ihp_28ghz_lna_rsi")
        .join("evolved");
    if let Ok(d) = dir.canonicalize() {
        return Some(d);
    }
    let allow = std::env::var("RUSTSCHEM_ALLOW_MISSING_TOOLS").is_ok_and(|v| v == "1");
    assert!(allow, "RustEMS LNA examples not found next to RustSchem");
    eprintln!("SKIPPED: RustEMS examples missing and RUSTSCHEM_ALLOW_MISSING_TOOLS=1");
    None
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

fn diag_message(env: &Value) -> String {
    env["diagnostic"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn p(v: &Value) -> PathBuf {
    PathBuf::from(
        v.as_str()
            .unwrap_or_else(|| panic!("expected path string, got {v}")),
    )
}

fn s(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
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

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("read json")).expect("json")
}

// ---------------------------------------------------------------------------------------------
// Sheet builders (unplaced semantic sheets: connectivity from `pin_nets` hints)
// ---------------------------------------------------------------------------------------------

fn inst(refdes: &str, symbol: &str, pins: &[(&str, &str)], params: &[(&str, &str)]) -> Value {
    let pins: BTreeMap<&str, &str> = pins.iter().copied().collect();
    let params: BTreeMap<&str, &str> = params.iter().copied().collect();
    json!({"refdes": refdes, "symbol": symbol, "pin_nets": pins, "params": params})
}

fn sheet(name: &str, instances: Vec<Value>, analyses: Value) -> Value {
    json!({
        "schema": "rustschem.sheet.v1",
        "name": name,
        "instances": instances,
        "analyses": analyses,
    })
}

fn divider_sheet() -> Value {
    sheet(
        "divider",
        vec![
            inst(
                "V1",
                "analog_basic:vdc",
                &[("P", "in"), ("N", "0")],
                &[("dc", "1.8")],
            ),
            inst(
                "R1",
                "analog_basic:res",
                &[("P", "in"), ("N", "out")],
                &[("r", "1k")],
            ),
            inst(
                "R2",
                "analog_basic:res",
                &[("P", "out"), ("N", "0")],
                &[("r", "3k")],
            ),
        ],
        json!([{"id": "op1", "kind": "op"}]),
    )
}

/// RC low-pass: `R = 1 kΩ`, `C = 1 nF` (pole at 159.155 kHz), sine drive at 100 kHz.
fn rc_sheet() -> Value {
    sheet(
        "rc_lowpass",
        vec![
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
            inst(
                "R1",
                "analog_basic:res",
                &[("P", "in"), ("N", "out")],
                &[("r", "1k")],
            ),
            inst(
                "C1",
                "analog_basic:cap",
                &[("P", "out"), ("N", "0")],
                &[("c", "1n")],
            ),
        ],
        json!([
            {"id": "op1", "kind": "op"},
            {"id": "ac1", "kind": "ac",
             "config": {"sweep": "dec", "points": 10, "f_start": "1k", "f_stop": "100meg"}},
            {"id": "tr1", "kind": "tran", "config": {"t_step": "10n", "t_stop": "20u"}}
        ]),
    )
}

// ---------------------------------------------------------------------------------------------
// Dataset helpers
// ---------------------------------------------------------------------------------------------

fn load_raw(path: &Path) -> SimDataset {
    parse_raw_file(path, &ResourceLimits::default())
        .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn plot<'a>(ds: &'a SimDataset, needle: &str) -> &'a PlotBlock {
    ds.plot_matching(needle).unwrap_or_else(|| {
        panic!(
            "plot `{needle}` missing; have {:?}",
            ds.plots.iter().map(|p| &p.plot_name).collect::<Vec<_>>()
        )
    })
}

fn real(plot: &PlotBlock, name: &str) -> Vec<f64> {
    let var = plot
        .variable(name)
        .unwrap_or_else(|| panic!("variable `{name}` missing in `{}`", plot.plot_name));
    match var.values.as_real() {
        Some(v) => v.to_vec(),
        None => var
            .values
            .as_complex()
            .expect("values")
            .iter()
            .map(|c| c.re)
            .collect(),
    }
}

fn cplx(plot: &PlotBlock, name: &str) -> Vec<(f64, f64)> {
    let var = plot
        .variable(name)
        .unwrap_or_else(|| panic!("variable `{name}` missing in `{}`", plot.plot_name));
    var.values
        .as_complex()
        .unwrap_or_else(|| panic!("`{name}` is not complex"))
        .iter()
        .map(|c| (c.re, c.im))
        .collect()
}

fn x_of(plot: &PlotBlock) -> Vec<f64> {
    plot.x_values().expect("sweep axis")
}

/// Linear interpolation of `(xs, ys)` at `x` (clamped to the sampled range).
fn interp(xs: &[f64], ys: &[f64], x: f64) -> f64 {
    let i = xs.partition_point(|&v| v < x);
    if i == 0 {
        return ys[0];
    }
    if i >= xs.len() {
        return ys[ys.len() - 1];
    }
    let (x0, x1) = (xs[i - 1], xs[i]);
    let t = if x1 > x0 { (x - x0) / (x1 - x0) } else { 0.0 };
    ys[i - 1] + t * (ys[i] - ys[i - 1])
}

/// `max |a - b| / max |b|` over a real trace.
fn norm_err(a: &[f64], b: &[f64]) -> f64 {
    assert_eq!(a.len(), b.len());
    let scale = b.iter().fold(0.0_f64, |m, v| m.max(v.abs())).max(1e-300);
    a.iter()
        .zip(b)
        .fold(0.0_f64, |m, (x, y)| m.max((x - y).abs()))
        / scale
}

/// Pointwise `max_i |a_i - b_i| / |b_i|` over complex traces.
fn complex_rel_err(a: &[(f64, f64)], b: &[(f64, f64)]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).fold(0.0_f64, |m, (x, y)| {
        let d = (x.0 - y.0).hypot(x.1 - y.1);
        m.max(d / y.0.hypot(y.1).max(1e-300))
    })
}

fn pointwise_rel_err(a: &[f64], b: &[f64]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).fold(0.0_f64, |m, (x, y)| {
        m.max((x - y).abs() / y.abs().max(1e-300))
    })
}

fn cabs(c: (f64, f64)) -> f64 {
    c.0.hypot(c.1)
}

fn sp_s21(sp_json: &Path) -> (Vec<f64>, Vec<(f64, f64)>) {
    let sp = read_json(sp_json);
    let n = sp["num_ports"].as_u64().expect("num_ports") as usize;
    assert_eq!(n, 2);
    let freqs = sp["frequencies"]
        .as_array()
        .expect("frequencies")
        .iter()
        .map(|f| f.as_f64().expect("f"))
        .collect();
    let s21 = sp["s_matrices"]
        .as_array()
        .expect("s_matrices")
        .iter()
        .map(|m| {
            let c = &m[n]; // [r * N + c] with r = 1, c = 0
            (c[0].as_f64().expect("re"), c[1].as_f64().expect("im"))
        })
        .collect();
    (freqs, s21)
}

// ---------------------------------------------------------------------------------------------
// 1. RustSpice vs ngspice black-box parity (OP / DC / AC / TRAN / NOISE)
// ---------------------------------------------------------------------------------------------

const PARITY_TOL: f64 = 1e-3; // 0.1 %

#[test]
fn rustspice_vs_ngspice_op_dc_ac_tran_noise() {
    let (Some(rustspice), Some(ngspice)) = (rustspice_bin(), ngspice_bin()) else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let envs = [
        ("RUSTSCHEM_RUSTSPICE", rustspice.as_path()),
        ("RUSTSCHEM_NGSPICE", ngspice.as_path()),
    ];
    // Clean-room textbook model cards shared verbatim by both simulators.
    write(
        &dir.join("models.inc"),
        "* clean-room test models\n\
         .model dmod D(IS=1e-14 N=1.05 RS=5)\n\
         .model nmos NMOS(LEVEL=1 VTO=0.5 KP=200u LAMBDA=0.02)\n",
    );
    write_json(&dir.join("rc.rschem"), &rc_sheet());
    write_json(
        &dir.join("dc.rschem"),
        &sheet(
            "dc_sweep",
            vec![
                inst(
                    "V1",
                    "analog_basic:vdc",
                    &[("P", "in"), ("N", "0")],
                    &[("dc", "0.8")],
                ),
                inst(
                    "R1",
                    "analog_basic:res",
                    &[("P", "in"), ("N", "a")],
                    &[("r", "1k")],
                ),
                inst(
                    "D1",
                    "analog_basic:diode",
                    &[("A", "a"), ("K", "0")],
                    &[("area", "1")],
                ),
                inst(
                    "R2",
                    "analog_basic:res",
                    &[("P", "in"), ("N", "g")],
                    &[("r", "10k")],
                ),
                inst(
                    "R3",
                    "analog_basic:res",
                    &[("P", "g"), ("N", "0")],
                    &[("r", "10k")],
                ),
                inst(
                    "V2",
                    "analog_basic:vdc",
                    &[("P", "vdd"), ("N", "0")],
                    &[("dc", "1.8")],
                ),
                inst(
                    "R4",
                    "analog_basic:res",
                    &[("P", "vdd"), ("N", "d")],
                    &[("r", "2k")],
                ),
                inst(
                    "M1",
                    "analog_basic:nmos_4t",
                    &[("D", "d"), ("G", "in"), ("S", "0"), ("B", "0")],
                    &[("w", "10u"), ("l", "1u"), ("m", "1")],
                ),
            ],
            json!([{"id": "dc1", "kind": "dc",
                    "config": {"source": "V1", "start": "0", "stop": "2", "step": "0.02"}}]),
        ),
    );
    // Thermal noise of R1 || R2 = 5 kΩ shaped by C1 = 10 pF (pole at 3.183 MHz).
    write_json(
        &dir.join("noise.rschem"),
        &sheet(
            "thermal_noise",
            vec![
                inst(
                    "V1",
                    "analog_basic:vsin",
                    &[("P", "in"), ("N", "0")],
                    &[
                        ("dc", "0"),
                        ("ac_mag", "1"),
                        ("ac_phase", "0"),
                        ("vo", "0"),
                        ("va", "0"),
                        ("freq", "1k"),
                        ("phase", "0"),
                    ],
                ),
                inst(
                    "R1",
                    "analog_basic:res",
                    &[("P", "in"), ("N", "out")],
                    &[("r", "10k")],
                ),
                inst(
                    "R2",
                    "analog_basic:res",
                    &[("P", "out"), ("N", "0")],
                    &[("r", "10k")],
                ),
                inst(
                    "C1",
                    "analog_basic:cap",
                    &[("P", "out"), ("N", "0")],
                    &[("c", "10p")],
                ),
            ],
            json!([{"id": "n1", "kind": "noise",
                    "config": {"output": "v(out)", "input_source": "V1", "sweep": "dec",
                               "points": 10, "f_start": "1k", "f_stop": "100meg"}}]),
        ),
    );

    let run = |stem: &str, backend: &str| -> SimDataset {
        let out_dir = format!("out_{stem}_{backend}");
        let payload = cli_ok(
            dir,
            &envs,
            &[
                "sim",
                &format!("{stem}.rschem"),
                "--backend",
                backend,
                "--include",
                "models.inc",
                "--out-dir",
                &out_dir,
            ],
        );
        assert_eq!(payload["backend"], backend);
        load_raw(&p(&payload["raw_path"]))
    };

    // --- OP + AC + TRAN on the RC low-pass -------------------------------------------------
    let (rs, ng) = (run("rc", "rustspice"), run("rc", "ngspice"));
    let op_err = ["v(in)", "v(out)"]
        .iter()
        .map(|v| {
            norm_err(
                &real(plot(&rs, "operating point"), v),
                &real(plot(&ng, "operating point"), v),
            )
        })
        .fold(0.0_f64, f64::max);
    assert!(
        (real(plot(&rs, "operating point"), "v(out)")[0] - 0.5).abs() < 1e-9,
        "RC OP v(out) must be 0.5 V"
    );

    let (rs_ac, ng_ac) = (plot(&rs, "ac analysis"), plot(&ng, "ac analysis"));
    let (f_rs, f_ng) = (x_of(rs_ac), x_of(ng_ac));
    assert_eq!(f_rs.len(), 51);
    assert!(pointwise_rel_err(&f_rs, &f_ng) < 1e-12, "AC grids differ");
    let ac_err = complex_rel_err(&cplx(rs_ac, "v(out)"), &cplx(ng_ac, "v(out)"));
    // Analytic H(f) = 1 / (1 + j 2π f R C).
    let analytic: Vec<(f64, f64)> = f_rs
        .iter()
        .map(|f| {
            let w = 2.0 * std::f64::consts::PI * f * 1e3 * 1e-9;
            let d = 1.0 + w * w;
            (1.0 / d, -w / d)
        })
        .collect();
    let ac_analytic_err = complex_rel_err(&cplx(rs_ac, "v(out)"), &analytic);

    let (rs_tr, ng_tr) = (plot(&rs, "transient"), plot(&ng, "transient"));
    let (t_rs, t_ng) = (x_of(rs_tr), x_of(ng_tr));
    let mut tran_err = 0.0_f64;
    for node in ["v(in)", "v(out)"] {
        let y_ng = real(ng_tr, node);
        let on_rs_grid: Vec<f64> = t_rs.iter().map(|&t| interp(&t_ng, &y_ng, t)).collect();
        tran_err = tran_err.max(norm_err(&real(rs_tr, node), &on_rs_grid));
    }

    // --- DC sweep: resistor + diode + level-1 MOSFET ----------------------------------------
    let (rs, ng) = (run("dc", "rustspice"), run("dc", "ngspice"));
    let (rs_dc, ng_dc) = (plot(&rs, "dc transfer"), plot(&ng, "dc transfer"));
    let (x_rs, x_ng) = (x_of(rs_dc), x_of(ng_dc));
    assert_eq!(x_rs.len(), 101);
    assert!(
        x_rs.iter().zip(&x_ng).all(|(a, b)| (a - b).abs() < 1e-12),
        "DC sweep axes differ"
    );
    let mut dc_err = 0.0_f64;
    for sig in ["v(a)", "v(d)", "v(g)", "i(v1)", "i(v2)"] {
        let e = norm_err(&real(rs_dc, sig), &real(ng_dc, sig));
        eprintln!("[parity] DC {sig}: max|Δ|/max|ref| = {e:.3e}");
        dc_err = dc_err.max(e);
    }
    // Sanity: the diode clamps and the MOSFET turns on across the sweep.
    let v_a = real(rs_dc, "v(a)");
    let v_d = real(rs_dc, "v(d)");
    assert!(
        v_a[100] > 0.55 && v_a[100] < 0.9,
        "diode clamp {}",
        v_a[100]
    );
    assert!(v_d[0] > 1.79 && v_d[100] < 0.5, "MOS pull-down {v_d:?}");

    // --- NOISE: thermal noise of 5 kΩ shaped by the RC pole ---------------------------------
    let (rs, ng) = (run("noise", "rustspice"), run("noise", "ngspice"));
    let (rs_n, ng_n) = (plot(&rs, "noise spectral"), plot(&ng, "noise spectral"));
    let f_n = x_of(rs_n);
    assert!(pointwise_rel_err(&f_n, &x_of(ng_n)) < 1e-12);
    let noise_err = pointwise_rel_err(
        &real(rs_n, "onoise_spectrum"),
        &real(ng_n, "onoise_spectrum"),
    );
    let (kb, temp_k, r_par, c) = (1.380_649e-23, 300.15, 5e3, 10e-12);
    let noise_analytic: Vec<f64> = f_n
        .iter()
        .map(|f| {
            let w = 2.0 * std::f64::consts::PI * f * r_par * c;
            (4.0 * kb * temp_k * r_par).sqrt() / (1.0 + w * w).sqrt()
        })
        .collect();
    let noise_analytic_err = pointwise_rel_err(&real(rs_n, "onoise_spectrum"), &noise_analytic);
    let total_err = pointwise_rel_err(
        &real(plot(&rs, "integrated noise"), "v(onoise_total)"),
        &real(plot(&ng, "integrated noise"), "v(onoise_total)"),
    );

    eprintln!("[parity] OP   max rel err      = {op_err:.3e}");
    eprintln!("[parity] AC   max rel err      = {ac_err:.3e} (vs analytic {ac_analytic_err:.3e})");
    eprintln!("[parity] TRAN max|Δ|/max|ref|  = {tran_err:.3e}");
    eprintln!("[parity] DC   max|Δ|/max|ref|  = {dc_err:.3e}");
    eprintln!(
        "[parity] NOISE max rel err     = {noise_err:.3e} (vs analytic 4kTR {noise_analytic_err:.3e}; \
         integrated {total_err:.3e})"
    );
    for (what, e) in [
        ("OP", op_err),
        ("AC", ac_err),
        ("AC analytic", ac_analytic_err),
        ("TRAN", tran_err),
        ("DC", dc_err),
        ("NOISE", noise_err),
        ("NOISE analytic", noise_analytic_err),
        ("NOISE integrated", total_err),
    ] {
        assert!(
            e <= PARITY_TOL,
            "{what} RustSpice vs reference error {e:.3e} > 0.1 %"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// 2. 28 GHz LNA with real RustEMS spirals: split .sp (Touchstone) + .tran (passive Vector Fit)
// ---------------------------------------------------------------------------------------------

fn em_spiral(refdes: &str, p1: &str, p2: &str, examples: &Path, stem: &str) -> Value {
    json!({
        "refdes": refdes,
        "symbol": "rf_ems:em_spiral_ind",
        "pin_nets": {"P1": p1, "P2": p2},
        "em_block": {
            "source": s(&examples.join(format!("{stem}.gds"))),
            "stackup": "ihp-sg13g2",
            "ports": s(&examples.join(format!("{stem}.ports.json"))),
            "tier": "auto",
            "f_start_ghz": 1.0,
            "f_stop_ghz": 55.0,
            "points": 55
        }
    })
}

/// Inductively degenerated common-source 28 GHz LNA: gate inductor `L_g` (RustEMS `L_b`),
/// source degeneration `L_s` (`L_e`), drain load `L_d` (`L_c`); the active device is an ideal
/// transconductor so the test needs no PDK model library.
fn lna_sheet(examples: &Path) -> Value {
    let mut sheet = sheet(
        "lna28_em_cosim",
        vec![
            inst(
                "V_rf",
                "analog_basic:vsin",
                &[("P", "pexc"), ("N", "0")],
                &[
                    ("dc", "0"),
                    ("ac_mag", "0"),
                    ("ac_phase", "0"),
                    ("vo", "0"),
                    ("va", "10m"),
                    ("freq", "28G"),
                    ("phase", "0"),
                ],
            ),
            inst(
                "P1",
                "rf_ems:rf_port",
                &[("P", "rfin"), ("N", "pexc")],
                &[("num", "1"), ("z0", "50")],
            ),
            inst(
                "C_in",
                "analog_basic:cap",
                &[("P", "rfin"), ("N", "ngi")],
                &[("c", "300f")],
            ),
            em_spiral("L_g", "ngi", "g1", examples, "L_b"),
            inst(
                "C_gs",
                "analog_basic:cap",
                &[("P", "g1"), ("N", "ns")],
                &[("c", "40f")],
            ),
            inst(
                "G1",
                "analog_basic:vccs",
                &[("P", "nd"), ("N", "ns"), ("CP", "g1"), ("CN", "ns")],
                &[("gm", "40m")],
            ),
            inst(
                "R_ds",
                "analog_basic:res",
                &[("P", "nd"), ("N", "ns")],
                &[("r", "2k")],
            ),
            em_spiral("L_s", "ns", "0", examples, "L_e"),
            em_spiral("L_d", "vdd", "nd", examples, "L_c"),
            inst(
                "R_d",
                "analog_basic:res",
                &[("P", "vdd"), ("N", "nd")],
                &[("r", "1k")],
            ),
            inst(
                "V_dd",
                "analog_basic:vdc",
                &[("P", "vdd"), ("N", "0")],
                &[("dc", "1.2")],
            ),
            inst(
                "R_b1",
                "analog_basic:res",
                &[("P", "ngi"), ("N", "vb")],
                &[("r", "5k")],
            ),
            inst(
                "R_b2",
                "analog_basic:res",
                &[("P", "g1"), ("N", "vb")],
                &[("r", "5k")],
            ),
            inst(
                "V_b",
                "analog_basic:vdc",
                &[("P", "vb"), ("N", "0")],
                &[("dc", "0.6")],
            ),
            inst(
                "C_out",
                "analog_basic:cap",
                &[("P", "nd"), ("N", "rfout")],
                &[("c", "200f")],
            ),
            inst(
                "P2",
                "rf_ems:rf_port",
                &[("P", "rfout"), ("N", "0")],
                &[("num", "2"), ("z0", "50")],
            ),
        ],
        json!([
            {"id": "sp1", "kind": "sp",
             "config": {"f_start_ghz": 1, "f_stop_ghz": 50, "points": 50, "sweep": "lin"}},
            {"id": "tr1", "kind": "tran", "config": {"t_step": "0.5p", "t_stop": "300p"}}
        ]),
    );
    sheet["description"] = json!("Phase 4 EM co-simulation LNA (RustEMS evolved spirals)");
    sheet
}

#[test]
fn lna_28ghz_em_cosim_sp_tran_and_cache_hit() {
    let (Some(rustspice), Some(rustems), Some(examples)) =
        (rustspice_bin(), rustems_bin(), rustems_lna_examples())
    else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    write_json(&dir.join("lna.rschem"), &lna_sheet(&examples));
    let args = |run: &str| -> Vec<String> {
        [
            "sim",
            "lna.rschem",
            "--with-em",
            "--fit-passive-em",
            "--cache-dir",
            "em_cache",
            "--out-dir",
            run,
            "--out",
            &format!("{run}.summary.json"),
        ]
        .map(str::to_owned)
        .to_vec()
    };

    // --- Cold run: every EM block is solved by RustEMS -------------------------------------
    let t0 = Instant::now();
    let cold_args = args("run_cold");
    let cold = cli_ok(
        dir,
        &[
            ("RUSTSCHEM_RUSTSPICE", rustspice.as_path()),
            ("RUSTSCHEM_RUSTEMS", rustems.as_path()),
        ],
        &cold_args.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let cold_ms = t0.elapsed().as_millis();
    assert_eq!(cold["em"]["blocks"], 3, "{cold:#}");
    assert_eq!(cold["em"]["cache_misses"], 3);
    assert_eq!(cold["em"]["cache_hits"], 0);
    for a in cold["em"]["artifacts"].as_array().expect("artifacts") {
        assert_eq!(a["passivity_ok"], true, "EM block not passive: {a:#}");
        assert_eq!(a["reciprocity_ok"], true, "EM block not reciprocal: {a:#}");
        assert!(p(&a["touchstone_path"]).is_file());
        assert!(
            p(&a["spice_subckt_path"]).is_file(),
            "missing Vector-Fit macro"
        );
        // Independent passivity check on the cached Touchstone: column power sums <= 1.
        let ts = parse_touchstone_file(&p(&a["touchstone_path"]), &ResourceLimits::default())
            .expect("touchstone");
        assert_eq!(ts.num_ports, 2);
        let n = ts.num_ports;
        for m in &ts.s_matrices {
            for c in 0..n {
                let col: f64 = (0..n).map(|r| m[r * n + c].norm_sqr()).sum();
                assert!(col <= 1.0 + 1e-6, "EM S column power {col} > 1");
            }
        }
    }
    // Split decks: Touchstone `.sp` main deck + Vector-Fit `.tran` deck.
    let decks: Vec<PathBuf> = cold["netlist_paths"]
        .as_array()
        .expect("decks")
        .iter()
        .map(p)
        .collect();
    assert_eq!(decks.len(), 2, "{cold:#}");
    let main_deck = std::fs::read_to_string(&decks[0]).expect("main deck");
    let tran_deck = std::fs::read_to_string(&decks[1]).expect("tran deck");
    for refdes in ["L_g", "L_s", "L_d"] {
        assert!(main_deck.contains(&format!("Y{refdes} ")), "{main_deck}");
        assert!(tran_deck.contains(&format!("X{refdes} ")), "{tran_deck}");
    }
    assert!(main_deck.contains(".sp lin 50") && !main_deck.contains(".tran"));
    assert!(tran_deck.contains(".tran") && tran_deck.contains(".include"));

    // .sp: finite S-parameters, passive input reflection, gain near 28 GHz.
    let sp = cold["sp"].clone();
    assert_eq!(sp["num_ports"], 2);
    assert_eq!(sp["num_frequencies"], 50);
    assert_eq!(sp["all_finite"], true);
    let sp_json = p(&cold["sp_json_path"]);
    let sp_doc = read_json(&sp_json);
    let mut s11_max = 0.0_f64;
    for m in sp_doc["s_matrices"].as_array().expect("s") {
        let s11 = (m[0][0].as_f64().expect("re"), m[0][1].as_f64().expect("im"));
        let s21 = (m[2][0].as_f64().expect("re"), m[2][1].as_f64().expect("im"));
        assert!(s11.0.is_finite() && s11.1.is_finite() && s21.0.is_finite() && s21.1.is_finite());
        s11_max = s11_max.max(cabs(s11));
    }
    assert!(s11_max < 1.0, "|S11| must stay below 1 (max {s11_max})");
    let (freqs, s21) = sp_s21(&sp_json);
    let k28 = freqs
        .iter()
        .position(|f| (f - 28e9).abs() < 1.0)
        .expect("28 GHz point");
    let s21_db_28 = 20.0 * cabs(s21[k28]).log10();
    assert!(
        s21_db_28 > 0.0,
        "LNA must show gain at 28 GHz ({s21_db_28} dB)"
    );

    // .tran: finite, bounded, and actually driven by the 28 GHz stimulus.
    let tran_raw = cold["raw_paths"]
        .as_array()
        .expect("raws")
        .iter()
        .map(p)
        .map(|r| load_raw(&r))
        .find(|ds| ds.plot_matching("transient").is_some())
        .expect("transient raw");
    let tr = plot(&tran_raw, "transient");
    assert!(tr.num_points >= 500, "tran points {}", tr.num_points);
    let mut v_peak = 0.0_f64;
    for node in ["v(rfin)", "v(g1)", "v(ns)", "v(nd)"] {
        let v = real(tr, node);
        assert!(v.iter().all(|x| x.is_finite()), "{node} not finite");
        v_peak = v_peak.max(v.iter().fold(0.0_f64, |m, x| m.max(x.abs())));
    }
    assert!(v_peak < 5.0, "transient diverged: peak {v_peak} V");
    let g1 = real(tr, "v(g1)");
    let swing = g1.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        - g1.iter().copied().fold(f64::INFINITY, f64::min);
    assert!(swing > 1e-3, "gate must be driven (swing {swing} V)");
    assert_eq!(
        read_json(&dir.join("run_cold.summary.json"))["em"]["cache_misses"],
        3
    );

    // --- Warm run: 100 % cache hits, zero RustEMS invocations -------------------------------
    // `rustems` is replaced by a non-executable poison file: any spawn attempt would fail.
    let poison = dir.join("poison_rustems");
    write(&poison, "not an executable\n");
    let t1 = Instant::now();
    let warm_args = args("run_warm");
    let warm = cli_ok(
        dir,
        &[
            ("RUSTSCHEM_RUSTSPICE", rustspice.as_path()),
            ("RUSTSCHEM_RUSTEMS", poison.as_path()),
        ],
        &warm_args.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let warm_ms = t1.elapsed().as_millis();
    assert_eq!(warm["em"]["cache_hits"], 3, "{warm:#}");
    assert_eq!(warm["em"]["cache_misses"], 0);
    assert_eq!(warm["em"]["cache_hit_rate"], 1.0);
    for (a, b) in cold["em"]["artifacts"]
        .as_array()
        .expect("a")
        .iter()
        .zip(warm["em"]["artifacts"].as_array().expect("b"))
    {
        assert_eq!(a["cache_key"], b["cache_key"]);
        assert_eq!(a["touchstone_path"], b["touchstone_path"]);
        assert_eq!(b["cache_hit"], true);
    }
    // Deterministic: identical S-parameters from cached EM models.
    assert_eq!(
        read_json(&p(&warm["sp_json_path"]))["s_matrices"],
        sp_doc["s_matrices"]
    );
    // `em-extract` over the same cache: also all hits.
    let em = cli_ok(
        dir,
        &[("RUSTSCHEM_RUSTEMS", poison.as_path())],
        &[
            "em-extract",
            "lna.rschem",
            "--fit-spice",
            "--cache-dir",
            "em_cache",
        ],
    );
    assert_eq!(em["cache_hits"], 3, "{em:#}");
    eprintln!(
        "[lna28] S21(28 GHz) = {s21_db_28:.3} dB, max|S11| = {s11_max:.4}, tran peak = {v_peak:.4} V, \
         gate swing = {swing:.4e} V"
    );
    eprintln!(
        "[lna28] cold run {cold_ms} ms (3/3 EM solves) -> warm run {warm_ms} ms, EM cache hit rate \
         {} (3/3)",
        warm["em"]["cache_hit_rate"]
    );
}

// ---------------------------------------------------------------------------------------------
// 3. Chained EM + SPICE adjoint (dS21_dB / d sigma_TopMetal2) vs central finite differences
// ---------------------------------------------------------------------------------------------

fn chain_sheet(name: &str, scene: &Path) -> Value {
    sheet(
        name,
        vec![
            inst(
                "P1",
                "rf_ems:rf_port",
                &[("P", "in"), ("N", "0")],
                &[("num", "1"), ("z0", "50")],
            ),
            json!({
                "refdes": "L1",
                "symbol": "rf_ems:em_spiral_ind",
                "pin_nets": {"P1": "in", "P2": "out"},
                "em_block": {
                    "source": s(scene),
                    "stackup": "ihp-sg13g2",
                    "tier": "peec",
                    "f_start_ghz": 20.0,
                    "f_stop_ghz": 36.0,
                    "points": 5
                }
            }),
            inst(
                "C1",
                "analog_basic:cap",
                &[("P", "out"), ("N", "0")],
                &[("c", "60f")],
            ),
            inst(
                "R1",
                "analog_basic:res",
                &[("P", "out"), ("N", "0")],
                &[("r", "200")],
            ),
            inst(
                "P2",
                "rf_ems:rf_port",
                &[("P", "out"), ("N", "0")],
                &[("num", "2"), ("z0", "50")],
            ),
        ],
        json!([{"id": "sp1", "kind": "sp",
                "config": {"f_start_ghz": 20, "f_stop_ghz": 36, "points": 5, "sweep": "lin"}}]),
    )
}

#[test]
fn chained_em_spice_adjoint_vs_central_fd() {
    let (Some(rustspice), Some(rustems), Some(examples)) =
        (rustspice_bin(), rustems_bin(), rustems_lna_examples())
    else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let envs = [
        ("RUSTSCHEM_RUSTSPICE", rustspice.as_path()),
        ("RUSTSCHEM_RUSTEMS", rustems.as_path()),
    ];

    // Canonical RustEMS scene of the real L_b spiral (stackup + ports embedded).
    let scene = dir.join("L_b.scene.json");
    let out = Command::new(&rustems)
        .arg("inspect")
        .arg(examples.join("L_b.gds"))
        .args(["--stackup", "ihp-sg13g2", "--ports"])
        .arg(examples.join("L_b.ports.json"))
        .arg("--out-scene")
        .arg(&scene)
        .args(["--format", "json"])
        .output()
        .expect("rustems inspect");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let scene_doc = read_json(&scene);
    let sigma = scene_doc["stackup"]["conductors"]
        .as_array()
        .expect("conductors")
        .iter()
        .find(|c| c["name"] == "TopMetal2")
        .and_then(|c| c["sigma_s_per_m"].as_f64())
        .expect("TopMetal2 sigma");
    write_json(&dir.join("chain.rschem"), &chain_sheet("em_chain", &scene));
    write_json(
        &dir.join("params.json"),
        &json!({"schema": "rustems.params.v1", "parameters": [
            {"name": "sigma_tm2", "kind": "conductor_sigma", "conductor": "TopMetal2"}
        ]}),
    );

    // Adjoint: one RustEMS adjoint solve + one RustSpice `.sp --sp-adjoint` run.
    let adj = cli_ok(
        dir,
        &envs,
        &[
            "adjoint",
            "chain.rschem",
            "--target",
            "db(s21)",
            "--with-em",
            "--em-params",
            "L1=params.json",
            "--cache-dir",
            "em_cache",
            "--out-dir",
            "adj",
            "--out",
            "adjoint.json",
        ],
    );
    assert_eq!(adj["mode"], "em_chained_sp", "{adj:#}");
    assert_eq!(adj["num_ports"], 2);
    let grads = adj["chained_em_gradients"].as_array().expect("grads");
    assert_eq!(grads.len(), 5);
    assert!(dir.join("adjoint.json").is_file());

    // Central finite differences through the full RustEMS -> Touchstone -> RustSpice stack.
    let h = sigma * 1e-3;
    let mut fd_s21 = Vec::new();
    for (tag, sign) in [("plus", 1.0), ("minus", -1.0)] {
        let mut perturbed = scene_doc.clone();
        for c in perturbed["stackup"]["conductors"]
            .as_array_mut()
            .expect("conductors")
        {
            if c["name"] == "TopMetal2" {
                c["sigma_s_per_m"] = json!(sigma + sign * h);
            }
        }
        let scene_p = dir.join(format!("L_b.{tag}.scene.json"));
        write_json(&scene_p, &perturbed);
        let sheet_p = format!("chain_{tag}.rschem");
        write_json(
            &dir.join(&sheet_p),
            &chain_sheet(&format!("em_chain_{tag}"), &scene_p),
        );
        let run = cli_ok(
            dir,
            &envs,
            &[
                "sim",
                &sheet_p,
                "--with-em",
                "--cache-dir",
                "em_cache",
                "--out-dir",
                &format!("fd_{tag}"),
            ],
        );
        assert_eq!(
            run["em"]["cache_misses"], 1,
            "perturbed scene must be re-solved"
        );
        fd_s21.push(sp_s21(&p(&run["sp_json_path"])));
    }
    let ((f_p, s_p), (_, s_m)) = (&fd_s21[0], &fd_s21[1]);
    let mut max_db_rel = 0.0_f64;
    let mut max_c_rel = 0.0_f64;
    for (k, g) in grads.iter().enumerate() {
        let f = g["freq_hz"].as_f64().expect("freq");
        assert!((f - f_p[k]).abs() < 1.0, "frequency grids differ");
        let db = |c: (f64, f64)| 20.0 * cabs(c).log10();
        let fd_db = (db(s_p[k]) - db(s_m[k])) / (2.0 * h);
        let fd_c = (
            (s_p[k].0 - s_m[k].0) / (2.0 * h),
            (s_p[k].1 - s_m[k].1) / (2.0 * h),
        );
        let adj_db = g["d_target_db_dp"].as_f64().expect("d_target_db_dp");
        let adj_c = (
            g["ds21_dp"][0].as_f64().expect("re"),
            g["ds21_dp"][1].as_f64().expect("im"),
        );
        assert!(adj_db.abs() > 0.0 && adj_db.is_finite());
        let e_db = (adj_db - fd_db).abs() / fd_db.abs();
        let e_c = (adj_c.0 - fd_c.0).hypot(adj_c.1 - fd_c.1) / cabs(fd_c);
        eprintln!(
            "[adjoint] f = {:>5.1} GHz  dS21dB/dσ adjoint = {adj_db:.9e}  FD = {fd_db:.9e}  \
             rel err = {e_db:.2e}  |dS21/dσ| rel err = {e_c:.2e}",
            f / 1e9
        );
        max_db_rel = max_db_rel.max(e_db);
        max_c_rel = max_c_rel.max(e_c);
    }
    eprintln!(
        "[adjoint] chained EM+SPICE adjoint vs central FD (h = 1e-3 σ): max rel err dB = \
         {max_db_rel:.3e}, complex dS21 = {max_c_rel:.3e}"
    );
    assert!(max_db_rel <= 1e-5, "dB gradient rel err {max_db_rel:.3e}");
    assert!(
        max_c_rel <= 1e-5,
        "complex gradient rel err {max_c_rel:.3e}"
    );

    // DC adjoint on a divider against the closed form dVout/dR.
    write_json(&dir.join("div.rschem"), &divider_sheet());
    let dc = cli_ok(
        dir,
        &envs,
        &[
            "adjoint",
            "div.rschem",
            "--target",
            "v(out)",
            "--out-dir",
            "adj_dc",
        ],
    );
    assert_eq!(dc["mode"], "dc");
    let grad = |dev: &str| {
        dc["dc_gradients"]
            .as_array()
            .expect("dc grads")
            .iter()
            .find(|g| {
                g["device"]
                    .as_str()
                    .is_some_and(|d| d.eq_ignore_ascii_case(dev))
            })
            .and_then(|g| g["gradient"].as_f64())
            .unwrap_or_else(|| panic!("gradient for {dev} missing: {dc:#}"))
    };
    let (v, r1, r2) = (1.8, 1e3, 3e3);
    let d_r1 = -v * r2 / ((r1 + r2) * (r1 + r2));
    let d_r2 = v * r1 / ((r1 + r2) * (r1 + r2));
    assert!((grad("R1") - d_r1).abs() <= 1e-9 * d_r1.abs());
    assert!((grad("R2") - d_r2).abs() <= 1e-9 * d_r2.abs());
}

// ---------------------------------------------------------------------------------------------
// 4. Custom TOML simulator plugin + argv-only sandbox
// ---------------------------------------------------------------------------------------------

const MOCK_SPICE_PY: &str = r#"
import re, sys
netlist, raw_out, log_out = sys.argv[1], sys.argv[2], sys.argv[3]
SUF = {"t": 1e12, "g": 1e9, "meg": 1e6, "k": 1e3, "m": 1e-3, "u": 1e-6, "n": 1e-9, "p": 1e-12, "f": 1e-15}
def num(tok):
    m = re.fullmatch(r"([-+]?[0-9.]+(?:e[-+]?[0-9]+)?)(meg|[tgkmunpf])?", tok.lower())
    return float(m.group(1)) * SUF.get(m.group(2) or "", 1.0)
v, r = {}, {}
for line in open(netlist):
    t = line.split()
    if not t or t[0][0] in "*.":
        continue
    up = [x.upper() for x in t]
    if up[0].startswith("V") and "DC" in up:
        v[t[1]] = num(t[up.index("DC") + 1])
    elif up[0].startswith("R"):
        r[up[0]] = num(t[3])
vin = v["in"]
vout = vin * r["R2"] / (r["R1"] + r["R2"])
with open(raw_out, "w") as f:
    f.write("Title: mock_spice\nDate: none\nPlotname: Operating Point\nFlags: real\n")
    f.write("No. Variables: 2\nNo. Points: 1\nVariables:\n\t0\tv(in)\tvoltage\n\t1\tv(out)\tvoltage\n")
    f.write("Values:\n 0\t%.17e\n\t%.17e\n" % (vin, vout))
with open(log_out, "w") as f:
    f.write("mock_spice ok\n")
"#;

const SLOW_PY: &str = r#"
import os, sys, time
open(sys.argv[2], "w").write(str(os.getpid()))
time.sleep(30)
open(sys.argv[3], "w").write("survived")
"#;

const MARKER_PY: &str = r#"
import sys
open(sys.argv[1], "w").write("spawned")
"#;

/// TOML literal string (single-quoted) for a runtime path.
fn lit(path: &Path) -> String {
    let text = s(path);
    assert!(
        !text.contains('\''),
        "path not representable as TOML literal"
    );
    format!("'{text}'")
}

fn manifest(
    name: &str,
    executable: &str,
    args: &[String],
    timeout_secs: u64,
    output_path: &str,
) -> String {
    format!(
        "schema = \"rustschem.simulator.v1\"\n\
         name = \"{name}\"\n\
         display_name = \"{name} (test plugin)\"\n\
         kind = \"circuit\"\n\
         executable = \"{executable}\"\n\
         netlist_dialect = \"ngspice\"\n\
         capabilities = [\"op\"]\n\n\
         [invocation]\n\
         args = [{}]\n\
         timeout_secs = {timeout_secs}\n\
         max_output_mib = 4\n\n\
         [output]\n\
         format = \"spice_raw\"\n\
         path = \"{output_path}\"\n\n\
         [probe]\n\
         version_args = [\"--version\"]\n\
         version_regex = 'Python ([0-9]+(?:\\.[0-9]+)*)'\n",
        args.join(", ")
    )
}

fn q(v: &str) -> String {
    format!("\"{v}\"")
}

fn pid_alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(files_under(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

#[test]
fn custom_toml_plugin_end_to_end_and_security_sandbox() {
    let Some(rustspice) = rustspice_bin() else {
        return;
    };
    if require_tool(&[], None, "python3").is_none() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let proj = tmp.path().join("proj");
    let tools = proj.join("tools");
    let plugins = proj.join(".rustschem").join("simulators");
    write(&tools.join("mock_spice.py"), MOCK_SPICE_PY);
    write(&tools.join("slow.py"), SLOW_PY);
    write(&tools.join("marker.py"), MARKER_PY);
    write_json(&proj.join("div.rschem"), &divider_sheet());
    let envs = [("RUSTSCHEM_RUSTSPICE", rustspice.as_path())];

    let mock_args = vec![
        q("-I"),
        lit(&tools.join("mock_spice.py")),
        q("{netlist}"),
        q("{raw_out}"),
        q("{log_out}"),
    ];
    write(
        &plugins.join("mock_spice.toml"),
        &manifest("mock_spice", "python3", &mock_args, 30, "{raw_out}"),
    );
    let pid_file = proj.join("slow.pid");
    let survived = proj.join("slow.survived");
    write(
        &plugins.join("mock_slow.toml"),
        &manifest(
            "mock_slow",
            "python3",
            &[
                q("-I"),
                lit(&tools.join("slow.py")),
                q("{netlist}"),
                lit(&pid_file),
                lit(&survived),
            ],
            1,
            "{raw_out}",
        ),
    );
    write(
        &plugins.join("evil_sh.toml"),
        &manifest(
            "evil_sh",
            "sh",
            &[q("-c"), q("echo pwned > {work_dir}/pwned.txt")],
            30,
            "{raw_out}",
        ),
    );
    write(
        &plugins.join("evil_env.toml"),
        &manifest(
            "evil_env",
            "env",
            &[q("sh"), q("-c"), q("echo pwned > {work_dir}/pwned.txt")],
            30,
            "{raw_out}",
        ),
    );
    let escape_marker = proj.join("escape.spawned");
    write(
        &plugins.join("evil_escape.toml"),
        &manifest(
            "evil_escape",
            "python3",
            &[q("-I"), lit(&tools.join("marker.py")), lit(&escape_marker)],
            30,
            "../../escape.raw",
        ),
    );
    let placeholder_marker = proj.join("placeholder.spawned");
    write(
        &plugins.join("evil_placeholder.toml"),
        &manifest(
            "evil_placeholder",
            "python3",
            &[
                q("-I"),
                lit(&tools.join("marker.py")),
                lit(&placeholder_marker),
                q("{home}"),
            ],
            30,
            "{raw_out}",
        ),
    );

    // --- Listing and probing pick up project plugins ----------------------------------------
    let list = cli_ok(&proj, &envs, &["simulators", "list"]);
    let entry = |list: &Value, name: &str| -> Value {
        list.as_array()
            .expect("list")
            .iter()
            .find(|e| e["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} not listed: {list:#}"))
    };
    let mock = entry(&list, "mock_spice");
    assert_eq!(mock["source"], "project");
    assert_eq!(mock["sandbox_ok"], true);
    assert_eq!(entry(&list, "rustspice")["source"], "builtin");
    for evil in ["evil_sh", "evil_env", "evil_escape", "evil_placeholder"] {
        assert_eq!(entry(&list, evil)["sandbox_ok"], false, "{evil}");
    }
    let probe = cli_ok(&proj, &envs, &["simulators", "probe"]);
    let mock_probe = entry(&probe, "mock_spice");
    assert_eq!(mock_probe["available"], true, "{mock_probe:#}");
    assert_eq!(mock_probe["resolved_via"], "PATH");
    for evil in ["evil_sh", "evil_env", "evil_escape", "evil_placeholder"] {
        let e = entry(&probe, evil);
        assert_eq!(e["available"], false, "{evil} must not be probed: {e:#}");
        assert!(
            e["rejected"]
                .as_str()
                .is_some_and(|m| m.contains("RSCHEM_PLUGIN_REJECTED")),
            "{e:#}"
        );
    }

    // --- Positive: sim through the plugin, parsed back as an ASCII raw ---------------------
    let sim = cli_ok(
        &proj,
        &envs,
        &[
            "sim",
            "div.rschem",
            "--backend",
            "mock_spice",
            "--out-dir",
            "run_mock",
        ],
    );
    assert_eq!(sim["backend"], "mock_spice");
    assert_eq!(sim["plugin"]["executable"], "python3");
    assert_eq!(sim["plugin"]["exit_code"], 0);
    let expect_out = 1.8 * 3e3 / (1e3 + 3e3);
    assert_eq!(sim["op_nodes"]["in"].as_f64(), Some(1.8));
    assert_eq!(sim["op_nodes"]["out"].as_f64(), Some(expect_out));
    let deck = std::fs::read_to_string(p(&sim["netlist_path"])).expect("deck");
    assert!(deck.contains("ngspice netlist"), "{deck}");
    let raw = p(&sim["raw_path"]);
    assert!(raw.ends_with("divider.mock_spice.raw"));
    let measured = cli_ok(
        &proj,
        &envs,
        &[
            "measure",
            s(&raw),
            "--plot",
            "operating",
            "--expr",
            "max(v(out))",
        ],
    );
    assert_eq!(measured["results"][0]["value"].as_f64(), Some(expect_out));

    // --- Negative A: timeout kills the plugin process -------------------------------------
    let t0 = Instant::now();
    let (code, env) = cli(
        &proj,
        &envs,
        &[
            "sim",
            "div.rschem",
            "--backend",
            "mock_slow",
            "--out-dir",
            "run_slow",
        ],
    );
    let elapsed = t0.elapsed();
    assert_eq!(code, 2, "{env:#}");
    assert!(
        diag_message(&env).contains("RSCHEM_PLUGIN_TIMEOUT"),
        "{env:#}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "timeout took {elapsed:?}"
    );
    let pid = std::fs::read_to_string(&pid_file).expect("slow plugin started");
    assert!(
        !pid_alive(pid.trim()),
        "timed-out plugin pid {pid} still alive"
    );
    assert!(!survived.exists());

    // --- Negative B: shells, env trampolines, escaping outputs, unknown placeholders --------
    let mut rejected = Vec::new();
    for (backend, needle) in [
        ("evil_sh", "shell"),
        ("evil_env", "shell"),
        ("evil_escape", "escapes the work directory"),
        ("evil_placeholder", "{home}"),
    ] {
        let work = proj.join(format!("run_{backend}")).join("a").join("b");
        std::fs::create_dir_all(&work).expect("mkdir");
        let (code, env) = cli(
            &proj,
            &envs,
            &[
                "sim",
                "div.rschem",
                "--backend",
                backend,
                "--out-dir",
                s(&work),
            ],
        );
        let msg = diag_message(&env);
        assert_eq!(code, 2, "{backend}: {env:#}");
        assert!(msg.contains("RSCHEM_PLUGIN_REJECTED"), "{backend}: {msg}");
        assert!(msg.contains(needle), "{backend}: {msg}");
        // Rejected before spawn: nothing was written into (or above) the work dir.
        assert!(files_under(&work).is_empty(), "{backend} touched {work:?}");
        rejected.push(format!("{backend}: {msg}"));
    }
    assert!(files_under(&proj).iter().all(|f| {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        name != "pwned.txt" && name != "escape.raw"
    }));
    assert!(!proj.join("escape.raw").exists() && !tmp.path().join("escape.raw").exists());
    assert!(!escape_marker.exists() && !placeholder_marker.exists());
    eprintln!(
        "[plugin] mock_spice OK (v(out) = {expect_out}); timeout killed after {:.2} s",
        elapsed.as_secs_f64()
    );
    for r in rejected {
        eprintln!("[plugin] rejected before spawn -> {r}");
    }
}

// ---------------------------------------------------------------------------------------------
// 5. `measure` on real datasets, TunerCancellation, deterministic parallel sweeps
// ---------------------------------------------------------------------------------------------

#[test]
fn cli_measure_and_tuner_cancellation_and_parallel_sweep() {
    let Some(rustspice) = rustspice_bin() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let envs = [("RUSTSCHEM_RUSTSPICE", rustspice.as_path())];
    let limits = ResourceLimits::default();

    // --- measure on a real RustSpice .raw ---------------------------------------------------
    write_json(&dir.join("rc.rschem"), &rc_sheet());
    let sim = cli_ok(
        dir,
        &envs,
        &[
            "sim",
            "rc.rschem",
            "--out-dir",
            "rc_run",
            "--out",
            "rc.json",
        ],
    );
    let raw = p(&sim["raw_path"]);
    let ds = load_raw(&raw);
    let measure = |plot_sel: &str, exprs: &[&str]| -> Vec<Value> {
        let mut args = vec!["measure", s(&raw), "--plot", plot_sel];
        for e in exprs {
            args.push("--expr");
            args.push(e);
        }
        cli_ok(dir, &envs, &args)["results"]
            .as_array()
            .expect("results")
            .clone()
    };
    let op = measure("operating", &["max(v(out))", "max(v(in))"]);
    assert_eq!(op[0]["value"].as_f64(), Some(0.5));
    assert_eq!(
        op[1]["value"].as_f64(),
        Some(real(plot(&ds, "operating"), "v(in)")[0])
    );
    let tran = measure("transient", &["max(v(in))", "min(v(out))"]);
    let tr = plot(&ds, "transient");
    let vin_max = real(tr, "v(in)").into_iter().fold(f64::MIN, f64::max);
    let vout_min = real(tr, "v(out)").into_iter().fold(f64::MAX, f64::min);
    assert_eq!(tran[0]["value"].as_f64(), Some(vin_max));
    assert_eq!(tran[1]["value"].as_f64(), Some(vout_min));
    assert!((vin_max - 1.0).abs() < 1e-6, "sine peak {vin_max}");
    let ac = measure("ac", &["at_x(mag(v(out)), 1k)", "v(out)"]);
    let ac_plot = plot(&ds, "ac analysis");
    let f = x_of(ac_plot);
    assert_eq!(f[0], 1e3);
    let h0 = cplx(ac_plot, "v(out)")[0];
    assert_eq!(ac[0]["value"].as_f64(), Some(cabs(h0)));
    let w = 2.0 * std::f64::consts::PI * 1e3 * 1e3 * 1e-9;
    assert!((cabs(h0) - 1.0 / (1.0 + w * w).sqrt()).abs() < 1e-9);
    assert_eq!(ac[1]["kind"], "vec_complex");
    assert_eq!(ac[1]["len"], 51);

    // --- measure on a Touchstone .s2p (matched 6.02 dB attenuator) -------------------------
    let s2p = dir.join("atten.s2p");
    write(
        &s2p,
        "! synthetic matched attenuator\n# GHZ S RI R 50\n\
         1.0 0.1 0.0 0.5 0.0 0.5 0.0 0.1 0.0\n\
         2.0 0.1 0.0 0.5 0.0 0.5 0.0 0.1 0.0\n\
         3.0 0.1 0.0 0.5 0.0 0.5 0.0 0.1 0.0\n",
    );
    let ts = cli_ok(
        dir,
        &envs,
        &[
            "measure",
            s(&s2p),
            "--expr",
            "at_x(db20(s(2,1)), 2G)",
            "--expr",
            "at_x(mag(s(1,1)), 2G)",
            "--expr",
            "at_x(vswr(s(1,1)), 2G)",
        ],
    );
    assert_eq!(ts["format"], "touchstone");
    assert_eq!(ts["touchstone_ports"], 2);
    let r = ts["results"].as_array().expect("results");
    let close = |v: &Value, want: f64| {
        let got = v["value"].as_f64().expect("scalar");
        assert!(
            (got - want).abs() <= 1e-12 * want.abs().max(1.0),
            "{got} != {want}"
        );
    };
    close(&r[0], 20.0 * 0.5_f64.log10());
    close(&r[1], 0.1);
    close(&r[2], 1.1 / 0.9);
    let (code, env) = cli(
        dir,
        &envs,
        &["measure", s(&s2p), "--expr", "bogus_fn(s(2,1))"],
    );
    assert_eq!(code, 2, "{env:#}");
    // The library parser agrees with the CLI view of the file.
    assert_eq!(
        parse_touchstone_file(&s2p, &limits).expect("s2p").num_ports,
        2
    );

    // --- Deterministic parallel sweep over 8 points ----------------------------------------
    write_json(&dir.join("div.rschem"), &divider_sheet());
    let db = read_rschem_file(&dir.join("div.rschem"), &limits).expect("sheet");
    let symbols = SymbolLibrary::builtin();
    let adapter = RustSpiceAdapter {
        executable: rustspice.clone(),
    };
    let opts = RustSpiceRunOptions::default();
    let base = NetlistOptions::default();
    let points = linear_sweep_points("R2.r", 1e3, 8e3, 8);
    let sweep = |tag: &str| {
        let t0 = Instant::now();
        let res = adapter
            .run_sweep(&db, &symbols, &base, &points, &dir.join(tag), &opts, None)
            .expect("sweep");
        (res, t0.elapsed())
    };
    let (a, ta) = sweep("sweep_a");
    let (b, tb) = sweep("sweep_b");
    assert_eq!(a.len(), 8);
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        assert_eq!(x.label, points[i].label, "order must follow the input");
        assert_eq!(x.label, y.label);
        assert_eq!(
            x.result.op_nodes, y.result.op_nodes,
            "non-deterministic sweep"
        );
        let r2 = 1e3 * (i as f64 + 1.0);
        let want = 1.8 * r2 / (1e3 + r2);
        let got = x.result.op_nodes["out"];
        assert!(
            (got - want).abs() <= 1e-9 * want,
            "R2={r2}: {got} != {want}"
        );
    }
    let mc = |seed| {
        rustschem_sim::rustspice::monte_carlo_points(
            &[MonteCarloParam {
                key: "R1.r".to_owned(),
                nominal: 1e3,
                rel_sigma: 0.05,
            }],
            16,
            seed,
        )
        .expect("mc")
    };
    let (m1, m2, m3) = (mc(42), mc(42), mc(43));
    assert_eq!(
        m1.iter().map(|p| &p.overrides).collect::<Vec<_>>(),
        m2.iter().map(|p| &p.overrides).collect::<Vec<_>>()
    );
    assert_ne!(
        m1.iter().map(|p| &p.overrides).collect::<Vec<_>>(),
        m3.iter().map(|p| &p.overrides).collect::<Vec<_>>()
    );

    // --- TunerCancellation ------------------------------------------------------------------
    // (a) A pre-cancelled token aborts the bus before any work.
    let token = TunerCancellation::new();
    token.cancel();
    let err = SimulationBus::new()
        .run_sim(
            &db,
            &symbols,
            &SimRequest {
                work_dir: dir.join("cancelled_sim"),
                cancel: Some(token.clone()),
                ..SimRequest::default()
            },
        )
        .expect_err("cancelled sim");
    assert!(is_cancelled_error(&err), "{err}");
    // (b) Cancelling a running 256-point sweep stops it early.
    let big = linear_sweep_points("R2.r", 1e3, 256e3, 256);
    let token = TunerCancellation::new();
    let watch_dir = dir.join("sweep_cancel");
    let watcher = {
        let token = token.clone();
        let watch_dir = watch_dir.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            // Cancel as soon as the first point has finished.
            while t0.elapsed() < Duration::from_secs(60) {
                let done = std::fs::read_dir(&watch_dir)
                    .map(|rd| rd.flatten().any(|e| e.path().join("deck.raw").is_file()))
                    .unwrap_or(false);
                if done {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            token.cancel();
            Instant::now()
        })
    };
    let err = adapter
        .run_sweep(&db, &symbols, &base, &big, &watch_dir, &opts, Some(&token))
        .expect_err("sweep must report cancellation");
    let returned = Instant::now();
    let cancelled_at = watcher.join().expect("watcher");
    assert!(is_cancelled_error(&err), "{err}");
    let latency = returned.saturating_duration_since(cancelled_at);
    let finished = std::fs::read_dir(&watch_dir)
        .expect("sweep dir")
        .flatten()
        .filter(|e| e.path().join("deck.raw").is_file())
        .count();
    assert!(finished < big.len(), "cancellation did not stop the sweep");
    assert!(
        latency < Duration::from_secs(5),
        "cancel latency {latency:?}"
    );
    eprintln!(
        "[sweep] 8-point parallel sweep {:.0} ms / {:.0} ms (bitwise identical); cancelled 256-point \
         sweep after {finished} points, returned {:.1} ms after cancel",
        ta.as_secs_f64() * 1e3,
        tb.as_secs_f64() * 1e3,
        latency.as_secs_f64() * 1e3
    );
}
