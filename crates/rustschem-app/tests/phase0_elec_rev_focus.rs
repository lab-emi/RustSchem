// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Phase 0 (mixed-signal flow) gates for `RustSchem`:
//!
//! * coordinate-invariant `elec_rev` on the canonical fixtures (moving any symbol in
//!   `diff_amp.rschem` changes `revision_sha256` while `elec_rev` stays bit-identical);
//! * semantic `rusteda.focus.v1` cross-probing: exact wire format, Lamport `seq`, echo
//!   suppression, incoming instance/net resolution with camera glide, and the guarantee that a
//!   `layout:` DBU hint never moves the schematic camera.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustschem_app::LaunchConfig;
use rustschem_app::WorkbenchState;
use rustschem_app::cross_probe::{
    FOCUS_SCHEMA_V1, FocusHint, FocusMessage, FocusPayload, FocusSession, FocusTarget,
    FocusTargetKind, FocusVerdict, LvsMismatchItem, lvs_mismatch_focus_message,
    parse_focus_payload, read_focus_payload, schematic_focus_message, write_focus_message,
};
use rustschem_app::panels::focus_layout;
use rustschem_app::runner::poll_focus_payload;
use rustschem_app::state::{SemanticFocusOutcome, load_cross_probe_focus};
use rustschem_core::{GRID_STEP_MGU, PointI64, ResourceLimits, SchematicDb};
use rustschem_formats::read_rschem_file;
use rustschem_layout::resolve_sheet_pins;
use rustschem_symbols::SymbolLibrary;
use serde_json::{Value, json};

const G: i64 = GRID_STEP_MGU;
const CANONICAL: [&str; 5] = [
    "diff_amp",
    "bandgap",
    "folded_cascode_ota",
    "lna_28ghz_em",
    "ring_osc",
];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(format!("{name}.rschem"))
}

fn load(name: &str) -> SchematicDb {
    read_rschem_file(&fixture(name), &ResourceLimits::default()).expect("fixture")
}

fn elec(db: &SchematicDb, symbols: &SymbolLibrary) -> String {
    db.electrical_revision_sha256_with(&|sheet: &SchematicDb| {
        resolve_sheet_pins(sheet, symbols)
            .ok()
            .map(|(pins, _)| pins)
    })
}

fn workbench(name: &str) -> WorkbenchState {
    let mut state = WorkbenchState::new(LaunchConfig::default());
    state.load_file(&fixture(name)).expect("load");
    state
}

fn translate_all(db: &mut SchematicDb, d: PointI64) {
    let shift = |p: &mut PointI64| *p = PointI64::new(p.x + d.x, p.y + d.y);
    for (_, i) in db.instances.iter_mut() {
        shift(&mut i.origin);
    }
    for (_, w) in db.wires.iter_mut() {
        shift(&mut w.p0);
        shift(&mut w.p1);
    }
    for (_, j) in db.junctions.iter_mut() {
        shift(&mut j.pos);
    }
    for (_, l) in db.labels.iter_mut() {
        shift(&mut l.pos);
    }
    for (_, p) in db.ports.iter_mut() {
        shift(&mut p.pos);
    }
    for (_, a) in db.annotations.iter_mut() {
        shift(&mut a.pos);
    }
    for sub in db.subsheets.values_mut() {
        translate_all(sub, d);
    }
}

// ---------------------------------------------------------------------------------------------
// elec_rev
// ---------------------------------------------------------------------------------------------

#[test]
fn moving_any_symbol_in_diff_amp_keeps_elec_rev_bit_identical() {
    let mut state = workbench("diff_amp");
    let elec0 = state.electrical_revision();
    let refdes: Vec<String> = state
        .active_sheet()
        .instances
        .iter()
        .map(|(_, i)| i.refdes.clone())
        .collect();
    let mut moved = 0;
    for r in &refdes {
        for delta in [
            PointI64::new(G, 0),
            PointI64::new(0, -G),
            PointI64::new(-2 * G, 0),
        ] {
            let rev0 = state.db.revision_sha256().expect("rev");
            // The workbench refuses a drag that would short / open a pin; such a drag is
            // electrical, not visual, so only accepted drags are part of the gate.
            if state.move_instance_rubber_band(r, delta).is_err() {
                continue;
            }
            moved += 1;
            assert_ne!(rev0, state.db.revision_sha256().expect("rev"), "{r} moved");
            assert_eq!(elec0, state.electrical_revision(), "{r} moved by {delta:?}");
        }
    }
    assert!(
        moved >= refdes.len(),
        "only {moved} accepted drags for {} symbols",
        refdes.len()
    );
}

#[test]
fn translating_whole_canonical_designs_keeps_elec_rev() {
    let symbols = SymbolLibrary::builtin();
    for name in CANONICAL {
        let db = load(name);
        let mut moved = db.clone();
        translate_all(&mut moved, PointI64::new(37 * G, -12 * G));
        assert_ne!(
            db.revision_sha256().expect("rev"),
            moved.revision_sha256().expect("rev"),
            "{name}"
        );
        assert_eq!(elec(&db, &symbols), elec(&moved, &symbols), "{name}");
    }
}

#[test]
fn diff_amp_electrical_edits_change_elec_rev() {
    let symbols = SymbolLibrary::builtin();
    let db = load("diff_amp");
    let base = elec(&db, &symbols);
    assert!(base.starts_with("sha256:") && base.len() == 71, "{base}");

    let mut wider = db.clone();
    let id = wider.find_instance("M1").expect("M1");
    wider
        .instances
        .get_mut(id)
        .expect("M1")
        .params
        .insert("w".to_owned(), "20u".to_owned());
    assert_ne!(base, elec(&wider, &symbols), "M1.w = Win -> 20u");

    let mut removed = db.clone();
    removed.remove_instance_by_refdes("C_L").expect("C_L");
    assert_ne!(base, elec(&removed, &symbols), "device removed");

    let mut renamed = db.clone();
    for (_, l) in renamed.labels.iter_mut() {
        if l.name == "vinp" {
            l.name = "vin_p".to_owned();
        }
    }
    assert_ne!(base, elec(&renamed, &symbols), "net rename");

    let mut noted = db.clone();
    noted.add_annotation(rustschem_core::AnnotationRec {
        id: "tidy".to_owned(),
        pos: PointI64::new(40 * G, 40 * G),
        text: "layout: common-centroid M1/M2".to_owned(),
        style: String::new(),
    });
    assert_ne!(db.revision_sha256().ok(), noted.revision_sha256().ok());
    assert_eq!(base, elec(&noted, &symbols), "text note");
}

#[test]
fn ring_osc_hierarchy_feeds_elec_rev() {
    let symbols = SymbolLibrary::builtin();
    let db = load("ring_osc");
    let base = elec(&db, &symbols);
    let mut edited = db.clone();
    let inv = edited.subsheets.get_mut("inv").expect("inv");
    let id = inv.find_instance("MN").expect("MN");
    inv.instances
        .get_mut(id)
        .expect("MN")
        .params
        .insert("w".to_owned(), "3u".to_owned());
    assert_ne!(base, elec(&edited, &symbols));
}

// ---------------------------------------------------------------------------------------------
// rusteda.focus.v1 wire format
// ---------------------------------------------------------------------------------------------

#[test]
fn canonical_focus_wire_format_round_trips_verbatim() {
    let wire = json!({
        "schema": "rusteda.focus.v1",
        "origin": "rustschem",
        "seq": 42,
        "targets": [
            { "kind": "instance", "block": "diff_amp", "path": "/M1", "uid": null, "net": null, "bit": null },
            { "kind": "net", "block": "diff_amp", "path": null, "uid": null, "net": "vout", "bit": null }
        ],
        "hint": { "space": "schematic:diff_amp", "bbox_units": [0, 0, 10000, 10000] },
        "layers": ["1/0", "5/0"]
    });
    let FocusPayload::Semantic(msg) = parse_focus_payload(&wire.to_string()).expect("parse") else {
        panic!("not semantic");
    };
    assert_eq!(msg.origin, "rustschem");
    assert_eq!(msg.seq, 42);
    assert_eq!(msg.targets[0], FocusTarget::instance("diff_amp", "/M1"));
    assert_eq!(msg.targets[1], FocusTarget::net("diff_amp", "vout"));
    assert_eq!(
        msg.hint.as_ref().and_then(FocusHint::schematic_sheet),
        Some("diff_amp")
    );
    assert_eq!(serde_json::to_value(&msg).expect("json"), wire);

    for kind in [
        "instance",
        "net",
        "pin",
        "drc_marker",
        "lvs_mismatch",
        "timing_path",
    ] {
        let text = format!(
            r#"{{"schema":"rusteda.focus.v1","origin":"rustroad","seq":1,"targets":[{{"kind":"{kind}","block":null}}],"hint":null}}"#
        );
        let FocusPayload::Semantic(m) = parse_focus_payload(&text).expect(kind) else {
            panic!("{kind}");
        };
        assert_eq!(m.targets[0].kind.as_str(), kind);
        assert!(m.targets[0].block.is_empty() && m.layers.is_empty());
    }
}

#[test]
fn legacy_payloads_parse_and_unknown_schemas_are_rejected() {
    let legacy = r#"{"bbox_dbu":[0,0,10,10],"highlights":[{"bbox_dbu":[1,2,3,4]}]}"#;
    assert!(matches!(
        parse_focus_payload(legacy).expect("legacy"),
        FocusPayload::Legacy(f) if f.bbox_dbu == Some([0, 0, 10, 10])
    ));
    let tagged = r#"{"schema":"rustlayout.focus.v1","layers":["68/20"]}"#;
    assert!(matches!(
        parse_focus_payload(tagged).expect("tagged legacy"),
        FocusPayload::Legacy(f) if f.layers == ["68/20"]
    ));
    assert!(parse_focus_payload(r#"{"schema":"rusteda.focus.v9"}"#).is_err());
    assert!(parse_focus_payload(r#"{"schema":"rusteda.focus.v1","origin":"x"}"#).is_err());
    assert!(
        parse_focus_payload(
            r#"{"schema":"rusteda.focus.v1","origin":"x","seq":1,"targets":[{"kind":"bogus"}]}"#
        )
        .is_err()
    );

    // The legacy loader refuses a semantic message instead of misreading it as empty.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("focus.json");
    write_focus_message(&path, &FocusMessage::new("rustlayout", 3)).expect("write");
    assert!(load_cross_probe_focus(&path).is_err());
    assert!(matches!(
        read_focus_payload(&path).expect("read"),
        FocusPayload::Semantic(m) if m.seq == 3
    ));
}

#[test]
fn focus_session_is_a_lamport_clock_with_echo_and_replay_suppression() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bus = dir.path().join("focus.json");
    let mut schem = FocusSession::new("rustschem");
    assert_eq!(schem.next_seq(Some(&bus)), 1, "missing bus file");
    assert_eq!(schem.next_seq(None), 2);

    // A restarted peer continues after whatever the shared file holds.
    write_focus_message(&bus, &FocusMessage::new("rustlayout", 41)).expect("write");
    let mut msg = FocusMessage::new("ignored", 0);
    schem.stamp(&mut msg, Some(&bus));
    assert_eq!((msg.origin.as_str(), msg.seq), ("rustschem", 42));
    assert_eq!(msg.schema, FOCUS_SCHEMA_V1);

    assert_eq!(schem.observe(&msg), FocusVerdict::Echo);
    assert_eq!(
        schem.observe(&FocusMessage::new("RustSchem", 99)),
        FocusVerdict::Echo
    );
    let layout = |seq| FocusMessage::new("rustlayout", seq);
    assert_eq!(schem.observe(&layout(43)), FocusVerdict::Accept);
    assert_eq!(
        schem.observe(&layout(43)),
        FocusVerdict::Stale { last_seen: 43 }
    );
    assert_eq!(
        schem.observe(&layout(40)),
        FocusVerdict::Stale { last_seen: 43 }
    );
    assert_eq!(schem.observe(&layout(44)), FocusVerdict::Accept);
    // Sequence numbers are tracked per origin.
    assert_eq!(
        schem.observe(&FocusMessage::new("rustroad", 2)),
        FocusVerdict::Accept
    );
    assert!(schem.next_seq(None) > 99);
}

// ---------------------------------------------------------------------------------------------
// Outgoing (RustSchem -> RustLayout)
// ---------------------------------------------------------------------------------------------

#[test]
fn outgoing_focus_is_semantic_never_schematic_mgu_as_layout_dbu() {
    let db = load("diff_amp");
    let symbols = SymbolLibrary::builtin();
    let (msg, overlay) = schematic_focus_message(&db, &symbols, Some("m1"), Some("VOUT"));
    assert_eq!(msg.schema, FOCUS_SCHEMA_V1);
    assert_eq!(msg.origin, "rustschem");
    assert_eq!(
        msg.targets,
        vec![
            FocusTarget::instance("diff_amp", "/M1"),
            FocusTarget::net("diff_amp", "vout"),
        ]
    );
    let hint = msg.hint.as_ref().expect("hint");
    assert_eq!(hint.space, "schematic:diff_amp");
    assert!(hint.layout_cell().is_none());
    assert_eq!(hint.bbox_units, overlay.bbox_dbu);
    assert_eq!(msg.layers, ["1/0", "5/0", "8/0", "10/0"]);
    // The wire format carries no legacy coordinate fields a layout viewer could misread.
    let raw = serde_json::to_value(&msg).expect("json");
    for legacy in ["bbox_dbu", "highlights", "message"] {
        assert!(raw.get(legacy).is_none(), "{legacy} in {raw}");
    }
    // The schematic keeps its own mgu overlay for the local canvas.
    assert!(overlay.highlights.iter().any(|h| h.label == "DEV: M1"));

    // Unresolved nets still go out (the layout may know them); unknown devices do not.
    let (msg, _) = schematic_focus_message(&db, &symbols, Some("M99"), Some("ghost"));
    assert_eq!(msg.targets, vec![FocusTarget::net("diff_amp", "ghost")]);
    assert!(msg.hint.is_none());
}

#[test]
fn lvs_mismatch_focus_carries_one_semantic_target() {
    let db = load("diff_amp");
    let symbols = SymbolLibrary::builtin();
    let item = LvsMismatchItem {
        kind: "parameter".to_owned(),
        device: Some("MM2".to_owned()),
        net: None,
        message: "W mismatch".to_owned(),
        pin: None,
        schematic_refdes: Some("M2".to_owned()),
        location: None,
    };
    let (msg, _) = lvs_mismatch_focus_message(&db, &symbols, &item);
    assert_eq!(msg.targets.len(), 1);
    let t = &msg.targets[0];
    assert_eq!(t.kind, FocusTargetKind::LvsMismatch);
    assert_eq!(
        (t.block.as_str(), t.path.as_deref()),
        ("diff_amp", Some("/M2"))
    );
}

#[test]
fn focus_layout_publishes_to_the_watched_bus_and_ignores_its_echo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bus = dir.path().join(".rusteda").join("focus.json");
    let mut state = WorkbenchState::new(LaunchConfig {
        watch_focus: Some(bus.clone()),
        ..LaunchConfig::default()
    });
    state.load_file(&fixture("diff_amp")).expect("load");
    state.selected_refdes = Some("M1".to_owned());
    state.selected_net = Some("vout".to_owned());
    focus_layout(&mut state);
    let FocusPayload::Semantic(first) = read_focus_payload(&bus).expect("bus") else {
        panic!("not semantic");
    };
    assert_eq!((first.origin.as_str(), first.seq), ("rustschem", 1));
    assert_eq!(first.targets.len(), 2);
    assert!(
        state.status_banner.contains("#1"),
        "{}",
        state.status_banner
    );
    assert!(state.focus_state.is_some(), "local highlight");

    focus_layout(&mut state);
    let mut last = None;
    let FocusPayload::Semantic(second) = poll_focus_payload(&bus, &mut last)
        .expect("changed")
        .expect("parse")
    else {
        panic!("not semantic");
    };
    assert_eq!(second.seq, 2);
    let camera = state.camera;
    assert_eq!(
        state.apply_semantic_focus(&second, 1600.0, 1000.0),
        SemanticFocusOutcome::Ignored(FocusVerdict::Echo)
    );
    assert_eq!(state.camera, camera);
    assert!(state.camera_glide.is_none());
}

// ---------------------------------------------------------------------------------------------
// Incoming (RustLayout -> RustSchem)
// ---------------------------------------------------------------------------------------------

fn from_layout(seq: u64, targets: Vec<FocusTarget>, hint: Option<FocusHint>) -> FocusMessage {
    FocusMessage {
        targets,
        hint,
        ..FocusMessage::new("rustlayout", seq)
    }
}

#[test]
fn incoming_instance_and_net_select_highlight_and_glide() {
    let mut state = workbench("diff_amp");
    let before = state.camera;
    let msg = from_layout(
        7,
        vec![
            FocusTarget::instance("diff_amp_top", "/M2"),
            FocusTarget::net("diff_amp_top", "VOUT"),
        ],
        Some(FocusHint {
            space: "layout:diff_amp_top".to_owned(),
            bbox_units: Some([-9_000_000, -9_000_000, 9_000_000, 9_000_000]),
        }),
    );
    let outcome = state.apply_semantic_focus(&msg, 1600.0, 1000.0);
    assert_eq!(
        outcome,
        SemanticFocusOutcome::Applied {
            sheet: "diff_amp".to_owned(),
            resolved: vec!["instance M2".to_owned(), "net vout".to_owned()],
            missing: Vec::new(),
        }
    );
    assert_eq!(state.selected_refdes.as_deref(), Some("M2"));
    assert_eq!(state.selected_net.as_deref(), Some("vout"));
    let focus = state.focus_state.clone().expect("highlight");
    assert!(focus.highlights.iter().any(|h| h.label == "DEV: M2"));
    assert!(
        state.status_banner.contains("rustlayout #7"),
        "{}",
        state.status_banner
    );

    // Smooth: the camera eases from where it was to the target over CAMERA_GLIDE.
    let glide = state.camera_glide.expect("glide");
    assert_eq!(glide.from, before);
    let start = glide.started;
    assert!(state.advance_camera_glide(start + Duration::from_millis(60)));
    let mid = state.camera;
    assert_ne!(mid, before);
    assert_ne!(mid, glide.to);
    assert!(!state.advance_camera_glide(start + Duration::from_secs(1)));
    assert_eq!(state.camera, glide.to);
    assert!(state.camera_glide.is_none());

    // The target box is the schematic M2 + vout overlay, never the layout DBU hint.
    let [x0, y0, x1, y1] = focus.bbox_dbu.expect("bbox");
    let cx = (x0 as f64 + x1 as f64) / 2.0;
    let cy = (y0 as f64 + y1 as f64) / 2.0;
    assert!((state.camera.center_x_mgu - cx).abs() < 1.0);
    assert!((state.camera.center_y_mgu - cy).abs() < 1.0);

    // Replaying the same message is suppressed.
    assert_eq!(
        state.apply_semantic_focus(&msg, 1600.0, 1000.0),
        SemanticFocusOutcome::Ignored(FocusVerdict::Stale { last_seen: 7 })
    );
}

#[test]
fn layout_space_hints_never_move_the_schematic_camera() {
    let mut state = workbench("diff_amp");
    let camera = state.camera;
    let layout_only = from_layout(
        1,
        Vec::new(),
        Some(FocusHint {
            space: "layout:diff_amp".to_owned(),
            bbox_units: Some([0, 0, 10_000, 10_000]),
        }),
    );
    assert!(matches!(
        state.apply_semantic_focus(&layout_only, 1600.0, 1000.0),
        SemanticFocusOutcome::Applied { ref resolved, .. } if resolved.is_empty()
    ));
    assert!(state.camera_glide.is_none());
    assert_eq!(state.camera, camera);

    // A hint in this sheet's own schematic space is honored when no target resolves.
    let own = from_layout(
        2,
        Vec::new(),
        Some(FocusHint {
            space: "schematic:diff_amp".to_owned(),
            bbox_units: Some([-4 * G, -4 * G, 4 * G, 4 * G]),
        }),
    );
    state.apply_semantic_focus(&own, 1600.0, 1000.0);
    state.finish_camera_glide();
    assert!(state.camera.center_x_mgu.abs() < 1.0 && state.camera.center_y_mgu.abs() < 1.0);

    // Another sheet's schematic space is not ours either.
    let camera = state.camera;
    let other = from_layout(
        3,
        Vec::new(),
        Some(FocusHint {
            space: "schematic:bandgap".to_owned(),
            bbox_units: Some([90 * G, 90 * G, 99 * G, 99 * G]),
        }),
    );
    state.apply_semantic_focus(&other, 1600.0, 1000.0);
    assert!(state.camera_glide.is_none());
    assert_eq!(state.camera, camera);
}

#[test]
fn unknown_targets_are_reported_not_guessed() {
    let mut state = workbench("diff_amp");
    state.selected_refdes = Some("M1".to_owned());
    let msg = from_layout(
        5,
        vec![
            FocusTarget::instance("diff_amp", "/M99"),
            FocusTarget::net("diff_amp", "nowhere"),
        ],
        None,
    );
    let outcome = state.apply_semantic_focus(&msg, 1600.0, 1000.0);
    assert!(matches!(
        outcome,
        SemanticFocusOutcome::Applied { ref resolved, ref missing, .. }
            if resolved.is_empty() && missing.len() == 2
    ));
    assert!(
        state
            .status_banner
            .contains("not found on sheet `diff_amp`"),
        "{}",
        state.status_banner
    );
    // Nothing resolved: the user's selection and view are left alone.
    assert_eq!(state.selected_refdes.as_deref(), Some("M1"));
    assert!(state.focus_state.is_none());
    assert!(state.camera_glide.is_none());
}

#[test]
fn incoming_pins_lvs_mismatches_and_hierarchical_paths_resolve() {
    let mut state = workbench("ring_osc");
    // `/X3/MN` from the top block drills into the `inv` subsheet.
    let msg = from_layout(1, vec![FocusTarget::instance("ring_osc", "/X3/MN")], None);
    assert!(matches!(
        state.apply_semantic_focus(&msg, 1600.0, 1000.0),
        SemanticFocusOutcome::Applied { ref sheet, ref resolved, .. }
            if sheet == "inv" && resolved == &["instance MN".to_owned()]
    ));
    assert_eq!(state.hierarchy_stack, ["inv"]);
    assert_eq!(state.selected_refdes.as_deref(), Some("MN"));

    // A block naming the top sheet pops back out of the hierarchy.
    let pin = FocusTarget {
        kind: FocusTargetKind::Pin,
        path: Some("/X2/IN".to_owned()),
        ..FocusTarget::instance("ring_osc", "")
    };
    state.apply_semantic_focus(&from_layout(2, vec![pin], None), 1600.0, 1000.0);
    assert!(state.hierarchy_stack.is_empty());
    assert_eq!(state.selected_refdes.as_deref(), Some("X2"));

    // A block naming a subsheet goes straight to it; LVS mismatches resolve like instances.
    let lvs = FocusTarget {
        kind: FocusTargetKind::LvsMismatch,
        net: Some("vdd".to_owned()),
        ..FocusTarget::instance("inv", "/MP")
    };
    assert!(matches!(
        state.apply_semantic_focus(&from_layout(3, vec![lvs], None), 1600.0, 1000.0),
        SemanticFocusOutcome::Applied { ref sheet, ref resolved, .. }
            if sheet == "inv" && resolved.len() == 2
    ));
    assert_eq!(state.selected_refdes.as_deref(), Some("MP"));
    assert_eq!(state.selected_net.as_deref(), Some("vdd"));
}

#[test]
fn bidirectional_round_trip_over_one_shared_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bus = dir.path().join("focus.json");
    let mut schem = WorkbenchState::new(LaunchConfig {
        watch_focus: Some(bus.clone()),
        ..LaunchConfig::default()
    });
    schem.load_file(&fixture("diff_amp")).expect("load");

    // RustSchem -> bus.
    schem.selected_refdes = Some("M3".to_owned());
    focus_layout(&mut schem);
    // A peer (RustLayout) reads it, then answers with the next Lamport seq.
    let mut layout = FocusSession::new("rustlayout");
    let FocusPayload::Semantic(seen) = read_focus_payload(&bus).expect("bus") else {
        panic!("not semantic");
    };
    assert_eq!(layout.observe(&seen), FocusVerdict::Accept);
    let mut reply = from_layout(0, vec![FocusTarget::instance("diff_amp", "/M4")], None);
    layout.stamp(&mut reply, Some(&bus));
    assert_eq!(reply.seq, seen.seq + 1);
    write_focus_message(&bus, &reply).expect("reply");

    // RustLayout -> RustSchem.
    let mut last = None;
    let Some(Ok(FocusPayload::Semantic(incoming))) = poll_focus_payload(&bus, &mut last) else {
        panic!("reply");
    };
    let t0 = Instant::now();
    assert!(matches!(
        schem.apply_semantic_focus(&incoming, 1600.0, 1000.0),
        SemanticFocusOutcome::Applied { .. }
    ));
    assert!(
        t0.elapsed() < Duration::from_millis(300),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(schem.selected_refdes.as_deref(), Some("M4"));
    let json: Value =
        serde_json::from_str(&std::fs::read_to_string(&bus).expect("bus")).expect("json");
    assert_eq!(json["origin"], "rustlayout");
}
