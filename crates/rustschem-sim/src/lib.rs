// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified simulator bus, native `RustSpice` & `RustEMS` adapters, safe `argv`-only TOML plugin
//! engine, streaming `.raw`/Touchstone/CSV dataset readers, and `rustschem-expr` formula engine.

#![deny(unsafe_code)]
pub mod ams;
pub use ams::RustEdaAmsAdapter;
pub mod bus;
pub mod mixed;
pub use mixed::{
    BridgeDiagnostic, BridgeEvent, BusFormat, CoSimStats, DigitalTrace, Logic, MixedDataset,
    MixedSignals,
};
pub mod dataset;
pub mod expr;
pub mod hdl;
pub mod plugin;
pub mod registry;
pub mod rf_dataset;
pub mod rustems;
pub mod rustspice;

pub use bus::{
    AdjointChainReport, AdjointRequest, ChainedEmGradient, EmExtractOptions, EmExtractReport,
    MixedModeKind, RfAdjointTarget, SimRequest, SimResponse, SimulationBus, apply_analysis_filter,
    eval_rf_target_adjoint, parse_rf_adjoint_target,
};
pub use dataset::{
    EnvelopeBin, EnvelopeMipMap, PlotBlock, SimDataset, TouchstoneNetwork, TraceKind, TraceVector,
    build_envelope_mipmap, parse_csv_str, parse_raw_bytes, parse_raw_file, parse_touchstone_file,
    parse_touchstone_str, s_to_abcd, s_to_y, s_to_z, y_to_s, z_to_s,
};
pub use expr::{
    ExprContext, ExprEvalLimits, ExprValue, WindowKind, builtin_function_names, evaluate_expr,
    evaluate_expr_scalar,
};
pub use plugin::{PluginRunOutput, load_all_simulator_manifests, run_plugin_manifest};
pub use registry::{
    SimulatorKind, SimulatorManifest, SimulatorProbeReport, builtin_simulator_manifests,
    probe_simulator, resolve_simulator_executable,
};
pub use rf_dataset::{
    HB_SCHEMA_V1, HbDatasetJson, HbHarmonic, HbPortData, HbSummary, PSS_SCHEMA_V1,
    RF_SWEEP_SCHEMA_V1, RfSweepAxes, RfSweepJson, RfSweepOptimum, RfSweepPoint, SoaViolationJson,
    peek_json_schema,
};
pub use rustems::{
    EmBlockArtifact, EmCacheConfig, EmParamGradEntry, RustEmsAdapter, RustEmsAdjointResult,
};
pub use rustspice::{
    DcAdjointEntry, OpDeviceMetrics, RustSpiceAdapter, RustSpiceRunOptions, RustSpiceRunResult,
    SpAnalysisJson, SweepPointResult, TunerCancellation,
};
