// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 1 CLI end-to-end tests: export SVG + Vector PDF + CPU/GPU PNG for all 5 golden
//! canonical circuits, verify structural integrity, 0 unknown symbols, and GPU vs CPU IoU >= 99.0%.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use rustschem_core::ResourceLimits;
use rustschem_formats::read_rschem_file;
use rustschem_render::{
    GpuContext, GpuRenderer, RenderOptions, ThemePalette, Viewport, build_display_list,
    compute_foreground_iou, render_cpu_rgba,
};
use rustschem_symbols::SymbolLibrary;
use serde_json::Value;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_rustschem")
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

const GOLDEN_SHEETS: [&str; 5] = [
    "diff_amp.rschem",
    "folded_cascode_ota.rschem",
    "bandgap.rschem",
    "ring_osc.rschem",
    "lna_28ghz_em.rschem",
];

#[test]
fn cli_render_all_five_golden_circuits_to_svg_pdf_and_png() {
    let root = workspace_root();
    let out_dir = tempfile::tempdir().expect("tempdir");

    for sheet in GOLDEN_SHEETS {
        let input = root.join("fixtures/canonical").join(sheet);
        let stem = sheet.trim_end_matches(".rschem");

        // 1. Vector SVG
        let svg_path = out_dir.path().join(format!("{stem}.svg"));
        let out_svg = Command::new(bin_path())
            .args([
                "render",
                input.to_str().expect("utf8"),
                "--out",
                svg_path.to_str().expect("utf8"),
                "--theme",
                "paper-light",
                "--strict-symbols",
                "--format",
                "json",
            ])
            .output()
            .expect("render svg");
        assert!(
            out_svg.status.success(),
            "svg failed for {sheet}: {}",
            String::from_utf8_lossy(&out_svg.stdout)
        );
        let v_svg: Value = serde_json::from_slice(&out_svg.stdout).expect("svg json");
        assert_eq!(v_svg["ok"], true);
        assert!(
            v_svg["payload"]["unknown_symbols"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let svg_text = fs::read_to_string(&svg_path).expect("read svg");
        assert!(svg_text.contains("<svg") && svg_text.contains("</svg>"));
        assert!(svg_text.contains("id=\"wires\"") && svg_text.contains("id=\"symbols\""));
        assert!(!svg_text.contains("NaN") && !svg_text.contains("inf"));

        // 2. Pure-Rust Vector PDF
        let pdf_path = out_dir.path().join(format!("{stem}.pdf"));
        let out_pdf = Command::new(bin_path())
            .args([
                "render",
                input.to_str().expect("utf8"),
                "--out",
                pdf_path.to_str().expect("utf8"),
                "--theme",
                "publication-bw",
                "--white-bg",
                "--no-grid",
                "--strict-symbols",
                "--format",
                "json",
            ])
            .output()
            .expect("render pdf");
        assert!(
            out_pdf.status.success(),
            "pdf failed for {sheet}: {}",
            String::from_utf8_lossy(&out_pdf.stdout)
        );
        let pdf_bytes = fs::read(&pdf_path).expect("read pdf");
        assert!(pdf_bytes.starts_with(b"%PDF-"));
        assert!(pdf_bytes.windows(5).any(|w| w == b"%%EOF"));
        assert!(pdf_bytes.len() > 512);

        // 3. Headless PNG (CPU via --device auto)
        let png_path = out_dir.path().join(format!("{stem}.png"));
        let out_png = Command::new(bin_path())
            .args([
                "render",
                input.to_str().expect("utf8"),
                "--out",
                png_path.to_str().expect("utf8"),
                "--theme",
                "paper-light",
                "--width",
                "1200",
                "--height",
                "800",
                "--strict-symbols",
                "--format",
                "json",
            ])
            .output()
            .expect("render png");
        assert!(
            out_png.status.success(),
            "png failed for {sheet}: {}",
            String::from_utf8_lossy(&out_png.stdout)
        );
        let png_bytes = fs::read(&png_path).expect("read png");
        assert_eq!(&png_bytes[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    }
}

#[test]
fn golden_circuits_gpu_vs_cpu_pixel_iou_exceeds_99_percent() {
    let root = workspace_root();
    let limits = ResourceLimits::default();
    let symbols = SymbolLibrary::builtin();
    let theme = ThemePalette::paper_light();
    let opts = RenderOptions::default();

    let ctx = GpuContext::new_headless().expect("headless wgpu adapter");
    let mut gpu = GpuRenderer::new(ctx).expect("gpu renderer");

    for sheet in GOLDEN_SHEETS {
        let db = read_rschem_file(&root.join("fixtures/canonical").join(sheet), &limits)
            .unwrap_or_else(|e| panic!("read {sheet}: {e}"));
        let dl = build_display_list(&db, &symbols, &theme, &opts).expect("display list");
        assert!(
            dl.unknown_symbols.is_empty(),
            "unknown symbols in {sheet}: {:?}",
            dl.unknown_symbols
        );
        let vp = Viewport::fit_bounds(dl.bounds_mgu, 1200, 800, 0.08);
        let cpu_img = render_cpu_rgba(&dl, &vp);
        let gpu_img = gpu.render_rgba(&dl, &vp).expect("gpu render");
        let iou = compute_foreground_iou(&cpu_img, &gpu_img, dl.background);
        assert!(
            iou >= 0.990,
            "GPU vs CPU pixel IoU for {sheet} was {:.4} (< 0.990)",
            iou
        );
    }
}
