// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Debounced async Interactive Parameter Tuner backed by `RustSpice` and cooperative
//! [`rustschem_sim::TunerCancellation`] so slider drags never block the UI thread.
//!
//! Sheets with EM-backed instances (`em_block`) run through [`SimulationBus`] with `RustEMS`
//! co-simulation (content-addressed extraction cache, so warm re-runs and slider drags only
//! re-simulate the circuit); every other sheet keeps the lightweight direct `RustSpice` path.
//! `.sp` results are always exposed to the Plot dock as an `"S-Parameter Analysis"` plot.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustschem_core::{
    AnalysisKind, EditOp, ResourceLimits, SchemError, SchemResult, SchematicDb, parse_si_number,
};
use rustschem_formats::{
    NetlistDialect, NetlistOptions, PdkKind, ProcessCorner, generate_netlist, resolve_pdk_context,
};
use rustschem_sim::dataset::TraceVariable;
use rustschem_sim::rustspice::{cancelled_error, extract_op_device_metrics, extract_op_nodes};
use rustschem_sim::{
    OpDeviceMetrics, PlotBlock, RustSpiceAdapter, RustSpiceRunOptions, SimDataset, SimRequest,
    SimulationBus, SimulatorManifest, SpAnalysisJson, TraceKind, TraceVector, TunerCancellation,
    builtin_simulator_manifests, parse_raw_file, run_plugin_manifest,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

/// Definition of a tunable schematic parameter slider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunerParamSpec {
    pub key: String,
    pub label: String,
    pub unit: String,
    pub min: f64,
    pub max: f64,
    pub current: f64,
    pub log_scale: bool,
}

/// Status of the background parameter tuner worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TunerStatus {
    #[default]
    Idle,
    Running,
    Cancelled,
    Error,
}

/// Snapshot produced by the latest completed tuner simulation.
#[derive(Debug, Clone, Default)]
pub struct TunerResultSnapshot {
    pub generation: u64,
    /// 1-based count of accepted (non-stale) runs in this session; `0` until
    /// the session has accepted its first result.
    pub run_index: u64,
    pub overrides: BTreeMap<String, String>,
    pub op_nodes: BTreeMap<String, f64>,
    pub op_devices: BTreeMap<String, OpDeviceMetrics>,
    pub foms: BTreeMap<String, f64>,
    pub elapsed_ms: u64,
    /// Full parsed simulator output (every analysis of the deck), handed to
    /// the plot panel so `Run Sim` makes waveforms immediately plottable.
    pub dataset: Option<SimDataset>,
}

/// Outcome of a completed background tuner request, as observed by the UI.
#[derive(Debug, Clone)]
pub enum TunerEvent {
    /// The latest request finished; the snapshot carries the full dataset.
    Completed(Box<TunerResultSnapshot>),
    /// The latest request failed with the given human-readable message.
    Failed(String),
    /// A superseded (stale) result arrived and was discarded.
    Cancelled,
}

const SI_PREFIXES: [(i32, &str); 11] = [
    (-18, "a"),
    (-15, "f"),
    (-12, "p"),
    (-9, "n"),
    (-6, "\u{b5}"),
    (-3, "m"),
    (0, ""),
    (3, "k"),
    (6, "M"),
    (9, "G"),
    (12, "T"),
];

/// Engineering (SI-prefix) rendering with three significant digits, e.g.
/// `5e-13 -> "500 f"`, `2e-5 -> "20.0 \u{b5}"`, `1000 -> "1.00 k"`.
#[must_use]
pub fn format_si(value: f64) -> String {
    let (mantissa, prefix) = si_parts(value);
    if prefix.is_empty() {
        mantissa
    } else {
        format!("{mantissa} {prefix}")
    }
}

/// [`format_si`] followed by a physical unit, e.g. `"500 fF"`, `"1.50 V"`.
#[must_use]
pub fn format_si_unit(value: f64, unit: &str) -> String {
    let (mantissa, prefix) = si_parts(value);
    let suffix = format!("{prefix}{unit}");
    if suffix.is_empty() {
        mantissa
    } else {
        format!("{mantissa} {suffix}")
    }
}

fn si_parts(value: f64) -> (String, &'static str) {
    if !value.is_finite() {
        return (format!("{value}"), "");
    }
    if value == 0.0 {
        return ("0".into(), "");
    }
    let decimals = |scaled: f64| {
        let a = scaled.abs();
        if a >= 99.95 {
            0
        } else if a >= 9.995 {
            1
        } else {
            2
        }
    };
    let mut exp3 = ((value.abs().log10() / 3.0).floor() as i32 * 3).clamp(-18, 12);
    let mut scaled = value / 10f64.powi(exp3);
    // Log-domain rounding can land one decade either side of the bucket.
    if scaled.abs() < 1.0 && exp3 > -18 {
        exp3 -= 3;
        scaled = value / 10f64.powi(exp3);
    }
    if scaled.abs() >= 999.5 && exp3 < 12 {
        exp3 += 3;
        scaled = value / 10f64.powi(exp3);
    }
    let prefix = SI_PREFIXES
        .iter()
        .find(|(e, _)| *e == exp3)
        .map_or("", |(_, p)| p);
    (format!("{:.*}", decimals(scaled), scaled), prefix)
}

/// Inverse of [`format_si_unit`] for slider text entry. Accepts SPICE
/// literals (`20u`, `1.5k`, `1meg`) as well as the UI rendering (`20.0 \u{b5}m`,
/// `1.00 M\u{3a9}`), where an upper-case `M` prefix means mega.
#[must_use]
pub fn parse_si_input(text: &str) -> Option<f64> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = compact.as_bytes();
    let mut end = 0;
    while end < bytes.len() {
        let c = bytes[end];
        let exponent = (c == b'e' || c == b'E')
            && end > 0
            && bytes
                .get(end + 1)
                .is_some_and(|n| n.is_ascii_digit() || *n == b'-' || *n == b'+');
        let sign = (c == b'+' || c == b'-') && (end == 0 || matches!(bytes[end - 1], b'e' | b'E'));
        if !(c.is_ascii_digit() || c == b'.' || exponent || sign) {
            break;
        }
        end += 1;
    }
    let (number, suffix) = compact.split_at(end);
    let normalized = match suffix.strip_prefix('M') {
        Some(rest) if !rest.to_ascii_lowercase().starts_with("eg") => format!("{number}meg{rest}"),
        _ => compact.clone(),
    };
    parse_si_number(&normalized).ok().filter(|v| v.is_finite())
}

/// Compact SPICE literal (4 significant digits) that round-trips through
/// [`parse_si_number`], e.g. `2e-5 -> "20u"`, `1500 -> "1.5k"`, `1e6 -> "1meg"`.
#[must_use]
pub fn spice_literal(value: f64) -> String {
    if !value.is_finite() || value == 0.0 {
        return if value == 0.0 {
            "0".into()
        } else {
            format!("{value:e}")
        };
    }
    const SUFFIX: [(i32, &str); 10] = [
        (-15, "f"),
        (-12, "p"),
        (-9, "n"),
        (-6, "u"),
        (-3, "m"),
        (0, ""),
        (3, "k"),
        (6, "meg"),
        (9, "g"),
        (12, "t"),
    ];
    let mut exp3 = ((value.abs().log10() / 3.0).floor() as i32 * 3).clamp(-15, 12);
    let mut scaled = value / 10f64.powi(exp3);
    if scaled.abs() < 1.0 && exp3 > -15 {
        exp3 -= 3;
        scaled = value / 10f64.powi(exp3);
    }
    let mut text = format!("{:.3}", scaled);
    if text.trim_start_matches('-').starts_with("1000") && exp3 < 12 {
        exp3 += 3;
        scaled = value / 10f64.powi(exp3);
        text = format!("{:.3}", scaled);
    }
    if !(1e-15..1e15).contains(&value.abs()) {
        return format!("{value:e}");
    }
    let text = text.trim_end_matches('0').trim_end_matches('.').to_owned();
    let suffix = SUFFIX
        .iter()
        .find(|(e, _)| *e == exp3)
        .map_or("", |(_, s)| s);
    format!("{text}{suffix}")
}

impl TunerParamSpec {
    fn from_literal(key: String, raw: &str, unit: &str) -> Option<Self> {
        let v = parse_si_number(raw).ok()?;
        let (min, max) = if unit == "V" || v == 0.0 {
            (v - 0.5, v + 0.5)
        } else {
            let (a, b) = (0.25 * v, 4.0 * v);
            (a.min(b), a.max(b))
        };
        if !min.is_finite() || !max.is_finite() || min >= max {
            return None;
        }
        Some(Self {
            label: key.clone(),
            key,
            unit: unit.to_owned(),
            min,
            max,
            current: v,
            log_scale: min > 0.0 && matches!(unit, "Ω" | "F" | "H" | "m" | "A"),
        })
    }
}

/// One private scratch directory per executing worker. A synchronous step can
/// never overwrite the raw file of a background process that is being killed.
#[derive(Debug)]
struct TunerEngine {
    adapter: RustSpiceAdapter,
    op_manifest: SimulatorManifest,
    dir: PathBuf,
}

impl Drop for TunerEngine {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl TunerEngine {
    fn new() -> SchemResult<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let adapter = RustSpiceAdapter::discover()?;
        // Explicit backend selection bypasses hardware probing on every tiny
        // operating-point run. The bounded manifest runner supports this flag.
        let mut op_manifest = builtin_simulator_manifests()
            .remove("rustspice")
            .ok_or_else(|| SchemError::SimUnavailable("rustspice".into()))?;
        op_manifest.executable = adapter.executable.to_string_lossy().into_owned();
        op_manifest.work_target_rel = None;
        op_manifest.env_override = None;
        op_manifest
            .invocation
            .args
            .extend(["--backend", "cpu", "--threads", "1"].map(String::from));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let root = std::env::temp_dir()
            .canonicalize()
            .map_err(|e| SchemError::Io(format!("tuner temporary directory: {e}")))?;
        for _ in 0..128 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = root.join(format!("rustschem-tuner-{}-{id}", std::process::id()));
            match builder.create(&dir) {
                Ok(()) => {
                    return Ok(Self {
                        adapter,
                        dir,
                        op_manifest,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(SchemError::Io(format!("{}: {e}", dir.display()))),
            }
        }
        Err(SchemError::Io(
            "could not reserve tuner scratch directory".into(),
        ))
    }

    fn run_op(&self, path: &Path) -> SchemResult<(BTreeMap<String, f64>, SimDataset)> {
        let raw = self.dir.join("tuner.raw");
        if let Err(e) = fs::remove_file(&raw)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(SchemError::Io(format!("{}: {e}", raw.display())));
        }
        let placeholders = BTreeMap::from([("raw_out".into(), raw.to_string_lossy().into_owned())]);
        let run = run_plugin_manifest(&self.op_manifest, path, &self.dir, &placeholders)?;
        if run.exit_code != 0 {
            let detail = if run.stderr.trim().is_empty() {
                run.stdout
            } else {
                run.stderr
            };
            return Err(SchemError::SimFailed(format!(
                "rustspice exited with code {}: {:.2000}",
                run.exit_code, detail
            )));
        }
        let output = run
            .raw_output_path
            .ok_or_else(|| SchemError::SimFailed("rustspice produced no operating point".into()))?;
        let dataset = parse_raw_file(&output, &ResourceLimits::default())?;
        Ok((extract_op_nodes(&dataset), dataset))
    }
}

/// `RustEMS` co-simulation context of one tuner step.
#[derive(Debug, Clone)]
struct EmStep {
    sheet_dir: Option<PathBuf>,
    workspace_root: Option<PathBuf>,
    cache_dir: PathBuf,
}

struct Step {
    generation: u64,
    overrides: BTreeMap<String, String>,
    corner: ProcessCorner,
    /// `Some` when EM co-simulation is enabled (used only if the sheet has EM blocks).
    em: Option<EmStep>,
}

impl Step {
    fn run(
        self,
        engine: &mut Option<TunerEngine>,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        cancel: Option<&TunerCancellation>,
    ) -> SchemResult<TunerResultSnapshot> {
        let start = Instant::now();
        if cancel.is_some_and(TunerCancellation::is_cancelled) {
            return Err(cancelled_error("tuner"));
        }
        if !db.analyses.iter().any(|(_, a)| a.enabled) {
            return Err(SchemError::InvalidOp(
                "sheet has no enabled analyses to simulate".into(),
            ));
        }
        let engine = match engine {
            Some(engine) => engine,
            None => engine.insert(TunerEngine::new()?),
        };
        let osdi_paths = db
            .pdk
            .as_deref()
            .and_then(|name| PdkKind::parse(name).ok())
            .map(|pdk| resolve_pdk_context(Some(pdk), self.corner).osdi_paths)
            .unwrap_or_default();
        let options = NetlistOptions {
            dialect: NetlistDialect::RustSpice,
            param_overrides: self.overrides,
            // PDK-backed sheets (IHP/SKY/GF) need their model libraries, or
            // every MOSFET card is an unknown model and the run fails.
            include_pdk_libs: db.pdk.is_some(),
            corner: self.corner,
            ..Default::default()
        };
        if let Some(em) = self.em.as_ref().filter(|_| sheet_has_em_blocks(db)) {
            return Self::run_em(
                self.generation,
                options.param_overrides,
                self.corner,
                em,
                engine,
                db,
                symbols,
                cancel,
                start,
            );
        }
        let deck = generate_netlist(db, symbols, &options)?;
        let path = engine.dir.join("tuner.sp");
        fs::write(&path, deck.text)
            .map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
        // The native adapter also supports killing an in-flight child, loading
        // PDK OSDI compact models, and reading mixed analyses.
        let (op_nodes, mut dataset, sp) = if cancel.is_none()
            && osdi_paths.is_empty()
            && db
                .analyses
                .iter()
                .all(|(_, a)| !a.enabled || a.kind == AnalysisKind::Op)
        {
            let (op_nodes, dataset) = engine.run_op(&path)?;
            (op_nodes, dataset, None)
        } else {
            let run = engine.adapter.run_deck(
                &path,
                &engine.dir,
                &RustSpiceRunOptions {
                    device: "cpu".into(),
                    threads: 1,
                    osdi_paths,
                    corner: self.corner,
                    include_pdk_libs: db.pdk.is_some(),
                    ..Default::default()
                },
                cancel,
            )?;
            (run.op_nodes, run.dataset, run.sp)
        };
        if let Some(sp) = &sp {
            ensure_sparam_plot(&mut dataset, sp);
        }
        let op_nodes = schematic_op_nodes(op_nodes);
        let op_devices = extract_op_device_metrics(db, symbols, &op_nodes);
        Ok(snapshot(
            self.generation,
            options.param_overrides,
            op_nodes,
            op_devices,
            dataset,
            start,
        ))
    }

    /// EM co-simulation through [`SimulationBus`]: cached `RustEMS` extraction of every EM block
    /// (Touchstone N-port for `.sp`/`.ac`/`.op`, passive Vector-Fit `.subckt` for `.tran`), then
    /// `RustSpice`. Cancellation is honoured before extraction, by the simulator child, and after.
    #[allow(clippy::too_many_arguments)]
    fn run_em(
        generation: u64,
        overrides: BTreeMap<String, String>,
        corner: ProcessCorner,
        em: &EmStep,
        engine: &TunerEngine,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        cancel: Option<&TunerCancellation>,
        start: Instant,
    ) -> SchemResult<TunerResultSnapshot> {
        let cancelled = || cancel.is_some_and(TunerCancellation::is_cancelled);
        if cancelled() {
            return Err(cancelled_error("EM co-simulation"));
        }
        let osdi_paths = db
            .pdk
            .as_deref()
            .and_then(|name| PdkKind::parse(name).ok())
            .map(|pdk| resolve_pdk_context(Some(pdk), corner).osdi_paths)
            .unwrap_or_default();
        let request = SimRequest {
            backend: "rustspice".into(),
            with_em: true,
            fit_passive_em: true,
            include_pdk_libs: db.pdk.is_some(),
            corner,
            device: "cpu".into(),
            // EM extraction is the expensive step on a cold cache: use every core.
            threads: 0,
            work_dir: engine.dir.join("em"),
            cache_dir: em.cache_dir.clone(),
            workspace_root: em.workspace_root.clone(),
            sheet_dir: em.sheet_dir.clone(),
            param_overrides: overrides.clone(),
            osdi_paths,
            cancel: cancel.cloned(),
            ..SimRequest::default()
        };
        let response = SimulationBus::new().run_sim(db, symbols, &request)?;
        if cancelled() {
            return Err(cancelled_error("EM co-simulation"));
        }
        let mut dataset = response.dataset;
        if let Some(sp) = &response.sp {
            ensure_sparam_plot(&mut dataset, sp);
        }
        let hits = response.em_artifacts.iter().filter(|a| a.cache_hit).count();
        dataset
            .metadata
            .insert("em_blocks".into(), response.em_artifacts.len().to_string());
        dataset
            .metadata
            .insert("em_cache_hits".into(), hits.to_string());
        let op_nodes = schematic_op_nodes(response.op_nodes);
        let op_devices = if response.op_devices.is_empty() {
            extract_op_device_metrics(db, symbols, &op_nodes)
        } else {
            response.op_devices
        };
        Ok(snapshot(
            generation, overrides, op_nodes, op_devices, dataset, start,
        ))
    }
}

fn snapshot(
    generation: u64,
    overrides: BTreeMap<String, String>,
    op_nodes: BTreeMap<String, f64>,
    op_devices: BTreeMap<String, OpDeviceMetrics>,
    dataset: SimDataset,
    start: Instant,
) -> TunerResultSnapshot {
    let foms = op_nodes
        .iter()
        .map(|(node, v)| (format!("v({node})"), *v))
        .collect();
    TunerResultSnapshot {
        generation,
        run_index: 0,
        overrides,
        op_nodes,
        op_devices,
        foms,
        elapsed_ms: start.elapsed().as_millis() as u64,
        dataset: Some(dataset),
    }
}

/// `true` when any (non-ignored) instance of `db` or its subsheets is EM-backed.
#[must_use]
pub fn sheet_has_em_blocks(db: &SchematicDb) -> bool {
    let mut stack = vec![db];
    while let Some(sheet) = stack.pop() {
        if sheet
            .instances
            .iter()
            .any(|(_, inst)| inst.em_block.is_some() && !inst.spice_ignore)
        {
            return true;
        }
        stack.extend(sheet.subsheets.values());
    }
    false
}

/// Number of EM-backed instances on the root sheet and its subsheets.
#[must_use]
pub fn em_block_count(db: &SchematicDb) -> usize {
    let mut stack = vec![db];
    let mut count = 0;
    while let Some(sheet) = stack.pop() {
        count += sheet
            .instances
            .iter()
            .filter(|(_, inst)| inst.em_block.is_some() && !inst.spice_ignore)
            .count();
        stack.extend(sheet.subsheets.values());
    }
    count
}

/// `true` for simulator-internal nodes (subcircuit macromodel internals such as
/// `xl_d.xcore.a_1`) that do not exist on the schematic.
#[must_use]
pub fn is_internal_node(name: &str) -> bool {
    name.contains('.')
}

/// Keep only real schematic nodes (drop subcircuit-internal `a.b.c` nodes).
#[must_use]
pub fn schematic_op_nodes(mut op_nodes: BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    op_nodes.retain(|name, _| !is_internal_node(name));
    op_nodes
}

/// Name of the Plot-dock analysis built from `rustspice --sp-json`.
pub const SPARAM_PLOT_NAME: &str = "S-Parameter Analysis";

/// `true` when `plot` already carries S-parameters (by name or by trace kind).
#[must_use]
pub fn is_sparam_plot(plot: &PlotBlock) -> bool {
    plot.plot_name.to_ascii_lowercase().contains("s-parameter")
        || plot.variable("s21").is_some()
        || plot.variable("s11").is_some()
        || plot.variables.iter().any(|v| v.kind == TraceKind::SParam)
}

/// Build the `"S-Parameter Analysis"` plot (`frequency`, complex `sRC`, and the real
/// `rollett_k` / `nf_db` / `mag_msg_db` figures of merit when present).
#[must_use]
pub fn sparam_plot(sp: &SpAnalysisJson) -> Option<PlotBlock> {
    let nf = sp.frequencies.len();
    let n = sp.num_ports;
    if nf == 0 || n == 0 || n > 9 || sp.s_matrices.len() != nf {
        return None;
    }
    let mut variables = vec![TraceVariable {
        name: "frequency".into(),
        unit: "Hz".into(),
        kind: TraceKind::Frequency,
        values: TraceVector::Real(sp.frequencies.clone()),
    }];
    for r in 0..n {
        for c in 0..n {
            // `rustschem-sim` owns the complex type; fill it through the enum payload.
            let mut values = TraceVector::Complex(vec![Default::default(); nf]);
            if let TraceVector::Complex(zs) = &mut values {
                for (z, m) in zs.iter_mut().zip(&sp.s_matrices) {
                    let (re, im) = m.get(r * n + c).copied().unwrap_or((0.0, 0.0));
                    z.re = re;
                    z.im = im;
                }
            }
            variables.push(TraceVariable {
                name: format!("s{}{}", r + 1, c + 1),
                unit: String::new(),
                kind: TraceKind::SParam,
                values,
            });
        }
    }
    for (name, unit, values) in [
        ("rollett_k", "", &sp.rollett_k),
        ("nf_db", "dB", &sp.nf_db),
        ("mag_msg_db", "dB", &sp.mag_msg_db),
    ] {
        if values.len() == nf {
            variables.push(TraceVariable {
                name: name.into(),
                unit: unit.into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(values.clone()),
            });
        }
    }
    Some(PlotBlock {
        title: SPARAM_PLOT_NAME.into(),
        plot_name: SPARAM_PLOT_NAME.into(),
        is_complex: true,
        num_points: nf,
        x_name: Some("frequency".into()),
        variables,
    })
}

/// Append the `"S-Parameter Analysis"` plot unless `dataset` already has one (idempotent: the
/// simulator adapter may have added it already).
pub fn ensure_sparam_plot(dataset: &mut SimDataset, sp: &SpAnalysisJson) -> bool {
    if dataset.plots.iter().any(is_sparam_plot) {
        return false;
    }
    match sparam_plot(sp) {
        Some(plot) => {
            dataset.plots.push(plot);
            true
        }
        None => false,
    }
}

type Reply = Result<TunerResultSnapshot, String>;

struct Request {
    step: Step,
    db: SchematicDb,
    symbols: SymbolLibrary,
    cancel: TunerCancellation,
    reply: mpsc::Sender<Reply>,
    on_done: Option<Box<dyn Fn() + Send + 'static>>,
}

// Debounce on the worker, never on the event loop. Reuse the same process
// adapter and directory, serializing access even across fast retriggers.
fn worker(requests: mpsc::Receiver<Request>) {
    let mut engine = None;
    while let Ok(mut request) = requests.recv() {
        while let Ok(newest) = requests.recv_timeout(Duration::from_millis(5)) {
            request = newest;
        }
        if request.cancel.is_cancelled() {
            continue;
        }
        let result = request.step.run(
            &mut engine,
            &request.db,
            &request.symbols,
            Some(&request.cancel),
        );
        if !request.cancel.is_cancelled()
            && request
                .reply
                .send(result.map_err(|e| e.to_string()))
                .is_ok()
            && let Some(wake) = request.on_done
        {
            wake();
        }
    }
}

/// Non-blocking async Interactive Parameter Tuner session.
#[derive(Debug)]
pub struct TunerSession {
    pub params: Vec<TunerParamSpec>,
    pub status: TunerStatus,
    pub latest: Option<TunerResultSnapshot>,
    pub last_error: Option<String>,
    pub generation: u64,
    /// Number of accepted runs (the UI shows `run #N`, 1-based).
    pub runs_completed: u64,
    /// Process corner for PDK model libraries (GUI Simulation setup).
    pub corner: ProcessCorner,
    /// `RustEMS` co-simulation of EM-backed instances (GUI "EM Co-Sim"). On by default; only
    /// takes effect on sheets that actually contain `em_block` instances, so plain sheets keep
    /// the fast direct `RustSpice` path.
    pub with_em: bool,
    /// Directory of the loaded sheet: relative EM `source` / `ports` paths resolve against it.
    pub sheet_dir: Option<PathBuf>,
    /// Persistent EM extraction cache (`None` = `<temp dir>/rustschem-em-cache`).
    pub em_cache_dir: Option<PathBuf>,
    cancel_token: Option<TunerCancellation>,
    rx: Option<mpsc::Receiver<Reply>>,
    requests: Option<mpsc::Sender<Request>>,
    sync_engine: Option<TunerEngine>,
}

impl Default for TunerSession {
    fn default() -> Self {
        Self {
            params: Vec::new(),
            status: TunerStatus::default(),
            latest: None,
            last_error: None,
            generation: 0,
            runs_completed: 0,
            corner: ProcessCorner::default(),
            with_em: true,
            sheet_dir: None,
            em_cache_dir: None,
            cancel_token: None,
            rx: None,
            requests: None,
            sync_engine: None,
        }
    }
}

impl Drop for TunerSession {
    fn drop(&mut self) {
        self.cancel_inflight();
    }
}

impl TunerSession {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn populate_from_sheet(&mut self, db: &SchematicDb) {
        self.cancel_inflight();
        self.status = TunerStatus::Idle;
        self.last_error = None;
        self.latest = None;
        self.params.clear();
        for (key, raw) in &db.params {
            let lower = key.to_ascii_lowercase();
            let unit = match lower.chars().next() {
                Some('v') => "V",
                Some('r') => "Ω",
                Some('c') => "F",
                Some('l') if is_inductance_param(db, key) => "H",
                Some('w' | 'l') => "m",
                Some('i') => "A",
                _ => "",
            };
            self.params
                .extend(TunerParamSpec::from_literal(key.clone(), raw, unit));
        }
        for (_, inst) in db.instances.iter() {
            for (key, raw) in &inst.params {
                let unit = match key.to_ascii_lowercase().as_str() {
                    "w" => "m",
                    "l" if inst.refdes.starts_with(['L', 'l']) => "H",
                    "l" => "m",
                    "r" => "Ω",
                    "c" => "F",
                    "dc" if inst.refdes.starts_with(['I', 'i']) => "A",
                    "dc" => "V",
                    "val" => match inst.refdes.chars().next() {
                        Some('R' | 'r') => "Ω",
                        Some('C' | 'c') => "F",
                        Some('L' | 'l') => "H",
                        Some('V' | 'v') => "V",
                        Some('I' | 'i') => "A",
                        _ => "",
                    },
                    _ => continue,
                };
                self.params.extend(TunerParamSpec::from_literal(
                    format!("{}.{key}", inst.refdes),
                    raw,
                    unit,
                ));
            }
        }
        self.params.sort_by(|a, b| a.key.cmp(&b.key));
    }

    pub fn set_param_value(&mut self, key: &str, value: f64) -> bool {
        let Some(param) = self.params.iter_mut().find(|p| p.key == key) else {
            return false;
        };
        if !value.is_finite() {
            return false;
        }
        let value = value.clamp(param.min, param.max);
        if param.current == value {
            return false;
        }
        param.current = value;
        self.generation = self.generation.wrapping_add(1);
        self.cancel_inflight();
        true
    }

    /// Netlist overrides (`key -> value`) for the current slider positions.
    #[must_use]
    pub fn overrides(&self) -> BTreeMap<String, String> {
        self.params
            .iter()
            .map(|p| (p.key.clone(), format!("{:e}", p.current)))
            .collect()
    }

    fn step(&self) -> Step {
        Step {
            generation: self.generation,
            overrides: self.overrides(),
            corner: self.corner,
            em: self.with_em.then(|| EmStep {
                sheet_dir: self.sheet_dir.clone(),
                workspace_root: self.sheet_dir.as_deref().and_then(workspace_root_of),
                cache_dir: self.em_cache_dir(),
            }),
        }
    }

    /// Effective persistent EM extraction cache directory.
    #[must_use]
    pub fn em_cache_dir(&self) -> PathBuf {
        self.em_cache_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("rustschem-em-cache"))
    }

    /// Whether the next run of `db` co-simulates its EM blocks with `RustEMS`.
    #[must_use]
    pub fn em_active(&self, db: &SchematicDb) -> bool {
        self.with_em && sheet_has_em_blocks(db)
    }

    /// Remember the directory of the sheet file `path` (relative EM paths resolve against it).
    pub fn set_sheet_path(&mut self, path: Option<&Path>) {
        self.sheet_dir = path.and_then(Path::parent).map(|dir| {
            if dir.as_os_str().is_empty() {
                std::env::current_dir().unwrap_or_default()
            } else {
                dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
            }
        });
    }

    fn fail(&mut self, message: String) {
        self.status = TunerStatus::Error;
        self.last_error = Some(message);
    }

    pub fn trigger_async_run(
        &mut self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        on_done: Option<Box<dyn Fn() + Send + 'static>>,
    ) {
        self.cancel_inflight();
        let step = self.step();
        let requests = match &self.requests {
            Some(tx) => tx,
            None => {
                let (tx, rx) = mpsc::channel();
                if let Err(e) = thread::Builder::new()
                    .name("rustschem-tuner".into())
                    .spawn(move || worker(rx))
                {
                    self.fail(e.to_string());
                    return;
                }
                self.requests.insert(tx)
            }
        };
        let (reply, rx) = mpsc::channel();
        let cancel = TunerCancellation::new();
        let request = Request {
            step,
            db: db.clone(),
            symbols: symbols.clone(),
            cancel: cancel.clone(),
            reply,
            on_done,
        };
        if requests.send(request).is_err() {
            self.requests = None;
            self.fail("tuner worker disconnected".into());
            return;
        }
        self.rx = Some(rx);
        self.cancel_token = Some(cancel);
        self.last_error = None;
        self.status = TunerStatus::Running;
    }

    /// Poll the background worker. Returns the accepted snapshot (including
    /// its full dataset) or `None` for pending, stale, or failed requests.
    pub fn poll_result(&mut self) -> Option<TunerResultSnapshot> {
        match self.poll_event()? {
            TunerEvent::Completed(snapshot) => Some(*snapshot),
            TunerEvent::Failed(_) | TunerEvent::Cancelled => None,
        }
    }

    /// Poll the background worker, reporting failures and stale results too,
    /// so the UI can always leave the "running" state.
    pub fn poll_event(&mut self) -> Option<TunerEvent> {
        let reply = match self.rx.as_ref()?.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("tuner worker disconnected".into()),
            Ok(reply) => reply,
        };
        self.rx = None;
        self.cancel_token = None;
        Some(match reply {
            Ok(snapshot) if snapshot.generation == self.generation => {
                TunerEvent::Completed(Box::new(self.accept(snapshot)))
            }
            Ok(_) => {
                self.status = TunerStatus::Cancelled;
                TunerEvent::Cancelled
            }
            Err(message) => {
                self.fail(message.clone());
                TunerEvent::Failed(message)
            }
        })
    }

    fn accept(&mut self, mut snapshot: TunerResultSnapshot) -> TunerResultSnapshot {
        self.runs_completed = self.runs_completed.wrapping_add(1);
        snapshot.run_index = self.runs_completed;
        self.status = TunerStatus::Idle;
        self.last_error = None;
        // Keep the session copy light: the (possibly large) dataset is owned
        // by whoever consumes the returned snapshot.
        let dataset = snapshot.dataset.take();
        self.latest = Some(snapshot.clone());
        snapshot.dataset = dataset;
        snapshot
    }

    /// Edits that write the current slider values back into the sheet as
    /// SPICE literals. Only parameters whose value actually changed (beyond a
    /// relative tolerance) are emitted; expressions that do not parse as plain
    /// literals are never touched.
    #[must_use]
    pub fn sheet_edit_ops(&self, db: &SchematicDb) -> Vec<EditOp> {
        let changed = |raw: &str, value: f64| {
            parse_si_number(raw).is_ok_and(|old| {
                let scale = old.abs().max(value.abs()).max(f64::MIN_POSITIVE);
                (old - value).abs() > 1e-9 * scale
            })
        };
        let mut ops = Vec::new();
        for param in &self.params {
            if let Some(raw) = db.params.get(&param.key) {
                if changed(raw, param.current) {
                    ops.push(EditOp::SetSheetParam {
                        key: param.key.clone(),
                        value: spice_literal(param.current),
                    });
                }
                continue;
            }
            let Some((refdes, key)) = param.key.split_once('.') else {
                continue;
            };
            let Some(raw) = db
                .instances
                .iter()
                .find(|(_, inst)| inst.refdes == refdes)
                .and_then(|(_, inst)| inst.params.get(key))
            else {
                continue;
            };
            if changed(raw, param.current) {
                ops.push(EditOp::SetParam {
                    refdes: refdes.to_owned(),
                    key: key.to_owned(),
                    value: spice_literal(param.current),
                });
            }
        }
        ops
    }

    pub fn run_sync_step(
        &mut self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
    ) -> SchemResult<TunerResultSnapshot> {
        self.cancel_inflight();
        match self.step().run(&mut self.sync_engine, db, symbols, None) {
            Ok(snapshot) => Ok(self.accept(snapshot)),
            Err(e) => {
                self.fail(e.to_string());
                Err(e)
            }
        }
    }

    pub fn cancel_inflight(&mut self) {
        if let Some(token) = self.cancel_token.take() {
            token.cancel();
            self.rx = None;
            self.status = TunerStatus::Cancelled;
        }
    }
}

/// Nearest ancestor of `dir` that looks like a workspace root (`Cargo.toml` or `.git`).
fn workspace_root_of(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|a| a.join("Cargo.toml").is_file() || a.join(".git").exists())
        .map(Path::to_path_buf)
}

/// `true` when a sheet `.param` starting with `l` denotes an inductance:
/// either named `L_*` (e.g. `L_g`, `L_d`, `L_s`) or referenced by an
/// inductor instance's value.
fn is_inductance_param(db: &SchematicDb, key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if lower.starts_with("l_") {
        return true;
    }
    db.instances.iter().any(|(_, inst)| {
        let inductor =
            inst.refdes.starts_with(['L', 'l']) || inst.symbol.to_ascii_lowercase().contains("ind");
        inductor
            && inst.params.values().any(|value| {
                value
                    .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .any(|token| token.eq_ignore_ascii_case(key))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn si_formatting_three_significant_digits() {
        assert_eq!(format_si(5e-13), "500 f");
        assert_eq!(format_si(2e-5), "20.0 \u{b5}");
        assert_eq!(format_si(1000.0), "1.00 k");
        assert_eq!(format_si(0.0), "0");
        assert_eq!(format_si(1.5), "1.50");
        assert_eq!(format_si(999.7), "1.00 k");
        assert_eq!(format_si(-0.0033), "-3.30 m");
        assert_eq!(format_si_unit(1e-6, "m"), "1.00 \u{b5}m");
        assert_eq!(format_si_unit(1.8, "V"), "1.80 V");
    }

    #[test]
    fn spice_literals_round_trip() {
        for v in [2e-5, 1500.0, 1e6, 1.8, 3.3e-12, 0.25, 47e3, 1e-15, 123.4] {
            let lit = spice_literal(v);
            let back = parse_si_number(&lit).expect(&lit);
            assert!((back - v).abs() <= 1e-3 * v.abs(), "{v} -> {lit} -> {back}");
        }
        assert_eq!(spice_literal(2e-5), "20u");
        assert_eq!(spice_literal(1500.0), "1.5k");
        assert_eq!(spice_literal(1e6), "1meg");
        for text in [
            "20.0 \u{b5}m",
            "1.00 k\u{3a9}",
            "500 fF",
            "1.5meg",
            "2.2 M\u{3a9}",
            "1e-3",
        ] {
            assert!(parse_si_input(text).is_some(), "{text}");
        }
        assert_eq!(parse_si_input("2.2 M\u{3a9}"), Some(2.2e6));
    }
}
