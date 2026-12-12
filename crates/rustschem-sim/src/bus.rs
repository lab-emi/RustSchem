// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified `SimulationBus` coordinating netlisting, `RustEMS` extraction & caching,
//! `RustSpice` native execution, TOML plugin dispatch, and chained EM+SPICE adjoints.
//!
//! EM-backed instances are modelled per analysis: `.sp` / `.ac` / `.op` decks use the exact
//! Touchstone `Y` N-port card, while `.tran` decks use the strictly passive Vector-Fit `.subckt`
//! (wrapped to the symbol's pin order). A sheet with both kinds of analyses is split into two
//! decks whose plots are merged into one [`SimDataset`].
//!
//! The chained RF adjoint contracts `RustEMS` geometry/material sensitivities `dY_EM/dp` with the
//! exact `RustSpice` circuit adjoint `dS/dY_EM` at every frequency:
//! `dS_qp/dp = sum_ab dS_qp/dY_EM[a,b] * dY_EM[a,b]/dp`.

#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use num_complex::Complex64;
use rayon::prelude::*;
use rustschem_core::{
    AnalysisKind, AnalysisRec, Diagnostic, EmBlockSpec, InstanceRec, ResourceLimits, SchemError,
    SchemResult, SchematicDb,
};
use rustschem_formats::{
    NetlistDialect, NetlistOptions, PdkKind, ProcessCorner, generate_netlist, resolve_pdk_context,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dataset::SimDataset;
use crate::plugin::{
    ManifestSource, PluginRunOutput, load_all_simulator_manifests_with_source,
    run_plugin_with_models, validate_plugin_manifest,
};
use crate::registry::SimulatorKind;
use crate::rustems::{
    EmBlockArtifact, EmCacheConfig, RustEmsAdapter, RustEmsAdjointResult, sanitize_ident,
    write_atomic,
};
use crate::rustspice::{
    DcAdjointEntry, OpDeviceMetrics, RustSpiceAdapter, RustSpiceRunOptions, SpAnalysisJson,
    TunerCancellation, extract_op_device_metrics, extract_op_nodes,
};

/// Request for unified schematic simulation (`rustschem sim`).
#[derive(Debug, Clone)]
pub struct SimRequest {
    pub backend: String,
    pub with_em: bool,
    pub fit_passive_em: bool,
    pub include_pdk_libs: bool,
    pub corner: ProcessCorner,
    pub pdk_override: Option<PdkKind>,
    pub device: String,
    pub threads: usize,
    pub work_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub sheet_dir: Option<PathBuf>,
    pub project_dir: Option<PathBuf>,
    pub param_overrides: BTreeMap<String, String>,
    pub osdi_paths: Vec<PathBuf>,
    pub sp_adjoint: bool,
    pub analyses_filter: Vec<String>,
    /// Extra SPICE `.include` files (e.g. `.model` cards) emitted ahead of the devices.
    pub extra_includes: Vec<PathBuf>,
    /// Wall-clock timeout per simulator / EM subprocess (seconds).
    pub timeout_secs: u64,
    /// Optional cooperative cancellation (interactive tuner).
    pub cancel: Option<TunerCancellation>,
}

impl Default for SimRequest {
    fn default() -> Self {
        Self {
            backend: "rustspice".to_owned(),
            with_em: false,
            fit_passive_em: false,
            include_pdk_libs: false,
            corner: ProcessCorner::Tt,
            pdk_override: None,
            device: "auto".to_owned(),
            threads: 0,
            work_dir: PathBuf::from(".work/rustschem/sim"),
            cache_dir: EmCacheConfig::default().cache_dir,
            workspace_root: None,
            sheet_dir: None,
            project_dir: None,
            param_overrides: BTreeMap::new(),
            osdi_paths: Vec::new(),
            sp_adjoint: false,
            analyses_filter: Vec::new(),
            extra_includes: Vec::new(),
            timeout_secs: 300,
            cancel: None,
        }
    }
}

/// Structured response from a unified schematic simulation.
#[derive(Debug, Clone)]
pub struct SimResponse {
    pub backend: String,
    pub netlist_path: PathBuf,
    pub netlist_sha256: String,
    /// Every deck executed (the `.tran` Vector-Fit deck follows the main Touchstone deck).
    pub netlist_paths: Vec<PathBuf>,
    pub raw_path: Option<PathBuf>,
    /// Every rawfile produced (one per executed deck).
    pub raw_paths: Vec<PathBuf>,
    pub sp_json_path: Option<PathBuf>,
    pub em_artifacts: Vec<EmBlockArtifact>,
    pub dataset: SimDataset,
    pub sp: Option<SpAnalysisJson>,
    pub op_nodes: BTreeMap<String, f64>,
    pub op_devices: BTreeMap<String, OpDeviceMetrics>,
    pub osdi_paths: Vec<PathBuf>,
    pub plugin: Option<PluginRunOutput>,
    pub elapsed_ms: u64,
    pub diagnostics: Vec<Diagnostic>,
}

/// Options for standalone EM extraction (`rustschem em-extract`).
#[derive(Debug, Clone)]
pub struct EmExtractOptions {
    pub cache: EmCacheConfig,
    pub fit_passive_subckt: bool,
    pub export_overlay: bool,
    pub target_refdes: Option<String>,
}

/// Report from `rustschem em-extract`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmExtractReport {
    pub artifacts: Vec<EmBlockArtifact>,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

/// Request for `rustschem adjoint`.
#[derive(Debug, Clone)]
pub struct AdjointRequest {
    pub target: String,
    pub with_em: bool,
    pub em_params_files: BTreeMap<String, PathBuf>,
    pub corner: ProcessCorner,
    pub pdk_override: Option<PdkKind>,
    pub include_pdk_libs: bool,
    pub device: String,
    pub threads: usize,
    pub work_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub sheet_dir: Option<PathBuf>,
    pub osdi_paths: Vec<PathBuf>,
    /// Netlist parameter overrides (`refdes.param` or sheet parameters).
    pub param_overrides: BTreeMap<String, String>,
    /// Extra SPICE `.include` files.
    pub extra_includes: Vec<PathBuf>,
    /// Wall-clock timeout per subprocess (seconds).
    pub timeout_secs: u64,
}

impl Default for AdjointRequest {
    fn default() -> Self {
        Self {
            target: String::new(),
            with_em: false,
            em_params_files: BTreeMap::new(),
            corner: ProcessCorner::Tt,
            pdk_override: None,
            include_pdk_libs: false,
            device: "auto".to_owned(),
            threads: 0,
            work_dir: PathBuf::from(".work/rustschem/adjoint"),
            cache_dir: EmCacheConfig::default().cache_dir,
            workspace_root: None,
            sheet_dir: None,
            osdi_paths: Vec::new(),
            param_overrides: BTreeMap::new(),
            extra_includes: Vec::new(),
            timeout_secs: 300,
        }
    }
}

/// Single chained EM+SPICE sensitivity entry (`dS/dp` and `d|S21|_dB/dp` per frequency).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChainedEmGradient {
    pub em_block: String,
    pub param_name: String,
    pub freq_hz: f64,
    pub ds21_dp: (f64, f64),
    pub ds11_dp: (f64, f64),
    pub d_s21_db_dp: f64,
    pub d_s11_db_dp: f64,
    /// Circuit `S11` / `S21` at this frequency (for reference / finite-difference checks).
    pub s11: (f64, f64),
    pub s21: (f64, f64),
    /// Full row-major `N x N` circuit `dS/dp`.
    pub ds_dp: Vec<(f64, f64)>,
    /// `d|S_ij|_dB/dp` of the requested RF target (e.g. `db(s21)`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d_target_db_dp: Option<f64>,
}

/// Unified report from DC and/or chained EM+SPICE adjoint execution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AdjointChainReport {
    pub target: String,
    /// `dc` (node-voltage discrete adjoint) or `em_chained_sp` (chained EM + circuit S adjoint).
    pub mode: String,
    pub dc_gradients: Vec<DcAdjointEntry>,
    pub chained_em_gradients: Vec<ChainedEmGradient>,
    pub em_artifacts: Vec<EmBlockArtifact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub netlist_path: Option<PathBuf>,
    pub num_ports: usize,
    pub frequencies_hz: Vec<f64>,
}

/// Top-level simulation orchestrator.
#[derive(Debug, Default)]
pub struct SimulationBus;

/// `20 / ln(10)`: converts `Re(dS/S)` into `d|S|_dB`.
const DB_PER_NEPER: f64 = 20.0 / std::f64::consts::LN_10;

fn io_err(path: &Path, e: &std::io::Error) -> SchemError {
    SchemError::Io(format!("{}: {e}", path.display()))
}

fn canonical_dir(dir: &Path) -> SchemResult<PathBuf> {
    fs::create_dir_all(dir).map_err(|e| io_err(dir, &e))?;
    dir.canonicalize().map_err(|e| io_err(dir, &e))
}

fn analysis_kind_name(kind: AnalysisKind) -> &'static str {
    match kind {
        AnalysisKind::Op => "op",
        AnalysisKind::Dc => "dc",
        AnalysisKind::Ac => "ac",
        AnalysisKind::Tran => "tran",
        AnalysisKind::Noise => "noise",
        AnalysisKind::Sp => "sp",
        AnalysisKind::Hb => "hb",
        AnalysisKind::Pss => "pss",
        AnalysisKind::Sweep => "sweep",
        AnalysisKind::MonteCarlo => "monte_carlo",
    }
}

/// Keep only analyses whose kind (or id) is listed in `filter` (no-op for an empty filter).
fn apply_analysis_filter(db: &mut SchematicDb, filter: &[String]) -> SchemResult<()> {
    let wanted: BTreeSet<String> = filter
        .iter()
        .flat_map(|f| f.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    const KNOWN: [&str; 10] = [
        "op",
        "dc",
        "ac",
        "tran",
        "noise",
        "sp",
        "hb",
        "pss",
        "sweep",
        "monte_carlo",
    ];
    let ids: BTreeSet<String> = db
        .analyses
        .iter()
        .map(|(_, a)| a.id.to_ascii_lowercase())
        .collect();
    if let Some(bad) = wanted
        .iter()
        .find(|w| !KNOWN.contains(&w.as_str()) && !ids.contains(*w))
    {
        return Err(SchemError::InvalidOp(format!(
            "unknown analysis `{bad}` (expected op, dc, ac, tran, noise, sp, or an analysis id)"
        )));
    }
    for (_, a) in db.analyses.iter_mut() {
        let keep = wanted.contains(analysis_kind_name(a.kind))
            || wanted.contains(&a.id.to_ascii_lowercase());
        a.enabled = a.enabled && keep;
    }
    Ok(())
}

fn enabled_kinds(db: &SchematicDb) -> BTreeSet<AnalysisKind> {
    db.analyses
        .iter()
        .filter(|(_, a)| a.enabled)
        .map(|(_, a)| a.kind)
        .collect()
}

/// Return a copy of `db` keeping only enabled analyses for which `keep(kind)` holds.
fn with_analyses(db: &SchematicDb, keep: impl Fn(AnalysisKind) -> bool) -> SchematicDb {
    let mut out = db.clone();
    for (_, a) in out.analyses.iter_mut() {
        a.enabled = a.enabled && keep(a.kind);
    }
    out
}

/// Collect every EM-backed instance (top level and subsheets), keyed and sorted by refdes.
fn collect_em_blocks(
    db: &SchematicDb,
    target: Option<&str>,
) -> SchemResult<Vec<(String, EmBlockSpec)>> {
    let mut found: BTreeMap<String, EmBlockSpec> = BTreeMap::new();
    let mut stack = vec![db];
    while let Some(sheet) = stack.pop() {
        for (_, inst) in sheet.instances.iter() {
            if inst.spice_ignore {
                continue;
            }
            if let Some(spec) = &inst.em_block {
                match found.get(&inst.refdes) {
                    Some(prev) if prev != spec => {
                        return Err(SchemError::InvalidOp(format!(
                            "EM block refdes `{}` is bound to conflicting EM specs across sheets",
                            inst.refdes
                        )));
                    }
                    _ => {
                        found.insert(inst.refdes.clone(), spec.clone());
                    }
                }
            }
        }
        stack.extend(sheet.subsheets.values());
    }
    if let Some(t) = target {
        let spec = found.remove(t).ok_or_else(|| SchemError::NotFound {
            kind: "em_block",
            name: t.to_owned(),
        })?;
        return Ok(vec![(t.to_owned(), spec)]);
    }
    Ok(found.into_iter().collect())
}

fn find_instance<'a>(
    db: &'a SchematicDb,
    refdes: &str,
) -> Option<(&'a SchematicDb, &'a InstanceRec)> {
    let mut stack = vec![db];
    while let Some(sheet) = stack.pop() {
        if let Some(inst) = sheet
            .instances
            .iter()
            .map(|(_, i)| i)
            .find(|i| i.refdes == refdes)
        {
            return Some((sheet, inst));
        }
        stack.extend(sheet.subsheets.values());
    }
    None
}

/// Extract (or fetch from cache) every block concurrently, solving each distinct cache key once.
fn extract_blocks(
    adapter: &RustEmsAdapter,
    blocks: &[(String, EmBlockSpec)],
    need_passive: bool,
    need_overlay: bool,
) -> SchemResult<Vec<EmBlockArtifact>> {
    let keyed: Vec<(String, EmBlockSpec, String)> = blocks
        .iter()
        .map(|(r, s)| {
            Ok((
                r.clone(),
                s.clone(),
                adapter.cache_key(s, need_passive, need_overlay)?,
            ))
        })
        .collect::<SchemResult<_>>()?;
    let mut unique: BTreeMap<&str, (&str, &EmBlockSpec)> = BTreeMap::new();
    for (r, s, k) in &keyed {
        unique.entry(k.as_str()).or_insert((r.as_str(), s));
    }
    let unique: Vec<(&str, (&str, &EmBlockSpec))> = unique.into_iter().collect();
    let solved: Vec<(String, SchemResult<EmBlockArtifact>)> = unique
        .par_iter()
        .map(|(key, (r, s))| {
            (
                (*key).to_owned(),
                adapter.extract_block(r, s, need_passive, need_overlay),
            )
        })
        .collect();
    let mut by_key: BTreeMap<String, EmBlockArtifact> = BTreeMap::new();
    for (key, res) in solved {
        by_key.insert(key, res?);
    }
    let mut out: Vec<EmBlockArtifact> = keyed
        .iter()
        .map(|(r, _, k)| {
            let mut a = by_key[k].clone();
            a.refdes.clone_from(r);
            a
        })
        .collect();
    out.sort_by(|a, b| a.refdes.cmp(&b.refdes));
    Ok(out)
}

fn em_cache_config(
    cache_dir: &Path,
    workspace_root: Option<&PathBuf>,
    sheet_dir: Option<&PathBuf>,
    device: &str,
    threads: usize,
    timeout_secs: u64,
) -> EmCacheConfig {
    EmCacheConfig {
        cache_dir: cache_dir.to_path_buf(),
        workspace_root: workspace_root.cloned(),
        sheet_dir: sheet_dir.cloned(),
        device: device.to_owned(),
        threads,
        timeout_secs: timeout_secs.max(1),
    }
}

/// Rename the `.subckt`/`.ends` of a Vector-Fit macromodel to `new_name`; returns the new text
/// and the macromodel's pin count.
fn rename_subckt(text: &str, old: &str, new_name: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len() + 64);
    let mut pins = 0;
    for line in text.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        let kw = toks.first().map(|t| t.to_ascii_lowercase());
        match (kw.as_deref(), toks.get(1)) {
            (Some(".subckt"), Some(name)) if name.eq_ignore_ascii_case(old) => {
                pins = toks[2..].iter().filter(|t| !t.contains('=')).count();
                out.push_str(".subckt ");
                out.push_str(new_name);
                for t in &toks[2..] {
                    out.push(' ');
                    out.push_str(t);
                }
            }
            (Some(".ends"), Some(name)) if name.eq_ignore_ascii_case(old) => {
                out.push_str(".ends ");
                out.push_str(new_name);
            }
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    (out, pins)
}

/// Write per-instance Vector-Fit wrapper decks so each EM symbol instantiates a `.subckt`
/// whose pins match the symbol's netlist pin order (the macromodel's reference node is tied
/// to the symbol `REF` pin, or to ground when the symbol has none).
fn write_vf_wrappers(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    artifacts: &[EmBlockArtifact],
    work_dir: &Path,
) -> SchemResult<(BTreeMap<String, String>, Vec<String>)> {
    let mut names = BTreeMap::new();
    let mut includes = Vec::new();
    for art in artifacts {
        let (Some(path), Some(orig)) = (&art.spice_subckt_path, &art.subckt_name) else {
            return Err(SchemError::SimFailed(format!(
                "EM block `{}` has no passive Vector-Fit macromodel",
                art.refdes
            )));
        };
        let (sheet, inst) = find_instance(db, &art.refdes).ok_or_else(|| SchemError::NotFound {
            kind: "instance",
            name: art.refdes.clone(),
        })?;
        let doc = symbols
            .resolve_instance(sheet, inst)
            .ok_or_else(|| SchemError::NotFound {
                kind: "symbol",
                name: inst.symbol.clone(),
            })?;
        let mut pins: Vec<_> = doc.pins.iter().collect();
        if let Some(variant) = SymbolLibrary::resolve_variant(&doc, inst.variant.as_deref()) {
            pins.extend(&variant.extra_pins);
        }
        pins.sort_by_key(|p| p.netlist_order);
        let pin_names: Vec<String> = pins
            .iter()
            .map(|p| sanitize_ident(&p.name.to_ascii_lowercase()))
            .collect();
        let has_ref = pins.last().is_some_and(|p| p.name == "REF");
        let signal = pin_names.len() - usize::from(has_ref);
        let text = fs::read_to_string(path).map_err(|e| io_err(path, &e))?;
        let ident = sanitize_ident(&art.refdes);
        let core = format!("em_{ident}_core");
        let wrapper = format!("em_{ident}");
        let (renamed, core_pins) = rename_subckt(&text, orig, &core);
        if core_pins != signal + 1 {
            return Err(SchemError::InvalidOp(format!(
                "EM block `{}`: macromodel has {} ports but symbol `{}` has {signal} signal pins",
                art.refdes,
                core_pins.saturating_sub(1),
                doc.id
            )));
        }
        let mut deck = format!(
            "* RustSchem passive Vector-Fit wrapper for EM block {} (cache {})\n",
            art.refdes, art.cache_key
        );
        deck.push_str(&renamed);
        let reference = if has_ref { "ref" } else { "0" };
        deck.push_str(&format!(".subckt {wrapper} {}\n", pin_names.join(" ")));
        deck.push_str(&format!(
            "Xcore {} {reference} {core}\n",
            pin_names[..signal].join(" ")
        ));
        deck.push_str(&format!(".ends {wrapper}\n"));
        let file = work_dir.join(format!("em_{ident}.sp"));
        write_atomic(&file, deck.as_bytes())?;
        names.insert(art.refdes.clone(), wrapper);
        includes.push(file.to_string_lossy().into_owned());
    }
    Ok((names, includes))
}

fn non_identity_port_map(blocks: &[(String, EmBlockSpec)]) -> Vec<Diagnostic> {
    blocks
        .iter()
        .filter(|(_, s)| {
            s.port_map
                .iter()
                .any(|(k, v)| !k.eq_ignore_ascii_case(v.trim()))
        })
        .map(|(r, _)| {
            let mut d = Diagnostic::warning(
                "RSCHEM_EM_PORT_MAP_ORDER",
                format!(
                    "{r}: non-identity port_map; Touchstone ports are bound in symbol pin order"
                ),
            );
            d.refdes = Some(r.clone());
            d
        })
        .collect()
}

/// Parse an RF figure-of-merit target (`s21`, `s(2,1)`, `db(s21)`, `s21_db`) into 1-based `(i, j)`.
#[must_use]
pub fn parse_rf_target(target: &str) -> Option<(usize, usize)> {
    let l: String = target
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let inner = l
        .strip_prefix("db(")
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| l.strip_suffix("_db"))
        .unwrap_or(&l);
    let rest = inner.strip_prefix('s')?;
    let (i, j) = if let Some(args) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        let (a, b) = args.split_once(',')?;
        (a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)
    } else if rest.len() == 2 && rest.chars().all(|c| c.is_ascii_digit()) {
        let b = rest.as_bytes();
        (usize::from(b[0] - b'0'), usize::from(b[1] - b'0'))
    } else {
        return None;
    };
    (i >= 1 && j >= 1).then_some((i, j))
}

fn prefixed(prefix: &str, name: &str) -> String {
    if name
        .get(..prefix.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    {
        name.to_owned()
    } else {
        format!("{prefix}{name}")
    }
}

fn dedup_diagnostics(diags: &mut Vec<Diagnostic>) {
    let mut seen = BTreeSet::new();
    diags.retain(|d| seen.insert((d.code.clone(), d.message.clone())));
}

fn resolve_osdi(
    db: &SchematicDb,
    pdk_override: Option<PdkKind>,
    corner: ProcessCorner,
    include_pdk_libs: bool,
    explicit: &[PathBuf],
) -> Vec<PathBuf> {
    let mut osdi: Vec<PathBuf> = explicit.to_vec();
    let pdk = pdk_override.or_else(|| db.pdk.as_deref().and_then(|s| PdkKind::parse(s).ok()));
    if include_pdk_libs || pdk.is_some() {
        for p in resolve_pdk_context(pdk, corner).osdi_paths {
            if !osdi.contains(&p) {
                osdi.push(p);
            }
        }
    }
    osdi
}

fn include_strings(paths: &[PathBuf]) -> SchemResult<Vec<String>> {
    paths
        .iter()
        .map(|p| {
            let abs = p.canonicalize().map_err(|e| io_err(p, &e))?;
            Ok(abs.to_string_lossy().into_owned())
        })
        .collect()
}

/// One deck to execute: analyses subset + whether EM blocks use Vector-Fit subcircuits.
struct DeckPlan {
    suffix: &'static str,
    db: SchematicDb,
    vector_fit: bool,
}

impl SimulationBus {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Netlist and simulate `db` on `req.backend` (native `rustspice` or a TOML plugin), with
    /// optional cached `RustEMS` extraction of every EM-backed instance.
    pub fn run_sim(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &SimRequest,
    ) -> SchemResult<SimResponse> {
        let t0 = Instant::now();
        if req
            .cancel
            .as_ref()
            .is_some_and(TunerCancellation::is_cancelled)
        {
            return Err(crate::rustspice::cancelled_error("simulation"));
        }
        let mut diagnostics = Vec::new();
        let mut sim_db = db.clone();
        apply_analysis_filter(&mut sim_db, &req.analyses_filter)?;
        let kinds = enabled_kinds(&sim_db);
        if kinds.is_empty() {
            return Err(SchemError::InvalidOp(
                "sheet has no enabled analyses to simulate".to_owned(),
            ));
        }
        let has_tran = kinds.contains(&AnalysisKind::Tran);
        let has_non_tran = kinds.iter().any(|k| *k != AnalysisKind::Tran);

        // Resolve and statically validate the backend before any expensive work.
        let backend = req.backend.trim().to_owned();
        let native = backend.eq_ignore_ascii_case("rustspice");
        let manifest = if native {
            None
        } else {
            let all = load_all_simulator_manifests_with_source(req.project_dir.as_deref())?;
            let (m, source) = all
                .get(&backend)
                .or_else(|| {
                    all.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&backend))
                        .map(|(_, m)| m)
                })
                .ok_or_else(|| SchemError::NotFound {
                    kind: "simulator",
                    name: backend.clone(),
                })?
                .clone();
            match m.kind {
                SimulatorKind::Em => {
                    return Err(SchemError::InvalidOp(format!(
                        "`{}` is an EM field solver (role: em-only), not a circuit simulator: \
                         use `rustschem em-extract` or `rustschem sim --with-em` (RustEMS) for \
                         EM-backed blocks, and an analog backend (`rustspice`, `ngspice`, \
                         `xyce`) for the circuit",
                        m.name
                    )));
                }
                SimulatorKind::Digital => {
                    return Err(SchemError::InvalidOp(format!(
                        "`{}` is a digital RTL simulator (role: digital-verilog) and cannot run \
                         the analog analyses of `rustschem sim`: export structural Verilog with \
                         `rustschem netlist --dialect verilog` and run `{}` on it directly, or \
                         pick an analog backend (`rustspice`, `ngspice`, `xyce`)",
                        m.name, m.executable
                    )));
                }
                SimulatorKind::Circuit | SimulatorKind::Mixed => {}
            }
            validate_plugin_manifest(&m)?;
            Some((m, source))
        };
        let dialect = match &manifest {
            None => NetlistDialect::RustSpice,
            Some((m, _)) => NetlistDialect::parse(&m.netlist_dialect)?,
        };
        if matches!(dialect, NetlistDialect::Cdl | NetlistDialect::Verilog) {
            return Err(SchemError::InvalidOp(format!(
                "netlist dialect `{}` is not a simulation dialect: `{backend}` cannot run the \
                 sheet's analog analyses; pick an analog backend (`rustspice`, `ngspice`, `xyce`)",
                dialect.as_str()
            )));
        }
        let touchstone_ok = matches!(dialect, NetlistDialect::RustSpice | NetlistDialect::Spectre);
        // Create the run directory only once the backend is known to be usable, so a rejected
        // backend (EM-only, digital, CDL/Verilog dialect) leaves no empty run dir behind.
        let work_dir = canonical_dir(&req.work_dir)?;

        // EM extraction (content-addressed cache, parallel).
        let em_blocks = if req.with_em {
            collect_em_blocks(&sim_db, None)?
        } else {
            Vec::new()
        };
        let need_passive =
            !em_blocks.is_empty() && (req.fit_passive_em || has_tran || !touchstone_ok);
        let em_artifacts = if em_blocks.is_empty() {
            Vec::new()
        } else {
            diagnostics.extend(non_identity_port_map(&em_blocks));
            let cfg = em_cache_config(
                &req.cache_dir,
                req.workspace_root.as_ref(),
                req.sheet_dir.as_ref(),
                &req.device,
                req.threads,
                req.timeout_secs,
            );
            let adapter = RustEmsAdapter::discover(cfg)?;
            extract_blocks(&adapter, &em_blocks, need_passive, false)?
        };
        for a in &em_artifacts {
            if a.passivity_ok == Some(false) {
                let mut d = Diagnostic::warning(
                    "RSCHEM_EM_NOT_PASSIVE",
                    format!(
                        "{}: extracted EM model failed the passivity check",
                        a.refdes
                    ),
                );
                d.refdes = Some(a.refdes.clone());
                diagnostics.push(d);
            }
        }
        let touch_files: BTreeMap<String, String> = em_artifacts
            .iter()
            .map(|a| {
                (
                    a.refdes.clone(),
                    a.touchstone_path.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let (vf_names, vf_includes) = if need_passive {
            write_vf_wrappers(&sim_db, symbols, &em_artifacts, &work_dir)?
        } else {
            (BTreeMap::new(), Vec::new())
        };

        let osdi_paths = resolve_osdi(
            &sim_db,
            req.pdk_override,
            req.corner,
            req.include_pdk_libs,
            &req.osdi_paths,
        );
        let base = NetlistOptions {
            dialect,
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_analyses: true,
            include_pdk_libs: req.include_pdk_libs,
            param_overrides: req.param_overrides.clone(),
            em_resolved_files: BTreeMap::new(),
            em_subckt_names: BTreeMap::new(),
            extra_includes: include_strings(&req.extra_includes)?,
        };

        let plans: Vec<DeckPlan> = if em_artifacts.is_empty() {
            vec![DeckPlan {
                suffix: "",
                db: sim_db.clone(),
                vector_fit: false,
            }]
        } else if touchstone_ok && has_tran && has_non_tran {
            vec![
                DeckPlan {
                    suffix: "",
                    db: with_analyses(&sim_db, |k| k != AnalysisKind::Tran),
                    vector_fit: false,
                },
                DeckPlan {
                    suffix: "_tran",
                    db: with_analyses(&sim_db, |k| k == AnalysisKind::Tran),
                    vector_fit: true,
                },
            ]
        } else {
            vec![DeckPlan {
                suffix: "",
                db: sim_db.clone(),
                vector_fit: !touchstone_ok || has_tran,
            }]
        };

        let stem = sanitize_ident(&sim_db.name);
        let ext = if dialect == NetlistDialect::Spectre {
            "scs"
        } else {
            "sp"
        };
        let mut decks: Vec<(PathBuf, String)> = Vec::with_capacity(plans.len());
        for plan in &plans {
            let mut opts = base.clone();
            if plan.vector_fit {
                opts.em_subckt_names.clone_from(&vf_names);
                opts.extra_includes.extend(vf_includes.iter().cloned());
            } else {
                opts.em_resolved_files.clone_from(&touch_files);
            }
            let out = generate_netlist(&plan.db, symbols, &opts)?;
            diagnostics.extend(out.diagnostics);
            let path = work_dir.join(format!("{stem}{}.{ext}", plan.suffix));
            write_atomic(&path, out.text.as_bytes())?;
            decks.push((path, out.sha256));
        }
        dedup_diagnostics(&mut diagnostics);

        let mut dataset = SimDataset::default();
        let mut sp = None;
        let mut sp_json_path = None;
        let mut raw_paths = Vec::new();
        let mut op_nodes = BTreeMap::new();
        let mut plugin = None;

        if let Some((m, source)) = &manifest {
            let (deck, _) = &decks[0];
            let mut ph = BTreeMap::new();
            ph.insert(
                "raw_out".to_owned(),
                work_dir
                    .join(format!("{stem}.{}.raw", m.name))
                    .to_string_lossy()
                    .into_owned(),
            );
            ph.insert(
                "log_out".to_owned(),
                work_dir
                    .join(format!("{stem}.{}.log", m.name))
                    .to_string_lossy()
                    .into_owned(),
            );
            ph.insert(
                "sp_json".to_owned(),
                work_dir
                    .join(format!("{stem}.{}.sp.json", m.name))
                    .to_string_lossy()
                    .into_owned(),
            );
            ph.insert("threads".to_owned(), req.threads.to_string());
            ph.insert("device".to_owned(), req.device.clone());
            ph.insert(
                "osdi".to_owned(),
                osdi_paths
                    .first()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
            let ngspice = if m.name == "ngspice" && *source == ManifestSource::Builtin {
                let ihp = req
                    .pdk_override
                    .or_else(|| sim_db.pdk.as_deref().and_then(|p| PdkKind::parse(p).ok()))
                    == Some(PdkKind::IhpSg13g2);
                // Other PDKs use native ngspice models. Only load their
                // explicitly requested libraries, not unrelated discovered ones.
                Some((
                    if ihp {
                        osdi_paths.as_slice()
                    } else {
                        req.osdi_paths.as_slice()
                    },
                    ihp,
                ))
            } else {
                None
            };
            let out = run_plugin_with_models(m, deck, &work_dir, &ph, ngspice)?;
            if out.exit_code != 0 {
                let detail = if out.stderr.trim().is_empty() {
                    out.log_output_path
                        .as_ref()
                        .and_then(|p| fs::read_to_string(p).ok())
                        .unwrap_or_else(|| out.stdout.clone())
                } else {
                    out.stderr.clone()
                };
                let detail: String = detail
                    .trim()
                    .chars()
                    .rev()
                    .take(2000)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                return Err(SchemError::SimFailed(format!(
                    "plugin `{}` exited with code {}: {detail}",
                    m.name, out.exit_code
                )));
            }
            let limits = ResourceLimits::default();
            let produced = out.raw_output_path.clone().ok_or_else(|| {
                SchemError::SimFailed(format!(
                    "plugin `{}` produced no output file ({})",
                    m.name, m.output.format
                ))
            })?;
            let fmt = m.output.format.to_ascii_lowercase();
            if fmt.contains("touchstone") || fmt.contains("snp") {
                dataset.touchstone =
                    Some(crate::dataset::parse_touchstone_file(&produced, &limits)?);
            } else if fmt.contains("csv") {
                let text = fs::read_to_string(&produced).map_err(|e| io_err(&produced, &e))?;
                dataset = crate::dataset::parse_csv_str(&text, &limits)?;
            } else {
                dataset = crate::dataset::parse_raw_file(&produced, &limits)?;
                raw_paths.push(produced.clone());
            }
            op_nodes = extract_op_nodes(&dataset);
            plugin = Some(out);
        } else {
            let adapter = RustSpiceAdapter::discover()?;
            let ropts = RustSpiceRunOptions {
                device: req.device.clone(),
                threads: req.threads,
                osdi_paths: osdi_paths.clone(),
                sp_adjoint: req.sp_adjoint,
                corner: req.corner,
                pdk_override: req.pdk_override,
                include_pdk_libs: req.include_pdk_libs,
                timeout_secs: req.timeout_secs,
            };
            for (deck, _) in &decks {
                let res = adapter.run_deck(deck, &work_dir, &ropts, req.cancel.as_ref())?;
                if op_nodes.is_empty() {
                    op_nodes = res.op_nodes;
                }
                if sp.is_none() && res.sp.is_some() {
                    sp = res.sp;
                    sp_json_path = res.sp_json_path;
                }
                if let Some(p) = res.raw_path {
                    raw_paths.push(p);
                }
                dataset.plots.extend(res.dataset.plots);
                for (k, v) in res.dataset.metadata {
                    dataset.metadata.entry(k).or_insert(v);
                }
            }
        }
        dataset
            .metadata
            .insert("backend".to_owned(), backend.to_ascii_lowercase());
        dataset
            .metadata
            .insert("decks".to_owned(), decks.len().to_string());
        let op_devices = extract_op_device_metrics(&sim_db, symbols, &op_nodes);
        let netlist_paths: Vec<PathBuf> = decks.iter().map(|(p, _)| p.clone()).collect();
        let netlist_sha256 = if decks.len() == 1 {
            decks[0].1.clone()
        } else {
            let mut h = Sha256::new();
            for (_, sha) in &decks {
                h.update(sha.as_bytes());
                h.update([0u8]);
            }
            format!("{:x}", h.finalize())
        };
        Ok(SimResponse {
            backend: backend.to_ascii_lowercase(),
            netlist_path: netlist_paths[0].clone(),
            netlist_sha256,
            netlist_paths,
            raw_path: raw_paths.first().cloned(),
            raw_paths,
            sp_json_path,
            em_artifacts,
            dataset,
            sp,
            op_nodes,
            op_devices,
            osdi_paths,
            plugin,
            elapsed_ms: u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
            diagnostics,
        })
    }

    /// Extract (or fetch from the SHA-256 cache) every EM-backed instance concurrently; the report
    /// is sorted by refdes.
    pub fn extract_em(
        &self,
        db: &SchematicDb,
        opts: &EmExtractOptions,
    ) -> SchemResult<EmExtractReport> {
        let blocks = collect_em_blocks(db, opts.target_refdes.as_deref())?;
        if blocks.is_empty() {
            return Ok(EmExtractReport {
                artifacts: Vec::new(),
                cache_hits: 0,
                cache_misses: 0,
            });
        }
        let adapter = RustEmsAdapter::discover(opts.cache.clone())?;
        let artifacts = extract_blocks(
            &adapter,
            &blocks,
            opts.fit_passive_subckt,
            opts.export_overlay,
        )?;
        let cache_hits = artifacts.iter().filter(|a| a.cache_hit).count();
        Ok(EmExtractReport {
            cache_misses: artifacts.len() - cache_hits,
            cache_hits,
            artifacts,
        })
    }

    /// DC node-voltage adjoint (`v(node)` targets) or chained EM + circuit S-parameter adjoint
    /// (`s21`, `db(s21)`, ... targets with `with_em`).
    pub fn run_adjoint(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &AdjointRequest,
    ) -> SchemResult<AdjointChainReport> {
        let target = req.target.trim();
        if target.is_empty() {
            return Err(SchemError::InvalidOp(
                "adjoint requires a non-empty --target".to_owned(),
            ));
        }
        match parse_rf_target(target) {
            Some(ij) if req.with_em => self.run_chained_em_adjoint(db, symbols, req, ij),
            Some(_) => Err(SchemError::InvalidOp(format!(
                "RF target `{target}` requires `--with-em` and at least one `--em-params refdes=params.json`"
            ))),
            None => self.run_dc_adjoint(db, symbols, req),
        }
    }

    fn adjoint_base_options(
        &self,
        req: &AdjointRequest,
        touch_files: BTreeMap<String, String>,
    ) -> SchemResult<NetlistOptions> {
        Ok(NetlistOptions {
            dialect: NetlistDialect::RustSpice,
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_analyses: true,
            include_pdk_libs: req.include_pdk_libs,
            param_overrides: req.param_overrides.clone(),
            em_resolved_files: touch_files,
            em_subckt_names: BTreeMap::new(),
            extra_includes: include_strings(&req.extra_includes)?,
        })
    }

    fn run_dc_adjoint(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &AdjointRequest,
    ) -> SchemResult<AdjointChainReport> {
        let work_dir = canonical_dir(&req.work_dir)?;
        let mut dc_db = with_analyses(db, |_| false);
        dc_db.upsert_analysis(AnalysisRec {
            id: "__adjoint_op".to_owned(),
            kind: AnalysisKind::Op,
            enabled: true,
            config: BTreeMap::new(),
        });
        let mut em_artifacts = Vec::new();
        let mut touch = BTreeMap::new();
        if req.with_em {
            let blocks = collect_em_blocks(db, None)?;
            if !blocks.is_empty() {
                let adapter = RustEmsAdapter::discover(em_cache_config(
                    &req.cache_dir,
                    req.workspace_root.as_ref(),
                    req.sheet_dir.as_ref(),
                    &req.device,
                    req.threads,
                    req.timeout_secs,
                ))?;
                em_artifacts = extract_blocks(&adapter, &blocks, false, false)?;
                touch = em_artifacts
                    .iter()
                    .map(|a| {
                        (
                            a.refdes.clone(),
                            a.touchstone_path.to_string_lossy().into_owned(),
                        )
                    })
                    .collect();
            }
        }
        let opts = self.adjoint_base_options(req, touch)?;
        let net = generate_netlist(&dc_db, symbols, &opts)?;
        let deck = work_dir.join(format!("{}_adjoint_op.sp", sanitize_ident(&db.name)));
        write_atomic(&deck, net.text.as_bytes())?;
        let osdi = resolve_osdi(
            db,
            req.pdk_override,
            req.corner,
            req.include_pdk_libs,
            &req.osdi_paths,
        );
        let adapter = RustSpiceAdapter::discover()?;
        let ropts = RustSpiceRunOptions {
            device: req.device.clone(),
            threads: req.threads,
            osdi_paths: osdi,
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_pdk_libs: req.include_pdk_libs,
            timeout_secs: req.timeout_secs,
            ..RustSpiceRunOptions::default()
        };
        let mut grads = adapter.run_dc_adjoint(&deck, &req.target, &ropts)?;
        grads.sort_by(|a, b| (&a.device, &a.param).cmp(&(&b.device, &b.param)));
        Ok(AdjointChainReport {
            target: req.target.trim().to_owned(),
            mode: "dc".to_owned(),
            dc_gradients: grads,
            chained_em_gradients: Vec::new(),
            em_artifacts,
            netlist_path: Some(deck),
            num_ports: 0,
            frequencies_hz: Vec::new(),
        })
    }

    fn run_chained_em_adjoint(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &AdjointRequest,
        (ti, tj): (usize, usize),
    ) -> SchemResult<AdjointChainReport> {
        if req.em_params_files.is_empty() {
            return Err(SchemError::InvalidOp(
                "chained EM adjoint requires at least one `--em-params refdes=params.json`"
                    .to_owned(),
            ));
        }
        let work_dir = canonical_dir(&req.work_dir)?;
        let blocks = collect_em_blocks(db, None)?;
        let spec_of: BTreeMap<&str, &EmBlockSpec> =
            blocks.iter().map(|(r, s)| (r.as_str(), s)).collect();
        for refdes in req.em_params_files.keys() {
            if !spec_of.contains_key(refdes.as_str()) {
                return Err(SchemError::NotFound {
                    kind: "em_block",
                    name: refdes.clone(),
                });
            }
        }
        let adapter = RustEmsAdapter::discover(em_cache_config(
            &req.cache_dir,
            req.workspace_root.as_ref(),
            req.sheet_dir.as_ref(),
            &req.device,
            req.threads,
            req.timeout_secs,
        ))?;
        let adj_dir = work_dir.join("em_adjoint");
        let jobs: Vec<(&String, &PathBuf)> = req.em_params_files.iter().collect();
        let adjoints: Vec<SchemResult<RustEmsAdjointResult>> = jobs
            .par_iter()
            .map(|(refdes, params)| {
                adapter.run_adjoint(refdes, spec_of[refdes.as_str()], params, &adj_dir)
            })
            .collect();
        let adjoints: Vec<RustEmsAdjointResult> =
            adjoints.into_iter().collect::<SchemResult<_>>()?;
        let others: Vec<(String, EmBlockSpec)> = blocks
            .iter()
            .filter(|(r, _)| !req.em_params_files.contains_key(r))
            .cloned()
            .collect();
        let mut em_artifacts = extract_blocks(&adapter, &others, false, false)?;
        for a in &adjoints {
            em_artifacts.push(EmBlockArtifact {
                refdes: a.refdes.clone(),
                cache_key: adapter.cache_key(spec_of[a.refdes.as_str()], false, false)?,
                cache_hit: false,
                touchstone_path: a.touchstone_path.clone(),
                spice_subckt_path: None,
                subckt_name: None,
                overlay_path: None,
                passivity_ok: None,
                reciprocity_ok: None,
            });
        }
        em_artifacts.sort_by(|a, b| a.refdes.cmp(&b.refdes));

        // `.sp` grid = the first adjoint block's EM grid (exact sample points, no interpolation).
        let grid: Vec<f64> = adjoints
            .first()
            .and_then(|a| a.gradients.first())
            .map(|g| g.frequencies_hz.clone())
            .unwrap_or_default();
        if grid.is_empty() {
            return Err(SchemError::SimFailed(
                "rustems adjoint returned no parameter gradients".to_owned(),
            ));
        }
        let n_f = grid.len();
        let (f0, f1) = (grid[0], grid[n_f - 1]);
        if n_f > 1 {
            let df = (f1 - f0) / (n_f - 1) as f64;
            for (i, f) in grid.iter().enumerate() {
                let expect = f0 + df * i as f64;
                if (f - expect).abs() > 1e-9 * f1.abs() {
                    return Err(SchemError::InvalidOp(
                        "EM adjoint frequency grid is not uniformly spaced".to_owned(),
                    ));
                }
            }
        }
        for a in &adjoints {
            for g in &a.gradients {
                if g.frequencies_hz.len() != n_f
                    || g.frequencies_hz
                        .iter()
                        .zip(&grid)
                        .any(|(x, y)| (x - y).abs() > 1e-9 * y.abs().max(1.0))
                {
                    return Err(SchemError::InvalidOp(format!(
                        "EM block `{}` uses a different frequency grid; chained adjoint blocks must share one sweep",
                        a.refdes
                    )));
                }
            }
        }
        let mut sp_db = with_analyses(db, |_| false);
        let mut config = BTreeMap::new();
        config.insert(
            "f_start".to_owned(),
            serde_json::Value::String(format!("{f0:e}")),
        );
        config.insert(
            "f_stop".to_owned(),
            serde_json::Value::String(format!("{f1:e}")),
        );
        config.insert("points".to_owned(), serde_json::Value::from(n_f as u64));
        config.insert(
            "sweep".to_owned(),
            serde_json::Value::String("lin".to_owned()),
        );
        sp_db.upsert_analysis(AnalysisRec {
            id: "__adjoint_sp".to_owned(),
            kind: AnalysisKind::Sp,
            enabled: true,
            config,
        });
        let touch: BTreeMap<String, String> = em_artifacts
            .iter()
            .map(|a| {
                (
                    a.refdes.clone(),
                    a.touchstone_path.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let opts = self.adjoint_base_options(req, touch)?;
        let net = generate_netlist(&sp_db, symbols, &opts)?;
        let deck = work_dir.join(format!("{}_adjoint_sp.sp", sanitize_ident(&db.name)));
        write_atomic(&deck, net.text.as_bytes())?;
        let osdi = resolve_osdi(
            db,
            req.pdk_override,
            req.corner,
            req.include_pdk_libs,
            &req.osdi_paths,
        );
        let spice = RustSpiceAdapter::discover()?;
        let ropts = RustSpiceRunOptions {
            device: req.device.clone(),
            threads: req.threads,
            osdi_paths: osdi,
            sp_adjoint: true,
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_pdk_libs: req.include_pdk_libs,
            timeout_secs: req.timeout_secs,
        };
        let res = spice.run_deck(&deck, &work_dir, &ropts, None)?;
        let sp = res.sp.ok_or_else(|| {
            SchemError::SimFailed(
                "RustSpice produced no `.sp` result (does the sheet place rf_ems:rf_port instances?)"
                    .to_owned(),
            )
        })?;
        let n = sp.num_ports;
        if n == 0 || ti > n || tj > n {
            return Err(SchemError::InvalidOp(format!(
                "target S{ti}{tj} is out of range for a {n}-port circuit"
            )));
        }
        if sp.frequencies.len() != n_f || sp.em_adjoints.len() != n_f {
            return Err(SchemError::SimFailed(format!(
                "RustSpice `.sp` returned {} frequencies / {} adjoint sets, expected {n_f}",
                sp.frequencies.len(),
                sp.em_adjoints.len()
            )));
        }
        let s_at = |fi: usize, r: usize, c: usize| -> Complex64 {
            sp.s_matrices[fi]
                .get(r * n + c)
                .map_or(Complex64::new(0.0, 0.0), |&(re, im)| Complex64::new(re, im))
        };
        let db_grad = |s: Complex64, ds: Complex64| -> f64 {
            if s.norm() > 0.0 {
                DB_PER_NEPER * (ds / s).re
            } else {
                0.0
            }
        };
        let mut chained = Vec::new();
        for a in &adjoints {
            let card = prefixed("Y", &a.refdes);
            for g in &a.gradients {
                for fi in 0..n_f {
                    let block = sp.em_adjoints[fi]
                        .iter()
                        .find(|b| b.name.eq_ignore_ascii_case(&card))
                        .ok_or_else(|| {
                            SchemError::SimFailed(format!(
                                "RustSpice adjoint has no N-port block `{card}` for EM block `{}`",
                                a.refdes
                            ))
                        })?;
                    let m = block.block_ports;
                    if m != g.num_ports || block.ds_dy.len() != n * n {
                        return Err(SchemError::SimFailed(format!(
                            "EM block `{}`: {m}-port circuit adjoint vs {}-port EM gradient",
                            a.refdes, g.num_ports
                        )));
                    }
                    let dy: Vec<Complex64> = g.dy_dp[fi]
                        .iter()
                        .map(|&(re, im)| Complex64::new(re, im))
                        .collect();
                    let ds: Vec<Complex64> = block
                        .ds_dy
                        .iter()
                        .map(|row| {
                            row.iter()
                                .zip(&dy)
                                .map(|(&(re, im), d)| Complex64::new(re, im) * d)
                                .sum::<Complex64>()
                        })
                        .collect();
                    let s11 = s_at(fi, 0, 0);
                    let ds11 = ds[0];
                    let (s21, ds21) = if n >= 2 {
                        (s_at(fi, 1, 0), ds[n])
                    } else {
                        (Complex64::new(0.0, 0.0), Complex64::new(0.0, 0.0))
                    };
                    let st = s_at(fi, ti - 1, tj - 1);
                    let dst = ds[(ti - 1) * n + (tj - 1)];
                    chained.push(ChainedEmGradient {
                        em_block: a.refdes.clone(),
                        param_name: g.param_name.clone(),
                        freq_hz: sp.frequencies[fi],
                        ds21_dp: (ds21.re, ds21.im),
                        ds11_dp: (ds11.re, ds11.im),
                        d_s21_db_dp: db_grad(s21, ds21),
                        d_s11_db_dp: db_grad(s11, ds11),
                        s11: (s11.re, s11.im),
                        s21: (s21.re, s21.im),
                        ds_dp: ds.iter().map(|c| (c.re, c.im)).collect(),
                        d_target_db_dp: Some(db_grad(st, dst)),
                    });
                }
            }
        }
        Ok(AdjointChainReport {
            target: req.target.trim().to_owned(),
            mode: "em_chained_sp".to_owned(),
            dc_gradients: Vec::new(),
            chained_em_gradients: chained,
            em_artifacts,
            netlist_path: Some(deck),
            num_ports: n,
            frequencies_hz: sp.frequencies.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rf_targets_parse() {
        assert_eq!(parse_rf_target("s21"), Some((2, 1)));
        assert_eq!(parse_rf_target("DB(S21)"), Some((2, 1)));
        assert_eq!(parse_rf_target("s(1, 1)"), Some((1, 1)));
        assert_eq!(parse_rf_target("s22_db"), Some((2, 2)));
        assert_eq!(parse_rf_target("v(out)"), None);
        assert_eq!(parse_rf_target("out"), None);
        assert_eq!(parse_rf_target("s0"), None);
    }

    #[test]
    fn subckt_rename_counts_pins() {
        let (txt, pins) = rename_subckt(
            "* x\n.subckt LB p1 p2 gnd\nR1 p1 p2 1\n.ends LB\n",
            "LB",
            "em_L_g_core",
        );
        assert_eq!(pins, 3);
        assert!(txt.contains(".subckt em_L_g_core p1 p2 gnd"));
        assert!(txt.contains(".ends em_L_g_core"));
    }
}
