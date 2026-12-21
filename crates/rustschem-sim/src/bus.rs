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
    /// Optional `RustSpice` SOA PDK preset (e.g. `ihp-sg13g2`).
    pub soa_pdk: Option<String>,
    /// Fail `RustSpice` execution on error-level SOA violations.
    pub strict_soa: bool,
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
            soa_pdk: None,
            strict_soa: false,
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
    pub hb_json_path: Option<PathBuf>,
    pub pss_json_path: Option<PathBuf>,
    pub sweep_json_path: Option<PathBuf>,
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
    /// Circuit parameters (`DEV.PARAM`) passed to `rustspice --adjoint-params` for `.sp`/`.hb`
    /// adjoints (e.g. `Vb1.dc`, `Lc.l`, `Xq1.Nx`).
    pub adjoint_params: Vec<String>,
    /// Optional `--hb-gmres-threshold` override passed to `rustspice` for `.hb` adjoints.
    pub hb_gmres_threshold: Option<usize>,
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
            adjoint_params: Vec::new(),
            hb_gmres_threshold: None,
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
    /// `d|target|_dB/dp` when the requested RF target is an S-parameter or dB-valued metric.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d_target_db_dp: Option<f64>,
    /// Evaluated scalar value of the requested RF target at this frequency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_value: Option<f64>,
    /// Exact scalar derivative `d(target)/dp` in `target_units` at this frequency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub d_target_dp: Option<f64>,
    /// Units of `target_value` / `d_target_dp` numerator (e.g. `dB`, `linear`, `deg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_units: Option<String>,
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
    /// Per-parameter `.sp` scalar target gradients (`DEV.PARAM -> [d_target/dp per freq]`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sp_param_gradients: BTreeMap<String, Vec<f64>>,
    /// Raw `rustspice.hb-adjoint.v1` payload when running a harmonic-balance adjoint target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hb_adjoint: Option<serde_json::Value>,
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
///
/// # Errors
/// An entry that is neither a known analysis kind nor an analysis id of `db`.
pub fn apply_analysis_filter(db: &mut SchematicDb, filter: &[String]) -> SchemResult<()> {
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
/// whose pins match the symbol's netlist pin order followed by the reference node `ref`: the
/// symbol's own `REF` pin when it has one, else an explicit trailing `ref` pin that the
/// netlister binds to the sheet ground net (never a hardcoded global `0` inside the wrapper).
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
        let mut pin_names: Vec<String> = pins
            .iter()
            .map(|p| sanitize_ident(&p.name.to_ascii_lowercase()))
            .collect();
        let has_ref = pins.last().is_some_and(|p| p.name == "REF");
        let signal = pin_names.len() - usize::from(has_ref);
        if !has_ref {
            pin_names.push("ref".to_owned());
        }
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
        let reference = &pin_names[signal];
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

/// Mixed-mode 4-port S-parameter family matching `rustschem_sim::expr::mixed_mode_entry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MixedModeKind {
    Sdd,
    Scc,
    Sdc,
    Scd,
}

/// Scalar `.sp`-derivable RF adjoint figure of merit accepted by `rustschem adjoint --target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RfAdjointTarget {
    /// Single-ended `S_ij` (1-based). When `in_db` is true, `d_target_dp` is `d|S_ij|_dB/dp`;
    /// otherwise `d|S_ij|/dp` (while `d_target_db_dp` still reports `d|S_ij|_dB/dp`).
    SParam { i: usize, j: usize, in_db: bool },
    /// Rollett stability factor `K`.
    RollettK,
    /// Edwards-Sinsky load stability factor `mu_1`.
    Mu1,
    /// Edwards-Sinsky source stability factor `mu_2`.
    Mu2,
    /// Maximum stable gain `MSG = 10 log10(|S21|/|S12|)` in dB.
    MsgDb,
    /// Maximum available/stable gain (`MAG` for `K >= 1`, `MSG` for `K < 1`) in dB.
    MagMsgDb,
    /// 4-port mixed-mode S-parameter (1-based pair indices `1` or `2`).
    MixedMode {
        kind: MixedModeKind,
        i: usize,
        j: usize,
        in_db: bool,
    },
    /// Balun / differential common-mode rejection ratio `CMRR` in dB (`n >= 3`).
    CmrrDb,
    /// Balun amplitude imbalance `20 log10(|Sa|/|Sb|)` in dB (`n >= 3`).
    ImbAmpDb,
    /// Balun phase imbalance relative to 180 deg (`n >= 3`).
    ImbPhaseDeg,
    /// Noise figure `NF` in dB (read directly from `RustSpice` `--sp-adjoint` `metric_adjoints`).
    NfDb,
}

/// Parse an RF figure-of-merit target (`s21`, `s(2,1)`, `db(s21)`, `s21_db`) into 1-based `(i, j)`.
#[must_use]
pub fn parse_rf_target(target: &str) -> Option<(usize, usize)> {
    match parse_rf_adjoint_target(target) {
        Some(RfAdjointTarget::SParam { i, j, .. }) => Some((i, j)),
        _ => None,
    }
}

fn parse_pair_indices(rest: &str) -> Option<(usize, usize)> {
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

/// Parse any `.sp`-derivable scalar RF adjoint target (`s21`, `db(s21)`, `s11_db`, `rollett_k`,
/// `mu_1`, `mu_2`, `msg_db`, `mag_msg_db`, `gmax_db`, `sdd21`, `db(sdd21)`, `cmrr_db`,
/// `imb_amp_db`, `imb_phase_deg`).
#[must_use]
pub fn parse_rf_adjoint_target(target: &str) -> Option<RfAdjointTarget> {
    let l: String = target
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let stripped = l.strip_suffix("()").unwrap_or(&l);
    match stripped {
        "rollett_k" | "k_factor" => return Some(RfAdjointTarget::RollettK),
        "mu_1" | "mu1" | "mu_stability" => return Some(RfAdjointTarget::Mu1),
        "mu_2" | "mu2" => return Some(RfAdjointTarget::Mu2),
        "msg_db" | "msg" => return Some(RfAdjointTarget::MsgDb),
        "mag_msg_db" | "gmax_db" | "gmax" => return Some(RfAdjointTarget::MagMsgDb),
        "cmrr_db" | "cmrr" => return Some(RfAdjointTarget::CmrrDb),
        "imb_amp_db" => return Some(RfAdjointTarget::ImbAmpDb),
        "imb_phase_deg" => return Some(RfAdjointTarget::ImbPhaseDeg),
        "nf_db" | "nf" => return Some(RfAdjointTarget::NfDb),
        _ => {}
    }
    let (inner, in_db) = if let Some(s) = stripped
        .strip_prefix("db(")
        .and_then(|s| s.strip_suffix(')'))
    {
        (s, true)
    } else if let Some(s) = stripped.strip_suffix("_db") {
        (s, true)
    } else {
        (stripped, false)
    };
    for (prefix, kind) in [
        ("sdd", MixedModeKind::Sdd),
        ("scc", MixedModeKind::Scc),
        ("sdc", MixedModeKind::Sdc),
        ("scd", MixedModeKind::Scd),
    ] {
        if let Some(rest) = inner.strip_prefix(prefix) {
            let (i, j) = parse_pair_indices(rest)?;
            if i <= 2 && j <= 2 {
                return Some(RfAdjointTarget::MixedMode { kind, i, j, in_db });
            }
            return None;
        }
    }
    if let Some(rest) = inner.strip_prefix('s') {
        let (i, j) = parse_pair_indices(rest)?;
        return Some(RfAdjointTarget::SParam { i, j, in_db });
    }
    None
}

/// Parse a large-signal `.hb` adjoint target into its canonical `RustSpice` metric key (and
/// optional `--hb-adjoint-peak` selector `Dev.vce` / `Dev.vbe` / `Dev.vds`).
#[must_use]
pub fn parse_hb_adjoint_target(target: &str) -> Option<(String, Option<String>)> {
    let trimmed = target.trim();
    if let Some((prefix, dev)) = trimmed.split_once(':') {
        let p = prefix.trim().to_ascii_lowercase();
        let d = dev.trim();
        if !d.is_empty() && matches!(p.as_str(), "vce_pk" | "vbe_pk" | "vds_pk") {
            let term = p.trim_end_matches("_pk");
            return Some((format!("{p}:{d}"), Some(format!("{d}.{term}"))));
        }
    }
    let l: String = trimmed
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let stripped = l.strip_suffix("()").unwrap_or(&l);
    let key = match stripped {
        "pae" | "pae_pct" => "pae_pct",
        "pout" | "pout_dbm" => "pout_dbm",
        "pin_delivered_dbm" | "pin_del" => "pin_delivered_dbm",
        "gain" | "gain_db" => "gain_db",
        "gt" | "gt_db" => "gt_db",
        "gp" | "gp_db" => "gp_db",
        "de" | "drain_eff" | "de_pct" => "de_pct",
        "pdc" | "pdc_w" => "pdc_w",
        "am_pm" | "am_pm_deg" => "am_pm_deg",
        "imd3" | "imd3_dbc" => "imd3_dbc",
        "oip3" | "oip3_dbm" => "oip3_dbm",
        "iip3" | "iip3_dbm" => "iip3_dbm",
        "max_dt_k" => "max_dt_k",
        "vce_pk" => "vce_pk",
        "vds_pk" => "vds_pk",
        _ => return None,
    };
    Some((key.to_owned(), None))
}

fn db_grad(s: Complex64, ds: Complex64) -> f64 {
    if s.norm() > 0.0 {
        DB_PER_NEPER * (ds / s).re
    } else {
        0.0
    }
}

fn norm_grad(s: Complex64, ds: Complex64) -> f64 {
    let n = s.norm();
    if n > 0.0 { (s.conj() * ds).re / n } else { 0.0 }
}

fn norm_sqr_grad(s: Complex64, ds: Complex64) -> f64 {
    2.0 * (s.conj() * ds).re
}

fn eval_mixed_mode(
    kind: MixedModeKind,
    n: usize,
    m: &[Complex64],
    ri: usize,
    ci: usize,
) -> Complex64 {
    let at = |r: usize, c: usize| m[r * n + c];
    let (rp, rn) = if ri == 1 { (0, 1) } else { (2, 3) };
    let (cp, cn) = if ci == 1 { (0, 1) } else { (2, 3) };
    match kind {
        MixedModeKind::Sdd => 0.5 * (at(rp, cp) - at(rp, cn) - at(rn, cp) + at(rn, cn)),
        MixedModeKind::Scc => 0.5 * (at(rp, cp) + at(rp, cn) + at(rn, cp) + at(rn, cn)),
        MixedModeKind::Sdc => 0.5 * (at(rp, cp) + at(rp, cn) - at(rn, cp) - at(rn, cn)),
        MixedModeKind::Scd => 0.5 * (at(rp, cp) - at(rp, cn) + at(rn, cp) - at(rn, cn)),
    }
}

fn balun_pair(n: usize, m: &[Complex64]) -> (Complex64, Complex64) {
    if n >= 4 {
        (m[2 * n], m[3 * n])
    } else {
        (m[n], m[2 * n])
    }
}

/// Evaluate `(value, d_value_dp, d_target_db_dp, units)` of `target` from `n x n` `S` and `dS/dp`.
///
/// # Errors
/// Returns `SchemError::InvalidOp` when the circuit does not have enough ports for `target`.
pub fn eval_rf_target_adjoint(
    target: RfAdjointTarget,
    n: usize,
    s: &[Complex64],
    ds: &[Complex64],
) -> SchemResult<(f64, f64, Option<f64>, &'static str)> {
    let at = |r: usize, c: usize| (s[r * n + c], ds[r * n + c]);
    let db_val = |z: Complex64| 20.0 * z.norm().max(1e-30).log10();
    match target {
        RfAdjointTarget::SParam { i, j, in_db } => {
            if n == 0 || i > n || j > n {
                return Err(SchemError::InvalidOp(format!(
                    "target S{i}{j} is out of range for a {n}-port circuit"
                )));
            }
            let (st, dst) = at(i - 1, j - 1);
            let gdb = db_grad(st, dst);
            if in_db {
                Ok((db_val(st), gdb, Some(gdb), "dB"))
            } else {
                Ok((st.norm(), norm_grad(st, dst), Some(gdb), "linear"))
            }
        }
        RfAdjointTarget::RollettK
        | RfAdjointTarget::Mu1
        | RfAdjointTarget::Mu2
        | RfAdjointTarget::MsgDb
        | RfAdjointTarget::MagMsgDb => {
            if n < 2 {
                return Err(SchemError::InvalidOp(format!(
                    "2-port RF target requires at least 2 ports, got {n}"
                )));
            }
            let (a, da) = at(0, 0);
            let (b, db) = at(0, 1);
            let (c, dc) = at(1, 0);
            let (d, dd) = at(1, 1);
            let delta = a * d - b * c;
            let ddelta = da * d + a * dd - db * c - b * dc;
            let bc = b * c;
            let dbc = db * c + b * dc;
            let coupling = bc.norm();
            let dcoupling = norm_grad(bc, dbc);
            let k_num = 1.0 - a.norm_sqr() - d.norm_sqr() + delta.norm_sqr();
            let dk_num =
                -norm_sqr_grad(a, da) - norm_sqr_grad(d, dd) + norm_sqr_grad(delta, ddelta);
            let k_den = 2.0 * coupling;
            let (k, dk) = if k_den > 1e-30 {
                (
                    k_num / k_den,
                    (dk_num * k_den - k_num * (2.0 * dcoupling)) / (k_den * k_den),
                )
            } else {
                (f64::INFINITY, 0.0)
            };
            let db10 = 0.5 * DB_PER_NEPER;
            match target {
                RfAdjointTarget::RollettK => Ok((k, dk, None, "linear")),
                RfAdjointTarget::Mu1 => {
                    let num = 1.0 - a.norm_sqr();
                    let dnum = -norm_sqr_grad(a, da);
                    let w = d - delta * a.conj();
                    let dw = dd - ddelta * a.conj() - delta * da.conj();
                    let den = w.norm() + coupling;
                    let dden = norm_grad(w, dw) + dcoupling;
                    let dmu = if den > 1e-30 {
                        (dnum * den - num * dden) / (den * den)
                    } else {
                        0.0
                    };
                    Ok((num / den, dmu, None, "linear"))
                }
                RfAdjointTarget::Mu2 => {
                    let num = 1.0 - d.norm_sqr();
                    let dnum = -norm_sqr_grad(d, dd);
                    let w = a - delta * d.conj();
                    let dw = da - ddelta * d.conj() - delta * dd.conj();
                    let den = w.norm() + coupling;
                    let dden = norm_grad(w, dw) + dcoupling;
                    let dmu = if den > 1e-30 {
                        (dnum * den - num * dden) / (den * den)
                    } else {
                        0.0
                    };
                    Ok((num / den, dmu, None, "linear"))
                }
                RfAdjointTarget::MsgDb => {
                    let val = 10.0 * (c.norm().max(1e-30) / b.norm().max(1e-30)).log10();
                    let dval = 0.5 * (db_grad(c, dc) - db_grad(b, db));
                    Ok((val, dval, Some(dval), "dB"))
                }
                RfAdjointTarget::MagMsgDb => {
                    let (val, dval) = if b.norm() > 1e-30 {
                        let msg = c.norm().max(1e-30) / b.norm();
                        let dmsg_db = 0.5 * (db_grad(c, dc) - db_grad(b, db));
                        if k >= 1.0 && k.is_finite() {
                            let r = ((k - 1.0) * (k + 1.0)).max(0.0).sqrt();
                            let v = 10.0 * (msg / (k + r)).log10();
                            let dv = if r > 1e-15 {
                                dmsg_db - db10 * (dk / r)
                            } else {
                                dmsg_db
                            };
                            (v, dv)
                        } else {
                            (10.0 * msg.log10(), dmsg_db)
                        }
                    } else {
                        let da2 = (1.0 - a.norm_sqr()).max(1e-30);
                        let dd2 = (1.0 - d.norm_sqr()).max(1e-30);
                        let v = 10.0 * (c.norm_sqr().max(1e-30) / (da2 * dd2)).log10();
                        let dv = db_grad(c, dc)
                            + db10 * (norm_sqr_grad(a, da) / da2 + norm_sqr_grad(d, dd) / dd2);
                        (v, dv)
                    };
                    Ok((val, dval, Some(dval), "dB"))
                }
                _ => unreachable!(),
            }
        }
        RfAdjointTarget::MixedMode { kind, i, j, in_db } => {
            if n < 4 {
                return Err(SchemError::InvalidOp(format!(
                    "mixed-mode S-parameter target requires at least 4 ports, got {n}"
                )));
            }
            let st = eval_mixed_mode(kind, n, s, i, j);
            let dst = eval_mixed_mode(kind, n, ds, i, j);
            let gdb = db_grad(st, dst);
            if in_db {
                Ok((db_val(st), gdb, Some(gdb), "dB"))
            } else {
                Ok((st.norm(), norm_grad(st, dst), Some(gdb), "linear"))
            }
        }
        RfAdjointTarget::CmrrDb | RfAdjointTarget::ImbAmpDb | RfAdjointTarget::ImbPhaseDeg => {
            if n < 3 {
                return Err(SchemError::InvalidOp(format!(
                    "balun metric target requires at least 3 ports, got {n}"
                )));
            }
            let (sa, sb) = balun_pair(n, s);
            let (dsa, dsb) = balun_pair(n, ds);
            match target {
                RfAdjointTarget::CmrrDb => {
                    let sd = sa - sb;
                    let dsd = dsa - dsb;
                    let sc = sa + sb;
                    let dsc = dsa + dsb;
                    let val = 20.0 * (sd.norm().max(1e-18) / sc.norm().max(1e-18)).log10();
                    let dval = if sd.norm() > 1e-18 && sc.norm() > 1e-18 {
                        db_grad(sd, dsd) - db_grad(sc, dsc)
                    } else {
                        0.0
                    };
                    Ok((val, dval, Some(dval), "dB"))
                }
                RfAdjointTarget::ImbAmpDb => {
                    let val = 20.0 * (sa.norm().max(1e-18) / sb.norm().max(1e-18)).log10();
                    let dval = db_grad(sa, dsa) - db_grad(sb, dsb);
                    Ok((val, dval, Some(dval), "dB"))
                }
                RfAdjointTarget::ImbPhaseDeg => {
                    let mut val = (sa.arg() - sb.arg()).to_degrees() - 180.0;
                    while val > 180.0 {
                        val -= 360.0;
                    }
                    while val < -180.0 {
                        val += 360.0;
                    }
                    let d_arg_a = if sa.norm() > 1e-30 {
                        (dsa / sa).im
                    } else {
                        0.0
                    };
                    let d_arg_b = if sb.norm() > 1e-30 {
                        (dsb / sb).im
                    } else {
                        0.0
                    };
                    Ok((val, (d_arg_a - d_arg_b).to_degrees(), None, "deg"))
                }
                _ => unreachable!(),
            }
        }
        RfAdjointTarget::NfDb => Err(SchemError::InvalidOp(
            "nf_db derivative is supplied directly by RustSpice --sp-adjoint metric_adjoints"
                .to_owned(),
        )),
    }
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

/// OSDI models of a run plus the pinned PDK snapshot (`pdk_root` / `pdk_snapshot` metadata) and
/// any explicit mixed-snapshot warnings.
fn resolve_osdi(
    db: &SchematicDb,
    pdk_override: Option<PdkKind>,
    corner: ProcessCorner,
    include_pdk_libs: bool,
    explicit: &[PathBuf],
) -> (Vec<PathBuf>, BTreeMap<String, String>, Vec<Diagnostic>) {
    let mut osdi: Vec<PathBuf> = explicit.to_vec();
    let mut metadata = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let pdk = pdk_override.or_else(|| db.pdk.as_deref().and_then(|s| PdkKind::parse(s).ok()));
    if include_pdk_libs || pdk.is_some() {
        let context = resolve_pdk_context(pdk, corner);
        for p in context.osdi_paths {
            if !osdi.contains(&p) {
                osdi.push(p);
            }
        }
        if let Some(root) = &context.pdk_root {
            metadata.insert("pdk_root".to_owned(), root.to_string_lossy().into_owned());
        }
        if let Some(snapshot) = context.pdk_snapshot {
            metadata.insert("pdk_snapshot".to_owned(), snapshot);
        }
        diagnostics.extend(
            context
                .warnings
                .into_iter()
                .map(|w| Diagnostic::warning("RSCHEM_PDK_MIXED_SNAPSHOT", w)),
        );
    }
    (osdi, metadata, diagnostics)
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

        let (osdi_paths, pdk_metadata, pdk_diagnostics) = resolve_osdi(
            &sim_db,
            req.pdk_override,
            req.corner,
            req.include_pdk_libs,
            &req.osdi_paths,
        );
        diagnostics.extend(pdk_diagnostics);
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
            force_rf_ports: false,
        };

        // RF ports are S-parameter port cards in a `.sp` deck but driven Thevenin sources with
        // a z0 termination in `.tran`: a sheet with both analyses gets one deck per form (the
        // native backend runs every deck; plugins run a single deck).
        let rf_port_split = native
            && has_tran
            && kinds.contains(&AnalysisKind::Sp)
            && sim_db
                .instances
                .iter()
                .any(|(_, i)| i.symbol == "rf_ems:rf_port" && !i.spice_ignore);
        let plans: Vec<DeckPlan> = if rf_port_split
            || (!em_artifacts.is_empty() && touchstone_ok && has_tran && has_non_tran)
        {
            vec![
                DeckPlan {
                    suffix: "",
                    db: with_analyses(&sim_db, |k| k != AnalysisKind::Tran),
                    vector_fit: false,
                },
                DeckPlan {
                    suffix: "_tran",
                    db: with_analyses(&sim_db, |k| k == AnalysisKind::Tran),
                    vector_fit: !em_artifacts.is_empty(),
                },
            ]
        } else if em_artifacts.is_empty() {
            vec![DeckPlan {
                suffix: "",
                db: sim_db.clone(),
                vector_fit: false,
            }]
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
        let mut hb_json_path = None;
        let mut pss_json_path = None;
        let mut sweep_json_path = None;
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
                soa_pdk: req.soa_pdk.clone(),
                strict_soa: req.strict_soa,
                ..RustSpiceRunOptions::default()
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
                if hb_json_path.is_none() && res.hb_json_path.is_some() {
                    hb_json_path = res.hb_json_path;
                }
                if pss_json_path.is_none() && res.pss_json_path.is_some() {
                    pss_json_path = res.pss_json_path;
                }
                if sweep_json_path.is_none() && res.sweep_json_path.is_some() {
                    sweep_json_path = res.sweep_json_path;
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
        dataset.metadata.extend(pdk_metadata);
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
            hb_json_path,
            pss_json_path,
            sweep_json_path,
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
        if let Some((metric_key, peak_spec)) = parse_hb_adjoint_target(target) {
            return self.run_hb_adjoint(db, symbols, req, &metric_key, peak_spec.as_deref());
        }
        match parse_rf_adjoint_target(target) {
            Some(rf_target) if req.with_em || !req.adjoint_params.is_empty() => {
                if req.em_params_files.is_empty() {
                    self.run_sp_param_adjoint(db, symbols, req, rf_target)
                } else {
                    self.run_chained_em_adjoint(db, symbols, req, rf_target)
                }
            }
            Some(_) => Err(SchemError::InvalidOp(format!(
                "RF target `{target}` requires `--with-em --em-params REFDES=params.json` or `--adjoint-params DEV.PARAM`"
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
            force_rf_ports: false,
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
        let (osdi, _, _) = resolve_osdi(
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
            sp_param_gradients: BTreeMap::new(),
            hb_adjoint: None,
        })
    }

    fn prepare_adjoint_em(
        &self,
        db: &SchematicDb,
        req: &AdjointRequest,
    ) -> SchemResult<(Vec<EmBlockArtifact>, BTreeMap<String, String>)> {
        if !req.with_em {
            return Ok((Vec::new(), BTreeMap::new()));
        }
        let blocks = collect_em_blocks(db, None)?;
        if blocks.is_empty() {
            return Ok((Vec::new(), BTreeMap::new()));
        }
        let adapter = RustEmsAdapter::discover(em_cache_config(
            &req.cache_dir,
            req.workspace_root.as_ref(),
            req.sheet_dir.as_ref(),
            &req.device,
            req.threads,
            req.timeout_secs,
        ))?;
        let arts = extract_blocks(&adapter, &blocks, false, false)?;
        let touch = arts
            .iter()
            .map(|a| {
                (
                    a.refdes.clone(),
                    a.touchstone_path.to_string_lossy().into_owned(),
                )
            })
            .collect();
        Ok((arts, touch))
    }

    fn run_sp_param_adjoint(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &AdjointRequest,
        rf_target: RfAdjointTarget,
    ) -> SchemResult<AdjointChainReport> {
        let work_dir = canonical_dir(&req.work_dir)?;
        let (em_artifacts, touch) = self.prepare_adjoint_em(db, req)?;
        let mut sp_db = with_analyses(db, |k| k == AnalysisKind::Sp);
        if sp_db.analyses.is_empty() {
            return Err(SchemError::InvalidOp(
                "`.sp` adjoint requires an enabled `.sp` analysis on the sheet (or `--em-params`)"
                    .to_owned(),
            ));
        }
        if matches!(rf_target, RfAdjointTarget::NfDb) {
            let updated: Vec<AnalysisRec> = sp_db
                .analyses
                .iter()
                .map(|(_, a)| {
                    let mut rec = a.clone();
                    rec.config
                        .insert("noise".to_owned(), serde_json::Value::Bool(true));
                    rec
                })
                .collect();
            for rec in updated {
                sp_db.upsert_analysis(rec);
            }
        }
        let mut opts = self.adjoint_base_options(req, touch)?;
        opts.force_rf_ports = true;
        let net = generate_netlist(&sp_db, symbols, &opts)?;
        let deck = work_dir.join(format!("{}_adjoint_sp.sp", sanitize_ident(&db.name)));
        write_atomic(&deck, net.text.as_bytes())?;
        let (osdi, _, _) = resolve_osdi(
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
            adjoint_params: req.adjoint_params.clone(),
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_pdk_libs: req.include_pdk_libs,
            timeout_secs: req.timeout_secs,
            ..RustSpiceRunOptions::default()
        };
        let res = spice.run_deck(&deck, &work_dir, &ropts, None)?;
        let sp = res.sp.ok_or_else(|| {
            SchemError::SimFailed("RustSpice produced no `.sp` result".to_owned())
        })?;
        let metric_name = sp_metric_adjoint_key(rf_target).ok_or_else(|| {
            SchemError::InvalidOp(format!(
                "circuit-parameter `.sp` adjoint does not yet expose `{}` (use `s11_db`/`s21_db`/`s12_db`/`s22_db`/`rollett_k`/`mag_msg_db`/`nf_db`)",
                req.target.trim()
            ))
        })?;
        let mut sp_param_gradients: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        if let Some(ma) = &sp.metric_adjoints {
            for row in &ma.frequencies {
                if let Some(entry) = row.metrics.get(metric_name) {
                    for (k, &v) in &entry.d_phi_dp {
                        sp_param_gradients.entry(k.clone()).or_default().push(v);
                    }
                }
            }
        }
        Ok(AdjointChainReport {
            target: req.target.trim().to_owned(),
            mode: "sp_param".to_owned(),
            dc_gradients: Vec::new(),
            chained_em_gradients: Vec::new(),
            em_artifacts,
            netlist_path: Some(deck),
            num_ports: sp.num_ports,
            frequencies_hz: sp.frequencies,
            sp_param_gradients,
            hb_adjoint: None,
        })
    }

    fn run_hb_adjoint(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &AdjointRequest,
        metric_key: &str,
        peak_spec: Option<&str>,
    ) -> SchemResult<AdjointChainReport> {
        let work_dir = canonical_dir(&req.work_dir)?;
        let (em_artifacts, touch) = self.prepare_adjoint_em(db, req)?;
        let hb_db = with_analyses(db, |k| k == AnalysisKind::Hb);
        if hb_db.analyses.is_empty() {
            return Err(SchemError::InvalidOp(
                "`.hb` adjoint requires an enabled `.hb` analysis on the sheet".to_owned(),
            ));
        }
        let mut opts = self.adjoint_base_options(req, touch)?;
        opts.force_rf_ports = true;
        let net = generate_netlist(&hb_db, symbols, &opts)?;
        let deck = work_dir.join(format!("{}_adjoint_hb.sp", sanitize_ident(&db.name)));
        write_atomic(&deck, net.text.as_bytes())?;
        let (osdi, _, _) = resolve_osdi(
            db,
            req.pdk_override,
            req.corner,
            req.include_pdk_libs,
            &req.osdi_paths,
        );
        let spice = RustSpiceAdapter::discover()?;
        let base_metric = metric_key
            .split(':')
            .next()
            .unwrap_or(metric_key)
            .to_owned();
        let ropts = RustSpiceRunOptions {
            device: req.device.clone(),
            threads: req.threads,
            osdi_paths: osdi,
            hb_adjoint: true,
            hb_adjoint_metrics: vec![base_metric],
            hb_adjoint_peaks: peak_spec.map(|s| vec![s.to_owned()]).unwrap_or_default(),
            adjoint_params: req.adjoint_params.clone(),
            hb_gmres_threshold: req.hb_gmres_threshold,
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_pdk_libs: req.include_pdk_libs,
            timeout_secs: req.timeout_secs,
            ..RustSpiceRunOptions::default()
        };
        let res = spice.run_deck(&deck, &work_dir, &ropts, None)?;
        Ok(AdjointChainReport {
            target: metric_key.to_owned(),
            mode: "hb".to_owned(),
            dc_gradients: Vec::new(),
            chained_em_gradients: Vec::new(),
            em_artifacts,
            netlist_path: Some(deck),
            num_ports: 0,
            frequencies_hz: Vec::new(),
            sp_param_gradients: BTreeMap::new(),
            hb_adjoint: res.hb_adjoint,
        })
    }

    fn run_chained_em_adjoint(
        &self,
        db: &SchematicDb,
        symbols: &SymbolLibrary,
        req: &AdjointRequest,
        rf_target: RfAdjointTarget,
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
        if matches!(rf_target, RfAdjointTarget::NfDb) {
            config.insert("noise".to_owned(), serde_json::Value::Bool(true));
        }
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
        let (osdi, _, _) = resolve_osdi(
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
            adjoint_params: req.adjoint_params.clone(),
            corner: req.corner,
            pdk_override: req.pdk_override,
            include_pdk_libs: req.include_pdk_libs,
            timeout_secs: req.timeout_secs,
            ..RustSpiceRunOptions::default()
        };
        let res = spice.run_deck(&deck, &work_dir, &ropts, None)?;
        let sp = res.sp.ok_or_else(|| {
            SchemError::SimFailed(
                "RustSpice produced no `.sp` result (does the sheet place rf_ems:rf_port instances?)"
                    .to_owned(),
            )
        })?;
        let n = sp.num_ports;
        match rf_target {
            RfAdjointTarget::SParam { i, j, .. } if n == 0 || i > n || j > n => {
                return Err(SchemError::InvalidOp(format!(
                    "target S{i}{j} is out of range for a {n}-port circuit"
                )));
            }
            RfAdjointTarget::RollettK
            | RfAdjointTarget::Mu1
            | RfAdjointTarget::Mu2
            | RfAdjointTarget::MsgDb
            | RfAdjointTarget::MagMsgDb
                if n < 2 =>
            {
                return Err(SchemError::InvalidOp(format!(
                    "target `{}` requires at least 2 ports, got {n}",
                    req.target.trim()
                )));
            }
            RfAdjointTarget::MixedMode { .. } if n < 4 => {
                return Err(SchemError::InvalidOp(format!(
                    "target `{}` requires at least 4 ports, got {n}",
                    req.target.trim()
                )));
            }
            RfAdjointTarget::CmrrDb | RfAdjointTarget::ImbAmpDb | RfAdjointTarget::ImbPhaseDeg
                if n < 3 =>
            {
                return Err(SchemError::InvalidOp(format!(
                    "target `{}` requires at least 3 ports, got {n}",
                    req.target.trim()
                )));
            }
            _ => {}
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
                    let s_mat: Vec<Complex64> = sp.s_matrices[fi]
                        .iter()
                        .map(|&(re, im)| Complex64::new(re, im))
                        .collect();
                    let s11 = s_at(fi, 0, 0);
                    let ds11 = ds[0];
                    let (s21, ds21) = if n >= 2 {
                        (s_at(fi, 1, 0), ds[n])
                    } else {
                        (Complex64::new(0.0, 0.0), Complex64::new(0.0, 0.0))
                    };
                    let (t_val, dt_dp, dt_db_dp, units) =
                        if matches!(rf_target, RfAdjointTarget::NfDb) {
                            let entry = sp
                                .metric_adjoints
                                .as_ref()
                                .and_then(|ma| ma.frequencies.get(fi))
                                .and_then(|row| row.metrics.get("nf_db"))
                                .ok_or_else(|| {
                                    SchemError::SimFailed(
                                        "RustSpice --sp-adjoint returned no `nf_db` entry"
                                            .to_owned(),
                                    )
                                })?;
                            let blk = entry
                                .d_phi_dy
                                .iter()
                                .find(|b| b.name.eq_ignore_ascii_case(&card))
                                .ok_or_else(|| {
                                    SchemError::SimFailed(format!(
                                        "RustSpice `nf_db` adjoint missing block `{card}`"
                                    ))
                                })?;
                            let g: f64 = blk
                                .d_phi_dy
                                .iter()
                                .zip(&dy)
                                .map(|(&(gre, gim), d)| gre * d.re + gim * d.im)
                                .sum();
                            (entry.value, g, Some(g), "dB")
                        } else {
                            eval_rf_target_adjoint(rf_target, n, &s_mat, &ds)?
                        };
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
                        d_target_db_dp: dt_db_dp,
                        target_value: Some(t_val),
                        d_target_dp: Some(dt_dp),
                        target_units: Some(units.to_owned()),
                    });
                }
            }
        }
        let mut sp_param_gradients: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        if !req.adjoint_params.is_empty()
            && let Some(metric_name) = sp_metric_adjoint_key(rf_target)
            && let Some(ma) = &sp.metric_adjoints
        {
            for row in &ma.frequencies {
                if let Some(entry) = row.metrics.get(metric_name) {
                    for (k, &v) in &entry.d_phi_dp {
                        sp_param_gradients.entry(k.clone()).or_default().push(v);
                    }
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
            sp_param_gradients,
            hb_adjoint: None,
        })
    }
}

fn sp_metric_adjoint_key(target: RfAdjointTarget) -> Option<&'static str> {
    match target {
        RfAdjointTarget::SParam { i: 1, j: 1, .. } => Some("s11_db"),
        RfAdjointTarget::SParam { i: 1, j: 2, .. } => Some("s12_db"),
        RfAdjointTarget::SParam { i: 2, j: 1, .. } => Some("s21_db"),
        RfAdjointTarget::SParam { i: 2, j: 2, .. } => Some("s22_db"),
        RfAdjointTarget::RollettK => Some("rollett_k"),
        RfAdjointTarget::MagMsgDb => Some("mag_msg_db"),
        RfAdjointTarget::NfDb => Some("nf_db"),
        _ => None,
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
        assert_eq!(
            parse_rf_adjoint_target("rollett_k"),
            Some(RfAdjointTarget::RollettK)
        );
        assert_eq!(
            parse_rf_adjoint_target("k_factor()"),
            Some(RfAdjointTarget::RollettK)
        );
        assert_eq!(parse_rf_adjoint_target("k"), None);
        assert_eq!(parse_rf_adjoint_target("mu_1"), Some(RfAdjointTarget::Mu1));
        assert_eq!(parse_rf_adjoint_target("mu_2"), Some(RfAdjointTarget::Mu2));
        assert_eq!(
            parse_rf_adjoint_target("msg_db"),
            Some(RfAdjointTarget::MsgDb)
        );
        assert_eq!(
            parse_rf_adjoint_target("mag_msg_db"),
            Some(RfAdjointTarget::MagMsgDb)
        );
        assert_eq!(
            parse_rf_adjoint_target("gmax_db"),
            Some(RfAdjointTarget::MagMsgDb)
        );
        assert_eq!(
            parse_rf_adjoint_target("cmrr_db"),
            Some(RfAdjointTarget::CmrrDb)
        );
        assert_eq!(
            parse_rf_adjoint_target("imb_amp_db"),
            Some(RfAdjointTarget::ImbAmpDb)
        );
        assert_eq!(
            parse_rf_adjoint_target("imb_phase_deg"),
            Some(RfAdjointTarget::ImbPhaseDeg)
        );
        assert_eq!(
            parse_rf_adjoint_target("db(sdd21)"),
            Some(RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Sdd,
                i: 2,
                j: 1,
                in_db: true,
            })
        );
        assert_eq!(
            parse_rf_adjoint_target("scd(2,1)"),
            Some(RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Scd,
                i: 2,
                j: 1,
                in_db: false,
            })
        );
    }

    #[test]
    fn rf_target_adjoints_match_central_fd() {
        let h = 1e-6;
        // 2-port stable (K > 1) and potentially unstable (K < 1) matrices.
        let cases_2p: &[(&str, [Complex64; 4])] = &[
            (
                "stable",
                [
                    Complex64::new(0.25, -0.30),
                    Complex64::new(0.05, 0.08),
                    Complex64::new(2.10, -1.40),
                    Complex64::new(-0.18, 0.22),
                ],
            ),
            (
                "unstable",
                [
                    Complex64::new(0.65, -0.40),
                    Complex64::new(0.18, 0.12),
                    Complex64::new(2.80, -0.90),
                    Complex64::new(-0.55, 0.35),
                ],
            ),
        ];
        let ds2 = [
            Complex64::new(0.13, -0.27),
            Complex64::new(-0.04, 0.09),
            Complex64::new(0.31, 0.17),
            Complex64::new(-0.22, -0.08),
        ];
        for (label, s0) in cases_2p {
            let sp: Vec<Complex64> = s0.iter().zip(&ds2).map(|(a, b)| a + b * h).collect();
            let sm: Vec<Complex64> = s0.iter().zip(&ds2).map(|(a, b)| a - b * h).collect();
            let z = [Complex64::new(0.0, 0.0); 4];
            for target in [
                RfAdjointTarget::SParam {
                    i: 2,
                    j: 1,
                    in_db: true,
                },
                RfAdjointTarget::SParam {
                    i: 1,
                    j: 1,
                    in_db: false,
                },
                RfAdjointTarget::RollettK,
                RfAdjointTarget::Mu1,
                RfAdjointTarget::Mu2,
                RfAdjointTarget::MsgDb,
                RfAdjointTarget::MagMsgDb,
            ] {
                let (_, g, _, _) = eval_rf_target_adjoint(target, 2, s0, &ds2).expect(label);
                let (vp, _, _, _) = eval_rf_target_adjoint(target, 2, &sp, &z).expect(label);
                let (vm, _, _, _) = eval_rf_target_adjoint(target, 2, &sm, &z).expect(label);
                let fd = (vp - vm) / (2.0 * h);
                let rel = (g - fd).abs() / fd.abs().max(1.0);
                assert!(
                    rel <= 1e-8,
                    "{label} {target:?}: adj={g:.12e} fd={fd:.12e} rel={rel:.3e}"
                );
            }
        }
        // 4-port slightly imbalanced balun/differential matrix.
        let mut s4 = [Complex64::new(0.0, 0.0); 16];
        let mut ds4 = [Complex64::new(0.0, 0.0); 16];
        for idx in 0..16 {
            let r = idx / 4;
            let c = idx % 4;
            let sign = if (r == 3) ^ (c == 1) { -1.0 } else { 1.0 };
            s4[idx] = Complex64::new(
                sign * (0.12 + 0.03 * (idx as f64)),
                0.07 - 0.02 * (r as f64),
            );
            ds4[idx] = Complex64::new(0.05 * ((idx % 5) as f64 - 2.0), -0.04 * ((idx % 3) as f64));
        }
        let sp: Vec<Complex64> = s4.iter().zip(&ds4).map(|(a, b)| a + b * h).collect();
        let sm: Vec<Complex64> = s4.iter().zip(&ds4).map(|(a, b)| a - b * h).collect();
        let z4 = [Complex64::new(0.0, 0.0); 16];
        for target in [
            RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Sdd,
                i: 2,
                j: 1,
                in_db: true,
            },
            RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Sdd,
                i: 1,
                j: 1,
                in_db: false,
            },
            RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Scc,
                i: 2,
                j: 1,
                in_db: true,
            },
            RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Sdc,
                i: 2,
                j: 1,
                in_db: true,
            },
            RfAdjointTarget::MixedMode {
                kind: MixedModeKind::Scd,
                i: 2,
                j: 1,
                in_db: true,
            },
            RfAdjointTarget::CmrrDb,
            RfAdjointTarget::ImbAmpDb,
            RfAdjointTarget::ImbPhaseDeg,
        ] {
            let (_, g, _, _) = eval_rf_target_adjoint(target, 4, &s4, &ds4).expect("4p");
            let (vp, _, _, _) = eval_rf_target_adjoint(target, 4, &sp, &z4).expect("4p");
            let (vm, _, _, _) = eval_rf_target_adjoint(target, 4, &sm, &z4).expect("4p");
            let fd = (vp - vm) / (2.0 * h);
            let rel = (g - fd).abs() / fd.abs().max(1.0);
            assert!(
                rel <= 1e-8,
                "4p {target:?}: adj={g:.12e} fd={fd:.12e} rel={rel:.3e}"
            );
        }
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
