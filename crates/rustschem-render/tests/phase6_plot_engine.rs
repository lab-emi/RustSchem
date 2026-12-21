// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Phase 6 scientific oracles, publication exports and release performance gates.

use std::f64::consts::TAU;
use std::hint::black_box;
use std::time::Instant;

use rustschem_render::{
    ComplexSeries, DualCursorSpec, PlotEnvelopeBin, PlotKind, PlotMipMap, PlotSpec, RealSeries,
    ThemePalette, compute_bode_metrics, compute_cursor_readout, render_plot_pdf, render_plot_rgba,
    render_plot_svg, smith_point_readout, write_plot_file,
};

fn real(name: &str, x: Vec<f64>, y: Vec<f64>) -> RealSeries {
    RealSeries {
        name: name.into(),
        x,
        y,
        envelope: vec![],
        unit_y: "V".into(),
        axis_group: 0,
    }
}

fn peaks(bins: &[PlotEnvelopeBin], spikes: &[(usize, f64)], lo: usize, hi: usize) {
    assert!(!bins.is_empty() && bins.len() <= 1200);
    assert_eq!(bins[0].x_min, lo as f64);
    assert_eq!(bins.last().unwrap().x_max, hi as f64);
    for &(index, value) in spikes {
        if (lo..=hi).contains(&index) {
            let bin = &bins[bins.partition_point(|b| b.x_max < index as f64)];
            assert!(bin.x_min <= index as f64);
            assert_eq!(
                if value > 0.0 { bin.y_max } else { bin.y_min },
                value,
                "spike at {index}"
            );
        }
    }
}

#[test]
fn ten_million_point_waveform_first_frame_and_120fps_zoom() {
    const N: usize = 10_000_000;
    let xs: Vec<_> = (0..N).map(|i| i as f64).collect();
    let mut ys: Vec<_> = (0..N)
        .map(|i| ((i % 1024) as f64 / 512. - 1.).abs())
        .collect();
    let spikes: Vec<_> = (0..64)
        .map(|j| {
            let index = j * (N / 64) + 1337 + j * 137;
            let y = if j % 2 == 0 { 50. } else { -50. };
            ys[index] = y;
            (index, y)
        })
        .collect();
    let mut spec = PlotSpec {
        real_series: vec![real("v(out)", xs, ys)],
        ..PlotSpec::default()
    };
    let theme = ThemePalette::paper_light();
    let start = Instant::now();
    let series = &mut spec.real_series[0];
    let map = PlotMipMap::build(&series.x, &series.y);
    let build = start.elapsed().as_secs_f64() * 1000.;
    series.envelope = map.query(0., (N - 1) as f64, 1200);
    let svg = black_box(render_plot_svg(&spec, &theme).unwrap().0);
    let first = start.elapsed().as_secs_f64() * 1000.;
    assert!(svg.contains("plot-data-0"));
    assert_eq!(map.base_len, N);
    peaks(&spec.real_series[0].envelope, &spikes, 0, N - 1);

    let mut seed = 0x5eed_beef_u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize
    };
    let mut frames = Vec::with_capacity(200);
    for i in 0..200 {
        let span = (N >> (random() % 15)).min(N - 1);
        let lo = if i < 64 {
            spikes[i].0.min(N - 1 - span)
        } else {
            random() % (N - span)
        };
        let hi = lo + span;
        let start = Instant::now();
        spec.real_series[0].envelope = map.query(lo as f64, hi as f64, 1200);
        let svg = black_box(render_plot_svg(&spec, &theme).unwrap().0);
        frames.push(start.elapsed().as_secs_f64() * 1000.);
        assert!(svg.contains("<path"));
        peaks(&spec.real_series[0].envelope, &spikes, lo, hi);
    }
    frames.sort_by(f64::total_cmp);
    let median = frames[99].midpoint(frames[100]);
    eprintln!(
        "10M build {build:.6} ms, first SVG {first:.6} ms, median query + SVG {median:.6} ms ({:.2} FPS)",
        1000. / median
    );
    if !cfg!(debug_assertions) {
        assert!(build < 90., "mipmap took {build} ms");
        assert!(first < 100., "first frame took {first} ms");
        assert!(median < 8.33, "median took {median} ms");
    }
}

#[test]
fn clipped_queries_match_raw_samples_even_at_duplicate_x() {
    let xs: Vec<_> = (0..8195).map(|i| (i / 3) as f64).collect();
    let ys: Vec<_> = (0..xs.len()).map(|i| ((i * 179) % 271) as f64).collect();
    let map = PlotMipMap::build(&xs, &ys);
    for lo in [0., 1.5, 2., 4., 21., 100., 999., 2000.1] {
        for hi in [lo, lo + 1., lo + 19.5, lo + 523., 9000.] {
            for budget in [1, 2, 3, 7, 8, 19, 128, 1000, 9999] {
                let bins = map.query(lo, hi, budget);
                assert!(bins.len() <= budget);
                let mut i = xs.partition_point(|&x| x < lo);
                for b in bins {
                    assert_eq!((b.x_min, b.y_first), (xs[i], ys[i]));
                    let first = i;
                    while (xs[i], ys[i]) != (b.x_max, b.y_last) {
                        i += 1;
                    }
                    assert_eq!(
                        b.y_min,
                        ys[first..=i].iter().copied().reduce(f64::min).unwrap()
                    );
                    assert_eq!(
                        b.y_max,
                        ys[first..=i].iter().copied().reduce(f64::max).unwrap()
                    );
                    i += 1;
                }
                assert_eq!(i, xs.partition_point(|&x| x <= hi));
            }
        }
    }
    assert!(map.query(10., 0., 1).is_empty());
    assert!(map.query(0., 100., 0).is_empty());
    assert!(map.query(0., 100., usize::MAX).len() > 100);
    assert!(
        PlotMipMap::build(&[1., 3., 2.], &[0.; 3])
            .query(0., 5., 4)
            .is_empty()
    );
    assert!(PlotMipMap::build(&[1.], &[f64::NAN]).levels.is_empty());
    let rev = PlotMipMap::build(&[4., 3., 2., 1., 0.], &[50., -1., 2., 1., -50.]);
    let b = rev.query(1., 3., 1)[0];
    assert_eq!((b.y_first, b.y_last, b.y_min, b.y_max), (1., -1., -1., 2.));
}
fn response(poles: &[f64], a0: f64) -> ComplexSeries {
    let freq_hz: Vec<_> = std::iter::once(0.)
        .chain((0..=12000).map(|i| 10.0_f64.powf(-1. + i as f64 / 1500.)))
        .collect();
    let values = freq_hz
        .iter()
        .map(|&f| {
            poles.iter().fold((a0, 0.), |(re, im), p| {
                let t = f / p;
                ((re + im * t) / (1. + t * t), (im - re * t) / (1. + t * t))
            })
        })
        .collect();
    ComplexSeries {
        name: "H(s)".into(),
        freq_hz,
        values,
    }
}

fn smith_series() -> ComplexSeries {
    let freq_hz: Vec<_> = (0..=256).map(|i| 1e9 * (1. + i as f64 / 64.)).collect();
    let values = freq_hz
        .iter()
        .map(|f| {
            let t = f * 1e-9;
            let r = 0.1 + 0.12 * t;
            (r * t.cos(), r * t.sin())
        })
        .collect();
    ComplexSeries {
        name: "S11".into(),
        freq_hz,
        values,
    }
}

fn error(observed: f64, expected: f64) -> f64 {
    if observed == expected {
        return 0.;
    }
    assert!(
        observed.is_finite() && expected.is_finite(),
        "{observed} vs {expected}"
    );
    (observed - expected).abs() / if expected == 0. { 1. } else { expected.abs() }
}

fn layer<'a>(svg: &'a str, name: &str) -> &'a str {
    svg.split_once(&format!("id=\"plot-{name}\""))
        .unwrap()
        .1
        .split_once("</g>")
        .unwrap()
        .0
}

fn attribute(text: &str, name: &str) -> f64 {
    text.split_once(&format!("{name}=\""))
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn path_points(path: &str) -> impl Iterator<Item = (f64, f64)> + '_ {
    path.split('"').next().unwrap().split('L').map(|pair| {
        let (x, y) = pair.split_once(' ').unwrap();
        (x.parse().unwrap(), y.parse().unwrap())
    })
}

#[test]
fn bode_and_smith_analytical_oracles_under_1e4() {
    let (a0, p, q, r) = (250., 83., 3150., 17290.);
    let two = compute_bode_metrics(&response(&[p, q], a0)).unwrap();
    // Invert (1 + f²/p²)(1 + f²/q²) = k, avoiding cancellation.
    let solve = |k: f64| {
        let b = p * p + q * q;
        let d = (k - 1.) * p * p * q * q;
        (2. * d / (b + (b * b + 4. * d).sqrt())).sqrt()
    };
    let unity = solve(a0 * a0);
    let margin = 180. - ((unity / p).atan() + (unity / q).atan()).to_degrees();
    let three = compute_bode_metrics(&response(&[p, q, r], a0)).unwrap();
    // The imaginary part of the denominator vanishes at f² = pq + qr + rp.
    let f2 = p * q + q * r + r * p;
    let gain_margin = 20. * ((f2 * (1. / (p * q) + 1. / (q * r) + 1. / (r * p)) - 1.) / a0).log10();
    let mut bode_error = 0.0_f64;
    for (got, want) in [
        (two.dc_gain_db, 20. * a0.log10()),
        (two.bw_3db_hz.unwrap(), solve(2.)),
        (two.ugbw_hz.unwrap(), unity),
        (two.phase_margin_deg.unwrap(), margin),
        (three.gain_margin_db.unwrap(), gain_margin),
    ] {
        let e = error(got, want);
        assert!(e <= 1e-4, "Bode {got} vs {want}, relative error {e}");
        bode_error = bode_error.max(e);
    }
    assert!(two.gain_margin_db.is_none());
    let mut smith_error = 0.0_f64;
    let z0 = 50.;
    for (re, im) in [
        (50., 0.),
        (100., 50.),
        (25., -25.),
        (150., 0.),
        (0., 0.),
        (50., 50.),
    ] {
        let d = (re + z0) * (re + z0) + im * im;
        let (a, b) = ((re * re + im * im - z0 * z0) / d, 2. * z0 * im / d);
        let point = smith_point_readout((a, b), z0, Some(3e9));
        assert_eq!(point.freq_hz, Some(3e9));
        let mag = (a * a + b * b).sqrt();
        let (g, s) = if re == 0. && im == 0. {
            (f64::INFINITY, 0.)
        } else {
            (re / (re * re + im * im), -im / (re * re + im * im))
        };
        for (got, want) in [
            (point.z_re, re),
            (point.z_im, im),
            (point.y_re, g),
            (point.y_im, s),
            (point.gamma_mag, mag),
            (point.gamma_deg, b.atan2(a).to_degrees()),
            (point.vswr, (1. + mag) / (1. - mag)),
            (point.return_loss_db, -20. * mag.log10()),
        ] {
            let e = error(got, want);
            assert!(e <= 1e-6, "Smith {got} vs {want}, error {e}");
            smith_error = smith_error.max(e);
        }
    }
    eprintln!("maximum Bode relative error {bode_error:.12e}, Smith error {smith_error:.12e}");

    // Test the emitted geometry, including the actual clipped arc endpoints.
    let spec = PlotSpec {
        kind: PlotKind::Smith,
        complex_series: vec![smith_series()],
        ..PlotSpec::default()
    };
    let svg = render_plot_svg(&spec, &ThemePalette::paper_light())
        .unwrap()
        .0;
    let boundary = layer(&svg, "smith-grid").split_once("<circle ").unwrap().1;
    let (cx, cy, radius) = (
        attribute(boundary, "cx"),
        attribute(boundary, "cy"),
        attribute(boundary, "r"),
    );
    let circles: Vec<_> = layer(&svg, "vswr").split("<circle ").skip(1).collect();
    assert_eq!(circles.len(), spec.smith_vswr_circles.len());
    for (circle, &v) in circles.iter().zip(&spec.smith_vswr_circles) {
        assert_eq!((attribute(circle, "cx"), attribute(circle, "cy")), (cx, cy));
        assert!(error(attribute(circle, "r") / radius, (v - 1.) / (v + 1.)) < 1e-6);
    }
    let arcs: Vec<_> = layer(&svg, "q").split("<path d=\"M").skip(1).collect();
    assert_eq!(arcs.len(), spec.smith_q_circles.len() * 2);
    for (i, d) in arcs.iter().enumerate() {
        let q = spec.smith_q_circles[i / 2];
        for (x, y) in path_points(d) {
            let (u, v) = ((x - cx) / radius, (cy - y) / radius);
            assert!(u.hypot(v) <= 1. + 1e-7);
            assert!((u * u + (v.abs() + 1. / q).powi(2) - (1. + 1. / (q * q))).abs() < 1e-6);
        }
    }
    for id in ["impedance", "admittance"] {
        let grid = layer(&svg, id);
        assert_eq!(grid.matches("<circle ").count(), 5);
        assert_eq!(grid.matches("<path ").count(), 10);
        for d in grid.split("<path d=\"M").skip(1) {
            for (x, y) in path_points(d) {
                assert!((x - cx).hypot(y - cy) <= radius + 0.001);
            }
        }
    }
}

fn fixtures() -> Vec<PlotSpec> {
    let base = PlotSpec {
        title: "Transfer <A> & B".into(),
        width_px: 960,
        height_px: 560,
        x_label: "Time (s)".into(),
        y_label: "Voltage".into(),
        ..PlotSpec::default()
    };
    let t: Vec<_> = (0..=8192).map(|i| i as f64 / 8192. * 1e-6).collect();
    let voltage = real(
        "V(out)",
        t.clone(),
        t.iter().map(|x| (TAU * 1e6 * x).sin()).collect(),
    );
    let reference = real(
        "V(ref)",
        t.clone(),
        t.iter().map(|x| 0.6 * (TAU * 1e6 * x).cos()).collect(),
    );
    let mut current = real(
        "I(R1)",
        t.clone(),
        t.iter()
            .map(|x| 0.001 * (2. * TAU * 1e6 * x).sin())
            .collect(),
    );
    current.axis_group = 1;
    current.unit_y = "A".into();
    let sweep = (0..6)
        .map(|i| {
            let mut r = voltage.clone();
            r.name = format!("bias = {i}");
            for v in &mut r.y {
                *v *= 1. + i as f64 * 0.25;
            }
            r
        })
        .collect();
    let wave = PlotSpec {
        real_series: vec![voltage, reference, current],
        cursors: Some(DualCursorSpec {
            x1: 0.073e-6,
            x2: 0.893e-6,
        }),
        ..base.clone()
    };
    let bode = PlotSpec {
        kind: PlotKind::Bode,
        complex_series: vec![response(&[100., 2000., 10000.], 100.)],
        ..base.clone()
    };
    let smith = PlotSpec {
        kind: PlotKind::Smith,
        complex_series: vec![smith_series()],
        ..base.clone()
    };
    let x: Vec<_> = (0..4096).map(|i| i as f64 / 4096.).collect();
    let y = x
        .iter()
        .map(|t| (TAU * 61. * t).sin() + 0.01 * (2. * TAU * 61. * t).cos())
        .collect();
    let fft = PlotSpec {
        kind: PlotKind::Fft,
        real_series: vec![real("ADC", x, y)],
        ..base.clone()
    };
    let x: Vec<_> = (0..=2048).map(|i| i as f64 / 64. * 1e-9).collect();
    let y = x
        .iter()
        .map(|t| (5. * (TAU * 0.5e9 * t).sin()).tanh())
        .collect();
    let eye = PlotSpec {
        kind: PlotKind::Eye,
        eye_unit_interval_s: Some(1e-9),
        real_series: vec![real("Data", x, y)],
        ..base.clone()
    };
    let sweep = PlotSpec {
        kind: PlotKind::Sweep,
        real_series: sweep,
        ..base.clone()
    };
    let hist = PlotSpec {
        kind: PlotKind::Histogram,
        real_series: vec![real("Offset", vec![], vec![-2., -1., 0., 1., 2.])],
        hist_spec_low: Some(-1.),
        hist_spec_high: Some(1.),
        hist_bins: 5,
        ..base
    };
    vec![wave, bode, smith, fft, eye, sweep, hist]
}

fn verify_sine(r: &rustschem_render::CursorReadout) {
    let (a, b) = (TAU * 0.073, TAU * 0.893);
    let avg = (a.cos() - b.cos()) / (b - a);
    let rms = (0.5 - ((2. * b).sin() - (2. * a).sin()) / (4. * (b - a))).sqrt();
    for (got, want) in [
        (r.x1, 0.073e-6),
        (r.x2, 0.893e-6),
        (r.dx, 0.82e-6),
        (r.inv_dx.unwrap(), 1. / 0.82e-6),
        (r.y1, a.sin()),
        (r.y2, b.sin()),
        (r.dy, b.sin() - a.sin()),
        (r.rms, rms),
        (r.avg, avg),
        (r.min, -1.),
        (r.max, 1.),
    ] {
        assert!(error(got, want) <= 1e-4, "cursor {got} vs {want}");
    }
}

#[test]
fn all_seven_plot_modes_export_svg_pdf_and_png_across_themes() {
    let dir = tempfile::tempdir().unwrap();
    let specs = fixtures();
    for theme in [
        ThemePalette::paper_light(),
        ThemePalette::publication_bw(),
        ThemePalette::signal_forge_dark(),
    ] {
        for spec in &specs {
            let (svg, summary) = render_plot_svg(spec, &theme).unwrap();
            assert_eq!(summary.kind, Some(spec.kind));
            assert!(
                svg.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg""#)
                    && svg.ends_with("</svg>")
            );
            assert!(
                svg.contains("<path")
                    && svg.contains("<clipPath")
                    && svg.contains("clip-path=\"url(#clip-")
            );
            assert!(svg.contains("Transfer &lt;A&gt; &amp; B"));
            assert!(!svg.contains("NaN"));
            assert_eq!(svg.matches("<g ").count(), svg.matches("</g>").count());
            let (pdf, pdf_summary) = render_plot_pdf(spec, &theme).unwrap();
            assert_eq!(summary, pdf_summary);
            assert!(pdf.starts_with(b"%PDF-1.7"));
            let body = String::from_utf8_lossy(&pdf);
            for op in [" m\n", " l\n", "\nS\n", " re\n", "\nf\n", "\nW\n"] {
                assert!(body.contains(op), "missing PDF operator {op:?}");
            }
            assert!(!body.contains("/Image"));
            let (rgba, rgba_summary) = render_plot_rgba(spec, &theme).unwrap();
            assert_eq!(summary, rgba_summary);
            assert_eq!((rgba.width, rgba.height), (spec.width_px, spec.height_px));
            assert_eq!(
                rgba.pixels.len(),
                (spec.width_px * spec.height_px * 4) as usize
            );
            assert_eq!(rgba.pixels[..4], theme.canvas_paper.0);
            let ink = rgba
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| **p != theme.canvas_paper.0)
                .count();
            assert!(ink > 3000, "missing plot ink for {:?}", spec.kind);
            let path = dir
                .path()
                .join(format!("{}-{}.png", theme.name, spec.kind.as_str()));
            assert_eq!(write_plot_file(&path, spec, &theme).unwrap(), summary);
            assert_eq!(
                write_plot_file(&path.with_extension("svg"), spec, &theme).unwrap(),
                summary
            );
            assert_eq!(
                write_plot_file(&path.with_extension("pdf"), spec, &theme).unwrap(),
                summary
            );
            let mut reader =
                png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap()))
                    .read_info()
                    .unwrap();
            let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
            let frame = reader.next_frame(&mut pixels).unwrap();
            assert_eq!((frame.width, frame.height), (rgba.width, rgba.height));
            assert_eq!(pixels, rgba.pixels);
            if theme.name == "publication-bw" {
                assert!(
                    rgba.pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| p[0] == p[1] && p[1] == p[2])
                );
            }
            match spec.kind {
                PlotKind::Mixed => assert!(svg.contains("plot-logic-0")),
                PlotKind::Waveform => {
                    assert!(svg.contains("plot-axes-1") && svg.contains("plot-cursors-1"));
                    assert_eq!(summary.cursors.len(), 3);
                    verify_sine(&summary.cursors[0]);
                    for key in [
                        "X1", "X2", "ΔX", "1/ΔX", "Y1", "Y2", "ΔY", "RMS", "Avg", "Min", "Max",
                    ] {
                        assert!(layer(&svg, "readout").contains(&format!(">{key}</text>")));
                    }
                    if theme.name == "paper-light" {
                        for color in [
                            "#FCFBF8", "#181A1F", "#4A505C", "#E0DDD4", "#0B57D0", "#C62828",
                            "#16794F",
                        ] {
                            assert!(svg.contains(color));
                        }
                    }
                    if theme.name == "publication-bw" {
                        assert!(layer(&svg, "data-0").contains("stroke-dasharray"));
                    }
                }
                PlotKind::Bode => {
                    assert!(summary.bode.unwrap().gain_margin_db.is_some());
                    assert!(svg.contains("plot-axes-1"));
                    for label in ["DC Gain", "BW (-3 dB)", "UGBW", "PM", "GM"] {
                        assert!(svg.contains(label));
                    }
                }
                PlotKind::Smith => {
                    assert!(svg.contains("plot-admittance") && svg.contains("plot-smith-traces"))
                }
                PlotKind::Fft => {
                    let m = summary.fft.unwrap();
                    assert_eq!(m.fundamental_hz, 61.);
                    assert!(m.fundamental_db.abs() < 1e-6 && (m.sfdr_db - 40.).abs() < 1e-6);
                    assert!(
                        (m.thd_db + 40.).abs() < 1e-6
                            && m.snr_db > 140.
                            && (m.enob - (40. - 1.76) / 6.02).abs() < 1e-6
                    );
                }
                PlotKind::Eye => {
                    let m = summary.eye.unwrap();
                    assert_eq!(m.traces_folded, 31);
                    let traces = layer(&svg, "data-0")
                        .split("<path d=\"M")
                        .skip(1)
                        .collect::<Vec<_>>();
                    assert_eq!(traces.len(), m.traces_folded);
                    // Both bit polarities must occur at the first eye center.
                    let first = path_points(traces[0]).nth(32).unwrap();
                    let second = path_points(traces[1]).nth(32).unwrap();
                    assert_eq!(first.0, second.0);
                    assert!((first.1 - second.1).abs() > 200.);
                    assert!((m.eye_height - 2. * 5.0_f64.tanh()).abs() < 1e-6);
                    assert!((m.eye_width_ui - 1.).abs() < 1e-6);
                }
                PlotKind::Sweep => {
                    assert_eq!(layer(&svg, "data-0").matches("<path ").count(), 6);
                    if theme.name == "paper-light" {
                        assert!(svg.contains("#0B57D0") && svg.contains("#B45309"));
                    }
                }
                PlotKind::Histogram => {
                    let m = summary.histogram.unwrap();
                    assert_eq!(
                        (m.samples, m.min, m.max, m.mean, m.yield_pct),
                        (5, -2., 2., 0., Some(60.))
                    );
                    assert!((m.std_dev - 2.5_f64.sqrt()).abs() < 1e-12);
                    assert!((m.cpk.unwrap() - 1. / (3. * m.std_dev)).abs() < 1e-12);
                    assert_eq!(layer(&svg, "data-0").matches("<rect ").count(), 5);
                    let bar = layer(&svg, "data-0").split_once("<rect ").unwrap().1;
                    let x = attribute(bar, "x") as usize;
                    let y = attribute(bar, "y") as usize;
                    let w = attribute(bar, "width") as usize;
                    let h = attribute(bar, "height") as usize;
                    let pixel = |u, v| rgba.pixels.as_chunks::<4>().0[v * rgba.width as usize + u];
                    let fill = pixel(x + 5, y + 5);
                    // Sample across the shared diagonal, clear of the Gaussian stroke.
                    for i in x + w / 2 - 5..=x + w / 2 + 5 {
                        assert_eq!(
                            pixel(i, y + h / 2),
                            fill,
                            "histogram bar has an internal seam"
                        );
                    }
                }
                PlotKind::LoadPullSmith
                | PlotKind::StabilityCircles
                | PlotKind::DynamicLoadLine
                | PlotKind::PaPowerSweep
                | PlotKind::Polar => {}
            }
        }
    }
}

#[test]
fn cursor_integrates_fractional_endpoints_and_nonuniform_steps() {
    let mut r = real(
        "ramp",
        vec![0., 0.3, 1., 2., 5.],
        vec![0., 0.6, 2., 4., 10.],
    );
    for _ in 0..2 {
        let c = compute_cursor_readout(&r, DualCursorSpec { x1: 3.5, x2: 0.5 }).unwrap();
        assert_eq!(
            (c.dx, c.dy, c.y1, c.y2, c.min, c.max),
            (-3., -6., 7., 1., 1., 7.)
        );
        assert!((c.avg - 4.).abs() < 1e-14);
        assert!((c.rms - 19.0_f64.sqrt()).abs() < 1e-14);
        let point = compute_cursor_readout(&r, DualCursorSpec { x1: 1., x2: 1. }).unwrap();
        assert_eq!((point.inv_dx, point.avg, point.rms), (None, 2., 2.));
        r.x.reverse();
        r.y.reverse();
    }
    assert!(compute_cursor_readout(&r, DualCursorSpec { x1: 1., x2: 6. }).is_err());
}

#[test]
fn direct_spectrum_logs_and_missing_inputs() {
    let theme = ThemePalette::paper_light();
    let mut power = real(
        "Spectrum",
        vec![0., 1e3, 2e3, 3e3, 4e3],
        vec![-100., -40., -2., -80., -52.],
    );
    power.unit_y = "dBc".into();
    let mut spec = PlotSpec {
        kind: PlotKind::Fft,
        log_x: true,
        real_series: vec![power],
        x_label: "Frequency (Hz)".into(),
        ..PlotSpec::default()
    };
    let (svg, summary) = render_plot_svg(&spec, &theme).unwrap();
    assert!(svg.contains("dBc"));
    let m = summary.fft.unwrap();
    assert_eq!((m.fundamental_hz, m.fundamental_db), (2e3, -2.));
    assert!((m.sfdr_db - 38.).abs() < 1e-9);
    spec.kind = PlotKind::Waveform;
    spec.log_y = true;
    spec.real_series[0].y = vec![0., 1e-6, 1e-3, 1., 1e3];
    let (svg, _) = render_plot_svg(&spec, &theme).unwrap();
    assert!(!svg.contains("NaN") && !svg.contains("inf"));
    spec.kind = PlotKind::Fft;
    spec.x_label = "Time (s)".into();
    assert!(render_plot_svg(&spec, &theme).is_err());
    for kind in [
        PlotKind::Waveform,
        PlotKind::Bode,
        PlotKind::Smith,
        PlotKind::Fft,
        PlotKind::Eye,
        PlotKind::Sweep,
        PlotKind::Histogram,
    ] {
        assert!(
            render_plot_svg(
                &PlotSpec {
                    kind,
                    ..PlotSpec::default()
                },
                &theme
            )
            .is_err()
        );
    }
}
#[test]
fn raw_pixel_binning_and_precomputed_envelopes_keep_both_extrema() {
    // All four samples lie in the same display column. A stride sampler
    // would miss one or both single-sample pulses.
    let mut y = vec![0.; 100_000];
    y[50_002] = 8.;
    y[50_003] = -8.;
    let series = real("Pulses", (0..y.len()).map(|i| i as f64).collect(), y);
    let mut spec = PlotSpec {
        real_series: vec![series],
        ..PlotSpec::default()
    };
    let theme = ThemePalette::paper_light();
    for precomputed in [false, true] {
        let series = &mut spec.real_series[0];
        if precomputed {
            series.envelope = PlotMipMap::build(&series.x, &series.y).query(0., 100_000., 1200);
            series.x.clear();
            series.y.clear();
        }
        let svg = render_plot_svg(&spec, &theme).unwrap().0;
        let d = layer(&svg, "data-0").split_once("<path d=\"M").unwrap().1;
        let points: Vec<_> = path_points(d).collect();
        assert!(points.len() <= 4 * 1200);
        assert!(
            points
                .windows(2)
                .any(|p| p[0].0 == p[1].0 && (p[0].1 - p[1].1).abs() > 490.)
        );
    }
}

#[test]
fn half_power_is_exact_and_missing_crossings_remain_absent() {
    let pole = ComplexSeries {
        name: "single pole".into(),
        freq_hz: vec![0., 1000., 10_000.],
        values: vec![(2., 0.), (1., -1.), (2. / 101., -20. / 101.)],
    };
    let metrics = compute_bode_metrics(&pole).unwrap();
    assert!(error(metrics.bw_3db_hz.unwrap(), 1000.) < 1e-12);
    assert_eq!(metrics.gain_margin_db, None);
    let open = smith_point_readout((1., 0.), 50., None);
    assert!(open.z_re.is_infinite() && open.vswr.is_infinite());
    assert_eq!((open.y_re, open.y_im), (0., 0.));
    let invalid = ComplexSeries {
        values: vec![],
        ..pole
    };
    assert!(compute_bode_metrics(&invalid).is_err());
}
