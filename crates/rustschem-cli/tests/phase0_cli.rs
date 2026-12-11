// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 0 CLI contract integration tests (`rusteda.v1` JSON envelopes, deterministic `wall_ms`,
//! canonical fixtures, hostile negative controls, and simulator manifest validation).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use rustschem_sim::SimulatorManifest;
use serde_json::Value;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_rustschem")
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn cli_new_and_inspect_roundtrip_rusteda_v1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sheet_path = dir.path().join("demo_amp.rschem");

    let out = Command::new(bin_path())
        .args([
            "new",
            sheet_path.to_str().expect("utf8 path"),
            "--pdk",
            "ihp-sg13g2",
            "--format",
            "json",
        ])
        .output()
        .expect("run rustschem new");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(env["schema"], "rusteda.v1");
    assert_eq!(env["ok"], true);
    assert_eq!(env["command"], "new");
    assert!(
        env["wall_ms"].is_null(),
        "wall_ms must be null without --timing"
    );
    let rev = env["payload"]["rev"]
        .as_str()
        .expect("rev string")
        .to_owned();
    assert!(rev.starts_with("sha256:"));

    // Inspect same file twice: JSON output must be byte-identical.
    let inspect1 = Command::new(bin_path())
        .args([
            "inspect",
            sheet_path.to_str().expect("utf8 path"),
            "--format",
            "json",
        ])
        .output()
        .expect("run inspect 1");
    let inspect2 = Command::new(bin_path())
        .args([
            "inspect",
            sheet_path.to_str().expect("utf8 path"),
            "--format",
            "json",
        ])
        .output()
        .expect("run inspect 2");
    assert!(inspect1.status.success());
    assert_eq!(inspect1.stdout, inspect2.stdout);
    let inv: Value = serde_json::from_slice(&inspect1.stdout).expect("inspect json");
    assert_eq!(inv["payload"]["rev"], rev);
    assert_eq!(inv["payload"]["pdk"], "ihp-sg13g2");

    // Refusing silent overwrite without --force.
    let refuse = Command::new(bin_path())
        .args([
            "new",
            sheet_path.to_str().expect("utf8 path"),
            "--format",
            "json",
        ])
        .output()
        .expect("run rustschem new without force");
    assert_eq!(refuse.status.code(), Some(2));
    let rv: Value = serde_json::from_slice(&refuse.stdout).expect("refuse json");
    assert_eq!(rv["diagnostic"]["code"], "RSCHEM_INVALID_OP");
    assert!(
        !rv["diagnostic"]["message"]
            .as_str()
            .unwrap_or("")
            .starts_with("RSCHEM_INVALID_OP:"),
        "diagnostic message must not duplicate code prefix"
    );

    // Explicit --force succeeds.
    let overwrite = Command::new(bin_path())
        .args([
            "new",
            sheet_path.to_str().expect("utf8 path"),
            "--force",
            "--format",
            "json",
        ])
        .output()
        .expect("run rustschem new --force");
    assert!(overwrite.status.success());
}

#[test]
fn cli_inspect_all_canonical_fixtures() {
    let root = workspace_root();
    let cases = [
        ("diff_amp.rschem", false, false),
        ("folded_cascode_ota.rschem", false, false),
        ("bandgap.rschem", false, false),
        ("ring_osc.rschem", true, false),
        ("lna_28ghz_em.rschem", false, true),
    ];
    for (file, expect_subsheets, expect_em) in cases {
        let p = root.join("fixtures/canonical").join(file);
        let out = Command::new(bin_path())
            .args([
                "inspect",
                p.to_str().expect("utf8"),
                "--hierarchy",
                "--em",
                "--format",
                "json",
            ])
            .output()
            .expect("run inspect");
        assert!(
            out.status.success(),
            "inspect {file} failed: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let v: Value = serde_json::from_slice(&out.stdout).expect("json");
        assert_eq!(v["schema"], "rusteda.v1");
        assert_eq!(v["ok"], true);
        assert!(v["wall_ms"].is_null());
        if expect_subsheets {
            assert!(v["payload"]["subsheet_count"].as_u64().unwrap_or(0) >= 1);
        }
        if expect_em {
            assert!(v["payload"]["em_block_count"].as_u64().unwrap_or(0) >= 1);
        }
    }
}

#[test]
fn cli_inspect_hostile_fixtures_exit_2_with_coded_diagnostics() {
    let root = workspace_root();
    let cases = [
        ("malformed.rschem", "RSCHEM_INVALID_JSON"),
        ("unknown_schema.rschem", "RSCHEM_UNSUPPORTED_SCHEMA"),
        ("cyclic_params.rschem", "RSCHEM_PARAM_CYCLE"),
        ("coord_overflow.rschem", "RSCHEM_COORD_OVERFLOW"),
        ("cyclic_hierarchy.rschem", "RSCHEM_CYCLIC_HIERARCHY"),
    ];
    for (file, expected_code) in cases {
        let p = root.join("fixtures/hostile").join(file);
        let out = Command::new(bin_path())
            .args(["inspect", p.to_str().expect("utf8"), "--format", "json"])
            .output()
            .expect("run inspect hostile");
        assert_eq!(
            out.status.code(),
            Some(2),
            "hostile {file} must exit 2, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let v: Value = serde_json::from_slice(&out.stdout).expect("error json");
        assert_eq!(v["schema"], "rusteda.v1");
        assert_eq!(v["ok"], false);
        assert_eq!(v["diagnostic"]["code"], expected_code);
    }
}

#[test]
fn cli_simulators_list_probe_and_asset_manifests_valid() {
    let root = workspace_root();
    let sim_dir = root.join("assets/simulators");
    let mut count = 0usize;
    for entry in fs::read_dir(&sim_dir).expect("read assets/simulators") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            let text = fs::read_to_string(&path).expect("read toml");
            let manifest = SimulatorManifest::from_toml_str(&text)
                .unwrap_or_else(|e| panic!("invalid manifest {}: {e}", path.display()));
            assert!(!manifest.capabilities.is_empty());
            count += 1;
        }
    }
    assert!(
        count >= 8,
        "expected at least 8 simulator manifests, found {count}"
    );

    let out = Command::new(bin_path())
        .args(["simulators", "probe", "--format", "json"])
        .output()
        .expect("run simulators probe");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text.contains("/Users/") && !text.contains("/home/"),
        "probe JSON must not leak local machine absolute paths"
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("probe json");
    assert_eq!(v["schema"], "rusteda.v1");
    assert_eq!(v["ok"], true);
    assert!(v["payload"].as_array().expect("array").len() >= 8);
}
