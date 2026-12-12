// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Reader for the RustEDA AMS receipt and its binary transient data.
use crate::{SimDataset, parse_raw_file};
pub use rustschem_core::logic::{BusFormat, DigitalTrace, Logic};
use rustschem_core::{
    ResourceLimits, SchemError, SchemResult,
    v2::{check_schema, invalid},
};
use serde::Deserialize;
use std::{collections::BTreeMap, fs::File, io::Read, path::Path, sync::Arc};

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BridgeEvent {
    pub time_fs: u64,
    pub bridge_id: String,
    pub kind: String,
    pub from: String,
    pub to: String,
    pub analog_v: f64,
}
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BridgeDiagnostic {
    pub time_fs: u64,
    pub bridge_id: String,
    pub code: String,
    pub message: String,
}
#[derive(Debug, Clone, PartialEq, Deserialize, Default)]
#[serde(default)]
pub struct CoSimStats {
    pub accepted_steps: u64,
    pub rejected_steps: u64,
    pub nr_iterations: u64,
    pub lu_factorizations: u64,
    pub crossing_refinements: u64,
    pub crossing_count: u64,
    pub digital_events: u64,
    pub bridge_transitions: u64,
    pub analog_rows: u64,
    pub delta_cycles_max: u32,
}
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MixedSignals {
    pub schema: String,
    pub name: String,
    pub stop_time_fs: u64,
    pub analog_raw: Option<String>,
    pub vcd: Option<String>,
    #[serde(default)]
    pub analog_nodes: Vec<String>,
    pub digital_signals: BTreeMap<String, DigitalTrace>,
    #[serde(default)]
    pub bridge_events: Vec<BridgeEvent>,
    #[serde(default)]
    pub diagnostics: Vec<BridgeDiagnostic>,
    #[serde(default)]
    pub stats: CoSimStats,
    pub digest_sha256: String,
    pub wall_ms: Option<f64>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct MixedDataset {
    pub analog: SimDataset,
    pub signals: Arc<MixedSignals>,
}
impl std::ops::Deref for MixedDataset {
    type Target = MixedSignals;
    fn deref(&self) -> &Self::Target {
        &self.signals
    }
}

pub(crate) fn read_bytes(path: &Path, max: usize) -> SchemResult<Vec<u8>> {
    let mut buf = Vec::new();
    File::open(path)
        .and_then(|f| f.take(max.saturating_add(1) as u64).read_to_end(&mut buf))
        .map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
    if buf.len() > max {
        return Err(SchemError::ResourceLimit {
            resource: "file bytes",
            actual: buf.len(),
            limit: max,
        });
    }
    Ok(buf)
}
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    limits: &ResourceLimits,
) -> SchemResult<T> {
    serde_json::from_slice(&read_bytes(path, limits.max_file_bytes)?)
        .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", path.display())))
}

impl MixedDataset {
    pub fn load_path(path: &Path, limits: &ResourceLimits) -> SchemResult<Self> {
        #[derive(Deserialize)]
        struct Run {
            #[serde(alias = "mixed_dataset_path", alias = "dataset")]
            mixed_dataset: String,
        }
        let target;
        let path = if path.file_name().is_some_and(|s| s == "run.json") {
            let run: Run = read_json(path, limits)?;
            target = path.with_file_name(run.mixed_dataset);
            &target
        } else {
            path
        };
        let doc: MixedSignals = read_json(path, limits)?;
        check_schema(&doc.schema, "rusteda.mixed-dataset.v1")?;
        for (name, signal) in &doc.digital_signals {
            limits.check_usize(
                "digital transitions",
                signal.transitions.len(),
                limits.max_sim_points,
            )?;
            signal.validate()?;
            if name != &signal.name
                || signal
                    .transitions
                    .last()
                    .is_some_and(|t| t.0 > doc.stop_time_fs)
            {
                return Err(invalid(format!("invalid name or duration for {name}")));
            }
        }
        let raw = doc
            .analog_raw
            .as_deref()
            .ok_or_else(|| invalid("missing analog_raw in mixed dataset"))?;
        let mut analog = parse_raw_file(&path.with_file_name(raw), limits)?;
        let time = analog
            .first_plot()
            .and_then(|p| p.variable("time"))
            .and_then(|v| v.values.as_real())
            .ok_or_else(|| invalid("mixed dataset needs transient time axis"))?;
        if time.is_empty()
            || time.windows(2).any(|p| p[0] > p[1])
            || (doc.stats.analog_rows != 0 && time.len() as u64 != doc.stats.analog_rows)
        {
            return Err(invalid("inconsistent mixed transient rows"));
        }
        let signals = Arc::new(doc);
        analog.mixed = Some(signals.clone());
        Ok(Self { analog, signals })
    }
}
