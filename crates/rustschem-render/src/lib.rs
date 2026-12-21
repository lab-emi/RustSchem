// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! GUI-independent Paper & Ink multi-backend rendering engine for `RustSchem`:
//! - `ThemePalette` (`paper-light` default, `publication-bw`, `signal-forge-dark`)
//! - `DisplayList` backend-agnostic IR with Razavi math typography & OP/ERC/Adjoint badges
//! - Pure-Rust Vector SVG exporter
//! - Pure-Rust Vector PDF exporter (`pdf-writer`)
//! - Rayon parallel analytical-SDF CPU AA PNG rasterizer
//! - `wgpu 30` instanced analytical-SDF GPU renderer

pub mod cpu_raster;
pub mod display_list;
pub mod gpu;
pub mod math_text;
pub mod pdf;
mod placement;
pub mod plot;
mod shaders;
pub mod svg;
pub mod theme;
pub mod vector_font;

pub use cpu_raster::{RgbaImage, compute_foreground_iou, render_cpu_rgba};
pub use display_list::{
    CapsulePrim, CirclePrim, DeviceOpBadge, DisplayList, ErcOverlayMarker, GridSpec, LayerGroup,
    OverlayData, RenderOptions, TextPrim, TriPrim, Viewport, build_display_list,
};
pub use gpu::{GpuAdapterInfo, GpuBenchStats, GpuContext, GpuRenderer};
pub use math_text::{MathSpan, MathTextRun, ScriptPos, format_si_display};
pub use pdf::{render_pdf_bytes, write_pdf_file};
pub use plot::{
    BodeMetrics, BridgePlotMarker, BusFormat, ComplexSeries, ContourSet, CursorReadout,
    DigitalPlotSeries, DualCursorSpec, EyeMetrics, FftMetrics, HistogramMetrics, MixedPrimitive,
    PaSweepMarkers, PlotEnvelopeBin, PlotKind, PlotMipMap, PlotSpec, PlotSummary, RealSeries,
    RfPlotData, RfPlotSummary, SmithPointReadout, SoaBox, StabilityCircle, StabilityResult,
    compute_bode_metrics, compute_cursor_readout, compute_stability_circles, paint_mixed_scene,
    paint_rf_scene, render_plot_pdf, render_plot_rgba, render_plot_svg, smith_point_readout,
    write_plot_file,
};
pub use svg::{render_svg_string, write_svg_file};
pub use theme::{CrossingStyle, ResolvedStroke, Rgba8, THEME_SCHEMA_V1, ThemePalette};
pub use vector_font::{
    TextAlign, TextStrokeSeg, TextVAlign, glyph_strokes, layout_math_run_strokes,
    measure_math_run_mgu,
};

fn write_export(
    path: &std::path::Path,
    bytes: impl AsRef<[u8]>,
) -> rustschem_core::SchemResult<()> {
    use rustschem_core::SchemError;
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| SchemError::Io(format!("{}: {e}", dir.display())))?;
    }
    std::fs::write(path, bytes).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))
}
