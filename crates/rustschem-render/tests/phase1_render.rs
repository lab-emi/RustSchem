// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Phase 1 vector, raster and interactive rendering gates.

use std::path::Path;
use std::time::Instant;

use rustschem_core::{
    InstanceRec, PinDirection, PointI64, PortRec, RectI64, ResourceLimits, SchematicDb,
    TransformD4, WireRec,
};
use rustschem_formats::read_rschem_file;
use rustschem_render::{
    CapsulePrim, CirclePrim, DisplayList, GpuContext, GpuRenderer, LayerGroup, MathTextRun,
    RenderOptions, Rgba8, ScriptPos, TextAlign, TextPrim, TextVAlign, ThemePalette, TriPrim,
    Viewport, build_display_list, compute_foreground_iou, format_si_display, render_cpu_rgba,
    render_pdf_bytes, render_svg_string, write_pdf_file, write_svg_file,
};
use rustschem_symbols::SymbolLibrary;

fn canonical(name: &str) -> SchematicDb {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(format!("{name}.rschem"));
    read_rschem_file(&path, &ResourceLimits::default()).unwrap()
}

fn compile(db: &SchematicDb) -> DisplayList {
    build_display_list(
        db,
        &SymbolLibrary::builtin(),
        &ThemePalette::paper_light(),
        &RenderOptions::default(),
    )
    .unwrap()
}

fn instance(symbol: &str) -> InstanceRec {
    serde_json::from_value(serde_json::json!({"symbol": symbol, "refdes": "M1"})).unwrap()
}

// Include both windings, dashed wires, zero-length strokes, overlapped layers,
// translucent artwork and fractional pixel positions in every synthetic scene.
fn synthetic(offset: i64) -> DisplayList {
    let theme = ThemePalette::paper_light();
    let mut list = compile(&SchematicDb::new("synthetic", None));
    list.bounds_mgu = RectI64 {
        min_x: offset - 170_000,
        min_y: -offset - 110_000,
        max_x: offset + 170_000,
        max_y: -offset + 110_000,
    };
    for i in 0..24 {
        let x = (offset + (i % 6) * 55_000 - 138_000) as f64;
        let y = (-offset + (i / 6) * 54_000 - 81_000) as f64;
        let at = |dx, dy| [x + dx, y + dy];
        let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
        list.triangles.push(TriPrim {
            a: at(-8_250.0, -6_700.0),
            b: at(8_250.0, -6_700.0),
            c: at(0.0, sign * 11_750.0),
            color: theme.accent_teal,
            layer: LayerGroup::Symbols,
        });
        for (p0, p1, layer, color, dashed) in [
            (
                at(-22_000.0, -11_000.0),
                at(22_000.0, 11_000.0),
                LayerGroup::Wires,
                theme.ink_wire,
                false,
            ),
            (
                at(-19_000.0, 11_000.0),
                at(19_000.0, -11_000.0),
                LayerGroup::Symbols,
                theme.ink_device,
                true,
            ),
            (
                at(-17_000.0, 0.0),
                at(-17_000.0, 0.0),
                LayerGroup::Annotations,
                theme.accent_copper,
                false,
            ),
        ] {
            list.capsules.push(CapsulePrim {
                p0,
                p1,
                width_mgu: 1_250.0,
                color,
                dashed,
                layer,
            });
        }
        for (radius_mgu, filled, color, layer) in [
            (13_325.0, false, theme.ink_device, LayerGroup::Symbols),
            (2_000.0, true, theme.ink_wire, LayerGroup::Junctions),
            (
                4_400.0,
                false,
                Rgba8::rgba(189, 33, 66, 136),
                LayerGroup::Annotations,
            ),
        ] {
            list.circles.push(CirclePrim {
                center: at(0.0, 0.0),
                radius_mgu,
                stroke_width_mgu: 925.0,
                color,
                filled,
                layer,
            });
        }
        list.texts.push(TextPrim {
            anchor: at(0.0, 16_000.0),
            run: MathTextRun::parse_identifier(
                ["M1", "V_in+", "C_L", "V_DD"][i as usize % 4],
                true,
            ),
            size_pt: 7.5,
            color: theme.ink_text_primary,
            h_align: TextAlign::Center,
            v_align: TextVAlign::Baseline,
            layer: LayerGroup::Labels,
        });
    }
    list
}

#[test]
fn themes_and_invalid_inputs() {
    let paper = ThemePalette::builtin("paper-light").unwrap();
    assert!(paper.is_default && paper.grid_show && !paper.is_dark);
    assert_eq!(paper.canvas_paper, Rgba8::rgb(252, 251, 248));
    let bw = ThemePalette::builtin("publication-bw").unwrap();
    assert!(!bw.grid_show && bw.em_accent_dashed);
    assert_eq!(bw.ink_wire, bw.ink_device);
    let em = bw.stroke_for(rustschem_core::StrokeRole::EmAccent, false);
    assert!(em.dashed && em.width_pt == bw.auxiliary_pt);
    let dark = ThemePalette::builtin("signal-forge-dark").unwrap();
    assert!(dark.is_dark && dark.grid_show);
    assert_eq!(dark.canvas_paper, Rgba8::rgb(11, 18, 27));
    assert!(ThemePalette::builtin("paper-dark-unknown").is_err());
    assert!(Rgba8::from_hex("#0€01").is_err());
}

#[test]
fn math_and_si_typography() {
    for (name, base, sub, italic) in [
        ("M1", "M", "1", false),
        ("V_DD", "V", "DD", false),
        ("V_in+", "V", "in", false),
        ("C_L", "C", "L", true),
    ] {
        let run = MathTextRun::parse_identifier(name, true);
        let b = &run.spans[0];
        let s = &run.spans[1];
        assert_eq!(
            (b.text.as_str(), b.italic, b.script),
            (base, true, ScriptPos::Normal)
        );
        assert_eq!(
            (s.text.as_str(), s.italic, s.script),
            (sub, italic, ScriptPos::Sub)
        );
        if name == "V_in+" {
            assert_eq!(run.spans[2].script, ScriptPos::Sup);
            assert_eq!(run.spans[2].text, "+");
        }
    }
    assert_eq!(format_si_display("10u", Some("m")), "10 µm");
    assert_eq!(format_si_display("10k", Some("Ω")), "10 kΩ");
}

#[test]
fn d4_moves_anchors_but_preserves_glyph_orientation() {
    let mut reference = None;
    for transform in TransformD4::ALL {
        let mut db = SchematicDb::new("orientation", None);
        let mut device = instance("rf_ems:snp_nport");
        device.transform = transform;
        db.add_instance(device).unwrap();
        let list = compile(&db);
        assert!(list.unknown_symbols.is_empty());
        assert!(list.texts.iter().any(|t| t.layer == LayerGroup::Symbols));
        assert!(list.texts.iter().any(|t| t.run.plain_text() == "M1"));
        let vp = Viewport::fit_bounds(list.bounds_mgu, 640, 480, 0.08);
        let svg = render_svg_string(&list, &vp).unwrap();
        assert!(!svg.contains("transform=") && !svg.contains("rotate"));
        // Compare actual stroke geometry independent of anchor and left/right alignment.
        let mut shapes = Vec::new();
        for t in &list.texts {
            let strokes = rustschem_render::layout_math_run_strokes(
                &t.run, t.anchor, t.size_pt, t.h_align, t.v_align,
            );
            let origin = strokes[0].p0;
            for s in strokes {
                for p in [s.p0, s.p1] {
                    shapes.push([
                        (p[0] - origin[0]).round() as i64,
                        (p[1] - origin[1]).round() as i64,
                    ]);
                }
            }
        }
        assert_eq!(reference.get_or_insert_with(|| shapes.clone()), &shapes);
    }
}

fn assert_parity(gpu: &mut GpuRenderer, name: &str, list: &DisplayList, vp: &Viewport) {
    let cpu = render_cpu_rgba(list, vp);
    let image = gpu.render_rgba(list, vp).unwrap();
    assert_eq!(
        image.pixels.len(),
        (vp.width_px * vp.height_px * 4) as usize
    );
    assert!(
        cpu.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| *p == list.capsules[0].color.0)
    );
    let iou = compute_foreground_iou(&cpu, &image, list.background);
    eprintln!(
        "{name} {}x{} foreground IoU = {iou:.7}",
        vp.width_px, vp.height_px
    );
    assert!(iou >= 0.990, "{name} IoU = {iou}");
    // IoU cannot detect swapped foreground colors or painter-order mistakes.
    let max_diff = cpu
        .pixels
        .iter()
        .zip(&image.pixels)
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap();
    assert!(max_diff <= 4, "{name} max channel error {max_diff}");
}

#[test]
fn gpu_cpu_pixel_parity() {
    let ctx = GpuContext::new_headless().unwrap();
    let mut gpu = GpuRenderer::new(GpuContext::from_external(
        ctx.instance,
        ctx.adapter,
        ctx.device,
        ctx.queue,
    ))
    .unwrap();
    for offset in [0, 1_000_000_000_023_400] {
        let list = synthetic(offset);
        let mut vp = Viewport::fit_bounds(list.bounds_mgu, 1200, 800, 0.08);
        vp.center_mgu[0] += 1137.5;
        vp.center_mgu[1] -= 281.25;
        assert_parity(&mut gpu, &format!("synthetic offset {offset}"), &list, &vp);
    }
    let fallback = rustschem_render::glyph_strokes(char::REPLACEMENT_CHARACTER);
    for name in [
        "diff_amp",
        "folded_cascode_ota",
        "bandgap",
        "ring_osc",
        "lna_28ghz_em",
    ] {
        let list = compile(&canonical(name));
        assert!(
            list.unknown_symbols.is_empty(),
            "{name} unresolved: {:?}",
            list.unknown_symbols
        );
        for text in &list.texts {
            for ch in text.run.plain_text().chars() {
                assert_ne!(
                    rustschem_render::glyph_strokes(ch),
                    fallback,
                    "{name} missing glyph {ch:?}"
                );
            }
        }
        let vp = Viewport::fit_bounds(list.bounds_mgu, 1200, 800, 0.08);
        assert_parity(&mut gpu, name, &list, &vp);
    }
}

#[test]
fn transparent_paper_odd_width_and_grid_fade() {
    let mut list = synthetic(0);
    list.background = Rgba8::rgba(0, 0, 0, 0);
    list.capsules.clear();
    list.triangles.clear();
    list.texts.clear();
    list.circles = vec![CirclePrim {
        center: [0.0, 0.0],
        radius_mgu: 20_000.0,
        stroke_width_mgu: 0.0,
        color: Rgba8::rgba(255, 0, 0, 128),
        filled: true,
        layer: LayerGroup::Symbols,
    }];
    let vp = Viewport {
        width_px: 137,
        height_px: 91,
        center_mgu: [0.0, 0.0],
        mgu_per_px: 2_000.0,
    };
    let mut gpu = GpuRenderer::new(GpuContext::new_headless().unwrap()).unwrap();
    let cpu = render_cpu_rgba(&list, &vp);
    let image = gpu.render_rgba(&list, &vp).unwrap();
    let center = 4 * (45 * 137 + 68);
    for img in [&cpu, &image] {
        assert_eq!(&img.pixels[center..center + 4], &[255, 0, 0, 128]);
        assert_eq!(
            &img.pixels[..center - 4 * 137 * 11].iter().copied().max(),
            &Some(0)
        );
    }
    assert!(
        cpu.pixels
            .iter()
            .zip(&image.pixels)
            .all(|(&a, &b)| a.abs_diff(b) <= 1)
    );
    assert!(gpu.bench_gpu_frames(&list, &vp, 0).is_err());
}

#[test]
fn cpu_png_speed() {
    let list = compile(&canonical("diff_amp"));
    let vp = Viewport::fit_bounds(list.bounds_mgu, 2400, 1600, 0.08);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diff_amp.png");
    let start = Instant::now();
    let image = render_cpu_rgba(&list, &vp);
    let raster_ms = start.elapsed().as_secs_f64() * 1000.0;
    image.save_png(&path).unwrap();
    let total_ms = start.elapsed().as_secs_f64() * 1000.0;
    eprintln!("CPU diff_amp 2400x1600 raster {raster_ms:.3} ms, including PNG {total_ms:.3} ms");
    if !cfg!(debug_assertions) {
        assert!(total_ms < 40.0, "CPU PNG took {total_ms:.3} ms");
    }
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&bytes[16..20], &2400u32.to_be_bytes());
    assert_eq!(&bytes[20..24], &1600u32.to_be_bytes());
}

#[test]
fn gpu_25k_device_stress() {
    let mut db = SchematicDb::new("25k", None);
    // A chain of two-port RF blocks in each row. Each visible instance is a
    // real subsheet with a body label, I/O stubs and its own unique designator.
    let mut block = SchematicDb::new("RF", None);
    block.add_instance(instance("rf_ems:snp_nport")).unwrap();
    for (name, direction, x) in [
        ("IN", PinDirection::Input, -30_000),
        ("OUT", PinDirection::Output, 30_000),
    ] {
        block.add_port(PortRec {
            name: name.into(),
            direction,
            pos: PointI64::new(x, 0),
            bus_width: 1,
            orientation: None,
        });
    }
    db.subsheets.insert("RF".into(), block);
    let model = instance("sheet:RF");
    for i in 0..25_000 {
        let mut device = model.clone();
        device.refdes = format!("X{}", i + 1);
        let (x, y) = ((i % 200) * 90_000, (i / 200) * 60_000);
        device.origin = PointI64::new(x, y);
        db.add_instance(device).unwrap();
        if i % 200 != 0 {
            db.add_wire(WireRec {
                p0: PointI64::new(x - 60_000, y),
                p1: PointI64::new(x - 30_000, y),
                net_hint: None,
                bus_width: 1,
                locked: false,
            });
        }
    }
    let list = compile(&db);
    assert!(
        list.unknown_symbols.is_empty(),
        "unresolved: {:?}",
        list.unknown_symbols
    );
    assert!(list.texts.len() >= 50_000);
    let vp = Viewport::fit_bounds(list.bounds_mgu, 3024, 1964, 0.04);
    let mut gpu = GpuRenderer::new(GpuContext::new_headless().unwrap()).unwrap();
    let stats = gpu.bench_gpu_frames(&list, &vp, 30).unwrap();
    eprintln!("25,000 devices, 3024x1964, 30 synchronized frames: {stats:?}");
    assert!(stats.p50_ms > 0.0 && stats.p95_ms >= stats.p50_ms && stats.mean_ms.is_finite());
    if !cfg!(debug_assertions) {
        assert!(stats.p50_ms <= 8.3, "GPU frame budget exceeded: {stats:?}");
    }
}

// The exporter emits a deliberately small XML subset: double-quoted attributes,
// text, start/end and empty tags. Check its nesting, attribute syntax and escapes
// without depending on a platform XML utility.
fn assert_svg_xml(xml: &str) {
    let mut stack = Vec::new();
    let mut roots = 0;
    assert!(xml.starts_with('<'));
    for part in xml.split('<').skip(1) {
        let (tag, text) = part.split_once('>').unwrap();
        if let Some(close) = tag.strip_prefix('/') {
            assert_eq!(stack.pop(), Some(close));
        } else {
            let empty = tag.ends_with('/');
            let tag = tag.trim_end_matches('/');
            let (name, mut attrs) = tag.split_once(' ').unwrap_or((tag, ""));
            assert!(matches!(
                name,
                "svg" | "g" | "rect" | "line" | "circle" | "polygon" | "text" | "tspan"
            ));
            if stack.is_empty() {
                roots += 1;
                assert_eq!(name, "svg");
            }
            let mut keys = std::collections::BTreeSet::new();
            while !attrs.is_empty() {
                let (key, rest) = attrs.split_once("=\"").unwrap();
                assert!(!key.is_empty() && !key.contains(char::is_whitespace) && keys.insert(key));
                let (value, rest) = rest.split_once('"').unwrap();
                assert!(!value.contains('&'));
                assert!(rest.is_empty() || rest.starts_with(' '));
                attrs = rest.trim_start();
            }
            if !empty {
                stack.push(name);
            }
        }
        assert!(
            text.chars()
                .all(|c| c >= ' ' || matches!(c, '\n' | '\r' | '\t'))
        );
        for entity in text.split('&').skip(1) {
            assert!(matches!(
                entity.split_once(';').unwrap().0,
                "lt" | "gt" | "amp" | "apos" | "quot"
            ));
        }
    }
    assert!(stack.is_empty());
    assert_eq!(roots, 1);
}

#[test]
fn svg_semantic_layers_and_escaped_math() {
    let mut list = synthetic(0);
    list.texts[0].run = MathTextRun::plain("V < 2 & \"Ω\" > 'a'\0");
    let vp = Viewport::fit_bounds(list.bounds_mgu, 1200, 800, 0.08);
    let svg = render_svg_string(&list, &vp).unwrap();
    assert_svg_xml(&svg);
    let mut suffix = svg.as_str();
    for group in [
        "grid",
        "wires",
        "symbols",
        "junctions",
        "labels",
        "annotations",
    ] {
        suffix = suffix.split_once(&format!("<g id=\"{group}\">")).unwrap().1;
    }
    for expected in [
        r#"viewBox="0 0 1200 800""#,
        r#"stroke-linecap="round""#,
        r#"stroke-linejoin="round""#,
        "stroke-dasharray=",
        "<rect ",
        "<polygon ",
        "<circle ",
        "<text ",
        "<tspan",
        "font-style=\"italic\"",
        "baseline-shift=\"sub\"",
        "baseline-shift=\"super\"",
        "V &lt; 2 &amp; &quot;Ω&quot; &gt; &apos;a&apos;�",
    ] {
        assert!(svg.contains(expected), "missing {expected}");
    }
    assert!(!svg.contains("NaN") && !svg.contains("inf"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exports/test.svg");
    write_svg_file(&path, &list, &vp).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), svg);
}

#[test]
fn vector_pdf_paper_dimensions_paths_and_stream() {
    let list = synthetic(0);
    let vp = Viewport {
        width_px: 1200,
        height_px: 800,
        center_mgu: [0.0, 0.0],
        mgu_per_px: 312.5,
    };
    let bytes = render_pdf_bytes(&list, &vp).unwrap();
    let pdf = String::from_utf8_lossy(&bytes);
    assert!(pdf.starts_with("%PDF-1.7") && pdf.trim_end().ends_with("%%EOF"));
    assert!(pdf.contains("/MediaBox [0 0 375 250]"));
    assert!(pdf.contains("/ExtGState") && !pdf.contains("/Font") && !pdf.contains("/Image"));
    assert!(!pdf.contains("NaN") && !pdf.contains("inf"));
    let commands = pdf
        .split_once("stream\n")
        .unwrap()
        .1
        .split_once("endstream")
        .unwrap()
        .0;
    for op in ["1 J", "1 j", " re", " m", " l", " c", "S", "f"] {
        assert!(
            commands.lines().any(|line| line.ends_with(op)),
            "missing PDF operator {op}"
        );
    }
    let mut no_grid = list.clone();
    no_grid.grid.show = false;
    assert!(render_pdf_bytes(&no_grid, &vp).unwrap().len() < bytes.len());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exports/test.pdf");
    write_pdf_file(&path, &list, &vp).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn reject_nonfinite_geometry_before_export() {
    let mut list = synthetic(0);
    let mut vp = Viewport::fit_bounds(list.bounds_mgu, 1200, 800, 0.08);
    vp.mgu_per_px = 0.0;
    assert!(render_svg_string(&list, &vp).is_err());
    assert!(render_pdf_bytes(&list, &vp).is_err());
    vp.mgu_per_px = 300.0;
    let huge = Viewport {
        width_px: u32::MAX,
        height_px: u32::MAX,
        ..vp
    };
    assert!(render_svg_string(&list, &huge).is_err());
    assert!(render_pdf_bytes(&list, &huge).is_err());
    list.capsules[0].p1[0] = f64::INFINITY;
    list.texts[0].size_pt = f64::NAN;
    assert!(render_svg_string(&list, &vp).is_err());
    assert!(render_pdf_bytes(&list, &vp).is_err());
}

#[test]
fn long_annotation_bounds_include_descenders_and_endpoints() {
    let mut db = SchematicDb::new("title", None);
    db.add_annotation(rustschem_core::AnnotationRec {
        id: "title".into(),
        pos: PointI64::new(0, 0),
        style: "title".into(),
        text: "Amplifier gain & phase margin; supply 1.2 V".into(),
    });
    let list = compile(&db);
    assert!(list.bounds_mgu.max_x > 200_000 && list.bounds_mgu.min_y < 0);
    for stroke in list.expanded_text_capsules() {
        for [x, y] in [stroke.p0, stroke.p1] {
            let r = stroke.width_mgu * 0.5;
            assert!(x - r >= list.bounds_mgu.min_x as f64 && x + r <= list.bounds_mgu.max_x as f64);
            assert!(y - r >= list.bounds_mgu.min_y as f64 && y + r <= list.bounds_mgu.max_y as f64);
        }
    }
}
