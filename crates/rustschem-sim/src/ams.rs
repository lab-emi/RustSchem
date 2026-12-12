// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Native AMS adapter. Paths in a v2 sheet are relative to that sheet. The
//! simulation partition includes bench devices, unlike implementation export.
use crate::{
    MixedDataset, SimRequest, SimulationBus,
    hdl::{discover, source_hash},
    mixed::read_json,
    plugin::{BoundedExit, run_bounded},
    rustems::write_atomic,
};
use rustschem_core::{
    AnalysisKind, ResourceLimits, SchemError, SchemResult, parse_si_number, v2::*,
};
use rustschem_formats::partition::partition_for_sim;
use rustschem_layout::mixed::resolve_bits;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct RustEdaAmsAdapter {
    pub executable: PathBuf,
}
impl RustEdaAmsAdapter {
    pub fn discover() -> SchemResult<Self> {
        let executable = discover("RUSTEDA_AMS_BIN", "RustEDA", "rusteda-ams")
            .filter(|p| p.is_file())
            .ok_or_else(|| SchemError::SimUnavailable("rusteda-ams".into()))?;
        Ok(Self { executable })
    }
    pub fn run(
        &self,
        manifest: &Path,
        req: &SimRequest,
        limits: &ResourceLimits,
    ) -> SchemResult<MixedDataset> {
        let mut cmd = Command::new(&self.executable);
        let out = &req.work_dir;
        cmd.arg("run")
            .arg(manifest)
            .arg("--out")
            .arg(out)
            .args(["--format", "json"]);
        if req.threads > 0 {
            cmd.arg("--threads").arg(req.threads.to_string());
        }
        for (k, v) in &req.param_overrides {
            cmd.arg("--param").arg(format!("{k}={v}"));
        }
        let timeout = Duration::from_secs(req.timeout_secs.min(limits.max_subprocess_timeout_secs));
        match run_bounded(
            cmd,
            timeout,
            (limits.max_subprocess_output_mib as u64) << 20,
            &|| req.cancel.as_ref().is_some_and(|c| c.is_cancelled()),
        )? {
            BoundedExit::Exited { code: 0, .. } => {}
            BoundedExit::Exited {
                code,
                stdout,
                stderr,
            } => {
                return Err(SchemError::SimFailed(format!(
                    "rusteda-ams exited {code}: {} {}",
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr)
                )));
            }
            other => return Err(SchemError::SimFailed(format!("rusteda-ams: {other:?}"))),
        }
        let dataset = MixedDataset::load_path(&out.join("mixed_dataset.json"), limits)?;
        let run = json!({"schema":"rustschem.run.v1","backend":"rusteda-ams","name":dataset.name,
            "mixed_dataset":"mixed_dataset.json","analog_raw":dataset.analog_raw,"digest_sha256":dataset.digest_sha256});
        write_atomic(&out.join("run.json"), canonical(&run)?.as_bytes())?;
        Ok(dataset)
    }
}

#[derive(serde::Deserialize)]
struct Header {
    schema: String,
}

impl SimulationBus {
    /// Detect inputs by schema so a v1 sheet saved as JSON keeps its normal backend.
    pub fn requires_ams(path: &Path, limits: &ResourceLimits) -> SchemResult<bool> {
        let header: Header = read_json(path, limits)?;
        Ok(matches!(
            header.schema.as_str(),
            SHEET_SCHEMA_V2 | "rusteda.ams-run.v1"
        ))
    }
    pub fn is_mixed(sheet: &SheetDoc) -> bool {
        let kinds = sheet
            .instances
            .iter()
            .filter_map(|i| sheet.cells.get(i.cell()).map(|c| c.kind));
        kinds.clone().any(|k| k == CellKind::DigitalRtl)
            && kinds.into_iter().any(|k| k != CellKind::DigitalRtl)
    }
    /// Run either a native AMS bench or a mixed v2 sheet. Never send a mixed sheet
    /// through the v1 SPICE-only netlister.
    pub fn run_mixed(
        &self,
        path: &Path,
        config: &str,
        req: &SimRequest,
        limits: &ResourceLimits,
    ) -> SchemResult<MixedDataset> {
        if !matches!(req.backend.as_str(), "rusteda-ams" | "auto") {
            return Err(invalid("mixed sheets require rusteda-ams"));
        }
        ViewConfig::preset(config)?;
        let path = path
            .canonicalize()
            .map_err(|e| SchemError::Io(e.to_string()))?;
        let header: Header = read_json(&path, limits)?;
        let manifest = if header.schema == "rusteda.ams-run.v1" {
            if config == "extracted" {
                return Err(SchemError::ExtractedLocked(
                    "extracted requires a v2 sheet with signed-off abstract references".into(),
                ));
            }
            path
        } else {
            check_schema(&header.schema, SHEET_SCHEMA_V2)?;
            let doc: SheetDoc = read_json(&path, limits)?;
            doc.validate(limits)?;
            if !Self::is_mixed(&doc) {
                return Err(invalid("expected electrical and digital partitions"));
            }
            let base = path
                .parent()
                .ok_or_else(|| invalid("missing sheet directory"))?;
            prepare_run(&doc, base, config, req, limits)?
        };
        RustEdaAmsAdapter::discover()?.run(&manifest, req, limits)
    }
}

fn seconds(cfg: &BTreeMap<String, Value>, keys: &[&str], default: f64) -> SchemResult<f64> {
    let Some(v) = keys.iter().find_map(|k| cfg.get(*k)) else {
        return Ok(default);
    };
    let s = match v {
        Value::String(s) => parse_si_number(s)?,
        _ => v.as_f64().unwrap_or_default(),
    };
    if s.is_finite() && s > 0.0 {
        Ok(s)
    } else {
        Err(invalid("invalid transient time"))
    }
}

fn node(net: &str) -> String {
    if net == "0" {
        "0".into()
    } else {
        escape_spice(net)
    }
}

fn bridges(doc: &SheetDoc, deck: &mut String) -> SchemResult<(Value, Vec<Value>)> {
    let mut power = json!({});
    let mut grounds = BTreeSet::new();
    let mut supplies = BTreeMap::new();
    for (id, d) in &doc.power_domains {
        let (hi, lo) = (node(&d.supply_net), node(&d.ground_net));
        if lo != "0" && grounds.insert(lo.clone()) {
            writeln!(deck, "Vgnd_{} {lo} 0 0", grounds.len()).unwrap();
        }
        let binding = (lo.clone(), d.nominal_v);
        if let Some(old) = supplies.insert(hi.clone(), binding.clone()) {
            if binding != old {
                return Err(invalid("conflicting nominal rail bindings"));
            }
        } else {
            writeln!(deck, "Vdd_{} {hi} {lo} {}", supplies.len(), d.nominal_v).unwrap();
        }
        power[id] = json!({"supply_net":hi,"ground_net":lo,"nominal_v":d.nominal_v});
    }
    let mut bridges = vec![];
    for (n, b) in doc.bridge_policies.iter().enumerate() {
        let d = doc
            .power_domains
            .get(&b.domain_id)
            .ok_or_else(|| invalid("unknown bridge power domain"))?;
        let analog = node(&b.analog_net);
        let mut port = b.digital_signal.as_str();
        let mut bit = None;
        if let Some((bus, idx)) = port.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
            bit = Some(
                idx.parse::<i64>()
                    .map_err(|_| invalid("invalid bridge bit"))?,
            );
            port = bus;
        }
        let mut v = json!({"bridge_id":b.bridge_id,"domain_id":b.domain_id,"analog_net":analog,"kind":b.kind,"digital_port":port,"bit_index":bit});
        for (k, s) in &b.params {
            v[k] = match k.as_str() {
                "x_mode" | "r_hi_resistor" | "r_lo_resistor" => json!(s),
                "t_delay_fs" | "tr_fs" | "tf_fs" => json!(
                    s.parse::<u64>()
                        .map_err(|_| invalid("expected integer femtoseconds"))?
                ),
                "bit_index" => json!(s.parse::<i64>().map_err(|_| invalid("invalid bit index"))?),
                "r_on_ohm" | "r_off_ohm" | "v_hi_frac" | "v_lo_frac" => json!(parse_si_number(s)?),
                _ => return Err(invalid(format!("unsupported bridge parameter {k}"))),
            };
        }
        if b.kind != BridgeKind::A2d {
            for (side, rail) in [("hi", &d.supply_net), ("lo", &d.ground_net)] {
                let key = format!("r_{side}_resistor");
                let r = b
                    .params
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| format!("R__ams_{side}_{n}"));
                if !r.to_ascii_lowercase().starts_with('r')
                    || !r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return Err(invalid("invalid resistor identifier"));
                }
                let resistance = v["r_off_ohm"].as_f64().unwrap_or(1e9);
                writeln!(deck, "{r} {analog} {} {resistance}", node(rail)).unwrap();
                v[key] = json!(r);
            }
        }
        bridges.push(v);
    }
    Ok((power, bridges))
}

/// Check the closure of imported sources for both export and native co-simulation.
pub fn validate_sources(doc: &SheetDoc, base: &Path) -> SchemResult<()> {
    for c in doc.cells.values() {
        if let Some(src) = &c.va {
            let roots = [base.join(
                c.views
                    .get("va_source")
                    .ok_or_else(|| invalid("missing model source"))?,
            )];
            let includes = src
                .includes
                .iter()
                .map(|p| base.join(p))
                .collect::<Vec<_>>();
            if source_hash(&roots, &includes, &src.defines, &[])? != src.sources_sha256 {
                return Err(invalid(
                    "stale Verilog-A source or include; recompile before handoff",
                ));
            }
        }
        if let Some(src) = &c.rtl {
            let paths = |names: &[String]| names.iter().map(|n| base.join(n)).collect::<Vec<_>>();
            if source_hash(
                &paths(&src.files),
                &paths(&src.includes),
                &src.defines,
                &src.params,
            )? != src.rtl_sources_sha256
            {
                return Err(invalid("stale RTL; sync first"));
            }
        }
    }
    Ok(())
}

fn prepare_run(
    sheet: &SheetDoc,
    base: &Path,
    config: &str,
    req: &SimRequest,
    limits: &ResourceLimits,
) -> SchemResult<PathBuf> {
    let graph = resolve_bits(sheet, limits)?;
    let bundle = partition_for_sim(sheet, &graph, base, config)?;
    validate_sources(sheet, base)?;
    let design: Value = parse(&bundle.design)?;
    let bindings: Value = parse(&bundle.bindings)?;
    let out = &req.work_dir;
    fs::create_dir_all(out).map_err(|e| SchemError::Io(e.to_string()))?;
    let mut deck = bundle.analog;
    let (power, bridges) = bridges(sheet, &mut deck)?;
    deck.push_str(".end\n");
    let cfg = sheet
        .analyses
        .iter()
        .find(|a| a.enabled && a.kind == AnalysisKind::Tran)
        .map(|a| a.config.clone())
        .unwrap_or_default();
    let stop = match cfg.get("stop_time_fs") {
        Some(v) => v.as_u64().ok_or_else(|| invalid("invalid stop_time_fs"))?,
        None => (seconds(&cfg, &["t_stop", "stop"], 1e-6)? * 1e15).round() as u64,
    };
    let step = seconds(&cfg, &["tstep_s", "t_step", "step"], 1e-9)?;
    let mut digital = json!({});
    let mut sources = BTreeSet::new();
    let mut includes = BTreeSet::new();
    let mut defines = BTreeMap::new();
    let mut osdi: BTreeSet<_> = req
        .osdi_paths
        .iter()
        .map(|p| std::path::absolute(p).map_err(|e| SchemError::Io(e.to_string())))
        .collect::<SchemResult<_>>()?;
    let mut rtl = Vec::new();
    for i in design["instances"]
        .as_array()
        .ok_or_else(|| invalid("missing instances"))?
    {
        let path = i["hier_path"]
            .as_str()
            .ok_or_else(|| invalid("missing instance path"))?;
        let binding = &bindings["instances"][path];
        let cell = &sheet.cells[i["cell_id"]
            .as_str()
            .ok_or_else(|| invalid("missing cell"))?];
        let artifact = base.join(
            binding["artifact"]
                .as_str()
                .ok_or_else(|| invalid("missing artifact"))?,
        );
        match binding["view"].as_str() {
            Some("verilog_a") => {
                osdi.insert(artifact);
            }
            Some("mapped" | "rtl") => {
                rtl.push(&cell.name);
                if binding["view"] == "mapped" {
                    sources.insert(artifact);
                    if let Some(sdf) = cell.views.get("sdf") {
                        if digital["sdf"].is_string() {
                            return Err(invalid("multiple SDFs require a combined digital top"));
                        }
                        digital["sdf"] = json!(base.join(sdf));
                    }
                } else if let Some(src) = &cell.rtl {
                    sources.extend(src.files.iter().map(|s| base.join(s)));
                    includes.extend(src.includes.iter().map(|s| base.join(s)));
                    for d in &src.defines {
                        let (k, v) = d.split_once('=').unwrap_or((d, "1"));
                        defines.insert(k, v);
                    }
                } else {
                    sources.insert(artifact);
                }
            }
            _ => {}
        }
    }
    let top = if rtl.len() == 1
        && !sheet
            .ports
            .iter()
            .any(|p| p.discipline == Discipline::Logic)
    {
        rtl[0]
    } else {
        sources.insert(PathBuf::from("digital.sv"));
        &sheet.name
    };
    digital["top"] = json!(top);
    digital["sources"] = json!(sources);
    digital["includes"] = json!(includes);
    digital["defines"] = json!(defines);
    if let Some(libs) = cfg.get("libs") {
        let libs: Vec<PathBuf> = serde_json::from_value(libs.clone())
            .map_err(|_| invalid("libs must contain digital library paths"))?;
        digital["libs"] = json!(libs.iter().map(|p| base.join(p)).collect::<Vec<_>>());
    }
    for key in [
        "clock",
        "clocks",
        "stimulus",
        "sdf_scope",
        "sdf_corner",
        "vcd",
    ] {
        if let Some(v) = cfg.get(key) {
            digital[key] = v.clone()
        }
    }
    let extra = req
        .extra_includes
        .iter()
        .map(std::path::absolute)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| SchemError::Io(e.to_string()))?;
    let mut run = json!({"schema":"rusteda.ams-run.v1","name":design["top"],"stop_time_fs":stop,"tstep_s":step,
        "analog":{"netlist":"analog.sp","osdi":osdi,"includes":extra,"params":sheet.params,"pdk":req.pdk_override.map(|p|p.canonical_name()).or(sheet.pdk.as_deref()),"corner":sheet.corner.as_deref().unwrap_or(req.corner.as_str())},
        "digital":digital,"power_domains":power,"bridges":bridges});
    for key in ["record_signals", "crossing_tol_fs", "max_delta_cycles"] {
        if let Some(v) = cfg.get(key) {
            run[key] = v.clone()
        }
    }
    for key in ["uic", "reltol", "vntol", "trtol", "method"] {
        if let Some(v) = cfg.get(key) {
            run["analog"][key] = v.clone()
        }
    }
    if ["tmax_s", "t_max", "max"]
        .iter()
        .any(|k| cfg.contains_key(*k))
    {
        run["tmax_s"] = json!(seconds(&cfg, &["tmax_s", "t_max", "max"], step)?)
    }
    for (name, text) in [
        ("ams_design.json", bundle.design),
        ("bindings.json", bundle.bindings),
        ("analog.sp", deck),
        ("digital.sv", bundle.digital),
        ("ams_run.json", canonical(&run)?),
    ] {
        write_atomic(&out.join(name), text.as_bytes())?;
    }
    Ok(out.join("ams_run.json"))
}
