// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 5 acceptance: CLI cold start, Retina 600-frame GPU benchmark, headless `egui` workbench
//! across every theme and dock tab, and idle-loop discipline.
//!
//! Latency and frame-budget thresholds are asserted for optimized builds only; run with
//! `cargo test -p rustschem-cli --test phase5_workbench_bench --release`.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

fn rustschem() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustschem"))
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(name)
}

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_unstable_by(f64::total_cmp);
    samples[samples.len() / 2]
}

const OPTIMIZED: bool = !cfg!(debug_assertions);

#[test]
fn cold_start_latency_under_80ms() {
    let sheet = fixture("diff_amp.rschem");
    assert!(sheet.is_file(), "missing fixture {}", sheet.display());
    let mut version_ms = Vec::new();
    let mut inspect_ms = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        let out = rustschem()
            .arg("--version")
            .output()
            .expect("spawn rustschem");
        version_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("rustschem "));

        let t0 = Instant::now();
        let out = rustschem()
            .arg("inspect")
            .arg(&sheet)
            .args(["--format", "json"])
            .output()
            .expect("spawn rustschem inspect");
        inspect_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("inspect JSON");
        assert_eq!(v["schema"], "rusteda.v1");
        // 11 devices plus the V_SS reference source and its ground symbol.
        assert_eq!(v["payload"]["instance_count"], 13);
    }
    let (version, inspect) = (median(version_ms.clone()), median(inspect_ms.clone()));
    eprintln!(
        "cold start (median of 5): --version {version:.2} ms {version_ms:.2?}; \
         inspect diff_amp {inspect:.2} ms {inspect_ms:.2?}"
    );
    if OPTIMIZED {
        assert!(version < 80.0, "--version median {version:.2} ms >= 80 ms");
        assert!(inspect < 80.0, "inspect median {inspect:.2} ms >= 80 ms");
    }
}

#[test]
fn retina_600_frame_gpu_bench_1k_and_25k_gates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let report = dir.path().join("bench.json");
    let out = rustschem()
        .args([
            "bench",
            "--devices",
            "1000,25000",
            "--frames",
            "600",
            "--width",
            "3024",
            "--height",
            "1964",
            "--format",
            "json",
            "--out",
        ])
        .arg(&report)
        .output()
        .expect("spawn rustschem bench");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("bench JSON");
    assert_eq!(v["schema"], "rusteda.v1");
    assert_eq!(v["command"], "bench");
    assert_eq!(v["ok"], true);
    assert_eq!(v["device"]["gpu_used"], true);
    let file: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("--out report"))
            .expect("--out JSON");
    assert_eq!(file["payload"]["results"], v["payload"]["results"]);

    let payload = &v["payload"];
    assert_eq!(payload["width"], 3024);
    assert_eq!(payload["height"], 1964);
    assert_eq!(payload["frames"], 600);
    let results = payload["results"].as_array().expect("results");
    assert_eq!(results.len(), 2);
    let mut p50 = Vec::new();
    for (r, devices) in results.iter().zip([1_000_u64, 25_000]) {
        assert_eq!(r["devices"].as_u64(), Some(devices));
        assert!(r["hierarchical_blocks"].as_u64().unwrap_or(0) >= 1);
        assert!(r["wires"].as_u64().unwrap_or(0) > devices);
        assert!(r["junctions"].as_u64().unwrap_or(0) > 0);
        assert!(r["labels"].as_u64().unwrap_or(0) > 0);
        assert!(r["primitives_count"].as_u64().unwrap_or(0) > devices * 10);
        let f = |k: &str| r[k].as_f64().unwrap_or(f64::NAN);
        assert!(f("p50_ms") > 0.0 && f("p95_ms") >= f("p50_ms") && f("mean_ms").is_finite());
        assert!(f("upload_ms") >= 0.0 && f("fps_p50") > 0.0);
        eprintln!(
            "{:>6} devices: {} prims on {} ({}) | upload {:.2} ms | P50 {:.3} ms  P95 {:.3} ms  \
             mean {:.3} ms ({:.0} fps)",
            devices,
            r["primitives_count"],
            r["adapter_name"].as_str().unwrap_or("?"),
            r["backend"].as_str().unwrap_or("?"),
            f("upload_ms"),
            f("p50_ms"),
            f("p95_ms"),
            f("mean_ms"),
            f("fps_p50"),
        );
        p50.push(f("p50_ms"));
    }
    if OPTIMIZED {
        assert!(p50[0] <= 4.0, "1k-device P50 {:.3} ms > 4.0 ms", p50[0]);
        assert!(p50[1] <= 8.3, "25k-device P50 {:.3} ms > 8.3 ms", p50[1]);
    }
}

#[cfg(feature = "gui")]
#[test]
fn headless_egui_workbench_all_themes_panels_and_credits() {
    use rustschem_app::runner::{
        dock_with_active_tab, drive_headless_summary, drive_panels_frame_headless,
    };
    use rustschem_app::{DockTab, LaunchConfig, UiThemePreset, WorkbenchState, panels};

    let sheet = fixture("diff_amp.rschem");
    for theme in UiThemePreset::ALL {
        let mut state = WorkbenchState::new(LaunchConfig {
            theme,
            ..LaunchConfig::default()
        });
        state.load_file(&sheet).expect("load diff_amp");
        state.quick_place_open = true;
        state.show_credits_modal = true;

        // Every tab visible at once, plus the Quick-Place and Credits modals.
        let output = drive_panels_frame_headless(&mut state);
        assert!(!output.shapes.is_empty(), "{theme:?}: no shapes");
        let text = rustschem_app::runner::collect_painted_text(&output.shapes);
        for needle in [
            "analog-canvas",
            "Qucs-S",
            "xschem",
            "Razavi",
            "IEEE Std 315",
            "Apache",
        ] {
            assert!(text.contains(needle), "{theme:?}: Credits lack `{needle}`");
        }
        for needle in [
            "Quick Place",
            "Symbols",
            "Inspector",
            "Hierarchy",
            "Console",
        ] {
            assert!(text.contains(needle), "{theme:?}: `{needle}` not painted");
        }
        assert!(text.contains("Run Sim (RustSpice)") && text.contains("Auto-Layout"));

        // Each tab as the active tab of the default layout.
        for tab in DockTab::ALL {
            let mut dock = dock_with_active_tab(tab);
            let summary = drive_headless_summary(&mut state, &mut dock);
            assert!(
                summary.primitive_count > 0 && summary.vertex_count > 0,
                "{theme:?}/{tab:?}: empty tessellation"
            );
            assert!(
                summary.text.contains(tab.title()),
                "{theme:?}/{tab:?}: tab title missing"
            );
        }

        // Selected-device inspector and symbol palette search.
        state.quick_place_open = false;
        state.show_credits_modal = false;
        state.selected_refdes = Some("M1".into());
        let mut dock = dock_with_active_tab(DockTab::Inspector);
        let summary = drive_headless_summary(&mut state, &mut dock);
        assert!(summary.text.contains("M1") && summary.text.contains("Parameters"));
        assert!(!panels::search_symbols(&state, "nmos", "", 8).is_empty());
        assert!(
            panels::search_symbols(&state, "", "ihp", 64)
                .iter()
                .all(|h| h.id.starts_with("ihp:"))
        );
    }
}

#[test]
fn idle_loop_and_headless_build_discipline() {
    let runner = include_str!("../../rustschem-app/src/runner.rs");
    assert!(runner.contains("ControlFlow::Wait"));
    assert!(!runner.contains("ControlFlow::Poll"));
    assert!(runner.contains("register_native_texture"));
    assert!(runner.contains("render_into_view"));
    let cli = include_str!("../src/main.rs");
    assert!(cli.contains("#[cfg(not(feature = \"gui\"))]"));
    for src in [runner, cli] {
        assert!(!src.contains("Rc<RefCell"));
    }

    #[cfg(feature = "gui")]
    {
        use rustschem_app::{LaunchConfig, WorkbenchState, drive_panels_frame_headless};

        let mut state = WorkbenchState::new(LaunchConfig::default());
        state
            .load_file(&fixture("diff_amp.rschem"))
            .expect("load diff_amp");
        assert!(state.needs_redraw());
        state.rebuild_display_list_if_dirty().expect("display list");
        state.clear_redraw_flag();
        assert!(!state.needs_redraw(), "idle state still wants a redraw");

        // A frame without input must not re-arm itself.
        let _ = drive_panels_frame_headless(&mut state);
        state.clear_redraw_flag();
        assert!(!state.needs_redraw(), "input-free frame re-armed a redraw");
    }
}

#[cfg(feature = "gui")]
#[test]
fn watch_focus_poll_detects_changes() {
    use rustschem_app::runner::poll_focus_file;
    use rustschem_app::state::save_cross_probe_focus;
    use rustschem_app::{CrossProbeFocus, CrossProbeHighlight};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("focus.json");
    let mut last = None;
    assert!(poll_focus_file(&path, &mut last).is_none(), "missing file");
    let mut focus = CrossProbeFocus {
        bbox_dbu: Some([-60_000, -30_000, 60_000, 30_000]),
        message: Some("M1/M2 mismatch".into()),
        ..CrossProbeFocus::default()
    };
    save_cross_probe_focus(&path, &focus).expect("write focus");
    let got = poll_focus_file(&path, &mut last)
        .expect("first poll")
        .expect("parse");
    assert_eq!(got, focus);
    assert!(
        poll_focus_file(&path, &mut last).is_none(),
        "unchanged file"
    );

    focus.highlights.push(CrossProbeHighlight {
        bbox_dbu: [-10_000, -10_000, 10_000, 10_000],
        label: "M1".into(),
        color: Some("#C62828".into()),
    });
    save_cross_probe_focus(&path, &focus).expect("rewrite focus");
    let got = poll_focus_file(&path, &mut last)
        .expect("changed file")
        .expect("parse");
    assert_eq!(got.highlights.len(), 1);
}
