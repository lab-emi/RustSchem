// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Live, headless Phase 7 gates. Run against the actual CLI and companion binaries.

#![deny(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustschem_core::ResourceLimits;
use rustschem_sim::{TraceVector, parse_raw_file, parse_touchstone_file};
use serde_json::Value;

fn run(example: &str, name: &str) -> (PathBuf, Value) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let dir = root
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".work/rustschem-gates/phase7-flagships")
        .join(name);
    let status = Command::new("python3")
        .current_dir(root)
        .arg(
            root.join("examples")
                .join(example)
                .join(format!("run_{name}.py")),
        )
        .args(["--rustschem", env!("CARGO_BIN_EXE_rustschem"), "--out-dir"])
        .arg(&dir)
        .status()
        .expect("run example with Python 3");
    assert!(status.success(), "{name} exited with {status}");
    let text = fs::read_to_string(dir.join(format!("{name}_receipt.json"))).unwrap();
    for prefix in ["Users", "home"] {
        assert!(
            !text.contains(&format!("/{prefix}/")),
            "local path in {name}"
        );
    }
    let receipt: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(receipt["schema"], format!("rustschem.{name}.v1"));
    for key in ["initial_erc", "erc"] {
        assert_eq!(receipt[key]["ok"], true);
        assert_eq!(receipt[key]["error_count"], 0);
    }
    for rev in receipt["revisions"].as_object().unwrap().values() {
        let hash = rev.as_str().unwrap().strip_prefix("sha256:").unwrap();
        assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    assert_ne!(receipt["revisions"]["new"], receipt["revisions"]["edit"]);
    for item in receipt["artifacts"].as_array().unwrap() {
        let path = Path::new(item.as_str().unwrap());
        assert!(path.is_relative() && dir.join(path).is_file(), "{path:?}");
    }
    (dir, receipt)
}

fn finite(obj: &Value, key: &str) -> f64 {
    obj[key]
        .as_f64()
        .filter(|v| v.is_finite())
        .unwrap_or_else(|| panic!("missing or nonfinite {key}"))
}

fn figures(dir: &Path, stem: &str, raster: bool) {
    let svg = fs::read_to_string(dir.join(format!("{stem}.svg"))).unwrap();
    assert!(svg.contains("<svg ") && svg.contains("</svg>") && svg.len() > 1024);
    let pdf = fs::read(dir.join(format!("{stem}.pdf"))).unwrap();
    assert!(pdf.starts_with(b"%PDF-") && pdf.trim_ascii_end().ends_with(b"%%EOF"));
    assert!(pdf.len() > 1024);
    if raster {
        let png = fs::read(dir.join(format!("{stem}.png"))).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n") && png.len() > 1024);
        assert_eq!(&png[12..16], b"IHDR");
        let (width, height) = if matches!(stem, "ota" | "lna") {
            (2400_u32, 1600_u32)
        } else {
            (1200, 720)
        };
        assert_eq!(png[16..20], width.to_be_bytes());
        assert_eq!(png[20..24], height.to_be_bytes());
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }
}

fn traces(path: &Path, analyses: &[&str]) {
    let ds = parse_raw_file(path, &ResourceLimits::default()).unwrap();
    for name in analyses {
        let plot = ds
            .plot_matching(name)
            .unwrap_or_else(|| panic!("{path:?}: missing {name}"));
        assert!(!plot.variables.is_empty() && plot.num_points > 0);
        for var in &plot.variables {
            assert_eq!(var.values.len(), plot.num_points);
            assert!(
                match &var.values {
                    TraceVector::Real(v) => v.iter().all(|x| x.is_finite()),
                    TraceVector::Complex(v) => v.iter().all(|x| x.is_finite()),
                },
                "nonfinite {name} {}",
                var.name
            );
        }
    }
}

#[test]
fn ihp_ota_and_bandgap() {
    let (dir, a) = run("flagship_ihp_ota_bandgap", "flagship_a");
    assert_eq!(a["bandgap_erc"]["error_count"], 0);
    assert_eq!(a["ihp"]["status"], "passed");
    assert_eq!(a["ihp"]["osdi"], "psp103.osdi");
    for state in [&a["before"], &a["after"]] {
        let deck = fs::read_to_string(dir.join(state["deck"].as_str().unwrap())).unwrap();
        assert!(deck.contains("cornerMOSlv.lib' mos_tt"));
        assert_eq!(deck.matches(" sg13_lv_").count(), 11);
        traces(
            &dir.join(state["raw"].as_str().unwrap()),
            &[
                "operating",
                "dc transfer",
                "ac analysis",
                "transient",
                "noise spectral",
                "integrated noise",
            ],
        );
        for k in [
            "dc_gain_db",
            "bandwidth_3db_hz",
            "ugbw_hz",
            "phase_margin_deg",
            "power_mw",
            "transient_vpp",
            "output_noise_v_rms",
        ] {
            assert!(finite(state, k) > 0.0, "{k}");
        }
    }
    let steps = a["adjoint_steps"].as_array().unwrap();
    assert!((1..=3).contains(&steps.len()));
    let mut error = (finite(&a["before"], "vout_v") - 0.6).abs();
    for step in steps {
        assert_ne!(finite(step, "dvout_dr_v_per_ohm"), 0.0);
        assert_ne!(step["from_ohm"], step["to_ohm"]);
        let next = (finite(step, "vout_v") - 0.6).abs();
        assert!(next < error);
        error = next;
    }
    assert!(error < 1e-3);
    assert_eq!(steps.last().unwrap()["vout_v"], a["after"]["vout_v"]);
    assert_eq!(a["lvs"]["rustlvs"], "pass");
    assert_eq!(a["lvs"]["mismatch_count"], 0);
    assert_eq!(a["lvs"]["devices"], 13);
    assert_ne!(
        fs::read(dir.join("layout.spice")).unwrap(),
        fs::read(dir.join("ota.cdl")).unwrap()
    );
    figures(&dir, "bandgap", false);
    figures(&dir, "ota", true);
    figures(&dir, "ota_bode", true);
}

fn check_rf(dir: &Path, state: &Value) {
    let blocks = &state["blocks"];
    assert_eq!(blocks.as_object().unwrap().len(), 4);
    for name in ["L_b", "L_c", "L_e", "BPF1"] {
        let block = &blocks[name];
        if name == "BPF1" {
            assert_eq!(block["source"], "bpf_28ghz_detuned.kicad_pcb");
            assert_eq!(block["ports"], "bpf_28ghz.ports.json");
        } else {
            assert_eq!(block["source"], format!("{name}.gds"));
            assert_eq!(block["ports"], format!("{name}.ports.json"));
        }
        assert_eq!(block["passive"], true);
        assert_eq!(block["reciprocal"], true);
        assert!(finite(block, "fit_max_sigma") <= 1.0 + 1e-7);
        assert!(finite(block, "max_sigma") <= 1.0 + 1e-8);
        let model = fs::read_to_string(dir.join(block["subckt"].as_str().unwrap())).unwrap();
        assert!(model.contains(".subckt ") && model.contains("hamiltonian_passive: true"));
        let ts = parse_touchstone_file(
            &dir.join(block["touchstone"].as_str().unwrap()),
            &ResourceLimits::default(),
        )
        .unwrap();
        assert_eq!(ts.num_ports, 2);
        assert_eq!(ts.s_matrices.len(), 17);
        for m in ts.s_matrices {
            assert!((m[1] - m[2]).norm() < 1e-8);
            for j in 0..2 {
                assert!(m[j].norm_sqr() + m[j + 2].norm_sqr() <= 1.0 + 1e-8);
            }
        }
    }
    let sweep = state["sweep"].as_array().unwrap();
    assert_eq!(sweep.len(), 17);
    assert_eq!(sweep[8], state["at_28ghz"]);
    assert_eq!(finite(&sweep[8], "freq_hz"), 28e9);
    assert!(finite(&sweep[8], "s21_db") > 0.0);
    for point in sweep {
        for key in ["s11_db", "s21_db", "s22_db", "rollett_k", "nf_db"] {
            finite(point, key);
        }
    }
    let tr = &state["tran"];
    assert!(finite(tr, "peak_v") < 1.0 && finite(tr, "load_vpp") > 1e-3);
    assert_eq!(tr["settled"], true);
    assert!(finite(tr, "stop_s") >= 999.9e-12 && finite(tr, "samples") >= 10000.0);
    traces(&dir.join(tr["raw"].as_str().unwrap()), &["transient"]);
}

#[test]
fn lna_spirals_and_pcb_filter() {
    let (dir, b) = run("flagship_28ghz_lna_em", "flagship_b");
    assert_eq!(b["cold_misses"], 4);
    assert_eq!(b["warm_hits"], 4);
    assert_eq!(b["cache_hit_rate"], 1.0);
    check_rf(&dir, &b["before"]);
    check_rf(&dir, &b["after"]);
    let adj = &b["adjoint"];
    assert_eq!(adj["block"], "L_b");
    assert_ne!(finite(adj, "d_s21_db_dp"), 0.0);
    assert_ne!(
        b["before"]["blocks"]["L_b"]["cache_key"],
        b["after"]["blocks"]["L_b"]["cache_key"]
    );
    let delta =
        finite(&b["after"]["at_28ghz"], "s21_db") - finite(&b["before"]["at_28ghz"], "s21_db");
    let predicted = (finite(adj, "after") - finite(adj, "before")) * finite(adj, "d_s21_db_dp");
    assert!(delta > 0.0 && (delta / predicted - 1.0).abs() < 0.05);
    assert_eq!(b["ngspice"]["engine"], "ngspice-47");
    for key in ["ac_max_relative", "tran_max_relative"] {
        assert!((0.0..=0.005).contains(&finite(&b["ngspice"], key)));
    }
    for path in ["reference.raw", "ngspice.raw"] {
        traces(&dir.join(path), &["ac analysis", "transient"]);
    }
    for stem in ["lna", "smith", "s21_s11"] {
        figures(&dir, stem, true);
    }
}
