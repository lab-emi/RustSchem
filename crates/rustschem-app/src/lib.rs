// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Native Paper & Ink light-theme desktop schematic workbench (`winit 0.30` + `wgpu 30` +
//! `egui 0.37` + `egui_dock 0.22`).

pub mod cross_probe;
pub mod panels;
pub mod plot_panel;
pub mod runner;
pub mod state;
pub mod theme;
pub mod tuner;

pub use cross_probe::{
    LvsMismatchItem, LvsRunReport, SpefDataset, SpefNetParasitics, build_post_layout_rc_snippet,
    build_spef_overlay, focus_for_schematic_item, parse_spef_str, run_rustlvs_and_back_annotate,
};
pub use panels::{DockTab, ViewportBridge, default_dock_state, draw_workbench_ui};
pub use plot_panel::{PlotPanelState, draw_plot_panel};
pub use runner::{drive_panels_frame_headless, run_app};
pub use state::{
    CameraState, CrossProbeFocus, CrossProbeHighlight, KeymapAction, KeymapProfile, LaunchConfig,
    SymbolSearchHit, ToolMode, WorkbenchState,
};
pub use theme::{UiThemePreset, apply_theme};
pub use tuner::{TunerParamSpec, TunerResultSnapshot, TunerSession, TunerStatus};
