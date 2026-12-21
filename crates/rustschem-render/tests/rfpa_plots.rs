// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Verification of the five Phase 4 RF/PA Paper & Ink plot modes:
//! `LoadPullSmith`, `StabilityCircles`, `DynamicLoadLine`, `PaPowerSweep`, and `Polar`.

use std::f64::consts::TAU;

use rustschem_render::{
    ComplexSeries, ContourSet, PlotKind, PlotSpec, RealSeries, RfPlotData, SoaBox, ThemePalette,
    compute_stability_circles, paint_rf_scene, render_plot_pdf, render_plot_rgba, render_plot_svg,
};

fn build_rf_specs() -> Vec<PlotSpec> {
    // 1. Load-pull Smith (3 rings x 8 pts + center around Γopt = (0.35, 0.25))
    let mut pae = Vec::new();
    let mut pout = Vec::new();
    let mut dots = Vec::new();
    let mut add = |re: f64, im: f64| {
        let d_pae = ((re - 0.35).powi(2) + (im - 0.25).powi(2)).sqrt();
        let d_po = ((re - 0.20).powi(2) + (im + 0.10).powi(2)).sqrt();
        pae.push([re, im, (42.0 - 38.0 * d_pae * d_pae).max(2.0)]);
        pout.push([re, im, 18.5 - 9.0 * d_po * d_po]);
        let sev = if re > 0.5 && im > 0.2 {
            2.0
        } else if re > 0.4 {
            1.0
        } else {
            0.0
        };
        dots.push([re, im, sev]);
    };
    add(0.0, 0.0);
    for r in [0.2, 0.4, 0.6] {
        for k in 0..8 {
            let th = TAU * (k as f64) / 8.0;
            add(r * th.cos(), r * th.sin());
        }
    }
    let load_pull = PlotSpec {
        kind: PlotKind::LoadPullSmith,
        title: "28 GHz PA Load Pull".into(),
        width_px: 1000,
        height_px: 640,
        z0_ohm: 50.0,
        rf: Some(RfPlotData {
            contours: vec![
                ContourSet {
                    label: "PAE".into(),
                    unit: "%".into(),
                    color_slot: 1,
                    levels: vec![],
                    samples: pae,
                },
                ContourSet {
                    label: "Pout".into(),
                    unit: "dBm".into(),
                    color_slot: 0,
                    levels: vec![],
                    samples: pout,
                },
            ],
            sample_dots: dots,
            gamma_opt: Some([0.35, 0.25]),
            freq_hz: Some(28e9),
            pin_dbm: Some(2.0),
            opt_label: Some("42.0 % PAE".into()),
            ..RfPlotData::default()
        }),
        ..PlotSpec::default()
    };

    // 2. Stability circles auto-computed from 2-port S-parameters (conditionally stable sample)
    let freqs = vec![24e9, 28e9, 32e9];
    let stability = PlotSpec {
        kind: PlotKind::StabilityCircles,
        title: "28 GHz Stability Circles".into(),
        width_px: 1000,
        height_px: 640,
        complex_series: vec![
            ComplexSeries {
                name: "s11".into(),
                freq_hz: freqs.clone(),
                values: vec![(0.65, -0.35), (0.60, -0.40), (0.55, -0.45)],
            },
            ComplexSeries {
                name: "s12".into(),
                freq_hz: freqs.clone(),
                values: vec![(0.08, 0.05), (0.09, 0.06), (0.10, 0.07)],
            },
            ComplexSeries {
                name: "s21".into(),
                freq_hz: freqs.clone(),
                values: vec![(-2.5, 3.0), (-2.2, 2.8), (-1.9, 2.5)],
            },
            ComplexSeries {
                name: "s22".into(),
                freq_hz: freqs,
                values: vec![(0.55, -0.25), (0.50, -0.30), (0.48, -0.32)],
            },
        ],
        ..PlotSpec::default()
    };

    // 3. Dynamic load line with SOA box + hyperbola
    let mut vce = Vec::new();
    let mut ic = Vec::new();
    for k in 0..=128 {
        let th = TAU * (k as f64) / 128.0;
        vce.push(1.8 + 1.1 * th.cos() + 0.15 * (2.0 * th).cos());
        ic.push((0.045 - 0.040 * (th - 0.25).cos()).max(0.0));
    }
    let load_line = PlotSpec {
        kind: PlotKind::DynamicLoadLine,
        title: "Dynamic Load Line".into(),
        x_label: "Vce (V)".into(),
        y_label: "Ic (A)".into(),
        width_px: 1000,
        height_px: 640,
        real_series: vec![RealSeries {
            name: "Q2a".into(),
            x: vce,
            y: ic,
            envelope: vec![],
            unit_y: "A".into(),
            axis_group: 0,
        }],
        rf: Some(RfPlotData {
            soa_limits: Some(SoaBox {
                v_max: Some(3.7),
                v_min: Some(0.0),
                i_max: Some(0.10),
                i_min: Some(0.0),
                p_diss_max_w: Some(0.25),
                label: Some("npn13G2v".into()),
            }),
            ..RfPlotData::default()
        }),
        ..PlotSpec::default()
    };

    // 4. PA Power Sweep (cubic compression, SS gain = 15 dB, Psat ~ 17 dBm)
    let mut pin = Vec::new();
    let mut pout_s = Vec::new();
    let mut gain_s = Vec::new();
    let mut pae_s = Vec::new();
    let mut ampm_s = Vec::new();
    for i in -15..=8 {
        let p = f64::from(i);
        let comp = 1.0 / (1.0 + 10.0_f64.powf((p - 2.0) / 8.0));
        let g = 15.0 + 10.0 * comp.log10();
        let po = p + g;
        let po_w = 10.0_f64.powf((po - 30.0) / 10.0);
        let pi_w = 10.0_f64.powf((p - 30.0) / 10.0);
        let pdc = 0.08 + 0.4 * po_w;
        pin.push(p);
        pout_s.push(po);
        gain_s.push(g);
        pae_s.push(100.0 * (po_w - pi_w) / pdc);
        ampm_s.push(-2.5 * (1.0 - comp) * 10.0);
    }
    let pa_sweep = PlotSpec {
        kind: PlotKind::PaPowerSweep,
        title: "28 GHz PA Power Sweep".into(),
        width_px: 1000,
        height_px: 720,
        real_series: vec![
            RealSeries {
                name: "Pout".into(),
                x: pin.clone(),
                y: pout_s,
                envelope: vec![],
                unit_y: "dBm".into(),
                axis_group: 0,
            },
            RealSeries {
                name: "Gain".into(),
                x: pin.clone(),
                y: gain_s,
                envelope: vec![],
                unit_y: "dB".into(),
                axis_group: 0,
            },
            RealSeries {
                name: "PAE".into(),
                x: pin.clone(),
                y: pae_s,
                envelope: vec![],
                unit_y: "%".into(),
                axis_group: 1,
            },
            RealSeries {
                name: "AM-PM".into(),
                x: pin,
                y: ampm_s,
                envelope: vec![],
                unit_y: "deg".into(),
                axis_group: 2,
            },
        ],
        ..PlotSpec::default()
    };

    // 5. Polar plot
    let polar = PlotSpec {
        kind: PlotKind::Polar,
        title: "S21 Polar".into(),
        width_px: 900,
        height_px: 640,
        complex_series: vec![ComplexSeries {
            name: "S21".into(),
            freq_hz: (0..=20).map(|i| 10e9 + f64::from(i) * 2e9).collect(),
            values: (0..=20)
                .map(|i| {
                    let th = -0.15 * f64::from(i);
                    let r = 0.8 + 0.05 * f64::from(i);
                    (r * th.cos(), r * th.sin())
                })
                .collect(),
        }],
        ..PlotSpec::default()
    };

    vec![load_pull, stability, load_line, pa_sweep, polar]
}

#[test]
fn rfpa_five_modes_render_deterministically_svg_pdf_png() {
    let specs = build_rf_specs();
    for theme_name in ["paper-light", "signal-forge-dark"] {
        let theme = ThemePalette::builtin(theme_name).unwrap();
        for spec in &specs {
            let (svg1, sum1) = render_plot_svg(spec, &theme).unwrap();
            let (svg2, _) = render_plot_svg(spec, &theme).unwrap();
            assert_eq!(svg1, svg2, "SVG nondeterminism for {:?}", spec.kind);
            assert!(svg1.starts_with("<svg") && svg1.contains(&spec.title));

            let (pdf1, _) = render_plot_pdf(spec, &theme).unwrap();
            let (pdf2, _) = render_plot_pdf(spec, &theme).unwrap();
            assert_eq!(pdf1, pdf2, "PDF nondeterminism for {:?}", spec.kind);
            assert!(pdf1.starts_with(b"%PDF-"));

            let (rgba1, _) = render_plot_rgba(spec, &theme).unwrap();
            let (rgba2, _) = render_plot_rgba(spec, &theme).unwrap();
            assert_eq!(
                rgba1.pixels, rgba2.pixels,
                "PNG nondeterminism for {:?}",
                spec.kind
            );
            assert_eq!((rgba1.width, rgba1.height), (spec.width_px, spec.height_px));

            let mut prims = 0usize;
            paint_rf_scene(spec, &theme, |_, _, _| prims += 1).unwrap();
            assert!(prims > 20, "expected >20 primitives for {:?}", spec.kind);

            let rf = sum1.rf.expect("rf summary");
            match spec.kind {
                PlotKind::LoadPullSmith => {
                    assert!(rf.contour_segments.unwrap_or(0) > 40);
                    assert_eq!(rf.gamma_opt, Some([0.35, 0.25]));
                }
                PlotKind::StabilityCircles => {
                    assert!(rf.rollett_k_min.is_some_and(f64::is_finite));
                    assert!(rf.mu1_min.is_some_and(f64::is_finite));
                }
                PlotKind::DynamicLoadLine => {
                    assert_eq!(rf.soa_violated, Some(false));
                }
                PlotKind::PaPowerSweep => {
                    let m = rf.pa_markers.expect("pa markers");
                    assert!(m.ip1db_dbm.is_some());
                    assert!(m.op1db_dbm.is_some());
                    assert!(m.pae_peak_pct.is_some_and(|p| p > 5.0));
                }
                PlotKind::Polar => {}
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn stability_circle_formula_matches_pozar_reference() {
    // Passive symmetric lossless-like 2-port: |S11|=0.2, |S21|=0.8 -> unconditionally stable K > 1.
    let st = compute_stability_circles((0.2, 0.0), (0.8, 0.0), (0.8, 0.0), (0.2, 0.0)).unwrap();
    // Delta = 0.04 - 0.64 = -0.60, |Delta|^2 = 0.36; K = (1 - 0.04 - 0.04 + 0.36) / 1.28 = 1.0
    assert!((st.rollett_k - 1.0).abs() < 1e-12, "K={}", st.rollett_k);
    assert!((st.mu1 - 1.0).abs() < 1e-12, "mu1={}", st.mu1);
    // Cs = (-1, 0), Rs = 2.0: circle |Gamma + 1| = 2 encloses Gamma = 0 and |S22| = 0.2 < 1,
    // so the interior is stable (`center_unstable == false`) and the exterior is unstable.
    assert!((st.source_center[0] + 1.0).abs() < 1e-12 && st.source_center[1].abs() < 1e-12);
    assert!((st.source_radius - 2.0).abs() < 1e-12);
    assert!(!st.source_center_unstable);
    assert!(!st.load_center_unstable);

    // Dynamic load-line SOA violation detection
    let mut specs = build_rf_specs();
    let mut ll = specs.remove(2);
    ll.rf.as_mut().unwrap().soa_limits.as_mut().unwrap().v_max = Some(2.0);
    let (_, sum) = render_plot_svg(&ll, &ThemePalette::builtin("paper-light").unwrap()).unwrap();
    assert_eq!(sum.rf.unwrap().soa_violated, Some(true));
}

#[test]
fn plot_kind_aliases_parse() {
    assert_eq!(
        PlotKind::parse("loadpull").unwrap(),
        PlotKind::LoadPullSmith
    );
    assert_eq!(
        PlotKind::parse("stability").unwrap(),
        PlotKind::StabilityCircles
    );
    assert_eq!(
        PlotKind::parse("loadline").unwrap(),
        PlotKind::DynamicLoadLine
    );
    assert_eq!(PlotKind::parse("pa_sweep").unwrap(), PlotKind::PaPowerSweep);
    assert_eq!(PlotKind::parse("polar").unwrap(), PlotKind::Polar);
}
