// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Debounced async Interactive Parameter Tuner backed by `RustSpice` and cooperative
//! [`rustschem_sim::TunerCancellation`] so slider drags never block the UI thread.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustschem_core::{
    AnalysisKind, ResourceLimits, SchemError, SchemResult, SchematicDb, parse_si_number,
};
use rustschem_formats::{NetlistDialect, NetlistOptions, generate_netlist};
use rustschem_sim::rustspice::{cancelled_error, extract_op_device_metrics, extract_op_nodes};
use rustschem_sim::{
    OpDeviceMetrics, RustSpiceAdapter, RustSpiceRunOptions, SimulatorManifest, TunerCancellation,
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
    pub overrides: BTreeMap<String, String>,
    pub op_nodes: BTreeMap<String, f64>,
    pub op_devices: BTreeMap<String, OpDeviceMetrics>,
    pub foms: BTreeMap<String, f64>,
    pub elapsed_ms: u64,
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
            log_scale: min > 0.0 && matches!(unit, "Ω" | "F" | "H" | "m"),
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

    fn run_op(&self, path: &Path) -> SchemResult<BTreeMap<String, f64>> {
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
        Ok(extract_op_nodes(&dataset))
    }
}

struct Step {
    generation: u64,
    overrides: BTreeMap<String, String>,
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
        let options = NetlistOptions {
            dialect: NetlistDialect::RustSpice,
            param_overrides: self.overrides,
            ..Default::default()
        };
        let deck = generate_netlist(db, symbols, &options)?;
        let path = engine.dir.join("tuner.sp");
        fs::write(&path, deck.text)
            .map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
        // The native adapter also supports killing an in-flight child and
        // reading mixed analyses. Use it for every cancellable request.
        let op_nodes = if cancel.is_none()
            && db
                .analyses
                .iter()
                .all(|(_, a)| !a.enabled || a.kind == AnalysisKind::Op)
        {
            engine.run_op(&path)?
        } else {
            engine
                .adapter
                .run_deck(
                    &path,
                    &engine.dir,
                    &RustSpiceRunOptions {
                        device: "cpu".into(),
                        threads: 1,
                        ..Default::default()
                    },
                    cancel,
                )?
                .op_nodes
        };
        let op_devices = extract_op_device_metrics(db, symbols, &op_nodes);
        let foms = op_nodes
            .iter()
            .map(|(node, v)| (format!("v({node})"), *v))
            .collect();
        Ok(TunerResultSnapshot {
            generation: self.generation,
            overrides: options.param_overrides,
            op_nodes,
            op_devices,
            foms,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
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
#[derive(Debug, Default)]
pub struct TunerSession {
    pub params: Vec<TunerParamSpec>,
    pub status: TunerStatus,
    pub latest: Option<TunerResultSnapshot>,
    pub last_error: Option<String>,
    pub generation: u64,
    cancel_token: Option<TunerCancellation>,
    rx: Option<mpsc::Receiver<Reply>>,
    requests: Option<mpsc::Sender<Request>>,
    sync_engine: Option<TunerEngine>,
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

    fn step(&self) -> Step {
        Step {
            generation: self.generation,
            overrides: self
                .params
                .iter()
                .map(|p| (p.key.clone(), format!("{:e}", p.current)))
                .collect(),
        }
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

    pub fn poll_result(&mut self) -> Option<TunerResultSnapshot> {
        let reply = match self.rx.as_ref()?.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("tuner worker disconnected".into()),
            Ok(reply) => reply,
        };
        self.rx = None;
        self.cancel_token = None;
        match reply {
            Ok(snapshot) if snapshot.generation == self.generation => {
                self.status = TunerStatus::Idle;
                self.latest = Some(snapshot.clone());
                Some(snapshot)
            }
            Ok(_) => {
                self.status = TunerStatus::Cancelled;
                None
            }
            Err(message) => {
                self.fail(message);
                None
            }
        }
    }

    pub fn run_sync_step(
        &mut self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
    ) -> SchemResult<TunerResultSnapshot> {
        self.cancel_inflight();
        match self.step().run(&mut self.sync_engine, db, symbols, None) {
            Ok(snapshot) => {
                self.status = TunerStatus::Idle;
                self.last_error = None;
                self.latest = Some(snapshot.clone());
                Ok(snapshot)
            }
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
