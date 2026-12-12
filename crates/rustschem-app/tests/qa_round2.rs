// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Round-2 live GUI regressions (R2-7 .. R2-11), headless: EM co-simulation from `Run Sim`
//! with S-parameters in the Plot dock, dataset-aware click-to-probe, Plot dock domain guards /
//! compact layout / trace error chips, and the Inspector `Sheet parameters` value width.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rustschem_app::cross_probe::{PlotDomain, plot_domain, plot_domain_mismatch};
use rustschem_app::panels::{
    SHEET_PARAM_MIN_VALUE_W, ViewportBridge, probe_canvas_point, probe_canvas_point_resolved,
    sheet_param_value_width,
};
use rustschem_app::plot_panel::{
    MIN_Y_LABEL_GAP_PX, select_plot_index, trace_error_map, y_tick_target, y_tick_values,
};
use rustschem_app::runner::{collect_painted_text, dock_with_active_tab, drive_headless_frames};
use rustschem_app::tuner::{
    SPARAM_PLOT_NAME, ensure_sparam_plot, is_internal_node, is_sparam_plot, schematic_op_nodes,
    sheet_has_em_blocks, sparam_plot,
};
use rustschem_app::{DockTab, PlotPanelState, TunerSession, WorkbenchState};
use rustschem_core::{PointI64, ResourceLimits};
use rustschem_formats::read_rschem_file;
use rustschem_render::PlotKind;
use rustschem_sim::dataset::TraceVariable;
use rustschem_sim::{
    EmCacheConfig, PlotBlock, RustEmsAdapter, SimDataset, SpAnalysisJson, TraceKind, TraceVector,
};
use rustschem_symbols::SymbolLibrary;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../fixtures/canonical/{name}"))
}

fn real(name: &str, kind: TraceKind, values: Vec<f64>) -> TraceVariable {
    TraceVariable {
        name: name.to_owned(),
        unit: String::new(),
        kind,
        values: TraceVector::Real(values),
    }
}

/// A transient-only dataset (what `lna_28ghz_em` produced before R2-7: `.tran` only).
fn tran_only() -> SimDataset {
    let t: Vec<f64> = (0..256).map(|i| f64::from(i) * 1e-12).collect();
    let v: Vec<f64> = t.iter().map(|x| (2e10 * x).sin()).collect();
    SimDataset {
        plots: vec![PlotBlock {
            title: "tran".into(),
            plot_name: "Transient Analysis".into(),
            is_complex: false,
            num_points: t.len(),
            x_name: Some("time".into()),
            variables: vec![
                real("time", TraceKind::Time, t),
                real("v(rfout)", TraceKind::Voltage, v),
            ],
        }],
        ..SimDataset::default()
    }
}

fn two_port_sp() -> SpAnalysisJson {
    let freqs: Vec<f64> = (1..=50).map(|g| f64::from(g) * 1e9).collect();
    let s_matrices = freqs
        .iter()
        .map(|f| {
            let a = f / 50e9;
            vec![
                (0.3 - 0.2 * a, -0.1),
                (0.01, 0.0),
                (3.0 - a, 1.0),
                (0.2, 0.1 * a),
            ]
        })
        .collect();
    SpAnalysisJson {
        frequencies: freqs.clone(),
        num_ports: 2,
        z0_ohm: vec![50.0, 50.0],
        s_matrices,
        rollett_k: vec![1.2; freqs.len()],
        nf_db: vec![2.5; freqs.len()],
        mag_msg_db: vec![12.0; freqs.len()],
        ..SpAnalysisJson::default()
    }
}

fn plot_state(kind: PlotKind, expressions: &[&str]) -> PlotPanelState {
    let mut plot = PlotPanelState::default();
    plot.active_kind = kind;
    plot.expressions = expressions.iter().map(|e| (*e).to_owned()).collect();
    plot
}

fn rustems_available() -> bool {
    RustEmsAdapter::discover(EmCacheConfig::default()).is_ok()
}

// ---- R2-7: EM co-simulation in Run Sim + S-parameters in the Plot dock ----------------------

#[test]
fn sparam_plot_is_built_once_with_fom_traces() {
    let sp = two_port_sp();
    let plot = sparam_plot(&sp).expect("2-port plot");
    assert_eq!(plot.plot_name, SPARAM_PLOT_NAME);
    assert_eq!(plot.x_name.as_deref(), Some("frequency"));
    for name in ["s11", "s12", "s21", "s22"] {
        let v = plot.variable(name).expect(name);
        assert_eq!(v.kind, TraceKind::SParam);
        assert!(v.values.is_complex() && v.values.len() == 50, "{name}");
    }
    let s21 = plot.variable("s21").unwrap().values.as_complex().unwrap();
    assert!((s21[0].re - (3.0 - 1.0 / 50.0)).abs() < 1e-12 && (s21[0].im - 1.0).abs() < 1e-12);
    for name in ["rollett_k", "nf_db", "mag_msg_db"] {
        assert!(
            plot.variable(name).is_some_and(|v| !v.values.is_complex()),
            "{name}"
        );
    }
    assert!(is_sparam_plot(&plot));

    // Idempotent: appended once, never duplicated (also when the adapter already added one).
    let mut ds = tran_only();
    assert!(ensure_sparam_plot(&mut ds, &sp));
    assert!(!ensure_sparam_plot(&mut ds, &sp));
    let mut adapter_named = tran_only();
    let mut theirs = plot.clone();
    theirs.variables.retain(|v| v.name != "s11");
    adapter_named.plots.push(theirs);
    assert!(!ensure_sparam_plot(&mut adapter_named, &sp));
    assert_eq!(
        ds.plots.iter().filter(|p| is_sparam_plot(p)).count(),
        1,
        "{:?}",
        ds.plots.iter().map(|p| &p.plot_name).collect::<Vec<_>>()
    );
}

#[test]
fn internal_subcircuit_nodes_are_filtered_from_foms() {
    let nodes = BTreeMap::from([
        ("rfout".to_owned(), 0.6),
        ("vdd".to_owned(), 1.2),
        ("xl_d.xcore.a_1".to_owned(), 0.1),
        ("xl_g.xcore.vb_2".to_owned(), 0.2),
    ]);
    let kept = schematic_op_nodes(nodes);
    assert_eq!(kept.keys().collect::<Vec<_>>(), ["rfout", "vdd"]);
    assert!(is_internal_node("xl_d.xcore.a_1") && !is_internal_node("vout"));
}

#[test]
fn em_toggle_defaults_on_only_for_em_sheets() {
    let limits = ResourceLimits::default();
    let lna = read_rschem_file(&fixture("lna_28ghz_em.rschem"), &limits).unwrap();
    let diff = read_rschem_file(&fixture("diff_amp.rschem"), &limits).unwrap();
    assert!(sheet_has_em_blocks(&lna) && !sheet_has_em_blocks(&diff));
    let mut tuner = TunerSession::new();
    assert!(tuner.with_em, "EM co-sim defaults to on");
    assert!(tuner.em_active(&lna) && !tuner.em_active(&diff));
    tuner.with_em = false;
    assert!(!tuner.em_active(&lna));

    // Loading a sheet records its directory so `../RustEMS/...` geometry paths resolve.
    let mut state = WorkbenchState::new(Default::default());
    state.load_file(&fixture("lna_28ghz_em.rschem")).unwrap();
    let dir = state.tuner.sheet_dir.clone().expect("sheet dir");
    assert!(
        dir.is_absolute() && dir.ends_with("fixtures/canonical"),
        "{dir:?}"
    );
    assert!(state.tuner.em_active(&state.db));
}

#[test]
fn em_cosim_off_keeps_the_fast_ideal_model_path() {
    let mut state = WorkbenchState::new(Default::default());
    state.load_file(&fixture("lna_28ghz_em.rschem")).unwrap();
    let (db, symbols) = (state.db.clone(), state.symbols.clone());
    state.tuner.with_em = false;
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..5 {
        let start = Instant::now();
        last = Some(
            state
                .tuner
                .run_sync_step(&db, &symbols)
                .expect("ideal-model run"),
        );
        times.push(start.elapsed());
    }
    times.sort_unstable();
    let p50 = times[2];
    eprintln!("lna_28ghz_em with EM co-sim off: P50 {p50:.2?} over 5 runs");
    let snap = last.unwrap();
    let ds = snap.dataset.as_ref().expect("dataset");
    assert!(!ds.metadata.contains_key("em_blocks"), "{:?}", ds.metadata);
    assert!(snap.op_nodes.keys().all(|n| !is_internal_node(n)));
    assert!(snap.foms.keys().all(|k| !k.contains('.')));
    assert!(p50 < Duration::from_secs(2), "ideal-model P50 {p50:?}");
}

#[test]
fn em_backed_sheet_runs_rustems_cosim_and_exposes_sparams() {
    if !rustems_available() {
        eprintln!("skipped: RustEMS executable not found");
        return;
    }
    let mut state = WorkbenchState::new(Default::default());
    state.load_file(&fixture("lna_28ghz_em.rschem")).unwrap();
    let (db, symbols) = (state.db.clone(), state.symbols.clone());
    let tuner = &mut state.tuner;
    // Persistent cache: the first-ever run extracts the 3 RustEMS spirals (cold), every later
    // run (and every tuner drag) hits the content-addressed cache.
    let cold_t = Instant::now();
    let cold = tuner.run_sync_step(&db, &symbols).expect("EM co-sim run");
    let cold_t = cold_t.elapsed();
    let warm_t = Instant::now();
    let warm = tuner
        .run_sync_step(&db, &symbols)
        .expect("warm EM co-sim run");
    let warm_t = warm_t.elapsed();
    eprintln!(
        "lna_28ghz_em Run Sim with RustEMS: first {cold_t:.2?} ({} ms), warm {warm_t:.2?} ({} ms)",
        cold.elapsed_ms, warm.elapsed_ms
    );
    let ds = warm.dataset.as_ref().expect("dataset");
    assert_eq!(ds.metadata.get("em_blocks").map(String::as_str), Some("3"));
    assert_eq!(
        ds.metadata.get("em_cache_hits").map(String::as_str),
        Some("3"),
        "warm run must hit the EM cache for every spiral"
    );
    let sp = ds
        .plots
        .iter()
        .find(|p| is_sparam_plot(p))
        .expect("S-Parameter Analysis plot in the Plot dock dataset");
    assert_eq!(ds.plots.iter().filter(|p| is_sparam_plot(p)).count(), 1);
    for name in ["s11", "s21", "s22"] {
        assert!(
            sp.variable(name).is_some_and(|v| v.values.is_complex()),
            "{name}"
        );
    }
    assert!(sp.num_points >= 50, "{}", sp.num_points);
    assert!(
        ds.plots.iter().any(|p| plot_domain(p) == PlotDomain::Time),
        "the .tran (Vector-Fit) deck still runs"
    );
    for snap in [&cold, &warm] {
        assert!(!snap.op_nodes.is_empty());
        assert!(
            snap.op_nodes.keys().all(|n| !n.contains('.')),
            "{:?}",
            snap.op_nodes.keys().collect::<Vec<_>>()
        );
        assert!(snap.foms.keys().all(|k| !k.contains('.')));
    }
    assert!(warm.op_nodes.contains_key("rfout"), "{:?}", warm.op_nodes);
    assert!(
        warm_t < Duration::from_secs(10),
        "warm (cached) EM co-sim took {warm_t:?}"
    );

    // Smith / Bode on the EM dataset: S-parameters are selected automatically.
    let mut plot = plot_state(PlotKind::Smith, &["v(rfout)"]);
    let build = plot.build_plot(Some(ds), 900, 400);
    assert!(build.domain_error.is_none(), "{build:?}");
    let names: Vec<&str> = build
        .spec
        .complex_series
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["s11", "s21", "s22"]);
    plot.active_kind = PlotKind::Bode;
    let build = plot.build_plot(Some(ds), 900, 400);
    assert!(build.domain_error.is_none() && !build.spec.complex_series.is_empty());
}

// ---- R2-9: Plot dock domain guard, auto analysis, compact ticks -----------------------------

#[test]
fn bode_on_transient_only_dataset_is_a_clean_domain_error() {
    let ds = tran_only();
    let plot = plot_state(PlotKind::Bode, &[]);
    let build = plot.build_plot(Some(&ds), 900, 300);
    assert_eq!(
        build.domain_error.as_deref(),
        Some(
            "Bode requires an AC or S-Parameter analysis (active dataset has: Transient Analysis)"
        )
    );
    assert!(build.spec.complex_series.is_empty() && build.spec.real_series.is_empty());
    let msg = plot_state(PlotKind::Smith, &[])
        .build_plot(Some(&ds), 900, 300)
        .domain_error
        .expect("Smith of a transient");
    assert!(
        msg.starts_with("Smith requires complex S-parameters") && msg.contains("Transient"),
        "{msg}"
    );
    // FFT / Eye need a transient: an S-parameter-only dataset is refused.
    let mut sp_only = SimDataset::default();
    sp_only.plots.push(sparam_plot(&two_port_sp()).unwrap());
    for kind in [PlotKind::Fft, PlotKind::Eye] {
        let msg = plot_domain_mismatch(&sp_only, select_plot_index(&sp_only, kind), kind)
            .unwrap_or_else(|| panic!("{kind:?} accepted an S-parameter sweep"));
        assert!(msg.contains("S-Parameter Analysis"), "{msg}");
    }
    // Waveform still draws the transient.
    let wave = PlotPanelState::default().build_plot(Some(&ds), 900, 300);
    assert!(wave.domain_error.is_none() && !wave.spec.real_series.is_empty());

    // Headless Plot dock: the empty state is painted, never a pHz axis or -6000 dB.
    let mut state = WorkbenchState::new(Default::default());
    state.last_dataset = Some(ds);
    let mut bridge = ViewportBridge::default();
    bridge.plot_panel.active_kind = PlotKind::Bode;
    let mut dock = dock_with_active_tab(DockTab::Plot);
    let (out, _) = drive_headless_frames(&mut state, &mut dock, &mut bridge, &[], 3);
    let text = collect_painted_text(&out.shapes);
    assert!(
        text.contains("Bode requires an AC or S-Parameter analysis"),
        "{text}"
    );
    assert!(!text.contains("pHz") && !text.contains("-6000"), "{text}");
}

#[test]
fn auto_analysis_is_smart_per_plot_kind() {
    let mut ds = tran_only();
    let freqs: Vec<f64> = (0..40)
        .map(|i| 10f64.powf(3.0 + f64::from(i) * 0.1))
        .collect();
    let mut ac_v = TraceVector::Complex(vec![Default::default(); freqs.len()]);
    if let TraceVector::Complex(zs) = &mut ac_v {
        for (z, f) in zs.iter_mut().zip(&freqs) {
            z.re = 1.0 / (1.0 + (f / 1e5).powi(2));
            z.im = -(f / 1e5) / (1.0 + (f / 1e5).powi(2));
        }
    }
    ds.plots.push(PlotBlock {
        title: "ac".into(),
        plot_name: "AC Analysis".into(),
        is_complex: true,
        num_points: freqs.len(),
        x_name: Some("frequency".into()),
        variables: vec![
            real("frequency", TraceKind::Frequency, freqs),
            TraceVariable {
                name: "v(out)".into(),
                unit: "V".into(),
                kind: TraceKind::Voltage,
                values: ac_v,
            },
        ],
    });
    ds.plots.push(sparam_plot(&two_port_sp()).unwrap());
    let name = |kind| {
        ds.plots[select_plot_index(&ds, kind).unwrap()]
            .plot_name
            .clone()
    };
    assert_eq!(name(PlotKind::Smith), SPARAM_PLOT_NAME);
    assert_eq!(name(PlotKind::Bode), "AC Analysis");
    for kind in [PlotKind::Waveform, PlotKind::Fft, PlotKind::Eye] {
        assert_eq!(name(kind), "Transient Analysis", "{kind:?}");
    }
    // Smith with only time-domain probes: s11 / s21 / s22 are shown automatically...
    let mut plot = plot_state(PlotKind::Smith, &["v(rfout)"]);
    assert!(plot.effective_expressions(&ds).is_empty());
    let build = plot.build_plot(Some(&ds), 800, 400);
    assert_eq!(build.expressions, ["s11", "s21", "s22"]);
    // ...but an explicit S-parameter trace is respected.
    plot.expressions.push("s22".into());
    let build = plot.build_plot(Some(&ds), 800, 400);
    assert_eq!(build.expressions, ["v(rfout)", "s22"]);
    // Bode picks the AC block, never the transient.
    plot.active_kind = PlotKind::Bode;
    plot.expressions = vec!["v(out)".into()];
    let build = plot.build_plot(Some(&ds), 800, 400);
    assert_eq!(build.plot_index, Some(1));
    assert!(
        build.domain_error.is_none() && build.errors.is_empty(),
        "{build:?}"
    );
}

#[test]
fn compact_dock_y_ticks_never_overlap() {
    assert_eq!(y_tick_target(30.0), 2);
    assert_eq!(y_tick_target(150.0), 6);
    assert_eq!(y_tick_target(1000.0), 6);
    // Bode panes of a ~150 px bottom dock are ~35-55 px tall.
    for h in [28.0_f32, 35.0, 44.0, 55.0, 70.0, 94.0, 150.0, 400.0] {
        for (lo, hi) in [
            (-40.0, 20.0),
            (-300.0, 0.0),
            (-6.0, 0.5),
            (0.0, 1.2),
            (-0.08, 1.31),
            (1e-6, 3e-6),
        ] {
            let ticks = y_tick_values(lo, hi, h);
            assert!(!ticks.is_empty(), "{lo}..{hi} @ {h}px");
            assert!(ticks.len() <= 7, "{ticks:?}");
            for w in ticks.windows(2) {
                let gap = ((w[1] - w[0]) / (hi - lo)) as f32 * h;
                assert!(
                    gap >= MIN_Y_LABEL_GAP_PX - 1e-3,
                    "{lo}..{hi} @ {h}px: {ticks:?} gap {gap}"
                );
            }
        }
    }
}

#[test]
fn failed_trace_expressions_are_flagged_not_dropped() {
    let ds = tran_only();
    let plot = plot_state(PlotKind::Waveform, &["v(rfout)", "i(M1.D)", "v(nope)"]);
    let errors = plot.trace_errors_for(Some(&ds));
    assert!(!errors.contains_key("v(rfout)"));
    assert!(
        errors.contains_key("i(M1.D)") && errors.contains_key("v(nope)"),
        "{errors:?}"
    );
    assert_eq!(
        trace_error_map(
            &["a".to_owned(), "b".to_owned()],
            &["b: missing voltage/current trace".to_owned()]
        ),
        BTreeMap::from([("b".to_owned(), "missing voltage/current trace".to_owned())])
    );

    // The chip bar paints a warning marker on the failing traces.
    let mut state = WorkbenchState::new(Default::default());
    state.last_dataset = Some(ds);
    let mut bridge = ViewportBridge::default();
    bridge.plot_panel.expressions = plot.expressions.clone();
    let mut dock = dock_with_active_tab(DockTab::Plot);
    let (out, _) = drive_headless_frames(&mut state, &mut dock, &mut bridge, &[], 3);
    let text = collect_painted_text(&out.shapes);
    assert!(text.contains("\u{26a0} i(M1.D)"), "{text}");
    assert!(text.contains("\u{26a0} v(nope)") && !text.contains("\u{26a0} v(rfout)"));
    assert!(bridge.plot_panel.trace_errors.contains_key("i(M1.D)"));
    // The Y quantity lives in the header strip, not on the traces.
    assert!(
        text.contains("Waveform: Transient Analysis  \u{b7}  "),
        "{text}"
    );
}

// ---- R2-8: dataset-aware click-to-probe ------------------------------------------------------

fn pin_world(state: &WorkbenchState, refdes: &str, pin: &str) -> PointI64 {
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
        .unwrap_or_else(|| panic!("{refdes}.{pin}"))
}

#[test]
fn probe_resolves_source_currents_and_falls_back_for_unsaved_pins() {
    let mut state = WorkbenchState::new(Default::default());
    state.load_file(&fixture("diff_amp.rschem")).unwrap();
    let vdd_p = pin_world(&state, "V_DD", "P");
    let vdd_n = pin_world(&state, "V_DD", "N");
    let m1_d = pin_world(&state, "M1", "D");

    // Before Run Sim the pre-simulation workflow keeps `i(inst.pin)`.
    let mut plot = PlotPanelState::default();
    let pre = probe_canvas_point_resolved(&state, &mut plot, m1_d).expect("hit");
    assert_eq!(pre.expr.as_deref(), Some("i(M1.D)"));
    assert!(pre.notes.is_empty());
    let mut raw = PlotPanelState::default();
    assert_eq!(
        probe_canvas_point(&state, &mut raw, vdd_p).as_deref(),
        Some("i(V_DD.P)")
    );

    // Live Run Sim (OP + AC + TRAN) through the same tuner path as the GUI.
    let (db, symbols) = (state.db.clone(), SymbolLibrary::builtin());
    let snapshot = state
        .tuner
        .run_sync_step(&db, &symbols)
        .expect("diff_amp sim");
    state.op_nodes = snapshot.op_nodes;
    state.op_devices = snapshot.op_devices;
    state.last_dataset = snapshot.dataset;

    let mut plot = PlotPanelState::default();
    let p = probe_canvas_point_resolved(&state, &mut plot, vdd_p).expect("V_DD.P");
    assert_eq!(p.expr.as_deref(), Some("i(V_DD)"), "{p:?}");
    assert_eq!(p.net.as_deref(), Some("vdd"));
    assert!(
        p.notes
            .iter()
            .any(|n| n.contains("i(V_DD) = ") && n.contains("(DC)") && n.contains("net vdd = ")),
        "{:?}",
        p.notes
    );
    assert!(
        p.notes
            .iter()
            .all(|n| !n.contains("no operating point yet"))
    );
    let n = probe_canvas_point_resolved(&state, &mut plot, vdd_n).expect("V_DD.N");
    assert_eq!(n.expr.as_deref(), Some("-i(V_DD)"), "{n:?}");

    let m = probe_canvas_point_resolved(&state, &mut plot, m1_d).expect("M1.D");
    assert_eq!(m.expr.as_deref(), Some("v(n1)"), "{m:?}");
    assert!(
        m.notes
            .iter()
            .any(|n| n.contains("i(M1.D) not saved by simulator; probing net voltage v(n1)")),
        "{:?}",
        m.notes
    );
    assert_eq!(plot.expressions, ["i(V_DD)", "-i(V_DD)", "v(n1)"]);
    // Every probed trace evaluates: nothing silently fails to draw.
    let errors = plot.trace_errors_for(state.last_dataset.as_ref());
    assert!(errors.is_empty(), "{errors:?}");
    let spec = plot.build_plot_spec(&state, 900, 400);
    assert_eq!(spec.real_series.len(), 3, "{:?}", spec.real_series.len());
}

// ---- R2-11: Inspector `Sheet parameters` value boxes ------------------------------------------

#[test]
fn sheet_parameter_values_are_not_clipped() {
    assert!(sheet_param_value_width(120.0, 30.0) >= SHEET_PARAM_MIN_VALUE_W);
    assert!(sheet_param_value_width(f32::INFINITY, 30.0) <= 160.0);
    assert!((sheet_param_value_width(300.0, 30.0) - 160.0).abs() < 1e-3);

    let mut state = WorkbenchState::new(Default::default());
    state.load_file(&fixture("lna_28ghz_em.rschem")).unwrap();
    let mut bridge = ViewportBridge::default();
    let mut dock = dock_with_active_tab(DockTab::Inspector);
    let (out, _) = drive_headless_frames(&mut state, &mut dock, &mut bridge, &[], 3);
    // egui 0.37 clips a TextEdit's galley to the text atom itself, so measure against the
    // field's frame: the smallest row-height rect painted behind the value.
    let frames: Vec<egui::Rect> = out
        .shapes
        .iter()
        .filter_map(|c| match &c.shape {
            egui::Shape::Rect(r) if r.rect.height() < 40.0 && r.rect.width() < 400.0 => {
                Some(r.rect)
            }
            _ => None,
        })
        .collect();
    let mut checked = 0;
    for clipped in &out.shapes {
        let egui::Shape::Text(t) = &clipped.shape else {
            continue;
        };
        let text = t.galley.text();
        if !["0.13u", "0.62", "32u"].contains(&text) {
            continue;
        }
        let text_rect = t.galley.rect.translate(t.pos.to_vec2());
        let Some(frame) = frames
            .iter()
            .filter(|f| f.contains(text_rect.left_center()))
            .min_by(|a, b| a.width().total_cmp(&b.width()))
        else {
            continue;
        };
        eprintln!(
            "sheet parameter `{text}`: value box {:.1} px wide",
            frame.width()
        );
        assert!(
            frame.width() >= SHEET_PARAM_MIN_VALUE_W - 0.5,
            "`{text}` value box only {} px",
            frame.width()
        );
        assert!(
            text_rect.right() <= frame.right() + 0.5,
            "`{text}` clipped: text ends at {}, box ends at {}",
            text_rect.right(),
            frame.right()
        );
        checked += 1;
    }
    assert!(
        checked >= 2,
        "sheet parameter values not painted ({checked})"
    );
}
