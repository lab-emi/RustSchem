// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified simulator bus, native `RustSpice` & `RustEMS` adapters, TOML plugin registry,
//! streaming dataset readers, and `rustschem-expr` formula engine.

pub mod registry;

pub use registry::{
    SimulatorKind, SimulatorManifest, SimulatorProbeReport, builtin_simulator_manifests,
    probe_simulator,
};
