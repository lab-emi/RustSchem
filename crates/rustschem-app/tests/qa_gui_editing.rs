// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Headless regressions for the remaining desktop editing gaps of the RustSchem UX QA
//! report (P2-2): rotate/flip keep wires attached, copy/paste/duplicate, and the
//! Inspector "Simulation setup" (PDK, corner, analysis cards). No window or GPU required.

use egui::Event;
use rustschem_app::panels::{ViewportBridge, dispatch_action};
use rustschem_app::runner::{collect_painted_text, dock_with_active_tab, drive_headless_frames};
use rustschem_app::{CLIPBOARD_SCHEMA_V1, DockTab, KeymapAction, WorkbenchState};
use rustschem_core::{
    AnalysisKind, ConnectivityGraph, PointI64, TransformD4, extract_connectivity,
};
use rustschem_formats::{NetlistOptions, ProcessCorner, generate_netlist};
use rustschem_layout::resolve_sheet_pins;

fn grid(x: i64, y: i64) -> PointI64 {
    PointI64::from_grid(x, y).unwrap()
}

fn rev(state: &WorkbenchState) -> String {
    state.db.revision_sha256().unwrap()
}

fn connectivity(state: &WorkbenchState) -> ConnectivityGraph {
    let db = state.active_sheet();
    let (pins, _) = resolve_sheet_pins(db, &state.symbols).unwrap();
    extract_connectivity(db, &pins).unwrap()
}

fn net_of(state: &WorkbenchState, refdes: &str, pin: &str) -> String {
    connectivity(state).pin_to_net[&(refdes.to_owned(), pin.to_owned())].clone()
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

fn netlist(state: &WorkbenchState) -> String {
    generate_netlist(&state.db, &state.symbols, &NetlistOptions::default())
        .unwrap()
        .text
}

fn frame_text(state: &mut WorkbenchState, bridge: &mut ViewportBridge, tab: DockTab) -> String {
    let mut dock = dock_with_active_tab(tab);
    let (output, _) = drive_headless_frames(state, &mut dock, bridge, &[], 3);
    collect_painted_text(&output.shapes)
}

/// R1 between two wired stubs that end on labels `a` (P side) and `b` (N side).
fn wired_resistor() -> WorkbenchState {
    let mut state = WorkbenchState::new(Default::default());
    state
        .place_symbol("analog_basic:res", grid(0, 0), TransformD4::R0)
        .unwrap();
    for (pin, name) in [("P", "a"), ("N", "b")] {
        let p = pin_pos(&state, "R1", pin);
        let end = PointI64::new(p.x - 6 * 10_000, p.y);
        state.add_manhattan_wire(p, end, false).unwrap();
        state
            .place_label(name, end, rustschem_core::LabelKind::Local)
            .unwrap();
    }
    assert_eq!(net_of(&state, "R1", "P"), "a");
    assert_eq!(net_of(&state, "R1", "N"), "b");
    state.selected_refdes = Some("R1".into());
    state
}

/// R1 and R2 side by side; R1.N is wired to R2.P (a two-pin net), R1.P to label `a`.
fn series_resistors() -> WorkbenchState {
    let mut state = wired_resistor();
    state
        .place_symbol("analog_basic:res", grid(12, 0), TransformD4::R0)
        .unwrap();
    let (n, p) = (pin_pos(&state, "R1", "N"), pin_pos(&state, "R2", "P"));
    state.add_manhattan_wire(n, p, false).unwrap();
    assert_eq!(net_of(&state, "R1", "N"), net_of(&state, "R2", "P"));
    state.selected_refdes = Some("R1".into());
    state
}

#[test]
fn rotate_and_flip_keep_wires_attached_and_are_undoable() {
    let mut state = series_resistors();
    let before = rev(&state);
    let shared = net_of(&state, "R2", "P");
    let p_before = pin_pos(&state, "R1", "P");
    state.rotate_selected().unwrap();
    assert_ne!(pin_pos(&state, "R1", "P"), p_before, "pins really moved");
    assert_eq!(net_of(&state, "R1", "P"), "a", "P still on net a");
    assert_eq!(
        net_of(&state, "R1", "N"),
        net_of(&state, "R2", "P"),
        "R1.N still reaches R2.P"
    );
    let graph = connectivity(&state);
    let joined = &graph.nets[&net_of(&state, "R2", "P")];
    assert!(
        !joined.wire_indices.is_empty(),
        "R1.N-R2.P is still drawn with wires, not torn off"
    );
    let rotated = rev(&state);
    state.flip_selected().unwrap();
    assert_eq!(net_of(&state, "R1", "P"), "a");
    assert_eq!(net_of(&state, "R1", "N"), net_of(&state, "R2", "P"));
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), rotated);
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), before);
    assert_eq!(net_of(&state, "R1", "N"), shared);

    // An unconnected device still rotates freely.
    let mut lone = WorkbenchState::new(Default::default());
    lone.place_symbol("analog_basic:cap", grid(0, 0), TransformD4::R0)
        .unwrap();
    lone.selected_refdes = Some("C1".into());
    lone.rotate_selected().unwrap();
    let inst = lone
        .db
        .instances
        .get(lone.db.find_instance("C1").unwrap())
        .unwrap();
    assert_eq!(inst.transform, TransformD4::R90);
    assert!(lone.db.wires.is_empty(), "no wires invented for open pins");
}

#[test]
fn copy_paste_and_duplicate_place_fresh_unconnected_instances() {
    let mut state = wired_resistor();
    state.edit_instance_param("R1", "r", "4.7k").unwrap();
    let text = state.copy_selection().unwrap();
    assert!(text.contains(CLIPBOARD_SCHEMA_V1), "{text}");
    let before = rev(&state);

    // In-app paste cascades 2 grid steps down-right per paste.
    let origin = |state: &WorkbenchState, r: &str| {
        state
            .db
            .instances
            .get(state.db.find_instance(r).unwrap())
            .unwrap()
            .origin
    };
    assert_eq!(state.paste_clipboard(Some(&text), None).unwrap(), ["R2"]);
    assert_eq!(origin(&state, "R2"), grid(2, -2));
    assert_eq!(state.paste_clipboard(Some(&text), None).unwrap(), ["R3"]);
    assert_eq!(origin(&state, "R3"), grid(4, -4));
    let r2 = state
        .db
        .instances
        .get(state.db.find_instance("R2").unwrap())
        .unwrap();
    assert_eq!(r2.params["r"], "4.7k");
    assert!(r2.pin_nets.is_empty());
    assert_eq!(state.selected_refdes.as_deref(), Some("R3"));
    // The pasted device does not join the source nets.
    assert_ne!(net_of(&state, "R2", "P"), "a");
    assert_ne!(net_of(&state, "R2", "N"), "b");
    // Each paste is one undo step.
    assert!(state.undo().unwrap());
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), before);

    // Paste at the cursor.
    let placed = state.paste_clipboard(None, Some(grid(20, 20))).unwrap();
    assert_eq!(origin(&state, &placed[0]), grid(20, 20));

    // Cmd/Ctrl+D duplicates through the keymap.
    assert_eq!(
        state.map_key("d", true, false),
        Some(KeymapAction::Duplicate)
    );
    state.selected_refdes = Some("R1".into());
    let mut bridge = ViewportBridge::default();
    let count = state.db.instances.len();
    dispatch_action(&mut state, &mut bridge, KeymapAction::Duplicate);
    assert_eq!(state.db.instances.len(), count + 1);

    // Foreign clipboard text with nothing copied is a clear error.
    let mut fresh = WorkbenchState::new(Default::default());
    let err = fresh
        .paste_clipboard(Some("hello"), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no RustSchem instances"), "{err}");

    // System-clipboard Copy / Paste events drive the same path headlessly.
    let mut gui = wired_resistor();
    let mut bridge = ViewportBridge::default();
    let mut dock = dock_with_active_tab(DockTab::Canvas);
    let (output, _) = drive_headless_frames(&mut gui, &mut dock, &mut bridge, &[Event::Copy], 1);
    let copied = output
        .platform_output
        .commands
        .iter()
        .find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
        .expect("Copy puts the instance JSON on the system clipboard");
    assert!(copied.contains(CLIPBOARD_SCHEMA_V1));
    let paste = Event::Paste(copied);
    drive_headless_frames(&mut gui, &mut dock, &mut bridge, &[paste], 1);
    assert!(gui.db.find_instance("R2").is_some(), "Cmd+V pasted R2");
}

#[test]
fn inspector_simulation_setup_edits_pdk_corner_and_analyses() {
    let mut state = WorkbenchState::new(Default::default());
    state
        .place_symbol("analog_basic:vdc", grid(0, 0), TransformD4::R0)
        .unwrap();
    let r0 = rev(&state);

    // Analysis cards: add, edit, disable, remove; each step undoable.
    let ac = state.add_analysis(AnalysisKind::Ac).unwrap();
    assert_eq!(ac, "ac1");
    assert!(
        netlist(&state).contains(".ac dec 20 1 10G"),
        "{}",
        netlist(&state)
    );
    state.set_analysis_config("ac1", "f_stop", "1G").unwrap();
    state.set_analysis_config("ac1", "points", "50").unwrap();
    let cfg = &state.db.analyses.iter().next().unwrap().1.config;
    assert_eq!(cfg["points"], serde_json::json!(50), "numbers stay numbers");
    assert!(netlist(&state).contains(".ac dec 50 1 1G"));
    let dc = state.add_analysis(AnalysisKind::Dc).unwrap();
    assert!(
        netlist(&state).contains(".dc V1 0 1.8 0.01"),
        "DC seeded from the first source: {}",
        netlist(&state)
    );
    state.set_analysis_enabled(&dc, false).unwrap();
    assert!(!netlist(&state).contains(".dc "));
    state.set_analysis_config("ac1", "f_stop", "").unwrap();
    assert!(
        !state
            .db
            .analyses
            .iter()
            .next()
            .unwrap()
            .1
            .config
            .contains_key("f_stop")
    );
    state.remove_analysis(&dc).unwrap();
    assert_eq!(state.db.analyses.len(), 1);
    assert_eq!(state.add_analysis(AnalysisKind::Tran).unwrap(), "tran1");
    assert!(state.remove_analysis("nope").is_err());

    // PDK is normalised and validated; corner reaches the tuner.
    state.set_sheet_pdk(Some("ihp")).unwrap();
    assert_eq!(state.db.pdk.as_deref(), Some("ihp-sg13g2"));
    assert!(state.set_sheet_pdk(Some("tsmc7")).is_err());
    state.set_sheet_pdk(None).unwrap();
    assert!(state.db.pdk.is_none());
    assert_eq!(state.tuner.corner, ProcessCorner::Tt);

    while state.undo().unwrap() {
        if rev(&state) == r0 {
            break;
        }
    }
    assert_eq!(rev(&state), r0);
    assert!(state.db.analyses.is_empty());

    // The Inspector paints the section and its controls.
    state.add_analysis(AnalysisKind::Op).unwrap();
    let mut bridge = ViewportBridge::default();
    let text = frame_text(&mut state, &mut bridge, DockTab::Inspector);
    for needle in [
        "Simulation setup",
        "PDK",
        "Corner",
        "Analyses",
        "OP  op1",
        "+ Add analysis",
    ] {
        assert!(text.contains(needle), "`{needle}` not painted in: {text}");
    }
}

#[test]
fn multi_selection_box_select_group_delete_copy_and_move() {
    let mut state = WorkbenchState::new(Default::default());
    for (symbol, x) in [
        ("analog_basic:res", 0),
        ("analog_basic:cap", 10),
        ("analog_basic:res", 40),
    ] {
        state
            .place_symbol(symbol, grid(x, 0), TransformD4::R0)
            .unwrap();
    }
    let origin = |state: &WorkbenchState, r: &str| {
        state
            .db
            .instances
            .get(state.db.find_instance(r).unwrap())
            .unwrap()
            .origin
    };

    // Shift+click toggling.
    state.selected_refdes = None;
    state.toggle_selection("R1");
    state.toggle_selection("C1");
    assert_eq!(state.selection(), ["R1", "C1"]);
    state.toggle_selection("C1");
    assert_eq!(state.selection(), ["R1"]);
    state.toggle_selection("R1");
    assert!(state.selection().is_empty());

    // Box select takes bodies fully inside the box only.
    assert_eq!(
        state.select_in_rect(rustschem_core::RectI64::from_corners(
            grid(-6, -8),
            grid(16, 8)
        )),
        2
    );
    let mut picked = state.selection();
    picked.sort();
    assert_eq!(picked, ["C1", "R1"]);

    // Group move: both shift by the same delta in one undo step.
    let before = rev(&state);
    let (r1, c1) = (origin(&state, "R1"), origin(&state, "C1"));
    state
        .move_instance_rubber_band("C1", PointI64::new(0, 4 * 10_000))
        .unwrap();
    assert_eq!(origin(&state, "R1"), PointI64::new(r1.x, r1.y + 40_000));
    assert_eq!(origin(&state, "C1"), PointI64::new(c1.x, c1.y + 40_000));
    assert_eq!(origin(&state, "R2"), grid(40, 0), "unselected R2 stays");
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), before);

    // Group copy/paste keeps the relative layout and selects the copies.
    let text = state.copy_selection().unwrap();
    let placed = state.paste_clipboard(Some(&text), None).unwrap();
    assert_eq!(placed.len(), 2);
    assert_eq!(state.selection().len(), 2);
    assert_eq!(state.db.instances.len(), 5);

    // Group delete is one undo step and clears the selection.
    let five = rev(&state);
    state.delete_selected().unwrap();
    assert_eq!(state.db.instances.len(), 3);
    assert!(state.selection().is_empty());
    assert!(state.undo().unwrap());
    assert_eq!(rev(&state), five);
}
