// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Round-2 rendering regressions: collision-free OP / Adjoint device badges (R2-10), the
//! steady-state Eye unit interval and FFT auto-range on a startup-delayed oscillator, and the
//! temperature-sweep axis caption (R2-9).

use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::path::Path;

use rustschem_core::{ResourceLimits, SchematicDb};
use rustschem_formats::read_rschem_file;
use rustschem_render::plot::{estimate_eye_unit_interval, estimate_steady_period, fft_auto_x_max};
use rustschem_render::{
    DeviceOpBadge, DisplayList, LayerGroup, MathTextRun, OverlayData, PlotKind, PlotSpec,
    RealSeries, RenderOptions, TextAlign, ThemePalette, build_display_list, measure_math_run_mgu,
    render_plot_svg,
};
use rustschem_symbols::SymbolLibrary;

const OP_TEXT: &str = "Vgs=-0.57V Id=120\u{b5}A SAT";
const ADJ_TEXT: &str = "\u{2202}V/\u{2202}w = -1.69e+5";

fn canonical(name: &str) -> SchematicDb {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(format!("{name}.rschem"));
    read_rschem_file(&path, &ResourceLimits::default()).unwrap()
}

/// Every instance of the active sheet gets a long OP badge and an Adjoint badge (worst case:
/// the GUI shows both after `Run Sim` + `Adjoint`).
fn overlays_for(db: &SchematicDb) -> OverlayData {
    let mut device_ops = BTreeMap::new();
    let mut adjoint_badges = BTreeMap::new();
    for (_, inst) in db.instances.iter() {
        device_ops.insert(
            inst.refdes.clone(),
            DeviceOpBadge {
                summary: OP_TEXT.to_owned(),
                warning: false,
            },
        );
        adjoint_badges.insert(inst.refdes.clone(), ADJ_TEXT.to_owned());
    }
    OverlayData {
        device_ops,
        adjoint_badges,
        ..OverlayData::default()
    }
}

fn compile_with_badges(db: &SchematicDb, theme: &ThemePalette) -> DisplayList {
    let opts = RenderOptions {
        overlays: overlays_for(db),
        ..RenderOptions::default()
    };
    build_display_list(db, &SymbolLibrary::builtin(), theme, &opts).unwrap()
}

/// Pill rectangles `[min_x, min_y, max_x, max_y]` (MGU) of the OP / Adjoint badges, rebuilt
/// from their label primitive (left-aligned, `2_400` MGU inside the pill's left edge).
fn badge_pills(list: &DisplayList, theme: &ThemePalette) -> Vec<(String, [f64; 4])> {
    list.texts
        .iter()
        .filter(|t| t.layer == LayerGroup::Annotations && t.h_align == TextAlign::Left)
        .filter_map(|t| {
            let text = t.run.plain_text();
            (text == OP_TEXT || text == ADJ_TEXT).then(|| {
                assert!((t.size_pt - theme.badge_pt).abs() < 1e-9);
                let tw = measure_math_run_mgu(&MathTextRun::plain(&text), t.size_pt);
                let half_h = t.size_pt * 720.0;
                let x0 = t.anchor[0] - 2_400.0;
                (
                    text,
                    [
                        x0,
                        t.anchor[1] - half_h,
                        x0 + tw + 4_800.0,
                        t.anchor[1] + half_h,
                    ],
                )
            })
        })
        .collect()
}

fn intersects(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

#[test]
fn op_and_adjoint_badges_never_collide() {
    let theme = ThemePalette::paper_light();
    for name in ["diff_amp", "folded_cascode_ota", "bandgap", "lna_28ghz_em"] {
        let db = canonical(name);
        let expected = 2 * db.instances.len();
        let list = compile_with_badges(&db, &theme);
        let pills = badge_pills(&list, &theme);
        assert_eq!(pills.len(), expected, "{name}: every badge is drawn");
        let mut collisions = Vec::new();
        for (i, (ta, a)) in pills.iter().enumerate() {
            for (tb, b) in &pills[i + 1..] {
                if intersects(*a, *b) {
                    collisions.push(format!("{ta} {a:?} x {tb} {b:?}"));
                }
            }
        }
        assert!(collisions.is_empty(), "{name}: {collisions:#?}");
        // Deterministic: the same overlay always lands in the same place.
        assert_eq!(
            pills,
            badge_pills(&compile_with_badges(&db, &theme), &theme)
        );
    }
}

#[test]
fn mirrored_pair_badges_face_away_from_each_other() {
    // diff_amp: M3 (MY) and M4 (R0) are a mirrored current-mirror pair facing each other.
    let theme = ThemePalette::paper_light();
    let db = canonical("diff_amp");
    let inst = |r: &str| db.instances.get(db.find_instance(r).unwrap()).unwrap();
    let (m3, m4) = (inst("M3"), inst("M4"));
    assert!(m3.transform.is_mirrored() && !m4.transform.is_mirrored());
    let only = |refdes: &str| OverlayData {
        device_ops: BTreeMap::from([(
            refdes.to_owned(),
            DeviceOpBadge {
                summary: OP_TEXT.to_owned(),
                warning: false,
            },
        )]),
        adjoint_badges: BTreeMap::from([(refdes.to_owned(), ADJ_TEXT.to_owned())]),
        ..OverlayData::default()
    };
    let pills_of = |refdes: &str| {
        let opts = RenderOptions {
            overlays: only(refdes),
            ..RenderOptions::default()
        };
        let list = build_display_list(&db, &SymbolLibrary::builtin(), &theme, &opts).unwrap();
        badge_pills(&list, &theme)
    };
    let (left, right) = (pills_of("M3"), pills_of("M4"));
    assert_eq!((left.len(), right.len()), (2, 2));
    for (_, pill) in &left {
        assert!(
            pill[2] < m3.origin.x as f64,
            "M3 badge {pill:?} not on its left"
        );
    }
    for (_, pill) in &right {
        assert!(
            pill[0] > m4.origin.x as f64,
            "M4 badge {pill:?} not on its right"
        );
    }
    for (_, a) in &left {
        for (_, b) in &right {
            assert!(!intersects(*a, *b), "{a:?} x {b:?}");
        }
    }
}

/// Ring-oscillator-like record: ~1 ns of fast start-up glitches (81 ps half period), then a
/// steady 272.7 ps oscillation, sampled every 1 ps (Nyquist 500 GHz).
fn startup_delayed_oscillator() -> (Vec<f64>, Vec<f64>, f64) {
    let period = 272.7e-12;
    let dt = 1e-12;
    let n = 5_000;
    let t: Vec<f64> = (0..n).map(|i| f64::from(i) * dt).collect();
    let v = t
        .iter()
        .map(|&x| {
            let phase = if x < 1.0e-9 {
                TAU * x / 162e-12
            } else {
                TAU * x / period
            };
            0.6 + 0.6 * (4.0 * phase.sin()).tanh()
        })
        .collect();
    (t, v, period)
}

fn series(name: &str, x: Vec<f64>, y: Vec<f64>) -> RealSeries {
    RealSeries {
        name: name.into(),
        x,
        y,
        envelope: vec![],
        unit_y: "V".into(),
        axis_group: 0,
    }
}

#[test]
fn eye_unit_interval_uses_the_steady_state_window() {
    let (t, v, period) = startup_delayed_oscillator();
    let p = estimate_steady_period(&t, &v).expect("periodic");
    assert!((p - period).abs() < 0.02 * period, "period {p:e}");
    let ui = estimate_eye_unit_interval(&t, &v).expect("ui");
    assert!(
        (ui - 0.5 * period).abs() < 0.02 * period,
        "UI {ui:e} must come from the steady oscillation, not the 81 ps start-up glitch"
    );
    let spec = PlotSpec {
        kind: PlotKind::Eye,
        x_label: "Time (s)".into(),
        real_series: vec![series("v(out)", t, v)],
        eye_unit_interval_s: None,
        ..PlotSpec::default()
    };
    let (_, summary) = render_plot_svg(&spec, &ThemePalette::paper_light()).unwrap();
    let eye = summary.eye.expect("eye metrics");
    assert!((eye.unit_interval_s - ui).abs() < 1e-15, "{eye:?}");
    assert!(eye.eye_height > 0.5 && eye.traces_folded > 10, "{eye:?}");
}

#[test]
fn fft_auto_range_caps_at_a_clean_multiple_of_the_fundamental() {
    let (t, v, period) = startup_delayed_oscillator();
    let f0 = 1.0 / period;
    // Synthetic one-sided spectrum on the 1 ps grid: tone at f0, odd harmonics, noise floor.
    let df = 1.0 / 5e-9;
    let freq: Vec<f64> = (0..=2_500).map(|k| f64::from(k) * df).collect();
    let db: Vec<f64> = freq
        .iter()
        .map(|&f| {
            let h = f / f0;
            let near = (h - h.round()).abs() * f0 < df && h.round() as i64 % 2 == 1;
            if near { -6.0 * h.round() } else { -120.0 }
        })
        .collect();
    let x_max = fft_auto_x_max(&freq, &db).expect("Nyquist 500 GHz >> 20 f0");
    assert!(
        (10.0 * f0..=15.0 * f0).contains(&x_max),
        "auto x-range {x_max:e} vs f0 {f0:e}"
    );
    let mantissa = x_max / 10f64.powf(x_max.log10().floor());
    assert!(
        [1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0]
            .iter()
            .any(|m| (mantissa - m).abs() < 1e-9),
        "{x_max:e} is not a clean value"
    );
    // A spectrum already within 20x of its fundamental keeps the full range.
    assert_eq!(fft_auto_x_max(&freq[..60], &db[..60]), None);

    // End to end: the FFT plot's metrics are unchanged by the view cap.
    let spec = PlotSpec {
        kind: PlotKind::Fft,
        x_label: "Time (s)".into(),
        real_series: vec![series("v(out)", t, v)],
        ..PlotSpec::default()
    };
    let (svg, summary) = render_plot_svg(&spec, &ThemePalette::paper_light()).unwrap();
    let m = summary.fft.expect("fft metrics");
    assert!(
        (m.fundamental_hz - f0).abs() < 0.05 * f0,
        "fundamental {:e} vs {f0:e}",
        m.fundamental_hz
    );
    // x tick labels (`0 Hz`, `5 GHz`, ... `40 GHz`): the axis stops near 11 f0, not 500 GHz.
    let ghz_ticks: Vec<f64> = svg
        .split("</text>")
        .filter_map(|s| s.rsplit('>').next()?.strip_suffix(" GHz")?.parse().ok())
        .filter(|g: &f64| g.fract() == 0.0)
        .collect();
    let top = ghz_ticks.iter().copied().fold(0.0, f64::max) * 1e9;
    assert!(
        (9.0 * f0..=15.0 * f0).contains(&top),
        "FFT x axis tops at {top:e} Hz ({ghz_ticks:?}), f0 {f0:e}"
    );
    // Clipped FFT polyline must never spill past the right border of the plot area into the legend.
    let mut max_trace_x = 0.0_f64;
    for seg in svg.split("<polyline ") {
        if let Some(pts) = seg
            .split("points=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
        {
            for pair in pts.split_whitespace() {
                if let Some(x) = pair.split(',').next().and_then(|v| v.parse::<f64>().ok()) {
                    max_trace_x = max_trace_x.max(x);
                }
            }
        }
    }
    assert!(
        max_trace_x <= spec.width_px as f64 - 200.0,
        "FFT trace spilled past plot pane into legend margin: max_x={max_trace_x:.1}"
    );
}

#[test]
fn temperature_sweep_axis_reads_degrees_celsius() {
    let temps: Vec<f64> = (-40..=125).step_by(5).map(f64::from).collect();
    let vref: Vec<f64> = temps
        .iter()
        .map(|t| 1.2 + 1e-6 * (t - 27.0).powi(2))
        .collect();
    for x_label in ["temp", "Temperature"] {
        let spec = PlotSpec {
            kind: PlotKind::Waveform,
            x_label: x_label.into(),
            real_series: vec![series("v(vref)", temps.clone(), vref.clone())],
            ..PlotSpec::default()
        };
        let (svg, _) = render_plot_svg(&spec, &ThemePalette::paper_light()).unwrap();
        assert!(svg.contains("Temperature (\u{b0}C)"), "{x_label}");
        assert!(!svg.contains(">temp<"), "{x_label}");
    }
}
