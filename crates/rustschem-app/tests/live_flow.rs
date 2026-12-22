// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
use rustschem_app::{
    DockTab, LaunchConfig, ViewportBridge, WorkbenchState,
    cross_probe::{FocusMessage, FocusPayload, FocusSession, FocusVerdict, read_focus_payload},
    panels::focus_layout,
    runner::{
        FOCUS_POLL_INTERVAL, collect_painted_text, dock_with_active_tab, drive_headless_frames,
        poll_focus_payload,
    },
    state::{FlowState, SemanticFocusOutcome},
};
use rustschem_core::v2;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn setup(root: &Path) -> WorkbenchState {
    let sheet = root.join("diff_amp.rschem");
    fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/canonical/diff_amp.rschem"),
        &sheet,
    )
    .unwrap();
    let mut state = WorkbenchState::new(LaunchConfig {
        watch_focus: Some(root.join("focus.json")),
        ..Default::default()
    });
    state.load_file(&sheet).unwrap();
    state
}
fn save(p: &Path, v: &impl serde::Serialize) {
    fs::write(p, v2::canonical(v).unwrap()).unwrap()
}
fn ledger(root: &Path, rev: &str) {
    let dir = root.join(".rusteda");
    fs::create_dir_all(&dir).unwrap();
    fs::write(root.join("ctrl.sv"), "module ctrl; endmodule").unwrap();
    save(
        &root.join("abstract.json"),
        &json!({"schema":"rusteda.macro-abstract.v1","source":{"layout_rev":"l","elec_rev":rev},
        "views":{"gds_real":{"path":"layout.gds","sha256":"g"}},
        "revs":{"interface_rev":"i","body_rev":"b"},
        "evidence":{"contract":{"status":"conforming"},"drc":{"status":"failing","layout_rev":"l"},"lvs":{"status":"pass","elec_rev":rev,"layout_rev":"l"}}}),
    );
    save(
        &dir.join("sync-lock.json"),
        &json!({"schema":"rusteda.sync.v1","sync_rev":42,"blocks":{"diff_amp":{
            "schem":{"path":"diff_amp.rschem","elec_rev":rev},"rtl":{"path":"ctrl.sv","rtl_sources_sha256":v2::digest("module ctrl; endmodule")},
            "abstract":{"path":"abstract.json","interface_rev":"i","body_rev":"b","tier":3},
            "layout":{"path":"layout.gds","layout_rev":"l","synced_elec_rev":rev},"stale":[],"conflicts":[]
        }}}),
    );
}
#[test]
fn live_ribbon_and_reviewed_edit() {
    use FlowState::*;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut state = setup(root);
    ledger(root, &state.electrical_revision());
    let mut bridge = ViewportBridge::default();
    let mut dock = dock_with_active_tab(DockTab::Canvas);
    let (frame, primitives) = drive_headless_frames(&mut state, &mut dock, &mut bridge, &[], 3);
    assert!(!primitives.is_empty());
    assert_eq!(state.flow.states, [Green, Amber, Crimson, Grey]);
    assert_eq!(state.flow.tier, Some(2));
    let text = collect_painted_text(&frame.shapes);
    for label in state.flow.labels() {
        assert!(text.contains(&label), "{label} absent in {text}");
    }
    let mut click = None;
    for shape in &frame.shapes {
        if let egui::Shape::Text(t) = &shape.shape
            && t.galley.text() == "Abstract: Tier 2"
        {
            click = Some(t.pos + t.galley.size() / 2.);
        }
    }
    let pos = click.expect("abstract pill");
    let pointer = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    let ctx = egui::Context::default();
    let mut text = String::new();
    for events in [
        vec![],
        vec![egui::Event::PointerMoved(pos), pointer(true)],
        vec![pointer(false)],
        vec![],
        vec![],
    ] {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1800., 1200.),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            rustschem_app::draw_workbench_ui(ui, &mut state, &mut dock, &mut bridge)
        });
        // This headless frame inspects shapes without uploading the font atlas.
        output.textures_delta.clear();
        text = collect_painted_text(&output.shapes);
    }
    for label in [
        "Interactive ECO Review",
        "Apply",
        "Dismiss",
        "verification failed",
    ] {
        assert!(text.contains(label), "{label} absent in {text}");
    }
    let rev = state.db.revision_sha256().unwrap();
    let file = root.join("change.json");
    save(
        &file,
        &json!({"schema":"rustschem.edit.v1","base_rev":rev,"ops":[{"op":"set_param","refdes":"M1","key":"w","value":"17u"}]}),
    );
    state.preview_eco(&file);
    assert!(state.eco_review.as_ref().unwrap().details.contains("17u"));
    assert_eq!(state.db.revision_sha256().unwrap(), rev);
    state.apply_reviewed_eco().unwrap();
    assert!(state.dirty);
    assert_eq!(
        state
            .db
            .instances
            .get(state.db.find_instance("M1").unwrap())
            .unwrap()
            .params["w"],
        "17u"
    );
    state.undo().unwrap();
    assert_eq!(state.db.revision_sha256().unwrap(), rev);
    fs::write(root.join("ctrl.sv"), "module changed; endmodule").unwrap();
    state.refresh_flow_status();
    assert_eq!(state.flow.states[0], Amber);
}

#[test]
fn v2_review_is_atomic_and_rejects_replaced_proposal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let sheet = v2::SheetDoc::new("demo");
    let path = root.join("demo.rschem");
    save(&path, &sheet);
    let mut state = WorkbenchState::new(Default::default());
    state.load_file(&path).unwrap();
    let dir = root.join(".rusteda");
    fs::create_dir(&dir).unwrap();
    save(
        &dir.join("sync-lock.json"),
        &json!({"schema":"rusteda.sync.v1","sync_rev":1,"blocks":{}}),
    );
    let batch = dir.join("demo.edit.json");
    let add = |name: &str| json!({"schema":"rustschem.edit.v2","base_rev":sheet.revision_sha256().unwrap(),"ops":[{"op":"add_port","port":{"port_id":name,"name":name,"direction":"input","shape":"scalar","discipline":"logic"}}]});
    save(&batch, &add("clk"));
    state.refresh_flow_status();
    state.review_eco(0);
    save(&batch, &add("other"));
    assert!(state.apply_reviewed_eco().is_err());
    assert!(state.mixed_sheet.as_ref().unwrap().ports.is_empty());
    state.review_eco(0);
    state.apply_reviewed_eco().unwrap();
    let disk: v2::SheetDoc = v2::parse(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(disk.ports[0].name, "other");
    assert!(state.flow.batch.is_none());
    save(&batch, &add("replacement"));
    state.refresh_flow_status();
    assert_eq!(state.flow.batch.as_ref(), Some(&batch));
    assert_eq!(state.mixed_sheet.unwrap(), disk);
}

#[test]
fn three_origin_file_roundtrip_no_echo() {
    let tmp = tempfile::tempdir().unwrap();
    let mut schem = setup(tmp.path());
    let path = schem.focus_bus.clone().unwrap();
    let mut layout = FocusSession::new("rustlayout");
    let mut studio = FocusSession::new("rusteda-studio");
    let started = Instant::now();
    schem.selected_refdes = Some("M1".into());
    focus_layout(&mut schem);
    let read = || match read_focus_payload(&path).unwrap() {
        FocusPayload::Semantic(m) => m,
        _ => panic!(),
    };
    let request = read();
    assert_eq!(layout.observe(&request), FocusVerdict::Accept);
    assert_eq!(schem.focus_session.observe(&request), FocusVerdict::Echo);
    let mut last = None;
    for (i, (kind, device, net)) in [
        ("instance", "/M2", None),
        ("pin", "/M3/D", None),
        ("lvs", "/M4", Some("vout")),
        ("drc", "/M1", None),
        ("net", "", Some("vout")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut msg = FocusMessage::new("", 0);
        msg.targets.push(
            serde_json::from_value(json!({"block":"diff_amp","kind":kind,"path":device,"net":net}))
                .unwrap(),
        );
        let (sender, peer) = if i % 2 == 0 {
            (&mut layout, &mut studio)
        } else {
            (&mut studio, &mut layout)
        };
        sender.publish(&path, &mut msg).unwrap();
        let wire: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(wire["targets"][0]["kind"], kind);
        assert_eq!(sender.observe(&read()), FocusVerdict::Echo);
        assert_eq!(peer.observe(&read()), FocusVerdict::Accept);
        let FocusPayload::Semantic(recv) = poll_focus_payload(&path, &mut last).unwrap().unwrap()
        else {
            panic!()
        };
        let outcome = schem.apply_semantic_focus(&recv, 1400., 900.);
        assert!(
            matches!(outcome,SemanticFocusOutcome::Applied{ref resolved,ref missing,..} if !resolved.is_empty() && missing.is_empty()),
            "{outcome:?}"
        );
        if !device.is_empty() {
            assert_eq!(schem.selected_refdes.as_deref(), device.split('/').nth(1));
        }
        if net.is_some() {
            assert_eq!(schem.selected_net.as_deref(), net);
        }
        assert!(matches!(
            schem.apply_semantic_focus(&recv, 1400., 900.),
            SemanticFocusOutcome::Ignored(FocusVerdict::Stale { .. })
        ));
        assert!(poll_focus_payload(&path, &mut last).is_none());
        assert_eq!(read(), recv);
    }
    let time = started.elapsed();
    eprintln!("Three-origin focus file, 5 targets {time:?}, polling {FOCUS_POLL_INTERVAL:?}");
    assert!(time + FOCUS_POLL_INTERVAL < Duration::from_millis(300));
}
