// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Regression tests for the RustSchem UX/QA report fixes, exercised through the `rustschem`
//! CLI: canonical fixtures that simulate from any working directory, PDK model cards by default,
//! `symbols show`, ERC dead-end / reference-node rules, `db()` and half-power `bw3db` parity
//! with `plot --kind bode`, honest simulator roles, and the CLI text paper cuts.
//!
//! Simulation tests need RustSpice (and RustEMS for the LNA) under `.work/target/<Module>/release`
//! in an ancestor of this workspace, plus an IHP SG13G2 install. A missing tool fails the test
//! unless `RUSTSCHEM_ALLOW_MISSING_TOOLS=1` is set, in which case it is reported as skipped.

#![deny(unsafe_code)]

use std::f64::consts::TAU;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const FIXTURES: [&str; 5] = [
    "diff_amp",
    "folded_cascode_ota",
    "bandgap",
    "ring_osc",
    "lna_28ghz_em",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture(name: &str) -> String {
    workspace_root()
        .join("fixtures/canonical")
        .join(format!("{name}.rschem"))
        .canonicalize()
        .expect("canonical fixture")
        .to_string_lossy()
        .into_owned()
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", cwd.join(".xdg-config"))
        .args(args)
        .output()
        .expect("spawn rustschem")
}

fn json(cwd: &Path, args: &[&str]) -> (i32, Value) {
    let mut all = args.to_vec();
    all.extend(["--format", "json"]);
    let out = run(cwd, &all);
    let value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{args:?}: invalid JSON ({e})\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().expect("exit code"), value)
}

fn text(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let out = run(cwd, args);
    (
        out.status.code().expect("exit code"),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn allow_missing() -> bool {
    std::env::var("RUSTSCHEM_ALLOW_MISSING_TOOLS").is_ok_and(|v| v == "1")
}

/// `.work/target/<module>/release/<bin>` in an ancestor of this workspace.
fn workspace_tool(module: &str, bin: &str) -> Option<PathBuf> {
    workspace_root()
        .canonicalize()
        .ok()?
        .ancestors()
        .map(|a| {
            a.join(".work/target")
                .join(module)
                .join("release")
                .join(bin)
        })
        .find(|p| p.is_file())
}

fn require(module: &str, bin: &str) -> bool {
    if workspace_tool(module, bin).is_some() {
        return true;
    }
    assert!(
        allow_missing(),
        "`{bin}` not built under .work/target/{module}/release; set RUSTSCHEM_ALLOW_MISSING_TOOLS=1 to skip"
    );
    eprintln!("SKIPPED: `{bin}` missing and RUSTSCHEM_ALLOW_MISSING_TOOLS=1");
    false
}

fn ihp_pdk_available(cwd: &Path) -> bool {
    let (code, stdout, _) = text(
        cwd,
        &[
            "netlist",
            &fixture("diff_amp"),
            "--dialect",
            "rustspice",
            "--include-pdk-libs",
        ],
    );
    let found = code == 0 && stdout.contains("cornerMOSlv.lib");
    assert!(
        found || allow_missing(),
        "IHP SG13G2 models not found ($RUSTEDA_IHP_PDK_ROOT, $PDK_ROOT, ./pdks or ~/pdks); \
         set RUSTSCHEM_ALLOW_MISSING_TOOLS=1 to skip"
    );
    if !found {
        eprintln!("SKIPPED: IHP SG13G2 PDK missing and RUSTSCHEM_ALLOW_MISSING_TOOLS=1");
    }
    found
}

fn codes(erc: &Value) -> Vec<String> {
    erc["payload"]["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_owned())
        .collect()
}

fn measure(cwd: &Path, dataset: &Path, plot: &str, expr: &str) -> f64 {
    let (code, v) = json(
        cwd,
        &[
            "measure",
            &dataset.to_string_lossy(),
            "--plot",
            plot,
            "--expr",
            expr,
        ],
    );
    assert_eq!(code, 0, "{v}");
    v["payload"]["results"][0]["value"]
        .as_f64()
        .unwrap_or_else(|| panic!("{expr}: {v}"))
}

// ---------------------------------------------------------------------------------------------
// P0-1: canonical fixtures
// ---------------------------------------------------------------------------------------------

#[test]
fn canonical_fixtures_pass_strict_erc_and_tie_vss_to_node_0() {
    let dir = tempfile::tempdir().unwrap();
    for name in FIXTURES {
        let (code, erc) = json(dir.path(), &["erc", &fixture(name), "--strict"]);
        assert_eq!(code, 0, "{name}: {erc}");
        assert_eq!(erc["payload"]["error_count"], 0, "{name}");
        assert_eq!(erc["payload"]["warning_count"], 0, "{name}");
        let (code, deck, _) = text(
            dir.path(),
            &["netlist", &fixture(name), "--dialect", "rustspice"],
        );
        assert_eq!(code, 0, "{name}");
        assert!(deck.contains("V_SS vss 0 DC 0"), "{name}:\n{deck}");
    }
    // Substrate pins: SPICE gets BN, CDL keeps the LVS 3-terminal form.
    let (_, spice, _) = text(
        dir.path(),
        &["netlist", &fixture("bandgap"), "--dialect", "rustspice"],
    );
    assert!(
        spice.contains("XQ2 vx vx vss vss npn13G2 Nx=N m=1"),
        "{spice}"
    );
    assert!(spice.contains("XR1 vb vx vss rhigh"), "{spice}");
    let (_, cdl, _) = text(
        dir.path(),
        &["netlist", &fixture("bandgap"), "--dialect", "cdl"],
    );
    assert!(cdl.contains("XQ2 vx vx vss npn13G2"), "{cdl}");
}

#[test]
fn canonical_fixtures_simulate_with_default_pdk_models_from_any_cwd() {
    if !require("RustSpice", "rustspice") {
        return;
    }
    // Deliberately outside the workspace: discovery must follow the executable.
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    if !ihp_pdk_available(cwd) {
        return;
    }
    let mut op = std::collections::BTreeMap::new();
    for name in ["diff_amp", "folded_cascode_ota", "bandgap", "ring_osc"] {
        let out_dir = cwd.join(name);
        let (code, v) = json(
            cwd,
            &[
                "sim",
                &fixture(name),
                "--out-dir",
                &out_dir.to_string_lossy(),
            ],
        );
        assert_eq!(code, 0, "{name}: {v}");
        assert_eq!(v["payload"]["backend"], "rustspice");
        assert!(
            v["payload"]["osdi"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p.as_str().unwrap().ends_with("psp103.osdi")),
            "{name}: {v}"
        );
        assert_eq!(v["payload"]["op_nodes"]["vss"], 0.0, "{name}");
        op.insert(name, v);
    }
    let node = |name: &str, net: &str| op[name]["payload"]["op_nodes"][net].as_f64().unwrap();
    assert!((0.4..0.9).contains(&node("diff_amp", "vout")));
    assert!((0.1..0.5).contains(&node("diff_amp", "vtail")));
    assert!((0.1..1.1).contains(&node("folded_cascode_ota", "vout")));
    let vref = node("bandgap", "vref");
    assert!((0.70..0.77).contains(&vref), "bandgap vref {vref}");

    // Every point of the -40..125 C sweep stays in the regulating state.
    let raw = cwd.join("bandgap/bandgap.raw");
    let lo = measure(cwd, &raw, "0", "min(v(vref))");
    let hi = measure(cwd, &raw, "0", "max(v(vref))");
    assert!(lo > 0.70 && hi < 0.77 && hi - lo < 0.01, "{lo}..{hi}");
    assert!(measure(cwd, &raw, "0", "max(v(vg))") < 1.2);

    // The ring oscillates (> 1 GHz) rather than sitting at the metastable point.
    let raw = cwd.join("ring_osc/ring_osc.raw");
    let t3 = measure(cwd, &raw, "tran", "cross(v(vosc),0.6,\"rising\",3)");
    let t4 = measure(cwd, &raw, "tran", "cross(v(vosc),0.6,\"rising\",4)");
    assert!(1.0 / (t4 - t3) > 1e9, "period {}", t4 - t3);

    // `--no-pdk-libs` really drops the model cards.
    let (code, v) = json(
        cwd,
        &[
            "sim",
            &fixture("diff_amp"),
            "--no-pdk-libs",
            "--out-dir",
            &cwd.join("nolibs").to_string_lossy(),
        ],
    );
    assert_ne!(code, 0, "{v}");
}

#[test]
fn lna_fixture_cosimulates_with_rustems_spirals() {
    if !require("RustSpice", "rustspice") || !require("RustEMS", "rustems") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    if !ihp_pdk_available(cwd) {
        return;
    }
    // A persistent cache keeps repeated test runs fast; a miss solves all three spirals.
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("qa-lna-em-cache");
    let (code, v) = json(
        cwd,
        &[
            "sim",
            &fixture("lna_28ghz_em"),
            "--with-em",
            "--fit-passive-em",
            "--out-dir",
            &cwd.join("lna").to_string_lossy(),
            "--cache-dir",
            &cache.to_string_lossy(),
        ],
    );
    assert_eq!(code, 0, "{v}");
    let p = &v["payload"];
    assert_eq!(p["em"]["blocks"], 3);
    assert_eq!(p["sp"]["num_ports"], 2);
    assert_eq!(p["sp"]["all_finite"], true);
    assert_eq!(p["netlist_paths"].as_array().unwrap().len(), 2);
    let g1 = p["op_nodes"]["g1"].as_f64().unwrap();
    assert!((0.55..0.65).contains(&g1), "M1 gate bias {g1}");
    assert_eq!(p["op_devices"]["M1"]["region"], "saturation");
}

// ---------------------------------------------------------------------------------------------
// P2-5: symbols show
// ---------------------------------------------------------------------------------------------

#[test]
fn symbols_show_lists_pins_params_and_templates() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let (code, v) = json(cwd, &["symbols", "show", "ihp:npn13G2"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["command"], "symbols.show");
    let p = &v["payload"];
    let pins: Vec<_> = p["pins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pin| pin["name"].as_str().unwrap())
        .collect();
    assert_eq!(pins, ["C", "B", "E", "BN"]);
    assert_eq!(p["pins"][3]["optional_bulk"], true);
    let spice = p["netlist_templates"]["rustspice"].as_str().unwrap();
    assert!(
        spice.contains("{C} {B} {E} {BN} npn13G2 Nx={Nx}"),
        "{spice}"
    );
    let cdl = p["netlist_templates"]["cdl"].as_str().unwrap();
    assert!(!cdl.contains("{BN}"), "{cdl}");

    let (_, v) = json(cwd, &["symbols", "show", "ihp:cmim"]);
    let keys: Vec<_> = v["payload"]["params"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["w", "l"]);
    assert!(
        !v["payload"]["netlist_templates"]["rustspice"]
            .as_str()
            .unwrap()
            .contains("m=")
    );
    for id in ["ihp:rhigh", "ihp:rppd", "ihp:rfcmim"] {
        let (_, v) = json(cwd, &["symbols", "show", id]);
        let last = v["payload"]["pins"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(last["name"], "BN", "{id}");
        assert_eq!(last["optional_bulk"], true, "{id}");
    }
    let (_, v) = json(cwd, &["symbols", "show", "gf180:nfet_03v3"]);
    assert!(
        v["payload"]["netlist_templates"]["rustspice"]
            .as_str()
            .unwrap()
            .starts_with("M{refdes}"),
        "{v}"
    );

    let (code, out, _) = text(cwd, &["symbols", "show", "analog_basic:vdc"]);
    assert_eq!(code, 0);
    assert!(out.contains("pins (MGU offset from origin, R0):"), "{out}");
    assert!(
        out.contains("dc") && out.contains("{refdes} {P} {N} DC {dc}"),
        "{out}"
    );

    let (code, v) = json(cwd, &["symbols", "show", "analog_basic:nope"]);
    assert_eq!(code, 2);
    assert_eq!(v["diagnostic"]["code"], "RSCHEM_NOT_FOUND");
}

// ---------------------------------------------------------------------------------------------
// P0-3 / P1-6: ERC
// ---------------------------------------------------------------------------------------------

fn erc_sheet(dir: &Path, name: &str, extra_instances: &str, wires: &str, r1: &str) -> String {
    let sheet = format!(
        r#"{{
  "schema": "rustschem.sheet.v1",
  "name": "{name}",
  "grid_mgu": 10000,
  "instances": [
    {{"refdes": "R1", "symbol": "analog_basic:res", "origin": {{"x": 40000, "y": 0}},
      "params": {r1}}},
    {{"refdes": "V1", "symbol": "analog_basic:vdc", "origin": {{"x": 0, "y": 0}},
      "params": {{"dc": "1"}}}}{extra_instances}
  ],
  "wires": [{wires}],
  "labels": [
    {{"name": "a", "pos": {{"x": 0, "y": 20000}}, "kind": "local"}},
    {{"name": "a", "pos": {{"x": 40000, "y": 20000}}, "kind": "local"}},
    {{"name": "b", "pos": {{"x": 0, "y": -20000}}, "kind": "local"}},
    {{"name": "b", "pos": {{"x": 40000, "y": -20000}}, "kind": "local"}}
  ],
  "analyses": [{{"id": "op", "kind": "op", "enabled": true, "config": {{}}}}]
}}
"#
    );
    let path = dir.join(format!("{name}.rschem"));
    std::fs::write(&path, sheet).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn erc_reports_missing_reference_dead_ends_and_ignores_string_params() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let floating = erc_sheet(cwd, "floating", "", "", r#"{"r": "1k", "net": "vout"}"#);
    let (code, v) = json(cwd, &["erc", &floating]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(codes(&v), ["ERC_NO_GROUND"], "{v}");
    let (code, _) = json(cwd, &["erc", &floating, "--strict"]);
    assert_ne!(code, 0, "warnings fail --strict");

    let gnd = r##",
    {"refdes": "#GND1", "symbol": "analog_basic:gnd", "origin": {"x": 0, "y": -20000}}"##;
    let grounded = erc_sheet(cwd, "grounded", gnd, "", r#"{"r": "1k", "label": "load"}"#);
    let (code, v) = json(cwd, &["erc", &grounded, "--strict"]);
    assert_eq!(code, 0, "{v}");
    assert!(codes(&v).is_empty(), "{v}");

    // A third resistor whose N pin only reaches a wire stub is a dead end.
    let stub = r##",
    {"refdes": "#GND1", "symbol": "analog_basic:gnd", "origin": {"x": 0, "y": -20000}},
    {"refdes": "R2", "symbol": "analog_basic:res", "origin": {"x": 80000, "y": 0},
      "params": {"r": "Missing*2"}}"##;
    let wires = r#"{"p0": {"x": 80000, "y": 20000}, "p1": {"x": 40000, "y": 20000}},
    {"p0": {"x": 80000, "y": -20000}, "p1": {"x": 80000, "y": -40000}}"#;
    let dead = erc_sheet(cwd, "dead_end", stub, wires, r#"{"r": "1k"}"#);
    let (_, v) = json(cwd, &["erc", &dead]);
    let found = codes(&v);
    assert!(found.contains(&"ERC_FLOATING_NET".to_owned()), "{v}");
    assert!(found.contains(&"ERC_UNRESOLVED_PARAM".to_owned()), "{v}");
    let dead_end = v["payload"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "ERC_FLOATING_NET")
        .unwrap();
    assert_eq!(dead_end["severity"], "warning");
    assert!(
        dead_end["message"].as_str().unwrap().contains("R2.N"),
        "{dead_end}"
    );
}

// ---------------------------------------------------------------------------------------------
// P1-1 / P1-8 / P2-5: measure and plot
// ---------------------------------------------------------------------------------------------

/// ASCII SPICE raw file of a one-pole RC low-pass on a 20-points-per-decade sweep.
fn rc_raw(dir: &Path, fc: f64) -> PathBuf {
    let freqs: Vec<f64> = (0..=100)
        .map(|i| 10f64.powf(1.0 + f64::from(i) / 20.0))
        .collect();
    let mut s = format!(
        "Title: rc\nDate: today\nPlotname: AC Analysis\nFlags: complex\nNo. Variables: 2\n\
         No. Points: {}\nVariables:\n\t0\tfrequency\tfrequency\n\t1\tv(out)\tvoltage\nValues:\n",
        freqs.len()
    );
    for (i, f) in freqs.iter().enumerate() {
        let x = f / fc;
        let (re, im) = (1.0 / (1.0 + x * x), -x / (1.0 + x * x));
        writeln!(s, "{i}\t{f:.17e},0\n\t{re:.17e},{im:.17e}").unwrap();
    }
    let path = dir.join("rc.raw");
    std::fs::write(&path, s).unwrap();
    path
}

#[test]
fn measure_bw3db_matches_plot_bode_and_db_aliases_db20() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let fc = 1.0 / (TAU * 1e3 * 1e-6);
    let raw = rc_raw(cwd, fc);
    let bw = measure(cwd, &raw, "0", "bw3db(v(out))");
    let (code, plot) = json(
        cwd,
        &[
            "plot",
            &raw.to_string_lossy(),
            "--kind",
            "bode",
            "--expr",
            "v(out)",
            "--out",
            &cwd.join("bode.svg").to_string_lossy(),
        ],
    );
    assert_eq!(code, 0, "{plot}");
    let bode = plot["payload"]["summary"]["bode"]["bw_3db_hz"]
        .as_f64()
        .unwrap();
    assert!(
        (bw / bode - 1.0).abs() < 1e-12,
        "measure {bw} vs plot {bode}"
    );
    // 20 points per decade: geometric interpolation of the dB curve is within 0.5 %.
    assert!((bw / fc - 1.0).abs() < 5e-3, "{bw} vs pole {fc}");
    assert_eq!(
        measure(cwd, &raw, "0", "max(db(v(out)))"),
        measure(cwd, &raw, "0", "max(db20(v(out)))")
    );

    let (code, out, _) = text(
        cwd,
        &[
            "plot",
            &raw.to_string_lossy(),
            "--kind",
            "bode",
            "--expr",
            "v(out)",
            "--out",
            &cwd.join("bode.png").to_string_lossy(),
        ],
    );
    assert_eq!(code, 0);
    assert!(!out.contains("Some(") && !out.contains("None"), "{out}");
    assert!(out.contains(" Hz") && out.contains("GM -"), "{out}");
}

#[test]
fn smith_chart_of_a_voltage_warns() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let raw = rc_raw(cwd, 159.0);
    let out = cwd.join("smith.svg");
    let args = [
        "plot",
        &raw.to_string_lossy(),
        "--kind",
        "smith",
        "--expr",
        "v(out)",
        "--out",
        &out.to_string_lossy(),
    ]
    .map(|s| s.to_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, v) = json(cwd, &args);
    assert_eq!(code, 0, "{v}");
    let warnings = v["payload"]["warnings"].as_array().expect("warnings");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("reflection coefficients"),
        "{v}"
    );
    let (_, _, stderr) = text(cwd, &args);
    assert!(stderr.contains("warning: Smith chart"), "{stderr}");
}

// ---------------------------------------------------------------------------------------------
// P1-2 / P2-1: simulator discovery and roles
// ---------------------------------------------------------------------------------------------

#[test]
fn simulator_roles_are_explicit_and_non_analog_backends_explain_themselves() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let (code, v) = json(cwd, &["simulators", "list"]);
    assert_eq!(code, 0);
    let item = |name: &str| {
        v["payload"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["name"] == name)
            .unwrap()
            .clone()
    };
    for (name, role, backend) in [
        ("rustspice", "analog-sim", true),
        ("ngspice", "analog-sim", true),
        ("rustems", "em-only", false),
        ("rustsim", "digital-verilog", false),
    ] {
        assert_eq!(item(name)["role"], role, "{name}");
        assert_eq!(item(name)["sim_backend"], backend, "{name}");
    }
    let (code, v) = json(cwd, &["sim", &fixture("diff_amp"), "--backend", "rustsim"]);
    assert_eq!(code, 2);
    let message = v["diagnostic"]["message"].as_str().unwrap();
    assert!(message.contains("digital RTL simulator"), "{message}");
    assert!(message.contains("--dialect verilog"), "{message}");
    let (code, v) = json(cwd, &["sim", &fixture("diff_amp"), "--backend", "rustems"]);
    assert_eq!(code, 2);
    assert!(
        v["diagnostic"]["message"]
            .as_str()
            .unwrap()
            .contains("EM field solver"),
        "{v}"
    );
}

#[test]
fn companion_binaries_resolve_next_to_the_executable_from_any_cwd() {
    if !require("RustSpice", "rustspice") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (code, v) = json(dir.path(), &["simulators", "probe"]);
    assert_eq!(code, 0, "{v}");
    let rustspice = v["payload"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "rustspice")
        .unwrap();
    assert_eq!(rustspice["available"], true, "{rustspice}");
    let via = rustspice["resolved_via"].as_str().unwrap();
    // The temp CWD has no `.work`, so only an env override or the executable can resolve it.
    assert!(
        via.starts_with("exe:") || via.starts_with("env:") || via == "PATH",
        "{via}"
    );
}

// ---------------------------------------------------------------------------------------------
// P2-5: CLI text paper cuts
// ---------------------------------------------------------------------------------------------

#[test]
fn em_extract_and_help_text_paper_cuts() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let (code, out, _) = text(
        cwd,
        &[
            "em-extract",
            &fixture("diff_amp"),
            "--cache-dir",
            &cwd.join("cache").to_string_lossy(),
        ],
    );
    assert_eq!(code, 0);
    assert!(out.contains("0 EM blocks found in diff_amp"), "{out}");

    let (_, bench, _) = text(cwd, &["bench", "--help"]);
    assert!(bench.contains("[default: 1000,25000]"), "{bench}");
    for cmd in ["render", "plot", "lvs", "spef-annotate", "bench", "export"] {
        let (code, help, _) = text(cwd, &[cmd, "--help"]);
        assert_eq!(code, 0, "{cmd}");
        assert!(!help.contains("`paper_light`"), "{cmd}: {help}");
        assert!(help.contains("paper-light"), "{cmd}: {help}");
    }
    let (_, sim, _) = text(cwd, &["sim", "--help"]);
    assert!(sim.contains("--no-pdk-libs"), "{sim}");
    let (_, adjoint, _) = text(cwd, &["adjoint", "--help"]);
    assert!(adjoint.contains("--no-pdk-libs"), "{adjoint}");
    assert!(
        adjoint.contains("does not select the differentiated variable"),
        "{adjoint}"
    );
}
