// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF-PA flow Phase 0 (B4, B11) through the CLI: `netlist --analysis` renders the deck a
//! simulation run would (S-parameter port cards for `.sp`, Thevenin ports for `.tran`), and
//! the CDL carries one deterministic master per EM block.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(format!("{name}.rschem"))
}

fn netlist(args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let lna = fixture("lna_28ghz_em");
    let out = Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .current_dir(dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join(".xdg-config"))
        .arg("netlist")
        .arg(&lna)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn has(text: &str, line: &str) -> bool {
    text.lines().any(|l| l == line)
}

#[test]
fn netlist_analysis_filter_selects_port_model() {
    let sp = netlist(&["--dialect", "rustspice", "--analysis", "sp"]);
    for line in [
        "P1 rfin vss portnum=1 z0=50",
        "P2 rfout vss portnum=2 z0=50",
    ] {
        assert!(has(&sp, line), "missing {line} in\n{sp}");
    }
    assert!(!sp.contains(".tran"), "{sp}");
    let tran = netlist(&["--dialect", "rustspice", "--analysis", "tran"]);
    for line in [
        "VP1_src P1_int vss DC 0 SIN(0 0.02 28G 0 0 0)",
        "RP1_z0 P1_int rfin 50",
        "RP2_z0 rfout vss 50",
        ".tran 0.2p 500p",
    ] {
        assert!(has(&tran, line), "missing {line} in\n{tran}");
    }
    assert!(
        !tran.contains("portnum") && !tran.contains(".sp "),
        "{tran}"
    );
    let cdl = netlist(&["--dialect", "cdl"]);
    for line in [
        "XL_d vdd nd em_L_c",
        "XL_g ngi g1 em_L_b",
        "XL_s ns vss em_L_e",
    ] {
        assert!(has(&cdl, line), "missing {line} in\n{cdl}");
    }
}
