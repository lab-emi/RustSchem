// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Native `RustSpice` adapter: OP/DC/AC/TRAN/Noise/SP execution, OSDI loading,
//! DC OP operating-point metric extraction, sweeps/corners/MC, interactive tuner cancellation,
//! and exact circuit + EM adjoint chaining.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use rustschem_core::{ResourceLimits, SchemError, SchemResult, SchematicDb};
use rustschem_formats::{NetlistDialect, NetlistOptions, PdkKind, ProcessCorner, generate_netlist};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::dataset::{SimDataset, TraceKind, TraceVector};
use crate::plugin::{BoundedExit, run_bounded};
use crate::rustems::{sanitize_ident, write_atomic};

/// Captured stdout/stderr cap for `rustspice` invocations.
const RUSTSPICE_OUTPUT_CAP: u64 = 256 * 1024 * 1024;
/// Maximum number of points in a single sweep / corner / Monte Carlo campaign.
const MAX_SWEEP_POINTS: usize = 100_000;

/// Nominal magnitudes for the voltage-only region estimate, in volts.
/// An explicit instance `vth` takes precedence over this approximation.
fn nominal_vth(symbol: &str) -> f64 {
    match symbol {
        "ihp:sg13_lv_nmos" | "ihp:sg13_lv_pmos" => 0.30,
        "ihp:sg13_hv_nmos" | "ihp:sg13_hv_pmos" => 0.45,
        "sky130:nfet_01v8_lvt" => 0.32,
        "sky130:pfet_01v8_hvt" => 0.50,
        "sky130:nfet_01v8" | "sky130:pfet_01v8" => 0.42,
        s if s.starts_with("gf180:") => 0.50,
        _ => 0.40,
    }
}

/// Error-message prefix identifying a clean cooperative cancellation.
pub const CANCELLED_PREFIX: &str = "RSCHEM_SIM_CANCELLED";

/// Cooperative cancellation token for debounced interactive parameter tuning.
#[derive(Debug, Clone, Default)]
pub struct TunerCancellation {
    cancelled: Arc<AtomicBool>,
}

impl TunerCancellation {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Build the canonical cancellation error (`RSCHEM_INVALID_OP: RSCHEM_SIM_CANCELLED: ...`).
#[must_use]
pub fn cancelled_error(what: &str) -> SchemError {
    SchemError::InvalidOp(format!("{CANCELLED_PREFIX}: {what} cancelled"))
}

/// Whether `err` is a clean cooperative cancellation (not a simulator failure).
#[must_use]
pub fn is_cancelled_error(err: &SchemError) -> bool {
    matches!(err, SchemError::InvalidOp(msg) if msg.starts_with(CANCELLED_PREFIX))
}

/// Extracted DC operating point metrics for canvas badge annotation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpDeviceMetrics {
    pub refdes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v_d: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v_g: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v_gs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub v_ds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub i_d: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gm: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gm_over_id: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// Exact `dS/dY_EM` block parsed from `rustspice run --sp-json --sp-adjoint`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NPortSAdjointJson {
    pub name: String,
    pub block_ports: usize,
    pub ds_dy: Vec<Vec<(f64, f64)>>,
}

/// Per-EM-block real-coordinate sensitivity `[∂Φ/∂Re Y, ∂Φ/∂Im Y]` in `metric_adjoints`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpMetricEmAdjointJson {
    pub name: String,
    pub block_ports: usize,
    pub d_phi_dy: Vec<(f64, f64)>,
}

/// Scalar `.sp` metric sensitivity from `rustspice run --sp-adjoint --sp-json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpMetricAdjointEntryJson {
    pub value: f64,
    #[serde(default)]
    pub d_phi_dp: BTreeMap<String, f64>,
    #[serde(default)]
    pub d_phi_dy: Vec<SpMetricEmAdjointJson>,
}

/// One frequency row of `SpAnalysisJson::metric_adjoints`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpMetricAdjointFreqJson {
    pub freq_hz: f64,
    #[serde(default)]
    pub metrics: BTreeMap<String, SpMetricAdjointEntryJson>,
}

/// `metric_adjoints` block emitted by `rustspice run --sp-adjoint --sp-json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpMetricAdjointsJson {
    #[serde(default)]
    pub frequencies: Vec<SpMetricAdjointFreqJson>,
}

/// Parsed JSON output of `rustspice run --sp-json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpAnalysisJson {
    pub frequencies: Vec<f64>,
    pub num_ports: usize,
    pub z0_ohm: Vec<f64>,
    pub s_matrices: Vec<Vec<(f64, f64)>>,
    #[serde(default)]
    pub rollett_k: Vec<f64>,
    #[serde(default)]
    pub b1f: Vec<f64>,
    #[serde(default)]
    pub mag_msg_db: Vec<f64>,
    #[serde(default)]
    pub nf_db: Vec<f64>,
    #[serde(default)]
    pub nf_min_db: Vec<f64>,
    #[serde(default)]
    pub rn_ohm: Vec<f64>,
    #[serde(default)]
    pub gamma_opt: Vec<(f64, f64)>,
    #[serde(default)]
    pub em_adjoints: Vec<Vec<NPortSAdjointJson>>,
    #[serde(default)]
    pub metric_adjoints: Option<SpMetricAdjointsJson>,
}

/// Single DC adjoint gradient entry parsed from `rustspice adjoint --format json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DcAdjointEntry {
    pub device: String,
    pub param: String,
    pub gradient: f64,
}

/// Options for invoking `RustSpice`.
#[derive(Debug, Clone)]
pub struct RustSpiceRunOptions {
    pub device: String,
    pub threads: usize,
    pub osdi_paths: Vec<PathBuf>,
    pub sp_adjoint: bool,
    pub hb_adjoint: bool,
    pub hb_adjoint_metrics: Vec<String>,
    pub hb_adjoint_peaks: Vec<String>,
    pub adjoint_params: Vec<String>,
    pub hb_gmres_threshold: Option<usize>,
    pub corner: ProcessCorner,
    pub pdk_override: Option<PdkKind>,
    pub include_pdk_libs: bool,
    pub timeout_secs: u64,
    pub soa_pdk: Option<String>,
    pub strict_soa: bool,
}

impl Default for RustSpiceRunOptions {
    fn default() -> Self {
        Self {
            device: "auto".to_owned(),
            threads: 0,
            osdi_paths: Vec::new(),
            sp_adjoint: false,
            hb_adjoint: false,
            hb_adjoint_metrics: Vec::new(),
            hb_adjoint_peaks: Vec::new(),
            adjoint_params: Vec::new(),
            hb_gmres_threshold: None,
            corner: ProcessCorner::Tt,
            pdk_override: None,
            include_pdk_libs: false,
            timeout_secs: 120,
            soa_pdk: None,
            strict_soa: false,
        }
    }
}

/// Outcome of a single `RustSpice` invocation.
#[derive(Debug, Clone)]
pub struct RustSpiceRunResult {
    pub netlist_path: PathBuf,
    pub raw_path: Option<PathBuf>,
    pub sp_json_path: Option<PathBuf>,
    pub hb_json_path: Option<PathBuf>,
    pub hb_adjoint_json_path: Option<PathBuf>,
    pub hb_adjoint: Option<serde_json::Value>,
    pub pss_json_path: Option<PathBuf>,
    pub sweep_json_path: Option<PathBuf>,
    pub dataset: SimDataset,
    pub sp: Option<SpAnalysisJson>,
    pub op_nodes: BTreeMap<String, f64>,
    pub op_devices: BTreeMap<String, OpDeviceMetrics>,
    pub elapsed_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

/// Result of one point in a sweep, corner, or Monte Carlo campaign.
#[derive(Debug, Clone)]
pub struct SweepPointResult {
    pub label: String,
    pub overrides: BTreeMap<String, String>,
    pub result: RustSpiceRunResult,
}

/// One point of a parametric sweep / corner / Monte Carlo campaign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepPoint {
    pub label: String,
    /// Netlist parameter overrides (`refdes.param` or sheet parameter names).
    pub overrides: BTreeMap<String, String>,
    /// Optional process-corner override for this point.
    pub corner: Option<ProcessCorner>,
}

/// Gaussian Monte Carlo parameter: `value = nominal * (1 + rel_sigma * N(0, 1))`.
#[derive(Debug, Clone, PartialEq)]
pub struct MonteCarloParam {
    pub key: String,
    pub nominal: f64,
    pub rel_sigma: f64,
}

/// Build `n >= 1` linearly spaced sweep points of `key` over `[start, stop]`.
#[must_use]
pub fn linear_sweep_points(key: &str, start: f64, stop: f64, n: usize) -> Vec<SweepPoint> {
    let n = n.max(1);
    (0..n)
        .map(|i| {
            let t = if n == 1 {
                0.0
            } else {
                i as f64 / (n - 1) as f64
            };
            let v = start + (stop - start) * t;
            let value = format!("{v:.15e}");
            SweepPoint {
                label: format!("{key}={value}"),
                overrides: BTreeMap::from([(key.to_owned(), value)]),
                corner: None,
            }
        })
        .collect()
}

/// Deterministic SplitMix64 stream for reproducible Monte Carlo sampling.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `(0, 1]`.
    fn next_unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 1.0) / (1u64 << 53) as f64
    }

    /// Standard normal via Box-Muller.
    fn next_normal(&mut self) -> f64 {
        let u1 = self.next_unit();
        let u2 = self.next_unit();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// Whether the deck contains a control card starting with `card` (e.g. `.sp`).
#[must_use]
pub fn deck_has_card(deck: &str, card: &str) -> bool {
    deck.lines().any(|l| {
        l.split_whitespace()
            .next()
            .is_some_and(|t| t.eq_ignore_ascii_case(card))
    })
}

fn tail(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.len() <= max {
        return t.to_owned();
    }
    let mut start = t.len() - max;
    while !t.is_char_boundary(start) {
        start += 1;
    }
    t[start..].to_owned()
}

fn first_value(values: &TraceVector, idx: usize) -> Option<f64> {
    match values {
        TraceVector::Real(v) => v.get(idx).copied(),
        TraceVector::Complex(v) => v.get(idx).map(|c| c.re),
    }
    .filter(|v| v.is_finite())
}

/// Normalize a probe name (`v(out)`, `V(OUT)`, `out`) into a lowercase node name.
#[must_use]
pub fn normalize_node_name(name: &str) -> String {
    let t = name.trim();
    let lower = t.to_ascii_lowercase();
    lower
        .strip_prefix("v(")
        .and_then(|s| s.strip_suffix(')'))
        .map_or(lower.clone(), |s| s.trim().to_owned())
}

/// Extract DC operating-point node voltages from a dataset: the OP plot if present, else the
/// `t = 0` transient point, else the first DC sweep point. Keys are lowercase node names.
#[must_use]
pub fn extract_op_nodes(ds: &SimDataset) -> BTreeMap<String, f64> {
    let pick = |needle: &str| {
        ds.plots
            .iter()
            .find(|p| p.plot_name.to_ascii_lowercase().contains(needle))
    };
    let Some(plot) = pick("operating point")
        .or_else(|| pick("transient"))
        .or_else(|| pick("dc transfer"))
    else {
        return BTreeMap::new();
    };
    let x_name = plot.x_name.as_deref().map(str::to_ascii_lowercase);
    let is_op = plot
        .plot_name
        .to_ascii_lowercase()
        .contains("operating point");
    let mut out = BTreeMap::new();
    for var in &plot.variables {
        let lower = var.name.to_ascii_lowercase();
        if !is_op && x_name.as_deref() == Some(lower.as_str()) {
            continue;
        }
        if lower == "v(v-sweep)" || lower == "time" || lower == "frequency" {
            continue;
        }
        let node = if let Some(inner) = lower.strip_prefix("v(").and_then(|s| s.strip_suffix(')')) {
            inner.to_owned()
        } else if var.kind == TraceKind::Voltage && !lower.contains('(') && !lower.contains('#') {
            lower.clone()
        } else {
            continue;
        };
        if let Some(v) = first_value(&var.values, 0) {
            out.insert(node, v);
        }
    }
    out
}

fn symbol_for<'a>(
    db: &SchematicDb,
    symbols: &'a SymbolLibrary,
    inst: &rustschem_core::InstanceRec,
) -> Option<std::borrow::Cow<'a, rustschem_core::SymbolDoc>> {
    if let Some(doc) = symbols.resolve_instance(db, inst) {
        return Some(std::borrow::Cow::Owned(doc));
    }
    let alias = match inst.symbol.as_str() {
        "sky130:nfet_01v8_lvt" => "sky130:nfet_01v8",
        "sky130:pfet_01v8_hvt" => "sky130:pfet_01v8",
        "analog_basic:nmos4" => "analog_basic:nmos_4t",
        "analog_basic:pmos4" => "analog_basic:pmos_4t",
        other => other,
    };
    symbols.get(alias).map(std::borrow::Cow::Borrowed)
}

/// Compute DC OP terminal voltages and a square-law region estimate (`cutoff` / `subth` /
/// `linear` / `sat`) for every top-level MOS instance whose pins map to netlist nodes in `op_nodes`.
///
/// Pin-to-node mapping is read from the instance's own deterministic `RustSpice` netlist card
/// (aligned token-by-token with the symbol's netlist template), so it always matches the node
/// names written by the simulator. `|V_th|` defaults to a device-specific nominal estimate.
#[must_use]
pub fn extract_op_device_metrics(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    op_nodes: &BTreeMap<String, f64>,
) -> BTreeMap<String, OpDeviceMetrics> {
    let mut out = BTreeMap::new();
    if op_nodes.is_empty() {
        return out;
    }
    let opts = NetlistOptions {
        dialect: NetlistDialect::RustSpice,
        include_analyses: false,
        ..NetlistOptions::default()
    };
    let Ok(netlist) = generate_netlist(db, symbols, &opts) else {
        return out;
    };
    let cards: Vec<Vec<&str>> = netlist
        .text
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|t| !t.is_empty())
        .collect();
    let mut insts: Vec<_> = db.instances.iter().map(|(_, i)| i).collect();
    insts.sort_by(|a, b| a.refdes.cmp(&b.refdes));
    for inst in insts {
        let Some(doc) = symbol_for(db, symbols, inst) else {
            continue;
        };
        let id = doc.id.to_ascii_lowercase();
        let is_mos = doc.refdes_prefix.eq_ignore_ascii_case("M")
            && (id.contains("mos") || id.contains("fet"));
        if !is_mos {
            continue;
        }
        let pmos = id.contains("pmos") || id.contains("pfet");
        let Some(template) = doc.netlist_templates.get("rustspice") else {
            continue;
        };
        let ttoks: Vec<&str> = template.split_whitespace().collect();
        let r = inst.refdes.to_ascii_lowercase();
        let names = [
            r.clone(),
            format!("m{r}"),
            format!("x{r}"),
            format!("xm{r}"),
        ];
        let Some(card) = cards
            .iter()
            .find(|toks| names.contains(&toks[0].to_ascii_lowercase()))
        else {
            continue;
        };
        let mut pin_node: BTreeMap<String, String> = BTreeMap::new();
        for (i, tt) in ttoks.iter().enumerate() {
            let Some(key) = tt.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
                continue;
            };
            if doc.pins.iter().any(|p| p.name == key)
                && let Some(net) = card.get(i)
            {
                pin_node
                    .entry(key.to_ascii_uppercase())
                    .or_insert_with(|| net.to_ascii_lowercase());
            }
        }
        let volt = |pin: &str| {
            pin_node.get(pin).and_then(|n| {
                if n == "0" || n == "gnd" {
                    Some(0.0)
                } else {
                    op_nodes.get(n).copied()
                }
            })
        };
        let (v_d, v_g, v_s) = (volt("D"), volt("G"), volt("S"));
        let v_gs = v_g.zip(v_s).map(|(g, s)| g - s);
        let v_ds = v_d.zip(v_s).map(|(d, s)| d - s);
        let vth = inst
            .params
            .get("vth")
            .and_then(|v| rustschem_core::parse_si_number(v).ok())
            .map_or_else(|| nominal_vth(&inst.symbol), f64::abs);
        let region = v_gs.zip(v_ds).map(|(vgs, vds)| {
            let (vov_drive, vds_eff) = if pmos { (-vgs, -vds) } else { (vgs, vds) };
            if vov_drive < 0.15 {
                "cutoff"
            } else if vov_drive < vth {
                if vds_eff > 0.05 { "subth" } else { "cutoff" }
            } else if vds_eff < vov_drive - vth {
                "linear"
            } else {
                "sat"
            }
            .to_owned()
        });
        out.insert(
            inst.refdes.clone(),
            OpDeviceMetrics {
                refdes: inst.refdes.clone(),
                v_d,
                v_g,
                v_s,
                v_gs,
                v_ds,
                i_d: None,
                gm: None,
                gm_over_id: None,
                region,
            },
        );
    }
    out
}

/// Adapter wrapping the native `rustspice` executable.
#[derive(Debug, Clone)]
pub struct RustSpiceAdapter {
    pub executable: PathBuf,
}

impl RustSpiceAdapter {
    pub fn discover() -> SchemResult<Self> {
        let manifests = crate::registry::builtin_simulator_manifests();
        let manifest = manifests
            .get("rustspice")
            .ok_or_else(|| SchemError::SimUnavailable("rustspice".to_owned()))?;
        let (exe, _) = crate::registry::resolve_simulator_executable(manifest)
            .ok_or_else(|| SchemError::SimUnavailable("rustspice".to_owned()))?;
        Ok(Self { executable: exe })
    }

    fn run_bounded_cmd(
        &self,
        cmd: Command,
        timeout_secs: u64,
        cancel: Option<&TunerCancellation>,
        what: &str,
    ) -> SchemResult<(Vec<u8>, Vec<u8>)> {
        let timeout = Duration::from_secs(timeout_secs.max(1));
        let is_cancelled = || cancel.is_some_and(TunerCancellation::is_cancelled);
        match run_bounded(cmd, timeout, RUSTSPICE_OUTPUT_CAP, &is_cancelled)? {
            BoundedExit::Exited {
                code,
                stdout,
                stderr,
            } => {
                if code != 0 {
                    let stdout_s = String::from_utf8_lossy(&stdout);
                    let diag = serde_json::from_str::<serde_json::Value>(&stdout_s)
                        .ok()
                        .and_then(|v| {
                            v.get("diagnostic")
                                .or_else(|| v.get("error"))
                                .map(ToString::to_string)
                        });
                    let detail = diag.unwrap_or_else(|| {
                        let err = tail(&String::from_utf8_lossy(&stderr), 2000);
                        if err.is_empty() {
                            tail(&stdout_s, 2000)
                        } else {
                            err
                        }
                    });
                    return Err(SchemError::SimFailed(format!(
                        "rustspice {what} exited with code {code}: {detail}"
                    )));
                }
                Ok((stdout, stderr))
            }
            BoundedExit::Cancelled => Err(cancelled_error(&format!("rustspice {what}"))),
            BoundedExit::TimedOut => Err(SchemError::InvalidOp(format!(
                "RSCHEM_SIM_TIMEOUT: rustspice {what} exceeded {}s and was killed",
                timeout.as_secs()
            ))),
            BoundedExit::OutputOverflow { bytes } => Err(SchemError::ResourceLimit {
                resource: "rustspice_output_bytes",
                actual: usize::try_from(bytes).unwrap_or(usize::MAX),
                limit: usize::try_from(RUSTSPICE_OUTPUT_CAP).unwrap_or(usize::MAX),
            }),
        }
    }

    /// Run `rustspice run <deck> --raw <work_dir>/<stem>.raw [--sp-json ... --sp-adjoint]
    /// [--osdi ...] --device <dev> --threads <n> --format json`, bounded by `opts.timeout_secs`
    /// and cooperatively cancellable via `cancel` (the child is killed immediately).
    pub fn run_deck(
        &self,
        deck_path: &Path,
        work_dir: &Path,
        opts: &RustSpiceRunOptions,
        cancel: Option<&TunerCancellation>,
    ) -> SchemResult<RustSpiceRunResult> {
        if cancel.is_some_and(TunerCancellation::is_cancelled) {
            return Err(cancelled_error("rustspice run"));
        }
        let t0 = Instant::now();
        let limits = ResourceLimits::default();
        fs::create_dir_all(work_dir)
            .map_err(|e| SchemError::Io(format!("{}: {e}", work_dir.display())))?;
        let deck_len = fs::metadata(deck_path)
            .map_err(|e| SchemError::Io(format!("{}: {e}", deck_path.display())))?
            .len();
        limits.check_usize(
            "file_bytes",
            usize::try_from(deck_len).unwrap_or(usize::MAX),
            limits.max_file_bytes,
        )?;
        let deck_text = fs::read_to_string(deck_path)
            .map_err(|e| SchemError::Io(format!("{}: {e}", deck_path.display())))?;
        let stem = sanitize_ident(
            &deck_path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "deck".to_owned()),
        );
        let raw_path = work_dir.join(format!("{stem}.raw"));
        let sp_json_path =
            deck_has_card(&deck_text, ".sp").then(|| work_dir.join(format!("{stem}.sp.json")));
        let has_sweep = deck_has_card(&deck_text, ".loadpull")
            || deck_has_card(&deck_text, ".sourcepull")
            || deck_has_card(&deck_text, ".step");
        let hb_json_path = (!has_sweep && deck_has_card(&deck_text, ".hb"))
            .then(|| work_dir.join(format!("{stem}.hb.json")));
        let hb_adjoint_json_path = (opts.hb_adjoint && deck_has_card(&deck_text, ".hb"))
            .then(|| work_dir.join(format!("{stem}.hb_adjoint.json")));
        let pss_json_path = (!has_sweep && deck_has_card(&deck_text, ".pss"))
            .then(|| work_dir.join(format!("{stem}.pss.json")));
        let sweep_json_path = has_sweep.then(|| work_dir.join(format!("{stem}.sweep.json")));
        let _ = fs::remove_file(&raw_path);
        for p in [
            &sp_json_path,
            &hb_json_path,
            &hb_adjoint_json_path,
            &pss_json_path,
            &sweep_json_path,
        ]
        .into_iter()
        .flatten()
        {
            let _ = fs::remove_file(p);
        }
        let mut cmd = Command::new(&self.executable);
        cmd.arg("run").arg(deck_path).arg("--raw").arg(&raw_path);
        if let Some(p) = &sp_json_path {
            cmd.arg("--sp-json").arg(p);
            if opts.sp_adjoint {
                cmd.arg("--sp-adjoint");
            }
        }
        if let Some(p) = &hb_json_path {
            cmd.arg("--hb-json").arg(p);
        }
        if let Some(p) = &hb_adjoint_json_path {
            cmd.arg("--hb-adjoint-json").arg(p);
            if !opts.hb_adjoint_metrics.is_empty() {
                cmd.arg("--hb-adjoint-metrics")
                    .arg(opts.hb_adjoint_metrics.join(","));
            }
            if !opts.hb_adjoint_peaks.is_empty() {
                cmd.arg("--hb-adjoint-peak")
                    .arg(opts.hb_adjoint_peaks.join(","));
            }
        }
        if !opts.adjoint_params.is_empty() {
            cmd.arg("--adjoint-params")
                .arg(opts.adjoint_params.join(","));
        }
        if let Some(th) = opts.hb_gmres_threshold {
            cmd.arg("--hb-gmres-threshold").arg(th.to_string());
        }
        if let Some(p) = &pss_json_path {
            cmd.arg("--pss-json").arg(p);
        }
        if let Some(p) = &sweep_json_path {
            cmd.arg("--sweep-json").arg(p);
        }
        if let Some(pdk) = &opts.soa_pdk {
            cmd.arg("--soa-pdk").arg(pdk);
        }
        if opts.strict_soa {
            cmd.arg("--strict-soa");
        }
        for osdi in &opts.osdi_paths {
            cmd.arg("--osdi").arg(osdi);
        }
        cmd.args(["--device", &opts.device])
            .args(["--threads", &opts.threads.to_string()])
            .args(["--format", "json"])
            .current_dir(work_dir);
        let (stdout, stderr) = self.run_bounded_cmd(cmd, opts.timeout_secs, cancel, "run")?;

        let mut dataset =
            if raw_path.is_file() && fs::metadata(&raw_path).map(|m| m.len()).unwrap_or(0) > 0 {
                crate::dataset::parse_raw_file(&raw_path, &limits)?
            } else {
                SimDataset::default()
            };
        // A pure .sp deck leaves an empty raw file. Track this before
        // merging its separately written JSON into the plot collection.
        let raw_path = (!dataset.plots.is_empty()).then_some(raw_path);
        let sp = sp_json_path
            .as_deref()
            .filter(|p| p.is_file())
            .map(|p| crate::dataset::read_sp_json(p, &limits))
            .transpose()?;
        if let Some(analysis) = &sp
            && !dataset.plots.iter().any(|plot| {
                plot.plot_name.eq_ignore_ascii_case("S-Parameter Analysis")
                    || plot.variables.iter().any(|v| v.kind == TraceKind::SParam)
            })
        {
            dataset
                .plots
                .push(crate::dataset::sp_json_to_plot(analysis));
        }
        let hb_json_path = hb_json_path.filter(|p| p.is_file());
        let hb_adjoint_json_path = hb_adjoint_json_path.filter(|p| p.is_file());
        let hb_adjoint = hb_adjoint_json_path
            .as_deref()
            .map(|p| {
                fs::read_to_string(p)
                    .map_err(|e| SchemError::Io(format!("{}: {e}", p.display())))
                    .and_then(|s| {
                        serde_json::from_str::<serde_json::Value>(&s)
                            .map_err(|e| SchemError::SimFailed(format!("invalid hb-adjoint: {e}")))
                    })
            })
            .transpose()?;
        let pss_json_path = pss_json_path.filter(|p| p.is_file());
        let sweep_json_path = sweep_json_path.filter(|p| p.is_file());
        if let Some(p) = &hb_json_path
            && let Ok(hb) = crate::rf_dataset::HbDatasetJson::load_path(p, &limits)
        {
            dataset
                .metadata
                .insert("hb_json".into(), p.display().to_string());
            dataset.plots.extend(hb.to_sim_dataset().plots);
        }
        if let Some(p) = &pss_json_path
            && let Ok(pss) = crate::rf_dataset::HbDatasetJson::load_path(p, &limits)
        {
            dataset
                .metadata
                .insert("pss_json".into(), p.display().to_string());
            dataset.plots.extend(pss.to_sim_dataset().plots);
        }
        if let Some(p) = &sweep_json_path
            && let Ok(sw) = crate::rf_dataset::RfSweepJson::load_path(p, &limits)
        {
            dataset
                .metadata
                .insert("sweep_json".into(), p.display().to_string());
            dataset.plots.extend(sw.to_sim_dataset().plots);
        }
        let op_nodes = extract_op_nodes(&dataset);
        Ok(RustSpiceRunResult {
            netlist_path: deck_path.to_path_buf(),
            raw_path,
            sp_json_path: sp_json_path.filter(|p| p.is_file()),
            hb_json_path,
            hb_adjoint_json_path,
            hb_adjoint,
            pss_json_path,
            sweep_json_path,
            dataset,
            sp,
            op_nodes,
            op_devices: BTreeMap::new(),
            elapsed_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }

    /// Run `rustspice adjoint <deck> --target-node <node>` and parse its DC gradients.
    pub fn run_dc_adjoint(
        &self,
        deck_path: &Path,
        target_node: &str,
        opts: &RustSpiceRunOptions,
    ) -> SchemResult<Vec<DcAdjointEntry>> {
        let node = normalize_node_name(target_node);
        if node.is_empty() || node.contains('\0') || node.chars().any(char::is_whitespace) {
            return Err(SchemError::InvalidOp(format!(
                "invalid adjoint target node `{target_node}`"
            )));
        }
        let mut cmd = Command::new(&self.executable);
        cmd.arg("adjoint")
            .arg(deck_path)
            .args(["--target-node", &node])
            .args(["--device", &opts.device])
            .args(["--threads", &opts.threads.to_string()])
            .args(["--format", "json"]);
        for osdi in &opts.osdi_paths {
            cmd.arg("--osdi").arg(osdi);
        }
        if let Some(dir) = deck_path.parent().filter(|d| !d.as_os_str().is_empty()) {
            cmd.current_dir(dir);
        }
        let (stdout, _) = self.run_bounded_cmd(cmd, opts.timeout_secs, None, "adjoint")?;
        #[derive(Deserialize)]
        struct AdjointOut {
            gradients: Vec<DcAdjointEntry>,
        }
        let parsed: AdjointOut = serde_json::from_slice(&stdout)
            .map_err(|e| SchemError::InvalidJson(format!("rustspice adjoint output: {e}")))?;
        Ok(parsed.gradients)
    }

    /// Execute `points` concurrently (Rayon), each netlisted with its overrides / corner into an
    /// isolated `<work_dir>/<index>_<label>/` subdirectory. Results keep the input order. A
    /// cancelled token aborts pending points and kills running ones.
    pub fn run_sweep(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        base: &NetlistOptions,
        points: &[SweepPoint],
        work_dir: &Path,
        opts: &RustSpiceRunOptions,
        cancel: Option<&TunerCancellation>,
    ) -> SchemResult<Vec<SweepPointResult>> {
        if points.len() > MAX_SWEEP_POINTS {
            return Err(SchemError::ResourceLimit {
                resource: "sweep_points",
                actual: points.len(),
                limit: MAX_SWEEP_POINTS,
            });
        }
        let mut base = base.clone();
        base.dialect = NetlistDialect::RustSpice;
        let mut point_opts = opts.clone();
        if point_opts.threads == 0 && points.len() > 1 {
            point_opts.threads = 1;
        }
        let results: Vec<SchemResult<SweepPointResult>> = points
            .par_iter()
            .enumerate()
            .map(|(idx, point)| {
                if cancel.is_some_and(TunerCancellation::is_cancelled) {
                    return Err(cancelled_error("sweep point"));
                }
                let mut nopts = base.clone();
                nopts
                    .param_overrides
                    .extend(point.overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
                if let Some(c) = point.corner {
                    nopts.corner = c;
                }
                let netlist = generate_netlist(db, symbols, &nopts)?;
                let mut label = sanitize_ident(&point.label);
                label.truncate(48);
                let dir = work_dir.join(format!("{idx:05}_{label}"));
                let deck = dir.join("deck.sp");
                write_atomic(&deck, netlist.text.as_bytes())?;
                let result = self.run_deck(&deck, &dir, &point_opts, cancel)?;
                Ok(SweepPointResult {
                    label: point.label.clone(),
                    overrides: point.overrides.clone(),
                    result,
                })
            })
            .collect();
        if cancel.is_some_and(TunerCancellation::is_cancelled) {
            return Err(cancelled_error("sweep"));
        }
        results.into_iter().collect()
    }

    /// Run every process corner concurrently (see [`Self::run_sweep`]).
    pub fn run_corners(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        base: &NetlistOptions,
        corners: &[ProcessCorner],
        work_dir: &Path,
        opts: &RustSpiceRunOptions,
        cancel: Option<&TunerCancellation>,
    ) -> SchemResult<Vec<SweepPointResult>> {
        let points: Vec<SweepPoint> = corners
            .iter()
            .map(|&c| SweepPoint {
                label: format!("corner_{}", c.as_str()),
                overrides: BTreeMap::new(),
                corner: Some(c),
            })
            .collect();
        self.run_sweep(db, symbols, base, &points, work_dir, opts, cancel)
    }

    /// Deterministic Gaussian Monte Carlo (`SplitMix64(seed)` + Box-Muller), executed concurrently.
    pub fn run_monte_carlo(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        base: &NetlistOptions,
        params: &[MonteCarloParam],
        samples: usize,
        seed: u64,
        work_dir: &Path,
        opts: &RustSpiceRunOptions,
        cancel: Option<&TunerCancellation>,
    ) -> SchemResult<Vec<SweepPointResult>> {
        let points = monte_carlo_points(params, samples, seed)?;
        self.run_sweep(db, symbols, base, &points, work_dir, opts, cancel)
    }
}

/// Deterministic Monte Carlo sample set (`mc00000`, `mc00001`, ...).
pub fn monte_carlo_points(
    params: &[MonteCarloParam],
    samples: usize,
    seed: u64,
) -> SchemResult<Vec<SweepPoint>> {
    if samples > MAX_SWEEP_POINTS {
        return Err(SchemError::ResourceLimit {
            resource: "monte_carlo_samples",
            actual: samples,
            limit: MAX_SWEEP_POINTS,
        });
    }
    if params
        .iter()
        .any(|p| !(p.nominal.is_finite() && p.rel_sigma.is_finite() && p.rel_sigma >= 0.0))
    {
        return Err(SchemError::InvalidOp(
            "Monte Carlo nominal / rel_sigma must be finite and rel_sigma >= 0".to_owned(),
        ));
    }
    let mut rng = SplitMix64(seed);
    Ok((0..samples)
        .map(|i| {
            let overrides = params
                .iter()
                .map(|p| {
                    let v = p.nominal * (1.0 + p.rel_sigma * rng.next_normal());
                    (p.key.clone(), format!("{v:.15e}"))
                })
                .collect();
            SweepPoint {
                label: format!("mc{i:05}"),
                overrides,
                corner: None,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_names_and_cards() {
        assert_eq!(normalize_node_name("V(OUT)"), "out");
        assert_eq!(normalize_node_name(" net1 "), "net1");
        assert!(deck_has_card("* x\n.SP lin 3 1G 2G\n.end\n", ".sp"));
        assert!(!deck_has_card("* x\n.spice\n", ".sp"));
    }

    #[test]
    fn monte_carlo_is_deterministic() {
        let params = [MonteCarloParam {
            key: "R1.r".into(),
            nominal: 1e3,
            rel_sigma: 0.01,
        }];
        let a = monte_carlo_points(&params, 64, 7).expect("mc");
        let b = monte_carlo_points(&params, 64, 7).expect("mc");
        assert_eq!(a, b);
        let vals: Vec<f64> = a
            .iter()
            .map(|p| p.overrides["R1.r"].parse::<f64>().expect("f64"))
            .collect();
        let mean = vals.iter().sum::<f64>() / vals.len() as f64;
        assert!((mean - 1e3).abs() < 5.0, "mean {mean}");
        let pts = linear_sweep_points("R1.r", 1.0, 2.0, 3);
        assert_eq!(pts.len(), 3);
        assert_eq!(pts[2].overrides["R1.r"].parse::<f64>().ok(), Some(2.0));
    }

    #[test]
    fn cancellation_token_and_error() {
        let t = TunerCancellation::new();
        assert!(!t.is_cancelled());
        t.clone().cancel();
        assert!(t.is_cancelled());
        assert!(is_cancelled_error(&cancelled_error("x")));
        assert!(!is_cancelled_error(&SchemError::SimFailed("x".into())));
    }
}
