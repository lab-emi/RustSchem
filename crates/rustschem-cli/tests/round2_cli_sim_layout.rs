// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Round 2 black-box regression tests. Use the same explicit opt-out for
//! unavailable external tools as the canonical fixture tests.

#![deny(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use rustschem_core::ResourceLimits;
use rustschem_formats::{PdkKind, ProcessCorner, read_rschem_file, resolve_pdk_context};
use rustschem_sim::{builtin_simulator_manifests, resolve_simulator_executable};
use rustschem_symbols::SymbolLibrary;
use serde_json::{Value, json};

fn available(pdk: PdkKind, tools: &[&str]) -> bool {
    let manifests = builtin_simulator_manifests();
    let found = !resolve_pdk_context(Some(pdk), ProcessCorner::Tt)
        .include_lines
        .is_empty()
        && tools
            .iter()
            .all(|t| resolve_simulator_executable(&manifests[*t]).is_some());
    if !found {
        assert!(
            std::env::var("RUSTSCHEM_ALLOW_MISSING_TOOLS").is_ok_and(|v| v == "1"),
            "requires {pdk:?} and {tools:?}"
        );
        eprintln!("SKIPPED missing {pdk:?} or {tools:?}");
    }
    found
}

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(format!("{name}.rschem"))
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn run(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .current_dir(dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{args:?}\n{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

fn payload(dir: &Path, args: &[&str]) -> Value {
    let mut args = args.to_vec();
    args.extend(["--format", "json"]);
    serde_json::from_str::<Value>(&run(dir, &args)).unwrap()["payload"].take()
}

#[test]
fn sky130_inverter_si_dimensions_and_symbolic_width() {
    if !available(PdkKind::Sky130A, &["rustspice", "ngspice"]) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let sheet = json!({
        "schema":"rustschem.sheet.v1", "name":"inv", "pdk":"sky130A",
        "params":{"Wn":"1u"},
        "instances":[
            {"refdes":"MN","symbol":"sky130:nfet_01v8","params":{"w":"1u","l":"0.15u"},
             "pin_nets":{"D":"out","G":"in","S":"0","B":"0"}},
            {"refdes":"MP","symbol":"sky130:pfet_01v8","params":{"w":"2u","l":"0.15u"},
             "pin_nets":{"D":"out","G":"in","S":"vdd","B":"vdd"}},
            {"refdes":"VDD","symbol":"analog_basic:vdc","params":{"dc":"1.8"},"pin_nets":{"P":"vdd","N":"0"}},
            {"refdes":"VIN","symbol":"analog_basic:vdc","params":{"dc":"0"},"pin_nets":{"P":"in","N":"0"}}
        ],"analyses":[{"id":"op","kind":"op"}]
    });
    fs::write(dir.join("inv.rschem"), sheet.to_string()).unwrap();
    for backend in ["rustspice", "ngspice"] {
        for (vin, w) in [("0", "1u"), ("1.8", "1u"), ("1.8", "Wn")] {
            let p = payload(
                dir,
                &[
                    "sim",
                    "inv.rschem",
                    "--backend",
                    backend,
                    "--param",
                    &format!("VIN.dc={vin}"),
                    "--param",
                    &format!("MN.w={w}"),
                ],
            );
            let deck = fs::read_to_string(p["netlist_path"].as_str().unwrap()).unwrap();
            assert!(deck.contains(".options scale=1u") && deck.contains("pfet_01v8 w=2 l=0.15"));
            assert!(deck.contains(if w == "Wn" {
                "nfet_01v8 w={Wn*1e6} l=0.15"
            } else {
                "nfet_01v8 w=1 l=0.15"
            }));
            let out = p["op_nodes"]["out"].as_f64().unwrap();
            eprintln!("{backend} inverter VIN={vin} w={w} Vout={out:.12e}");
            assert!(if vin == "0" { out > 1.7 } else { out < 0.1 });
        }
    }
}

#[test]
fn ihp_batch_analyses_current_polarity_and_input_pair() {
    if !available(PdkKind::IhpSg13g2, &["rustspice", "ngspice"]) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let sheet = fixture("diff_amp");
    let native = payload(dir, &["sim", &sheet]);
    let db = read_rschem_file(Path::new(&sheet), &ResourceLimits::default()).unwrap();
    let nodes = serde_json::from_value(native["op_nodes"].clone()).unwrap();
    let metrics =
        rustschem_sim::rustspice::extract_op_device_metrics(&db, &SymbolLibrary::builtin(), &nodes);
    for id in ["M1", "M2"] {
        assert_eq!(metrics[id].region.as_deref(), Some("sat"));
        assert_eq!(native["op_devices"][id]["region"], "saturation");
    }
    // A user-owned startup file must neither execute nor be overwritten.
    let output = dir.join("output with spaces");
    fs::create_dir(&output).unwrap();
    let init = output.join(".spiceinit");
    fs::write(&init, "quit\n").unwrap();
    let ng = payload(
        dir,
        &[
            "sim",
            "--backend",
            "ngspice",
            &sheet,
            "--out-dir",
            output.to_str().unwrap(),
        ],
    );
    assert_eq!(fs::read_to_string(init).unwrap(), "quit\n");
    assert_eq!(ng["plots"].as_array().unwrap().len(), 3);
    let vout = |p: &Value| p["op_nodes"]["vout"].as_f64().unwrap();
    let delta = (vout(&ng) - vout(&native)).abs();
    eprintln!(
        "diff_amp RustSpice={} ngspice={} error={delta:e}",
        vout(&native),
        vout(&ng)
    );
    assert!(delta < 1e-5 && (0.6..0.67).contains(&vout(&ng)));
    for p in [&native, &ng] {
        let values = payload(
            dir,
            &[
                "measure",
                p["raw_path"].as_str().unwrap(),
                "--plot",
                "operating",
                "--expr",
                "i(V_DD)",
                "--expr",
                "i(V_DD.P)",
                "--expr",
                "i(V_DD.N)",
            ],
        );
        let current = |i: usize| values["results"][i]["y_first"].as_f64().unwrap();
        assert!(current(0).abs() > 1e-6);
        assert_eq!(current(0), current(1));
        assert_eq!(current(0), -current(2));
    }
    let bg = payload(dir, &["sim", "--backend", "ngspice", &fixture("bandgap")]);
    assert_eq!(bg["plots"].as_array().unwrap().len(), 3);
    assert!((0.4..1.1).contains(&bg["op_nodes"]["vref"].as_f64().unwrap()));
    let ring = payload(dir, &["sim", "--backend", "ngspice", &fixture("ring_osc")]);
    assert!(ring["plots"][0]["num_points"].as_u64().unwrap() > 1000);
}

#[test]
fn ring_oscillator_steady_state_measurements() {
    if !available(PdkKind::IhpSg13g2, &["rustspice"]) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let sim = payload(dir, &["sim", &fixture("ring_osc")]);
    let p = payload(
        dir,
        &[
            "measure",
            sim["raw_path"].as_str().unwrap(),
            "--expr",
            "freq(v(vosc))",
            "--expr",
            "period(v(vosc))",
            "--expr",
            "pp(v(vosc))",
            "--expr",
            "pk2pk(v(vosc))",
        ],
    );
    let value = |i: usize| p["results"][i]["value"].as_f64().unwrap();
    eprintln!(
        "ring_osc freq={} period={} pp={}",
        value(0),
        value(1),
        value(2)
    );
    assert!((3e9..4.5e9).contains(&value(0)));
    assert!((value(0) * value(1) - 1.).abs() < 1e-12);
    assert!((value(2) - 1.4).abs() < 0.1);
    assert_eq!(value(2), value(3));
}

#[test]
fn lna_ideal_and_em_sp_json_plots_and_measurements() {
    if !available(PdkKind::IhpSg13g2, &["rustspice", "rustems"]) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let sheet = fixture("lna_28ghz_em");
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("qa-lna-em-cache");
    for em in [false, true] {
        let mut args = vec![
            "sim",
            sheet.as_str(),
            "--cache-dir",
            cache.to_str().unwrap(),
        ];
        if em {
            args.extend(["--with-em", "--fit-passive-em"]);
        }
        let sim = payload(dir, &args);
        let plots = sim["plots"].as_array().unwrap();
        assert_eq!(
            plots
                .iter()
                .filter(|p| p["plot_name"] == "S-Parameter Analysis")
                .count(),
            1
        );
        assert!(plots.iter().any(|p| p["plot_name"] == "Transient Analysis"));
        let file = sim["sp_json_path"].as_str().unwrap();
        let data: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        let i = data["frequencies"]
            .as_array()
            .unwrap()
            .iter()
            .position(|f| f.as_f64() == Some(28e9))
            .unwrap();
        let s = &data["s_matrices"][i][2];
        let db = 20. * s[0].as_f64().unwrap().hypot(s[1].as_f64().unwrap()).log10();
        let k = data["rollett_k"][i].as_f64().unwrap();
        eprintln!("LNA with_em={em} 28 GHz S21={db} dB K={k}");
        let m = payload(
            dir,
            &[
                "measure",
                file,
                "--expr",
                "db20(s21)",
                "--expr",
                "rollett_k",
                "--expr",
                "at_x(db20(s21),28G)",
            ],
        );
        assert!((m["results"][0]["values"][i].as_f64().unwrap() - db).abs() < 1e-10);
        assert_eq!(m["results"][1]["values"][i].as_f64(), Some(k));
        assert!((m["results"][2]["value"].as_f64().unwrap() - db).abs() < 1e-10);
        let plot = payload(
            dir,
            &["plot", file, "--kind", "smith", "--out", "smith.svg"],
        );
        assert_eq!(plot["expressions"], json!(["s11", "s22"]));
        assert!(
            fs::read_to_string(dir.join("smith.svg"))
                .unwrap()
                .contains("<svg")
        );
        if !em {
            let node = sim["op_nodes"]
                .as_object()
                .unwrap()
                .keys()
                .find(|k| k.contains('.'))
                .unwrap();
            let internal = format!("v({node})");
            assert!(!run(dir, &args).contains(&internal));
            args.push("--verbose");
            assert!(run(dir, &args).contains(&internal));
        }
    }
}

#[test]
fn help_mentions_sp_json_and_measurements() {
    let tmp = tempfile::tempdir().unwrap();
    let help = run(tmp.path(), &["measure", "--help"]);
    for term in [
        ".sp.json",
        "pk2pk",
        "freq",
        "period",
        "thd",
        "s21",
        "rollett_k",
        "i(V_DD.P)",
    ] {
        assert!(help.contains(term), "{term}");
    }
    assert!(run(tmp.path(), &["plot", "--help"]).contains(".sp.json"));
}
