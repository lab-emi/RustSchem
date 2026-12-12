// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Native Paper & Ink light-theme desktop schematic workbench (`winit 0.30` + `wgpu 30` +
//! `egui 0.37` + `egui_dock 0.22`).

pub mod panels;
pub mod runner;
pub mod state;
pub mod theme;
pub mod tuner;

pub use panels::{DockTab, ViewportBridge, default_dock_state, draw_workbench_ui};
pub use runner::{drive_panels_frame_headless, run_app};
pub use state::{
    CameraState, CrossProbeFocus, CrossProbeHighlight, KeymapAction, KeymapProfile, LaunchConfig,
    SymbolSearchHit, ToolMode, WorkbenchState,
};
pub use theme::{UiThemePreset, apply_theme};
pub use tuner::{TunerParamSpec, TunerResultSnapshot, TunerSession, TunerStatus};
