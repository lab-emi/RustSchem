// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Headless regressions for the desktop-GUI findings of the RustSchem UX QA report
//! (P0-2, P0-3, P1-4, P1-5, P2-2, P2-3, P2-4, P2-6): no window or GPU required.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers};
use rustschem_app::jobs::{JobKind, JobOutcome};
use rustschem_app::panels::{
    ConsoleLevel, EMPTY_SHEET_HINT, HostAction, SIM_RUNNING_BANNER, ViewportBridge, adjoint_target,
    apply_job_outcome, console_line_level, count_badge_fill, dispatch_action, poll_background,
    run_adjoint, run_lvs_overlay,
};
use rustschem_app::plot_panel::{PlotView, pan_range, zoom_range};
use rustschem_app::runner::{collect_painted_text, dock_with_active_tab, drive_headless_frames};
use rustschem_app::{
    ConnectorSymbol, DockTab, KeymapAction, KeymapProfile, PlotPanelState, ToolMode,
    TunerResultSnapshot, TunerSession, WorkbenchState, format_si, format_si_unit, parse_si_input,
    spice_literal,
};
use rustschem_core::{
    ConnectivityGraph, LabelKind, PinDirection, PointI64, SchematicDb, TransformD4,
    extract_connectivity,
};
use rustschem_layout::resolve_sheet_pins;
use rustschem_render::PlotKind;

const DIVIDER: &str =
    "* DC divider\n.param VBIAS=2\nV1 in 0 DC 2\nR1 in out 1k\nR2 out 0 1k\n.op\n.end\n";

fn grid(x: i64, y: i64) -> PointI64 {
    PointI64::from_grid(x, y).unwrap()
}

fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(relative)
}

fn rev(state: &WorkbenchState) -> String {
    state.db.revision_sha256().unwrap()
}

fn connectivity(state: &WorkbenchState) -> ConnectivityGraph {
    let db = state.active_sheet();
    let (pins, _) = resolve_sheet_pins(db, &state.symbols).unwrap();
    extract_connectivity(db, &pins).unwrap()
}

fn pin_pos(state: &WorkbenchState, refdes: &str, pin: &str) -> PointI64 {
    let sheet = state.active_sheet();
    let inst = sheet
        .instances
        .get(sheet.find_instance(refdes).unwrap())
        .unwrap();
    state
        .symbols
        .instance_pins_world(sheet, inst)
        .unwrap()
        .into_iter()
        .find(|(name, _, _)| name == pin)
        .map(|(_, pos, _)| pos)
        .unwrap()
}

fn net_of(state: &WorkbenchState, refdes: &str, pin: &str) -> String {
    connectivity(state).pin_to_net[&(refdes.to_owned(), pin.to_owned())].clone()
}

fn load_divider(state: &mut WorkbenchState, deck: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("divider.sp");
    fs::write(&path, deck).unwrap();
    state.load_file(&path).unwrap();
    dir
}

fn key(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn frame_text(
    state: &mut WorkbenchState,
    bridge: &mut ViewportBridge,
    tab: DockTab,
    events: &[Event],
) -> String {
    let mut dock = dock_with_active_tab(tab);
    let (output, _) = drive_headless_frames(state, &mut dock, bridge, events, 3);
    collect_painted_text(&output.shapes)
}

/// Poll the background tuner like the event loop does, until something arrives.
fn wait_background(state: &mut WorkbenchState, bridge: &mut ViewportBridge) -> bool {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        if poll_background(state, bridge) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

// ---- P0-3: first-class labels and ports ---------------------------------------------------

#[test]
fn label_and_port_tools_place_real_undoable_records() {
    let mut state = WorkbenchState::new(Default::default());
    assert_eq!(
        state.map_key("l", false, false),
        Some(KeymapAction::ToolLabel)
    );
    assert_eq!(
        state.map_key("P", false, false),
        Some(KeymapAction::ToolPort)
    );
    state
        .place_symbol("analog_basic:res", grid(0, 0), TransformD4::R0)
        .unwrap();
    let p = pin_pos(&state, "R1", "P");
    let n = pin_pos(&state, "R1", "N");

    state.begin_label_tool();
    assert!(
        matches!(&state.tool, ToolMode::Label { name, kind: LabelKind::Local } if name == "net1")
    );
    let before = rev(&state);
    // A click a little off the pin snaps onto it, so the label names R1.P's net.
    let near = PointI64::new(p.x + 300, p.y - 200);
    assert_eq!(
        state.place_label("vout", near, LabelKind::Local).unwrap(),
        "vout"
    );
    assert_eq!(state.db.labels.len(), 1);
    assert_eq!(state.db.labels.iter().next().unwrap().1.pos, p);
    let graph = connectivity(&state);
    let net = &graph.nets[&net_of(&state, "R1", "P")];
    assert!(net.explicit_names.iter().any(|n| n == "vout"), "{net:?}");
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), before);
    assert!(state.db.labels.is_empty());
    assert!(state.redo().unwrap());
    assert_eq!(state.db.labels.len(), 1);

    state.begin_port_tool();
    assert!(
        matches!(&state.tool, ToolMode::Port { name, direction: PinDirection::Input } if name == "in1")
    );
    state.place_port("in1", PinDirection::Input, n).unwrap();
    assert!(
        state
            .place_port("in1", PinDirection::Output, grid(30, 30))
            .is_err(),
        "duplicate port names are rejected"
    );
    let port = state.db.ports.iter().next().unwrap().1;
    assert_eq!(
        (port.name.as_str(), port.direction, port.pos),
        ("in1", PinDirection::Input, n)
    );
    assert!(graph_has_port(&state, "R1", "N", "in1"));
    assert!(
        state
            .place_label("  ", grid(5, 5), LabelKind::Local)
            .is_err()
    );
    assert!(
        state
            .place_label("a b", grid(5, 5), LabelKind::Local)
            .is_err()
    );

    // The tool advances numbered names so repeated clicks never collide.
    state.tool = ToolMode::Port {
        name: "in1".into(),
        direction: PinDirection::Input,
    };
    state.advance_connector_tool_name();
    assert!(matches!(&state.tool, ToolMode::Port { name, .. } if name == "in2"));
    state.tool = ToolMode::Label {
        name: "vout".into(),
        kind: LabelKind::Local,
    };
    state.advance_connector_tool_name();
    assert!(
        matches!(&state.tool, ToolMode::Label { name, .. } if name == "vout"),
        "hand-typed unnumbered label names are kept so they can join nets"
    );
}

fn graph_has_port(state: &WorkbenchState, refdes: &str, pin: &str, port: &str) -> bool {
    let graph = connectivity(state);
    graph.nets[&net_of(state, refdes, pin)]
        .port_names
        .iter()
        .any(|p| p == port)
}

#[test]
fn connector_symbols_from_palette_become_labels_and_ports() {
    let mut state = WorkbenchState::new(Default::default());
    for (id, expected) in [
        (
            "analog_basic:net_label",
            Some(ConnectorSymbol::Label(LabelKind::Local)),
        ),
        (
            "analog_basic:port_in",
            Some(ConnectorSymbol::Port(PinDirection::Input)),
        ),
        (
            "analog_basic:port_out",
            Some(ConnectorSymbol::Port(PinDirection::Output)),
        ),
        (
            "analog_basic:port_inout",
            Some(ConnectorSymbol::Port(PinDirection::InOut)),
        ),
        (
            "analog_basic:port_bidir",
            Some(ConnectorSymbol::Port(PinDirection::InOut)),
        ),
        ("analog_basic:res", None),
    ] {
        assert_eq!(ConnectorSymbol::classify(id), expected, "{id}");
    }
    assert!(matches!(
        state.tool_for_symbol("analog_basic:port_out"),
        ToolMode::Port {
            direction: PinDirection::Output,
            ..
        }
    ));
    assert!(matches!(
        state.tool_for_symbol("analog_basic:res"),
        ToolMode::Place { .. }
    ));

    // Quick Place / palette drops go through place_symbol.
    let label = state
        .place_symbol("analog_basic:net_label", grid(2, 2), TransformD4::R0)
        .unwrap();
    let port = state
        .place_symbol("analog_basic:port_out", grid(6, 2), TransformD4::R0)
        .unwrap();
    assert_eq!((label.as_str(), port.as_str()), ("net1", "out1"));
    assert!(state.db.instances.is_empty(), "no #LBL / #PORT instances");
    assert_eq!(state.db.labels.len(), 1);
    assert_eq!(
        state.db.ports.iter().next().unwrap().1.direction,
        PinDirection::Output
    );
    assert_eq!(state.default_label_name(), "net2");

    // The Symbols palette enters the Label tool and focuses its name editor.
    let mut bridge = ViewportBridge::default();
    dispatch_action(&mut state, &mut bridge, KeymapAction::ToolLabel);
    assert!(matches!(state.tool, ToolMode::Label { .. }));
    assert!(bridge.focus_connector_name);
    let text = frame_text(&mut state, &mut bridge, DockTab::Canvas, &[]);
    assert!(text.contains("Net label"), "name popover not painted");
    assert!(!bridge.focus_connector_name);
}

// ---- P0-2: Run Sim -> status, Console, Plot ------------------------------------------------

#[test]
fn run_sim_hands_dataset_to_plot_and_clears_running_banner() {
    let mut state = WorkbenchState::new(Default::default());
    let _dir = load_divider(&mut state, DIVIDER);
    let mut bridge = ViewportBridge::default();
    bridge.plot_panel.last_error = Some("stale".into());
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&wakes);
    bridge.wakeup = Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    dispatch_action(&mut state, &mut bridge, KeymapAction::RunSim);
    assert_eq!(state.status_banner, SIM_RUNNING_BANNER);
    assert!(
        wait_background(&mut state, &mut bridge),
        "no simulation result"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert!(
        state.status_banner.starts_with("Simulation finished"),
        "{}",
        state.status_banner
    );
    assert!(
        (state.op_nodes["out"] - 1.0).abs() < 1e-6,
        "{:?}",
        state.op_nodes
    );
    let dataset = state.last_dataset.as_ref().expect("dataset handed to Plot");
    assert!(!dataset.plots.is_empty());
    assert!(bridge.plot_panel.last_error.is_none());
    assert_eq!(state.tuner.runs_completed, 1);
    assert!(state.tuner.latest.as_ref().unwrap().dataset.is_none());
    assert!(
        state
            .console_lines
            .iter()
            .any(|l| l.starts_with("[sim] RustSpice run #1 done"))
    );
    let text = frame_text(&mut state, &mut bridge, DockTab::Tuner, &[]);
    assert!(text.contains("run #1"), "1-based run counter");
}

#[test]
fn run_sim_failure_and_cancellation_reach_status_bar_and_console() {
    let mut state = WorkbenchState::new(Default::default());
    let _dir = load_divider(&mut state, &DIVIDER.replace(".op\n", ""));
    let mut bridge = ViewportBridge::default();
    let text = frame_text(&mut state, &mut bridge, DockTab::Tuner, &[]);
    assert!(
        !text.contains("run #0"),
        "no run counter before the first run"
    );

    dispatch_action(&mut state, &mut bridge, KeymapAction::RunSim);
    assert!(wait_background(&mut state, &mut bridge));
    assert!(
        state.status_banner.starts_with("Simulation failed:")
            && state.status_banner.contains("no enabled analyses"),
        "{}",
        state.status_banner
    );
    let error_line = state
        .console_lines
        .iter()
        .find(|l| l.starts_with("[sim] error:"))
        .expect("console error line");
    assert_eq!(console_line_level(error_line), ConsoleLevel::Error);

    // A run superseded by an edit never leaves the banner stuck at "running".
    let _dir2 = load_divider(&mut state, DIVIDER);
    dispatch_action(&mut state, &mut bridge, KeymapAction::RunSim);
    assert_eq!(state.status_banner, SIM_RUNNING_BANNER);
    state.edit_instance_param("R2", "r", "2k").unwrap();
    assert!(poll_background(&mut state, &mut bridge));
    assert_ne!(state.status_banner, SIM_RUNNING_BANNER);
    assert!(
        state.status_banner.contains("cancelled"),
        "{}",
        state.status_banner
    );
}

// ---- P1-5: tuner formatting, units, Apply to Sheet -----------------------------------------

#[test]
fn si_formatting_and_tuner_units() {
    assert_eq!(format_si(5e-13), "500 f");
    assert_eq!(format_si(2e-5), "20.0 \u{b5}");
    assert_eq!(format_si(1000.0), "1.00 k");
    assert_eq!(format_si_unit(5e-13, "F"), "500 fF");
    assert_eq!(format_si_unit(1.8, "V"), "1.80 V");
    assert_eq!(parse_si_input("500 fF"), Some(5e-13));
    assert_eq!(parse_si_input("20.0 \u{b5}A"), Some(2e-5));
    assert_eq!(spice_literal(2e-5), "20u");

    let mut db = SchematicDb::new("lna", None);
    for (k, v) in [
        ("L_g", "1n"),
        ("L_d", "500p"),
        ("Ibias", "100u"),
        ("W1", "2u"),
    ] {
        db.params.insert(k.into(), v.into());
    }
    let mut tuner = TunerSession::new();
    tuner.populate_from_sheet(&db);
    let spec = |key: &str| tuner.params.iter().find(|p| p.key == key).unwrap().clone();
    assert_eq!(spec("L_g").unit, "H");
    assert_eq!(spec("L_d").unit, "H");
    assert_eq!(spec("W1").unit, "m");
    assert_eq!(spec("Ibias").unit, "A");
    assert!(spec("Ibias").log_scale, "current sliders are logarithmic");
}

#[test]
fn tuner_apply_to_sheet_is_one_undoable_edit() {
    let mut state = WorkbenchState::new(Default::default());
    let _dir = load_divider(&mut state, &DIVIDER.replace("DC 2", "DC {VBIAS}"));
    assert!(state.tuner.set_param_value("R2.r", 2000.0));
    // Pretend the latest run was at exactly these values: results must survive.
    state.tuner.latest = Some(TunerResultSnapshot {
        generation: state.tuner.generation,
        ..Default::default()
    });
    state.op_nodes.insert("out".into(), 1.333);
    let before = rev(&state);
    assert_eq!(state.apply_tuner_to_sheet().unwrap(), 1);
    let r2 = |s: &WorkbenchState| {
        s.db.instances
            .get(s.db.find_instance("R2").unwrap())
            .unwrap()
            .params["r"]
            .clone()
    };
    let v1_dc = |s: &WorkbenchState| {
        s.db.instances
            .get(s.db.find_instance("V1").unwrap())
            .unwrap()
            .params["dc"]
            .clone()
    };
    assert_eq!(r2(&state), "2k");
    assert_eq!(
        v1_dc(&state),
        "{VBIAS}",
        "expressions are never overwritten"
    );
    assert_eq!(state.db.params["VBIAS"], "2");
    assert_eq!(state.op_nodes.get("out"), Some(&1.333));
    assert!(state.dirty);
    assert_eq!(state.apply_tuner_to_sheet().unwrap(), 0, "already applied");
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), before);
    assert_eq!(r2(&state), "1k");
    assert!(state.redo().unwrap());
    assert_eq!(r2(&state), "2k");
}

// ---- P1-5: plot zoom / pan / selector ------------------------------------------------------

#[test]
fn plot_view_math_and_panel_state() {
    let zoomed = zoom_range((0.0, 100.0), 0.5, 4.0);
    assert_eq!(zoomed, (37.5, 62.5));
    let anchored = zoom_range((0.0, 100.0), 0.1, 2.0);
    assert!((anchored.0 - 5.0).abs() < 1e-12 && (anchored.1 - 55.0).abs() < 1e-12);
    assert_eq!(pan_range((10.0, 20.0), -0.5), (15.0, 25.0));

    let mut plot = PlotPanelState::default();
    assert!(plot.supports_cursors() && plot.supports_zoom());
    for (kind, cursors, zoom) in [
        (PlotKind::Bode, false, true),
        (PlotKind::Fft, false, true),
        (PlotKind::Smith, false, false),
        (PlotKind::Eye, false, false),
        (PlotKind::Histogram, false, false),
        (PlotKind::Sweep, true, true),
    ] {
        plot.active_kind = kind;
        assert_eq!(
            (plot.supports_cursors(), plot.supports_zoom()),
            (cursors, zoom),
            "{kind:?}"
        );
    }
    plot.selected_plot = Some(2);
    assert_eq!(plot.plot_request(640, 360).plot, Some(2));
    plot.view = PlotView {
        x: Some((1.0, 2.0)),
        y: Some((0.0, 1.0)),
        log_x: false,
    };
    assert!(!plot.view.is_reset());
    plot.on_dataset_replaced();
    assert!(plot.view.is_reset());
    assert_eq!(plot.selected_plot, None);
}

// ---- P1-4: keymap-derived hints and Cmd+E ---------------------------------------------------

#[test]
fn shortcut_hints_follow_the_active_keymap() {
    let cmd = if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Ctrl"
    };
    let mut state = WorkbenchState::new(Default::default());
    for (action, hint) in [
        (KeymapAction::FitView, "0".to_owned()),
        (KeymapAction::PopHierarchy, "Shift+E".to_owned()),
        (KeymapAction::DrillDown, "E".to_owned()),
        (KeymapAction::QuickPlace, "A".to_owned()),
        (KeymapAction::ToolLabel, "L".to_owned()),
        (KeymapAction::ToolPort, "P".to_owned()),
        (KeymapAction::ToolSelect, "Esc".to_owned()),
        (KeymapAction::Undo, format!("{cmd}+Z")),
        (KeymapAction::DeleteSelection, "Del".to_owned()),
    ] {
        assert_eq!(state.shortcut_hint(action), Some(hint), "{action:?}");
    }
    assert_eq!(state.with_hint("Fit", KeymapAction::FitView), "Fit (0)");
    state.keymap = KeymapProfile::XschemVirtuoso;
    assert_eq!(state.with_hint("Fit", KeymapAction::FitView), "Fit (F)");
    assert_eq!(
        state.shortcut_hint(KeymapAction::QuickPlace).as_deref(),
        Some("I")
    );
    assert_eq!(
        state.shortcut_hint(KeymapAction::Undo).as_deref(),
        Some("U")
    );
    assert_eq!(
        state.shortcut_hint(KeymapAction::PopHierarchy).as_deref(),
        Some("Shift+E")
    );

    // Painted labels match the bindings.
    state
        .load_file(&fixture("canonical/ring_osc.rschem"))
        .unwrap();
    let mut bridge = ViewportBridge::default();
    let text = frame_text(&mut state, &mut bridge, DockTab::Hierarchy, &[]);
    assert!(
        text.contains("Fit (F)") && text.contains("Up (Shift+E)"),
        "{text}"
    );
    assert!(text.contains("Place (I)") && text.contains("Label (L)"));
    state.keymap = KeymapProfile::Modern;
    let text = frame_text(&mut state, &mut bridge, DockTab::Hierarchy, &[]);
    assert!(text.contains("Fit (0)") && !text.contains("Fit (F)"));
    assert!(!text.contains("Up (Esc)"));
}

#[test]
fn cmd_e_pops_hierarchy_in_xschem_and_exports_in_modern() {
    let mut state = WorkbenchState::new(Default::default());
    state
        .load_file(&fixture("canonical/ring_osc.rschem"))
        .unwrap();
    state.keymap = KeymapProfile::XschemVirtuoso;
    state.drill_down("X1").unwrap();
    assert_eq!(state.hierarchy_stack.len(), 1);
    let mut bridge = ViewportBridge::default();
    frame_text(
        &mut state,
        &mut bridge,
        DockTab::Canvas,
        &[key(Key::E, Modifiers::COMMAND)],
    );
    assert!(state.hierarchy_stack.is_empty(), "Cmd+E must pop in xschem");
    assert!(!bridge.pending_actions.contains(&HostAction::ExportDialog));
    frame_text(
        &mut state,
        &mut bridge,
        DockTab::Canvas,
        &[key(Key::E, Modifiers::COMMAND | Modifiers::SHIFT)],
    );
    assert!(bridge.take_actions().contains(&HostAction::ExportDialog));

    state.keymap = KeymapProfile::Modern;
    state.drill_down("X1").unwrap();
    frame_text(
        &mut state,
        &mut bridge,
        DockTab::Canvas,
        &[key(Key::E, Modifiers::COMMAND)],
    );
    assert_eq!(state.hierarchy_stack.len(), 1);
    assert!(bridge.take_actions().contains(&HostAction::ExportDialog));
}

// ---- P2-2: wires, rubber band, sheet params ---------------------------------------------

#[test]
fn single_wires_can_be_selected_and_deleted() {
    let mut state = WorkbenchState::new(Default::default());
    state
        .add_manhattan_wire(grid(-2, 10), grid(2, 10), false)
        .unwrap();
    state
        .add_manhattan_wire(grid(2, 8), grid(2, 12), false)
        .unwrap();
    assert_eq!(state.db.junctions.len(), 1);
    let before = rev(&state);
    let wires = state.db.wires.len();
    let seg = state
        .db
        .wires
        .iter()
        .map(|(_, w)| (w.p0, w.p1))
        .find(|(a, b)| *a == grid(-2, 10) || *b == grid(-2, 10))
        .unwrap();
    state.selected_wire = Some(seg);
    let mut bridge = ViewportBridge::default();
    dispatch_action(&mut state, &mut bridge, KeymapAction::DeleteSelection);
    assert_eq!(state.db.wires.len(), wires - 1);
    assert!(state.db.junctions.is_empty(), "orphaned T dot removed");
    assert!(state.selected_wire.is_none());
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), before);
    assert!(state.redo().unwrap());
    assert_eq!(state.db.wires.len(), wires - 1);
    assert!(state.delete_wire(grid(50, 50), grid(60, 50)).is_err());
}

#[test]
fn rubber_band_lets_open_pins_connect_and_protects_connected_pins() {
    let mut state = WorkbenchState::new(Default::default());
    for x in [-10, 10] {
        state
            .place_symbol("analog_basic:res", grid(x, 0), TransformD4::R0)
            .unwrap();
    }
    // Open R1.N dropped onto open R2.P: allowed, and the pins now share a net.
    let delta = |state: &WorkbenchState| {
        let (a, b) = (pin_pos(state, "R1", "N"), pin_pos(state, "R2", "P"));
        PointI64::new(b.x - a.x, b.y - a.y)
    };
    let d = delta(&state);
    state.move_instance_rubber_band("R1", d).unwrap();
    assert_eq!(net_of(&state, "R1", "N"), net_of(&state, "R2", "P"));
    assert!(state.undo().unwrap());
    assert_ne!(net_of(&state, "R1", "N"), net_of(&state, "R2", "P"));
}

#[test]
fn rubber_band_protects_connected_pins() {
    let mut state = WorkbenchState::new(Default::default());
    for x in [-10, 10] {
        state
            .place_symbol("analog_basic:res", grid(x, 0), TransformD4::R0)
            .unwrap();
    }
    // Wire every pin to its own stub so all four nets are "connected".
    for (refdes, pin) in [("R1", "P"), ("R1", "N"), ("R2", "P"), ("R2", "N")] {
        let p = pin_pos(&state, refdes, pin);
        state
            .add_manhattan_wire(p, PointI64::new(p.x - 4 * 10_000, p.y), false)
            .unwrap();
    }
    let before = rev(&state);
    let (a, b) = (pin_pos(&state, "R1", "N"), pin_pos(&state, "R2", "P"));
    let result = state.move_instance_rubber_band("R1", PointI64::new(b.x - a.x, b.y - a.y));
    assert!(
        result.is_err(),
        "two connected nets must not be shorted by a drag"
    );
    assert_eq!(rev(&state), before);
}

#[test]
fn sheet_params_are_editable_and_undoable() {
    let mut state = WorkbenchState::new(Default::default());
    let r0 = rev(&state);
    state.set_sheet_param("VDD", "1.8").unwrap();
    assert_eq!(state.db.params["VDD"], "1.8");
    assert!(state.tuner.params.iter().any(|p| p.key == "VDD"));
    state.set_sheet_param("VDD", "1.2").unwrap();
    state.rename_sheet_param("VDD", "VSUP", "1.2").unwrap();
    assert!(!state.db.params.contains_key("VDD"));
    assert_eq!(state.db.params["VSUP"], "1.2");
    state.remove_sheet_param("VSUP").unwrap();
    assert!(state.db.params.is_empty());
    for _ in 0..4 {
        assert!(state.undo().unwrap());
    }
    assert_eq!(rev(&state), r0);
    assert!(state.set_sheet_param("1bad", "1").is_err());
    assert!(state.set_sheet_param("ok", "  ").is_err());
    assert!(state.remove_sheet_param("missing").is_err());

    // The Inspector shows an editable table with the add row.
    state.set_sheet_param("VDD", "1.8").unwrap();
    let mut bridge = ViewportBridge::default();
    let text = frame_text(&mut state, &mut bridge, DockTab::Inspector, &[]);
    assert!(
        text.contains("+ Add parameter") && text.contains("1.8"),
        "{text}"
    );
    assert_eq!(
        bridge.sheet_param_buffers.get("VDD").map(String::as_str),
        Some("1.8")
    );
}

// ---- P2-3: console levels and badges ------------------------------------------------------

#[test]
fn console_levels_never_flag_zero_counts() {
    use ConsoleLevel::*;
    for (line, level) in [
        (
            "[file] opened rc.rschem (3 instances, 2 wires; ERC 0 errors, 0 warnings)",
            Info,
        ),
        ("[erc] 4 diagnostics (0 errors, 4 warnings)", Warning),
        ("[erc] 5 diagnostics (2 errors, 3 warnings)", Error),
        ("[erc] 1 diagnostics (1 error, 0 warnings)", Error),
        ("[sim] error: RustSpice run failed", Error),
        ("[file] open x.sch failed: bad header", Error),
        ("[edit] label rejected: duplicate", Error),
        ("[sim] RustSpice run #3 done in 12 ms", Success),
        ("[lvs] RustLVS ihp top `x` vs a.sp: CLEAN", Success),
        ("[lvs] RustLVS ihp top `x` vs a.sp: 2 mismatch(es)", Warning),
        ("[edit] wire: 2 segment(s)", Info),
    ] {
        assert_eq!(console_line_level(line), level, "{line}");
    }
    let pal = rustschem_app::UiThemePreset::PaperLight.ui_palette();
    assert_eq!(count_badge_fill(0, pal.error, &pal), pal.success);
    assert_eq!(count_badge_fill(0, pal.warning, &pal), pal.success);
    assert_eq!(count_badge_fill(3, pal.error, &pal), pal.error);
}

// ---- P2-4: layout polish ------------------------------------------------------------------

#[test]
fn toolbar_is_one_row_at_1512_and_chrome_is_tidy() {
    assert_eq!(rustschem_app::runner::DEFAULT_WINDOW_POINTS[0], 1512.0);
    let mut state = WorkbenchState::new(Default::default());
    let mut bridge = ViewportBridge::default();
    // Empty sheet: centered onboarding hint, HUD without a dangling separator.
    let text = frame_text(&mut state, &mut bridge, DockTab::Canvas, &[]);
    assert!(text.contains(EMPTY_SHEET_HINT), "{text}");
    assert!(
        !text.contains("Select  |"),
        "HUD separator without coordinates"
    );

    state
        .load_file(&fixture("canonical/diff_amp.rschem"))
        .unwrap();
    let text = frame_text(&mut state, &mut bridge, DockTab::Canvas, &[]);
    assert!(!text.contains(EMPTY_SHEET_HINT));
    for needle in [
        "Run Sim (RustSpice)",
        "Auto-Layout",
        "Undo",
        "Redo",
        "Label (L)",
        "Port (P)",
        "Run Adjoint",
        "Adjoint Badges",
        "Reset Layout",
        "Credits",
        "LVS Overlay",
    ] {
        assert!(text.contains(needle), "`{needle}` not painted");
    }
    assert!(
        bridge.toolbar_row_height > 0.0 && bridge.toolbar_row_height < 32.0,
        "main toolbar wrapped: {} pt",
        bridge.toolbar_row_height
    );

    // Quick Place and Credits are mutually exclusive.
    state.show_credits_modal = true;
    dispatch_action(&mut state, &mut bridge, KeymapAction::QuickPlace);
    assert!(state.quick_place_open && !state.show_credits_modal);
    frame_text(
        &mut state,
        &mut bridge,
        DockTab::Canvas,
        &[key(Key::K, Modifiers::COMMAND)],
    );
    assert!(!state.quick_place_open);
}

// ---- P2-6 / P2-2: background LVS and adjoint ------------------------------------------------

#[test]
fn lvs_overlay_runs_in_the_background() {
    let mut state = WorkbenchState::new(Default::default());
    state
        .load_file(&fixture("canonical/diff_amp.rschem"))
        .unwrap();
    // Keep the `.work/rustschem/lvs` scratch directory out of the fixture tree.
    let dir = tempfile::tempdir().unwrap();
    state.current_file = Some(dir.path().join("diff_amp.rschem"));
    let mut bridge = ViewportBridge::default();
    let missing = dir.path().join("missing-layout.spice");
    let start = Instant::now();
    run_lvs_overlay(&mut state, &mut bridge, &missing);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "LVS blocked the UI thread"
    );
    assert!(state.jobs.is_running(JobKind::Lvs));
    assert!(state.status_banner.starts_with("RustLVS running"));
    // A second click while running is refused instead of stacking jobs.
    run_lvs_overlay(&mut state, &mut bridge, &missing);
    assert!(state.status_banner.contains("already running"));
    let outcome = state
        .jobs
        .wait(JobKind::Lvs, Duration::from_secs(60))
        .expect("LVS job finished");
    assert!(matches!(&outcome, JobOutcome::Lvs { result: Err(_), .. }));
    apply_job_outcome(&mut state, &mut bridge, outcome);
    assert!(
        state.status_banner.starts_with("LVS failed"),
        "{}",
        state.status_banner
    );
    assert!(!state.jobs.is_running(JobKind::Lvs));
    assert!(
        !dir.path().join(".work").exists(),
        "background LVS job must not pollute the opened sheet directory"
    );
}

#[test]
fn adjoint_device_matching_maps_flattened_osdi_subcircuits_to_refdes() {
    use rustschem_app::state::adjoint_device_matches_refdes;

    assert!(adjoint_device_matches_refdes("Nsg13_lv_nmos_XM1", "M1"));
    assert!(adjoint_device_matches_refdes("Nsg13_lv_pmos_XM4", "M4"));
    assert!(adjoint_device_matches_refdes(
        "Nsg13_lv_nmos_XM_in1",
        "M_in1"
    ));
    assert!(adjoint_device_matches_refdes("I_bias", "I_bias"));
    assert!(adjoint_device_matches_refdes("xm1.n1", "M1"));
    assert!(!adjoint_device_matches_refdes("Nsg13_lv_nmos_XM10", "M1"));
    assert!(!adjoint_device_matches_refdes("Nsg13_lv_nmos_XM2", "M1"));
}

#[test]
fn run_adjoint_targets_selected_net_and_reports_back() {
    let mut state = WorkbenchState::new(Default::default());
    let mut bridge = ViewportBridge::default();
    run_adjoint(&mut state, &bridge);
    assert!(state.status_banner.starts_with("Run Adjoint: select a net"));
    assert!(!state.jobs.is_running(JobKind::Adjoint));

    let dir = load_divider(&mut state, DIVIDER);
    // The adjoint scratch deck lands next to the sheet, i.e. in the tempdir.
    state.current_file = Some(dir.path().join("divider.rschem"));
    state.selected_net = Some("out".into());
    assert_eq!(adjoint_target(&state).as_deref(), Some("out"));
    run_adjoint(&mut state, &bridge);
    assert!(state.jobs.is_running(JobKind::Adjoint));
    let outcome = state
        .jobs
        .wait(JobKind::Adjoint, Duration::from_secs(120))
        .expect("adjoint job finished");
    let ok = matches!(&outcome, JobOutcome::Adjoint { result: Ok(_), .. });
    apply_job_outcome(&mut state, &mut bridge, outcome);
    if ok {
        assert!(state.show_adjoint_overlay);
        assert!(!state.adjoint_gradients.is_empty());
        assert!(
            state.status_banner.starts_with("Adjoint:"),
            "{}",
            state.status_banner
        );
    } else {
        assert!(
            state.status_banner.starts_with("Adjoint failed"),
            "{}",
            state.status_banner
        );
    }
    assert!(!state.status_banner.contains("running"));
}
