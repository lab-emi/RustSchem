// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Exercise the same workbench transitions as the native event loop, without a window or GPU.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustschem_app::state::{load_cross_probe_focus, save_cross_probe_focus};
use rustschem_app::{
    CrossProbeFocus, CrossProbeHighlight, KeymapAction, KeymapProfile, TunerSession, TunerStatus,
    WorkbenchState,
};
use rustschem_core::{
    ConnectivityGraph, PointI64, ResourceLimits, SchematicDb, Severity, TransformD4,
    extract_connectivity,
};
use rustschem_formats::import_spice_str;
use rustschem_layout::{auto_layout_schematic, resolve_sheet_pins};
use rustschem_sim::{DcAdjointEntry, OpDeviceMetrics};
use rustschem_symbols::SymbolLibrary;

const DIVIDER: &str =
    "* DC divider\n.param VBIAS=2\nV1 in 0 DC 2\nR1 in out 1k\nR2 out 0 1k\n.op\n.end\n";

#[test]
fn interactive_tuner_20_step_latency_under_50ms_and_cancel() {
    let symbols = SymbolLibrary::builtin();
    let mut db = import_spice_str(DIVIDER, "divider", &ResourceLimits::default())
        .unwrap()
        .db;
    auto_layout_schematic(&mut db, &symbols, &Default::default()).unwrap();
    let mut tuner = TunerSession::new();
    tuner.populate_from_sheet(&db);
    let slider = |key| tuner.params.iter().find(|p| p.key == key).unwrap();
    assert_eq!((slider("VBIAS").min, slider("VBIAS").max), (1.5, 2.5));
    assert_eq!(slider("V1.dc").unit, "V");
    assert!(slider("R2.r").log_scale);
    assert_eq!((slider("R2.r").min, slider("R2.r").max), (250.0, 4000.0));
    assert!(!tuner.set_param_value("missing", 1.0));
    assert!(!tuner.set_param_value("R2.r", f64::NAN));
    let mut previous = 0.0;
    let mut times = Vec::new();
    for step in 1u32..=20 {
        let r = 1000.0 + f64::from(step) * 100.0;
        assert!(tuner.set_param_value("R2.r", r));
        let start = Instant::now();
        let snapshot = tuner.run_sync_step(&db, &symbols).unwrap();
        let elapsed = start.elapsed();
        times.push(elapsed);
        assert!(snapshot.elapsed_ms <= elapsed.as_millis() as u64);
        assert_eq!(snapshot.generation, u64::from(step));
        let voltage = snapshot.op_nodes["out"];
        assert!(voltage > previous);
        assert!(
            (voltage - 2.0 * r / (1000.0 + r)).abs() < 1e-6,
            "R2={r} out={voltage}"
        );
        assert_eq!(snapshot.foms["v(out)"], voltage);
        previous = voltage;
    }
    times.sort_unstable();
    // Nearest-rank percentiles, including discovery, netlisting, execution, and raw parsing.
    let (p50, p95) = (times[9], times[18]);
    eprintln!("RustSpice 20 steps: P50 {p50:.3?}, P95 {p95:.3?}");
    assert!(p50 < Duration::from_millis(50));

    let (wake, wakes) = mpsc::channel();
    let old = wake.clone();
    assert!(tuner.set_param_value("R2.r", 2000.0));
    let start = Instant::now();
    tuner.trigger_async_run(&db, &symbols, Some(Box::new(move || old.send(1).unwrap())));
    let first = start.elapsed();
    assert_eq!(tuner.status, TunerStatus::Running);
    assert!(tuner.poll_result().is_none());
    assert!(tuner.set_param_value("R2.r", 1000.0));
    let start = Instant::now();
    tuner.trigger_async_run(&db, &symbols, Some(Box::new(move || wake.send(2).unwrap())));
    let second = start.elapsed();
    eprintln!("UI submissions: {first:.3?}, {second:.3?}");
    if !cfg!(debug_assertions) {
        assert!(first < Duration::from_millis(1) && second < Duration::from_millis(1));
    }
    assert_eq!(wakes.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
    let result = tuner.poll_result().unwrap();
    assert_eq!(result.generation, tuner.generation);
    assert_eq!(result.overrides["R2.r"].parse::<f64>().unwrap(), 1000.0);
    assert!((result.op_nodes["out"] - 1.0).abs() < 1e-6);
    assert_eq!(tuner.status, TunerStatus::Idle);
    assert!(tuner.last_error.is_none());
    assert!(tuner.poll_result().is_none());
    tuner.trigger_async_run(&db, &symbols, None);
    tuner.cancel_inflight();
    assert_eq!(tuner.status, TunerStatus::Cancelled);
    assert!(tuner.poll_result().is_none());
}

fn grid(x: i64, y: i64) -> PointI64 {
    PointI64::from_grid(x, y).unwrap()
}

fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(relative)
}

fn connectivity(state: &WorkbenchState) -> ConnectivityGraph {
    let db = state.active_sheet();
    let (pins, _) = resolve_sheet_pins(db, &state.symbols).unwrap();
    extract_connectivity(db, &pins).unwrap()
}

fn rev(state: &WorkbenchState) -> String {
    state.db.revision_sha256().unwrap()
}

fn assert_history(state: &mut WorkbenchState, before: &str) {
    let after = rev(state);
    assert_ne!(before, after);
    assert!(state.undo().unwrap());
    assert_eq!(rev(state), before);
    assert!(state.redo().unwrap());
    assert_eq!(rev(state), after);
}

fn stress_history(state: &mut WorkbenchState, refdes: &str, key: &str, steps: usize) {
    let mut revisions = vec![rev(state)];
    for n in 1..=steps {
        state
            .edit_instance_param(refdes, key, &format!("{n}u"))
            .unwrap();
        revisions.push(rev(state));
    }
    assert!(state.tx_log.undo_depth() >= steps);
    for expected in revisions[..steps].iter().rev() {
        assert!(state.undo().unwrap());
        assert_eq!(&rev(state), expected);
    }
    assert_eq!(state.tx_log.redo_depth(), steps);
    for expected in &revisions[1..] {
        assert!(state.redo().unwrap());
        assert_eq!(&rev(state), expected);
    }
    assert!(!state.redo().unwrap());
}

#[test]
fn headless_ui_state_machine_200_step_stress_test() {
    use TransformD4::{R0, R90};
    let mut state = WorkbenchState::new(Default::default());
    assert!(!state.undo().unwrap());
    for query in ["nmos", "res", "ihp", "ihp nmos", "nm4t"] {
        let hits = state.fuzzy_search_symbols(query, 12);
        assert!(!hits.is_empty(), "{query}");
        assert_eq!(hits, state.fuzzy_search_symbols(query, 12));
        assert!(hits.windows(2).all(|p| p[0].score > p[1].score
            || (p[0].score == p[1].score && p[0].id < p[1].id)));
    }
    assert!(
        state.fuzzy_search_symbols("ihp nmos", 1)[0]
            .id
            .starts_with("ihp:")
    );
    let res = &state.fuzzy_search_symbols("RES", 1)[0].id;
    assert_eq!(res, "analog_basic:res");
    assert_eq!(state.place_symbol(res, grid(-10, 0), R90).unwrap(), "R1");
    assert_eq!(state.place_symbol(res, grid(10, 0), R90).unwrap(), "R2");
    assert!(state.dirty && state.scene_dirty && state.needs_redraw());
    assert_eq!(
        state
            .add_manhattan_wire(
                PointI64::new(-74_000, 2_000),
                PointI64::new(77_000, -4_000),
                false
            )
            .unwrap(),
        1
    );
    let joined = connectivity(&state);
    let pin = |r: &str, p: &str| (r.to_owned(), p.to_owned());
    assert_eq!(
        joined.pin_to_net[&pin("R1", "N")],
        joined.pin_to_net[&pin("R2", "P")]
    );
    let original = rev(&state);
    assert_eq!(
        state
            .place_symbol(res, PointI64::new(-2100, 3200), R90)
            .unwrap(),
        "R3"
    );
    assert_history(&mut state, &original);
    assert_eq!(state.db.wires.len(), 2);
    let id = state.db.find_instance("R3").unwrap();
    let middle = state.db.instances.get(id).unwrap();
    assert_eq!(middle.params["r"], "1k");
    assert_eq!(middle.origin, PointI64::ZERO);
    let before = connectivity(&state).pin_to_net;
    assert_eq!(before[&pin("R1", "N")], before[&pin("R3", "P")]);
    assert_eq!(before[&pin("R2", "P")], before[&pin("R3", "N")]);
    assert_ne!(before[&pin("R3", "P")], before[&pin("R3", "N")]);
    let spliced = rev(&state);
    state
        .move_instance_rubber_band("R3", PointI64::new(2200, 49_000))
        .unwrap();
    assert_eq!(state.db.instances.get(id).unwrap().origin, grid(0, 5));
    assert_eq!(connectivity(&state).pin_to_net, before);
    assert!(
        state
            .db
            .wires
            .iter()
            .all(|(_, w)| w.p0.x == w.p1.x || w.p0.y == w.p1.y)
    );
    assert_history(&mut state, &spliced);
    assert_eq!(connectivity(&state).pin_to_net, before);

    state.edit_instance_param("R3", "r", "2k").unwrap();
    assert!(
        state
            .tuner
            .params
            .iter()
            .any(|p| p.key == "R3.r" && p.current == 2000.0)
    );
    assert_eq!(
        state.map_key("Space", false, false),
        Some(KeymapAction::FlipWireElbow)
    );
    assert_eq!(
        state
            .add_manhattan_wire(grid(0, 20), grid(10, 20), false)
            .unwrap(),
        1
    );
    let base = rev(&state);
    assert_eq!(
        state
            .add_manhattan_wire(grid(5, 20), grid(12, 27), true)
            .unwrap(),
        2
    );
    assert!(
        state
            .db
            .junctions
            .iter()
            .any(|(_, j)| j.explicit && j.pos == grid(5, 20))
    );
    assert!(
        state
            .db
            .wires
            .iter()
            .any(|(_, w)| w.p0 == grid(5, 20) && w.p1 == grid(5, 27))
    );
    assert!(
        connectivity(&state)
            .nets
            .values()
            .any(|net| net.wire_indices.len() == 3)
    );
    assert_history(&mut state, &base);
    assert_eq!(
        state
            .add_manhattan_wire(grid(-10, 30), grid(-2, 33), false)
            .unwrap(),
        2
    );
    assert!(
        state
            .db
            .wires
            .iter()
            .any(|(_, w)| w.p0 == grid(-10, 30) && w.p1 == grid(-2, 30))
    );
    let pristine = rev(&state);
    assert!(state.edit_instance_param("R3", "", "2k").is_err());
    assert!(
        state
            .move_instance_rubber_band("missing", grid(0, 1))
            .is_err()
    );
    assert!(
        state
            .place_symbol("bad:symbol", PointI64::ZERO, R0)
            .is_err()
    );
    assert_eq!(rev(&state), pristine);
    stress_history(&mut state, "R3", "r", 200);

    let errors = state.run_incremental_erc();
    assert!(errors > 0);
    assert_eq!(
        errors,
        state
            .erc_diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count()
    );
    let index = state
        .erc_diagnostics
        .iter()
        .position(|d| d.refdes.is_some() && d.location.is_some())
        .unwrap();
    let diag = state.erc_diagnostics[index].clone();
    let pos = diag.location.unwrap();
    state.clear_redraw_flag();
    state.focus_diagnostic(index, 800.0, 600.0);
    assert_eq!(state.selected_refdes, diag.refdes);
    assert_eq!(
        state.camera.screen_to_world(400.0, 300.0, 800.0, 600.0),
        pos
    );
    assert!(state.redraw_needed);
    state.rebuild_display_list_if_dirty().unwrap();
    assert!(!state.scene_dirty);
    state
        .load_file(&fixture("canonical/ring_osc.rschem"))
        .unwrap();
    assert_eq!(state.tx_log.undo_depth(), 0);
    assert!(!state.dirty && state.scene_dirty && state.redraw_needed);
    let root = rev(&state);
    state.drill_down("X1").unwrap();
    assert_eq!(state.breadcrumb_path(), ["ring_osc", "inv"]);
    assert_eq!(state.active_sheet().name, "inv");
    assert!(state.selected_refdes.is_none());
    assert!(state.drill_down("MN").is_err());
    stress_history(&mut state, "MN", "w", 256);
    let changed = rev(&state);
    assert!(state.pop_hierarchy());
    assert!(!state.pop_hierarchy());
    assert_eq!(state.active_sheet().name, "ring_osc");
    for _ in 0..256 {
        assert!(state.undo().unwrap());
    }
    assert_eq!(rev(&state), root);
    assert!(!state.dirty);
    for _ in 0..256 {
        assert!(state.redo().unwrap());
    }
    assert_eq!(rev(&state), changed);
    state.drill_down("X1").unwrap();
    let mn = state.active_sheet().find_instance("MN").unwrap();
    assert_eq!(
        state.active_sheet().instances.get(mn).unwrap().params["w"],
        "256u"
    );
    state.pop_hierarchy();
    let start = Instant::now();
    for _ in 0..50 {
        state.run_incremental_erc();
    }
    let per_check = start.elapsed() / 50;
    eprintln!("ring_osc active sheet ERC: {per_check:.3?} per check");
    if !cfg!(debug_assertions) {
        assert!(per_check < Duration::from_millis(2));
    }
}

#[test]
fn keymap_profiles_and_undoable_selection_tools() {
    use KeymapAction::*;
    let mut state = WorkbenchState::new(Default::default());
    for (key, cmd, shift, action) in [
        ("Escape", false, false, ToolSelect),
        ("W", false, false, ToolWire),
        ("a", false, false, QuickPlace),
        ("K", true, false, QuickPlace),
        ("m", false, false, ToolMove),
        ("r", false, false, RotateCcw),
        ("f", false, false, FlipHorizontal),
        (" ", false, false, FlipWireElbow),
        ("Z", true, false, Undo),
        ("Z", true, true, Redo),
        ("e", false, false, DrillDown),
        ("E", false, true, PopHierarchy),
        ("0", false, false, FitView),
        ("0", true, false, FitView),
        ("F5", false, false, RunSim),
        ("F7", false, false, RunErc),
        ("Delete", false, false, DeleteSelection),
        ("Backspace", false, false, DeleteSelection),
    ] {
        assert_eq!(state.map_key(key, cmd, shift), Some(action), "{key}");
    }
    assert_eq!(state.map_key("a", true, false), None);
    state.keymap = KeymapProfile::XschemVirtuoso;
    for (key, cmd, shift, action) in [
        ("w", false, false, ToolWire),
        ("i", false, true, QuickPlace),
        ("i", false, false, QuickPlace),
        ("m", false, false, ToolMove),
        ("r", false, true, RotateCcw),
        ("f", false, true, FlipHorizontal),
        ("Space", false, false, FlipWireElbow),
        ("u", false, false, Undo),
        ("u", false, true, Redo),
        ("e", false, false, DrillDown),
        ("e", true, false, PopHierarchy),
        ("e", false, true, PopHierarchy),
        ("f", false, false, FitView),
        ("Delete", false, false, DeleteSelection),
    ] {
        assert_eq!(state.map_key(key, cmd, shift), Some(action), "{key}");
    }
    let name = state
        .place_symbol("analog_basic:nmos_4t", grid(-8, 3), TransformD4::R0)
        .unwrap();
    assert_eq!(name, "M1");
    state.selected_refdes = Some(name);
    let baseline = rev(&state);
    state.rotate_selected().unwrap();
    assert_history(&mut state, &baseline);
    let rotated = rev(&state);
    state.flip_selected().unwrap();
    assert_history(&mut state, &rotated);
    let flipped = rev(&state);
    state.delete_selected().unwrap();
    assert!(state.db.instances.is_empty());
    assert_history(&mut state, &flipped);
    assert!(state.undo().unwrap());
    state.run_auto_layout().unwrap();
    assert!(!state.tx_log.can_redo());
    assert_history(&mut state, &flipped);
}

#[test]
fn cross_probe_focus_roundtrip_and_overlays() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("focus.json");
    let focus = CrossProbeFocus {
        bbox_dbu: Some([-120_000, -10_000, 80_000, 130_000]),
        layers: vec!["68/20".into(), "70/20".into()],
        highlights: vec![CrossProbeHighlight {
            bbox_dbu: [10_000, 0, 40_000, 10_000],
            label: "NET: out".into(),
            color: Some("#20AA90".into()),
        }],
        message: Some("Probe out".into()),
    };
    save_cross_probe_focus(&path, &focus).unwrap();
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        raw,
        serde_json::json!({
            "bbox_dbu": [-120000,-10000,80000,130000], "layers": ["68/20","70/20"],
            "highlights": [{"bbox_dbu":[10000,0,40000,10000], "label":"NET: out","color":"#20AA90"}],
            "message": "Probe out"
        })
    );
    assert_eq!(load_cross_probe_focus(&path).unwrap(), focus);
    let mut state = WorkbenchState::new(Default::default());
    state.clear_redraw_flag();
    state.apply_cross_probe_focus(focus.clone(), 1000.0, 700.0);
    assert_eq!(state.focus_state, Some(focus));
    assert_eq!(state.camera.center_x_mgu, -20_000.0);
    assert_eq!(state.camera.center_y_mgu, 60_000.0);
    assert!((state.camera.px_per_mgu - 0.0035).abs() < 1e-12);
    assert!(state.redraw_needed);
    fs::write(&path, r#"{"highlights":[{"bbox_dbu":[1,2,3,4]}]}"#).unwrap();
    let partial = load_cross_probe_focus(&path).unwrap();
    assert_eq!(partial.highlights[0].color, None);
    assert!(partial.layers.is_empty());
    fs::write(&path, "{").unwrap();
    assert!(load_cross_probe_focus(&path).is_err());

    state
        .place_symbol("analog_basic:nmos_4t", grid(1, 2), TransformD4::R0)
        .unwrap();
    assert!(!state.erc_diagnostics.is_empty());
    state.op_nodes.insert("out".into(), 1.2);
    state.op_nodes.insert("bias".into(), 0.612);
    let mut metrics = OpDeviceMetrics {
        refdes: "M1".into(),
        v_d: None,
        v_s: None,
        v_g: None,
        v_ds: None,
        v_gs: Some(0.52),
        i_d: Some(120e-6),
        gm: None,
        gm_over_id: None,
        region: Some("saturation".into()),
    };
    state.op_devices.insert("M1".into(), metrics.clone());
    metrics.refdes = "M2".into();
    metrics.region = Some("cutoff".into());
    state.op_devices.insert("M2".into(), metrics);
    state.adjoint_gradients.push(DcAdjointEntry {
        device: "M1".into(),
        param: "w".into(),
        gradient: 1420.0,
    });
    state.show_adjoint_overlay = true;
    let data = state.build_overlay_data();
    assert_eq!(data.node_voltages["out"], "1.20 V");
    assert_eq!(data.node_voltages["bias"], "612 mV");
    assert_eq!(data.device_ops["M1"].summary, "Vgs=0.52V Id=120µA SAT");
    assert!(!data.device_ops["M1"].warning);
    assert!(data.device_ops["M2"].warning);
    assert_eq!(data.adjoint_badges["M1"], "∂V/∂w = +1.42e3");
    assert!(!data.erc_markers.is_empty());
    assert_eq!(
        data.erc_markers.len(),
        state
            .erc_diagnostics
            .iter()
            .filter(|d| d.location.is_some())
            .count()
    );
    state.show_op_overlay = false;
    state.show_adjoint_overlay = false;
    let hidden = state.build_overlay_data();
    assert!(hidden.node_voltages.is_empty() && hidden.device_ops.is_empty());
    assert!(hidden.adjoint_badges.is_empty());
    assert_eq!(hidden.erc_markers, data.erc_markers);
    state.erc_diagnostics[0].location = None;
    state.erc_diagnostics[0].refdes = Some("M1".into());
    state.focus_diagnostic(0, 800.0, 600.0);
    assert_eq!(
        state.camera.screen_to_world(400.0, 300.0, 800.0, 600.0),
        grid(1, 2)
    );
}

#[test]
fn file_import_save_and_nested_transactions() {
    let temp = tempfile::tempdir().unwrap();
    let mut state = WorkbenchState::new(Default::default());
    for name in ["xschem_compat/rc_lowpass.sch", "qucs_compat/rc_lowpass.sch"] {
        state.load_file(&fixture(name)).unwrap();
        assert!(!state.db.wires.is_empty() && !state.db.instances.is_empty());
        assert!(!state.tx_log.can_undo());
    }
    for extension in ["sp", "cir", "cdl"] {
        let path = temp.path().join(format!("divider.{extension}"));
        fs::write(&path, DIVIDER).unwrap();
        state.load_file(&path).unwrap();
        assert_eq!(state.db.instances.len(), 3);
        assert!(
            state
                .db
                .instances
                .iter()
                .any(|(_, i)| i.origin != PointI64::ZERO)
        );
        assert!(!state.db.wires.is_empty());
        assert!(state.tuner.params.iter().any(|p| p.key == "R2.r"));
        assert_eq!(fs::read_to_string(path).unwrap(), DIVIDER);
    }
    state.edit_instance_param("R2", "r", "4k").unwrap();
    let current = rev(&state);
    let damaged = temp.path().join("bad.sch");
    fs::write(&damaged, "unknown header").unwrap();
    assert!(state.load_file(&damaged).is_err());
    assert!(state.save_file(temp.path()).is_err());
    assert_eq!(rev(&state), current);
    assert!(state.dirty && state.tx_log.can_undo());
    let saved = temp.path().join("saved").join("divider.rschem");
    state.save_file(&saved).unwrap();
    assert!(!state.dirty);
    assert_eq!(state.current_file.as_ref(), Some(&saved));
    let bytes = fs::read_to_string(&saved).unwrap();
    assert_eq!(bytes, state.db.to_canonical_json().unwrap());
    state.save_file(&saved).unwrap();
    assert_eq!(fs::read_to_string(&saved).unwrap(), bytes);
    state.load_file(&saved).unwrap();
    assert_eq!(rev(&state), current);
    assert!(!state.tx_log.can_undo());

    // Add a second level using the explicit subsheet field, distinct from
    // ring_osc's sheet:inv convention. Keep the fixture on disk untouched.
    state
        .load_file(&fixture("canonical/ring_osc.rschem"))
        .unwrap();
    let mut block = state
        .db
        .instances
        .get(state.db.find_instance("X1").unwrap())
        .unwrap()
        .clone();
    block.refdes = "Xchild".into();
    block.subsheet = Some("leaf".into());
    block.symbol = "custom:block".into();
    block.pin_nets.clear();
    state.drill_down("X1").unwrap();
    state
        .active_sheet_mut()
        .subsheets
        .insert("leaf".into(), SchematicDb::new("leaf", None));
    state.active_sheet_mut().add_instance(block).unwrap();
    state.drill_down("Xchild").unwrap();
    assert_eq!(state.breadcrumb_path(), ["ring_osc", "inv", "leaf"]);
    let parent = rev(&state);
    state
        .place_symbol("analog_basic:res", grid(0, 0), TransformD4::R0)
        .unwrap();
    assert_eq!(state.active_sheet().instances.len(), 1);
    let child = rev(&state);
    state.pop_hierarchy();
    state.edit_instance_param("MN", "w", "10u").unwrap();
    let edited = rev(&state);
    state.pop_hierarchy();
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), child);
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), parent);
    assert!(state.redo().unwrap());
    assert!(state.redo().unwrap());
    assert_eq!(rev(&state), edited);
    state.drill_down("X1").unwrap();
    state.drill_down("Xchild").unwrap();
    state.load_file(&saved).unwrap();
    assert!(state.hierarchy_stack.is_empty() && !state.tx_log.can_undo());
}

#[test]
fn tuner_failure_and_retrigger_do_not_publish_stale_results() {
    let db = SchematicDb::new("empty", None);
    let symbols = SymbolLibrary::builtin();
    let mut tuner = TunerSession::new();
    assert!(tuner.run_sync_step(&db, &symbols).is_err());
    assert_eq!(tuner.status, TunerStatus::Error);
    let (wake, wakes) = mpsc::channel();
    for index in 0..8 {
        let sender = wake.clone();
        tuner.trigger_async_run(
            &db,
            &symbols,
            Some(Box::new(move || {
                let _ = sender.send(index);
            })),
        );
    }
    assert_eq!(wakes.recv_timeout(Duration::from_secs(2)).unwrap(), 7);
    assert!(tuner.poll_result().is_none());
    assert_eq!(tuner.status, TunerStatus::Error);
    assert!(
        tuner
            .last_error
            .as_ref()
            .unwrap()
            .contains("no enabled analyses")
    );
    assert!(tuner.latest.is_none());
}

#[test]
fn pin_collisions_and_crossings_preserve_independent_nets() {
    let mut state = WorkbenchState::new(Default::default());
    for x in [-10, 10] {
        state
            .place_symbol("analog_basic:res", grid(x, 0), TransformD4::R0)
            .unwrap();
    }
    let initial = rev(&state);
    // QA P2-2: a never-connected (open) pin may now be dropped onto another
    // terminal; the move is a normal undoable edit. Previously-connected pins
    // stay protected (see `rubber_band_protects_connected_pins` in qa_gui.rs).
    state.move_instance_rubber_band("R1", grid(20, 4)).unwrap();
    assert_ne!(rev(&state), initial);
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), initial);
    assert_eq!(state.tx_log.undo_depth(), 2);

    state
        .add_manhattan_wire(grid(-5, 0), grid(5, 0), false)
        .unwrap();
    state
        .add_manhattan_wire(grid(0, -5), grid(0, 5), false)
        .unwrap();
    assert!(state.db.junctions.is_empty());
    assert_eq!(
        connectivity(&state)
            .nets
            .values()
            .filter(|n| !n.wire_indices.is_empty())
            .count(),
        2
    );
    // Draw the branch first, then complete a T in the opposite drawing order.
    state
        .add_manhattan_wire(grid(-2, 10), grid(2, 10), false)
        .unwrap();
    state
        .add_manhattan_wire(grid(2, 8), grid(2, 12), false)
        .unwrap();
    assert_eq!(state.db.junctions.len(), 1);
    let dot = state.db.junctions.iter().next().unwrap().1;
    assert_eq!(dot.pos, grid(2, 10));
    assert!(dot.explicit);
    let depth = state.tx_log.undo_depth();
    assert_eq!(
        state
            .add_manhattan_wire(grid(0, 0), PointI64::new(110, 230), true)
            .unwrap(),
        0
    );
    assert_eq!(state.tx_log.undo_depth(), depth);
}

#[test]
fn tuner_applies_sheet_overrides_without_replacing_expressions() {
    let deck = DIVIDER.replace("DC 2", "DC {VBIAS}");
    let db = import_spice_str(&deck, "parameterized", &ResourceLimits::default())
        .unwrap()
        .db;
    let mut tuner = TunerSession::new();
    tuner.populate_from_sheet(&db);
    assert!(tuner.params.iter().all(|p| p.key != "V1.dc"));
    assert!(tuner.set_param_value("VBIAS", 1.8));
    let snapshot = tuner.run_sync_step(&db, &SymbolLibrary::builtin()).unwrap();
    assert!((snapshot.op_nodes["out"] - 0.9).abs() < 1e-6);
    assert_eq!(db.params["VBIAS"], "2");
    assert_eq!(
        db.instances
            .get(db.find_instance("V1").unwrap())
            .unwrap()
            .params["dc"],
        "{VBIAS}"
    );
}
