// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Native `RustEMS` EM extraction, passive Vector-Fit SPICE macromodel synthesis,
//! SHA-256 content-addressed EM cache, overlay export, and EM adjoint wrapper.
//!
//! Cache layout (`<cache_dir>/<sha256>/`): `model.sNp`, optional `macro.sp` (passive Vector-Fit
//! `.subckt`), optional `overlay.json`, and `meta.json` (written last, the commit marker). A
//! cache hit never spawns `rustems`.

#![deny(unsafe_code)]

use std::env;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use num_complex::Complex64;
use rustschem_core::{EmBlockSpec, ResourceLimits, SchemError, SchemResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::plugin::{BoundedExit, run_bounded};

/// Cache entry schema written to `meta.json`.
const EM_CACHE_SCHEMA: &str = "rustschem.emcache.v1";
/// Captured stdout/stderr cap for `rustems` invocations.
const RUSTEMS_OUTPUT_CAP: u64 = 64 * 1024 * 1024;
/// Ancestor levels searched when resolving relative EM source paths.
const RESOLVE_ANCESTOR_LEVELS: usize = 6;

/// Configuration for the content-addressed EM extraction cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmCacheConfig {
    pub cache_dir: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub sheet_dir: Option<PathBuf>,
    pub device: String,
    pub threads: usize,
    /// Wall-clock timeout per `rustems` invocation (seconds).
    pub timeout_secs: u64,
}

impl Default for EmCacheConfig {
    fn default() -> Self {
        Self {
            cache_dir: PathBuf::from(".work/rustschem-cache/em"),
            workspace_root: None,
            sheet_dir: None,
            device: "auto".to_owned(),
            threads: 0,
            timeout_secs: 900,
        }
    }
}

/// Cached or freshly extracted artifacts for a single EM block instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmBlockArtifact {
    pub refdes: String,
    pub cache_key: String,
    pub cache_hit: bool,
    pub touchstone_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spice_subckt_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subckt_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay_path: Option<PathBuf>,
    pub passivity_ok: Option<bool>,
    pub reciprocity_ok: Option<bool>,
}

/// Sensitivity entry for a single EM geometry/material parameter across frequency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmParamGradEntry {
    pub param_name: String,
    pub frequencies_hz: Vec<f64>,
    pub num_ports: usize,
    /// Row-major `N x N` complex `dS/dp` per frequency point.
    pub ds_dp: Vec<Vec<(f64, f64)>>,
    /// Row-major `N x N` complex `dZ/dp` per frequency point.
    pub dz_dp: Vec<Vec<(f64, f64)>>,
    /// Row-major `N x N` complex `dY/dp` per frequency point (computed via `-Y dZ/dp Y`).
    pub dy_dp: Vec<Vec<(f64, f64)>>,
    pub dl_nh_dp: Vec<f64>,
    pub dq_dp: Vec<f64>,
}

/// Result of running `rustems adjoint` on an EM block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RustEmsAdjointResult {
    pub refdes: String,
    pub touchstone_path: PathBuf,
    pub gradients: Vec<EmParamGradEntry>,
}

/// `meta.json` commit record of a cache entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CacheMeta {
    schema: String,
    cache_key: String,
    num_ports: usize,
    touchstone: String,
    #[serde(default)]
    macro_spice: Option<String>,
    #[serde(default)]
    subckt_name: Option<String>,
    #[serde(default)]
    overlay: Option<String>,
    #[serde(default)]
    passivity_ok: Option<bool>,
    #[serde(default)]
    reciprocity_ok: Option<bool>,
    tier: String,
    f_start_ghz: f64,
    f_stop_ghz: f64,
    points: usize,
}

/// Parsed `rustems adjoint --out` gradient report (subset of `ParamGradientReport`).
#[derive(Debug, Deserialize)]
struct EmsGradReport {
    name: String,
    per_freq: Vec<EmsFreqGrad>,
}

#[derive(Debug, Deserialize)]
struct EmsComplex {
    re: f64,
    im: f64,
}

#[derive(Debug, Deserialize)]
struct EmsFreqGrad {
    freq_hz: f64,
    ds_dp: Vec<EmsComplex>,
    dz_dp: Vec<EmsComplex>,
    #[serde(default)]
    dl_nh_dp: f64,
    #[serde(default)]
    dq_dp: f64,
}

/// Effective solve settings of an EM block (spec values with defaults applied).
#[derive(Debug, Clone, PartialEq)]
pub struct EmSolveSettings {
    pub tier: String,
    pub f_start_ghz: f64,
    pub f_stop_ghz: f64,
    pub points: usize,
}

impl EmSolveSettings {
    /// Apply `rustems` defaults (`auto`, 1–30 GHz, 30 points) to an [`EmBlockSpec`].
    pub fn from_spec(spec: &EmBlockSpec) -> SchemResult<Self> {
        let tier = match spec
            .tier
            .as_deref()
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "auto" => "auto",
            "peec" => "peec",
            "full_wave" | "full-wave" | "fullwave" | "mpie" => "full-wave",
            other => {
                return Err(SchemError::InvalidOp(format!(
                    "unsupported EM solver tier `{other}` (expected auto, peec, full_wave)"
                )));
            }
        }
        .to_owned();
        let f_start_ghz = spec.f_start_ghz.unwrap_or(1.0);
        let f_stop_ghz = spec.f_stop_ghz.unwrap_or(30.0);
        let points = spec.points.unwrap_or(30).max(1);
        if !(f_start_ghz.is_finite() && f_stop_ghz.is_finite())
            || f_start_ghz <= 0.0
            || f_stop_ghz < f_start_ghz
        {
            return Err(SchemError::InvalidOp(format!(
                "invalid EM sweep {f_start_ghz}..{f_stop_ghz} GHz"
            )));
        }
        if points > 100_000 {
            return Err(SchemError::ResourceLimit {
                resource: "em_points",
                actual: points,
                limit: 100_000,
            });
        }
        Ok(Self {
            tier,
            f_start_ghz,
            f_stop_ghz,
            points,
        })
    }
}

/// Adapter orchestrating the `rustems` CLI binary with SHA-256 content caching.
#[derive(Debug, Clone)]
pub struct RustEmsAdapter {
    pub executable: PathBuf,
    pub config: EmCacheConfig,
}

fn io_err(path: &Path, e: &std::io::Error) -> SchemError {
    SchemError::Io(format!("{}: {e}", path.display()))
}

/// Atomically write `bytes` to `dest` (sibling `NamedTempFile` + fsync + persist).
pub(crate) fn write_atomic(dest: &Path, bytes: &[u8]) -> SchemResult<()> {
    let dir = dest
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| io_err(dir, &e))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| io_err(dir, &e))?;
    tmp.write_all(bytes).map_err(|e| io_err(dest, &e))?;
    tmp.as_file().sync_all().map_err(|e| io_err(dest, &e))?;
    tmp.persist(dest).map_err(|e| io_err(dest, &e.error))?;
    Ok(())
}

fn path_arg(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Extract the first `.subckt <name>` declared in a SPICE macromodel.
#[must_use]
pub fn first_subckt_name(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut toks = line.split_whitespace();
        let kw = toks.next()?;
        kw.eq_ignore_ascii_case(".subckt")
            .then(|| toks.next().map(str::to_owned))
            .flatten()
    })
}

impl RustEmsAdapter {
    pub fn discover(config: EmCacheConfig) -> SchemResult<Self> {
        let manifests = crate::registry::builtin_simulator_manifests();
        let manifest = manifests
            .get("rustems")
            .ok_or_else(|| SchemError::SimUnavailable("rustems".to_owned()))?;
        let (exe, _) = crate::registry::resolve_simulator_executable(manifest)
            .ok_or_else(|| SchemError::SimUnavailable("rustems".to_owned()))?;
        Ok(Self {
            executable: exe,
            config,
        })
    }

    /// Resolve a (possibly relative) EM input path against the sheet directory, the workspace
    /// root, and the current directory (and up to six ancestors of each, nearest first).
    pub fn resolve_input_path(&self, raw: &str) -> SchemResult<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(SchemError::InvalidOp(
                "EM input path must be non-empty".to_owned(),
            ));
        }
        let rel = Path::new(trimmed);
        if rel.is_absolute() {
            return if rel.is_file() {
                Ok(rel.to_path_buf())
            } else {
                Err(SchemError::NotFound {
                    kind: "em_source",
                    name: trimmed.to_owned(),
                })
            };
        }
        let mut bases: Vec<PathBuf> = Vec::new();
        bases.extend(self.config.sheet_dir.iter().cloned());
        bases.extend(self.config.workspace_root.iter().cloned());
        bases.extend(env::current_dir().ok());
        for base in &bases {
            for ancestor in base.ancestors().take(RESOLVE_ANCESTOR_LEVELS) {
                let candidate = ancestor.join(rel);
                if candidate.is_file() {
                    return Ok(candidate.canonicalize().unwrap_or(candidate));
                }
            }
        }
        Err(SchemError::NotFound {
            kind: "em_source",
            name: trimmed.to_owned(),
        })
    }

    /// Deterministic SHA-256 cache key of an EM block (content + solve settings + requested outputs).
    pub fn cache_key(
        &self,
        spec: &EmBlockSpec,
        need_passive_subckt: bool,
        need_overlay: bool,
    ) -> SchemResult<String> {
        let settings = EmSolveSettings::from_spec(spec)?;
        let limits = ResourceLimits::default();
        let mut h = Sha256::new();
        let mut field = |tag: &str, bytes: &[u8]| {
            h.update(tag.as_bytes());
            h.update([0u8]);
            h.update((bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        };
        field("schema", EM_CACHE_SCHEMA.as_bytes());
        let read_bounded = |p: &Path| -> SchemResult<Vec<u8>> {
            let len = fs::metadata(p).map_err(|e| io_err(p, &e))?.len();
            limits.check_usize(
                "file_bytes",
                usize::try_from(len).unwrap_or(usize::MAX),
                limits.max_file_bytes,
            )?;
            fs::read(p).map_err(|e| io_err(p, &e))
        };
        let source = self.resolve_input_path(&spec.source)?;
        field("source", &read_bounded(&source)?);
        match &spec.ports {
            Some(p) => {
                let ports = self.resolve_input_path(p)?;
                field("ports", &read_bounded(&ports)?);
            }
            None => field("ports", b"<none>"),
        }
        field("stackup", spec.stackup.trim().as_bytes());
        // A custom stackup JSON file contributes its bytes, not just its name.
        if spec.stackup.trim().to_ascii_lowercase().ends_with(".json") {
            let stack = self.resolve_input_path(&spec.stackup)?;
            field("stackup_file", &read_bounded(&stack)?);
        }
        field("tier", settings.tier.as_bytes());
        field("f_start_ghz", &settings.f_start_ghz.to_bits().to_le_bytes());
        field("f_stop_ghz", &settings.f_stop_ghz.to_bits().to_le_bytes());
        field("points", &(settings.points as u64).to_le_bytes());
        for (k, v) in &spec.params {
            field("param", k.as_bytes());
            field("value", &v.to_bits().to_le_bytes());
        }
        field("need_passive_subckt", &[u8::from(need_passive_subckt)]);
        field("need_overlay", &[u8::from(need_overlay)]);
        Ok(format!("{:x}", h.finalize()))
    }

    /// Look up a committed cache entry that contains every requested artifact.
    fn cache_lookup(
        &self,
        refdes: &str,
        key: &str,
        need_passive_subckt: bool,
        need_overlay: bool,
    ) -> Option<EmBlockArtifact> {
        // Canonical so cached artifact paths stay valid when the simulator runs in another
        // working directory (the configured cache dir may be relative to the caller's CWD).
        let dir = fs::canonicalize(self.config.cache_dir.join(key)).ok()?;
        let text = fs::read_to_string(dir.join("meta.json")).ok()?;
        let meta: CacheMeta = serde_json::from_str(&text).ok()?;
        if meta.schema != EM_CACHE_SCHEMA || meta.cache_key != key {
            return None;
        }
        // A tampered `meta.json` must not redirect the cache outside its own entry directory.
        let names = [
            Some(&meta.touchstone),
            meta.macro_spice.as_ref(),
            meta.overlay.as_ref(),
        ];
        if !names.into_iter().flatten().all(|n| is_plain_file_name(n)) {
            return None;
        }
        let touchstone = dir.join(&meta.touchstone);
        if !touchstone.is_file() {
            return None;
        }
        let spice = meta.macro_spice.as_ref().map(|m| dir.join(m));
        let overlay = meta.overlay.as_ref().map(|o| dir.join(o));
        if need_passive_subckt && !spice.as_ref().is_some_and(|p| p.is_file()) {
            return None;
        }
        if need_overlay && !overlay.as_ref().is_some_and(|p| p.is_file()) {
            return None;
        }
        Some(EmBlockArtifact {
            refdes: refdes.to_owned(),
            cache_key: key.to_owned(),
            cache_hit: true,
            touchstone_path: touchstone,
            spice_subckt_path: spice.filter(|p| p.is_file()),
            subckt_name: meta.subckt_name,
            overlay_path: overlay.filter(|p| p.is_file()),
            passivity_ok: meta.passivity_ok,
            reciprocity_ok: meta.reciprocity_ok,
        })
    }

    /// Run `rustems` with `args` under the configured timeout; returns parsed stdout JSON.
    fn run_rustems(&self, args: &[String], what: &str) -> SchemResult<serde_json::Value> {
        let mut cmd = Command::new(&self.executable);
        cmd.args(args)
            .args(["--device", &self.config.device])
            .args(["--threads", &self.config.threads.to_string()])
            .args(["--format", "json"]);
        let timeout = Duration::from_secs(self.config.timeout_secs.max(1));
        match run_bounded(cmd, timeout, RUSTEMS_OUTPUT_CAP, &|| false)? {
            BoundedExit::Exited {
                code,
                stdout,
                stderr,
            } => {
                let parsed: Option<serde_json::Value> = serde_json::from_slice(&stdout).ok();
                if code != 0 {
                    let detail = parsed
                        .as_ref()
                        .and_then(|v| v.get("diagnostic"))
                        .map(ToString::to_string)
                        .unwrap_or_else(|| tail(&String::from_utf8_lossy(&stderr), 2000));
                    return Err(SchemError::SimFailed(format!(
                        "rustems {what} exited with code {code}: {detail}"
                    )));
                }
                parsed.ok_or_else(|| {
                    SchemError::SimFailed(format!("rustems {what} emitted non-JSON output"))
                })
            }
            BoundedExit::TimedOut => Err(SchemError::SimFailed(format!(
                "rustems {what} exceeded {}s timeout and was killed",
                timeout.as_secs()
            ))),
            BoundedExit::Cancelled => Err(SchemError::InvalidOp(format!(
                "RSCHEM_SIM_CANCELLED: rustems {what} cancelled"
            ))),
            BoundedExit::OutputOverflow { bytes } => Err(SchemError::ResourceLimit {
                resource: "rustems_output_bytes",
                actual: usize::try_from(bytes).unwrap_or(usize::MAX),
                limit: usize::try_from(RUSTEMS_OUTPUT_CAP).unwrap_or(usize::MAX),
            }),
        }
    }

    fn common_solve_args(
        &self,
        spec: &EmBlockSpec,
        settings: &EmSolveSettings,
    ) -> SchemResult<(PathBuf, Vec<String>)> {
        let source = self.resolve_input_path(&spec.source)?;
        let mut args = vec![path_arg(&source)];
        let stackup = spec.stackup.trim();
        if !stackup.is_empty() {
            let value = if stackup.to_ascii_lowercase().ends_with(".json") {
                path_arg(&self.resolve_input_path(stackup)?)
            } else {
                stackup.to_owned()
            };
            args.extend(["--stackup".to_owned(), value]);
        }
        if let Some(p) = &spec.ports {
            args.extend(["--ports".to_owned(), path_arg(&self.resolve_input_path(p)?)]);
        }
        args.extend([
            "--tier".to_owned(),
            settings.tier.clone(),
            "--f-start-ghz".to_owned(),
            format!("{:?}", settings.f_start_ghz),
            "--f-stop-ghz".to_owned(),
            format!("{:?}", settings.f_stop_ghz),
            "--points".to_owned(),
            settings.points.to_string(),
        ]);
        Ok((source, args))
    }

    /// Extract (or fetch from the SHA-256 cache) the Touchstone model of one EM block, optionally
    /// with a strictly passive Vector-Fit `.subckt` and a current-density overlay.
    pub fn extract_block(
        &self,
        refdes: &str,
        spec: &EmBlockSpec,
        need_passive_subckt: bool,
        need_overlay: bool,
    ) -> SchemResult<EmBlockArtifact> {
        let settings = EmSolveSettings::from_spec(spec)?;
        let key = self.cache_key(spec, need_passive_subckt, need_overlay)?;
        if let Some(hit) = self.cache_lookup(refdes, &key, need_passive_subckt, need_overlay) {
            return Ok(hit);
        }
        fs::create_dir_all(&self.config.cache_dir)
            .map_err(|e| io_err(&self.config.cache_dir, &e))?;
        let staging = tempfile::Builder::new()
            .prefix(".staging-")
            .tempdir_in(&self.config.cache_dir)
            .map_err(|e| io_err(&self.config.cache_dir, &e))?;
        let st_touch = staging.path().join("model.s2p");
        let st_macro = staging.path().join("macro.sp");
        let st_overlay = staging.path().join("overlay.json");
        let (_, mut args) = self.common_solve_args(spec, &settings)?;
        args.insert(0, "solve".to_owned());
        args.extend(["--out".to_owned(), path_arg(&st_touch)]);
        if need_passive_subckt {
            args.extend(["--out-spice".to_owned(), path_arg(&st_macro)]);
        }
        if need_overlay {
            args.extend(["--out-overlay".to_owned(), path_arg(&st_overlay)]);
        }
        let json = self.run_rustems(&args, "solve")?;
        if json.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
            return Err(SchemError::SimFailed(format!(
                "rustems solve for `{refdes}` reported failure: {}",
                json.get("diagnostic")
                    .map(ToString::to_string)
                    .unwrap_or_default()
            )));
        }
        let payload = json.get("payload").cloned().unwrap_or_default();
        let num_ports = payload
            .get("num_ports")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .ok_or_else(|| {
                SchemError::SimFailed(format!("rustems solve for `{refdes}` reported no ports"))
            })?;
        if !st_touch.is_file() {
            return Err(SchemError::SimFailed(format!(
                "rustems solve for `{refdes}` produced no Touchstone output"
            )));
        }
        let invariants = payload.get("invariants");
        let mut passivity_ok = invariants
            .and_then(|i| i.get("passive"))
            .and_then(serde_json::Value::as_bool);
        let mut reciprocity_ok = invariants
            .and_then(|i| i.get("reciprocal"))
            .and_then(serde_json::Value::as_bool);
        if passivity_ok.is_none() || reciprocity_ok.is_none() {
            let verify = self.run_rustems(&["verify".to_owned(), path_arg(&st_touch)], "verify")?;
            let p = verify.get("payload");
            passivity_ok = p
                .and_then(|v| v.get("passive"))
                .and_then(serde_json::Value::as_bool);
            reciprocity_ok = p
                .and_then(|v| v.get("reciprocal"))
                .and_then(serde_json::Value::as_bool);
        }

        // Commit: artifacts first (atomic per file), `meta.json` last.
        let dir = self.config.cache_dir.join(&key);
        fs::create_dir_all(&dir).map_err(|e| io_err(&dir, &e))?;
        let touch_name = format!("model.s{num_ports}p");
        let touch_bytes = fs::read(&st_touch).map_err(|e| io_err(&st_touch, &e))?;
        write_atomic(&dir.join(&touch_name), &touch_bytes)?;
        let mut subckt_name = None;
        let macro_name = if need_passive_subckt {
            let text = fs::read_to_string(&st_macro).map_err(|e| io_err(&st_macro, &e))?;
            subckt_name = first_subckt_name(&text);
            if subckt_name.is_none() {
                return Err(SchemError::SimFailed(format!(
                    "rustems macromodel for `{refdes}` declares no .subckt"
                )));
            }
            write_atomic(&dir.join("macro.sp"), text.as_bytes())?;
            Some("macro.sp".to_owned())
        } else {
            None
        };
        let overlay_name = if need_overlay {
            let bytes = fs::read(&st_overlay).map_err(|e| io_err(&st_overlay, &e))?;
            write_atomic(&dir.join("overlay.json"), &bytes)?;
            Some("overlay.json".to_owned())
        } else {
            None
        };
        let meta = CacheMeta {
            schema: EM_CACHE_SCHEMA.to_owned(),
            cache_key: key.clone(),
            num_ports,
            touchstone: touch_name.clone(),
            macro_spice: macro_name.clone(),
            subckt_name: subckt_name.clone(),
            overlay: overlay_name.clone(),
            passivity_ok,
            reciprocity_ok,
            tier: settings.tier.clone(),
            f_start_ghz: settings.f_start_ghz,
            f_stop_ghz: settings.f_stop_ghz,
            points: settings.points,
        };
        let mut meta_json = serde_json::to_string_pretty(&meta)
            .map_err(|e| SchemError::InvalidJson(e.to_string()))?;
        meta_json.push('\n');
        write_atomic(&dir.join("meta.json"), meta_json.as_bytes())?;
        drop(staging);
        let canon = |p: PathBuf| p.canonicalize().unwrap_or(p);
        Ok(EmBlockArtifact {
            refdes: refdes.to_owned(),
            cache_key: key,
            cache_hit: false,
            touchstone_path: canon(dir.join(touch_name)),
            spice_subckt_path: macro_name.map(|m| canon(dir.join(m))),
            subckt_name,
            overlay_path: overlay_name.map(|o| canon(dir.join(o))),
            passivity_ok,
            reciprocity_ok,
        })
    }

    /// Run `rustems adjoint` for one EM block and return its Touchstone model plus exact
    /// `dS/dp`, `dZ/dp`, and `dY/dp = -Y (dZ/dp) Y` at every frequency point.
    pub fn run_adjoint(
        &self,
        refdes: &str,
        spec: &EmBlockSpec,
        params_json_path: &Path,
        out_dir: &Path,
    ) -> SchemResult<RustEmsAdjointResult> {
        let settings = EmSolveSettings::from_spec(spec)?;
        fs::create_dir_all(out_dir).map_err(|e| io_err(out_dir, &e))?;
        let safe = sanitize_ident(refdes);
        let grad_path = out_dir.join(format!("{safe}.grad.json"));
        let staged_touch = out_dir.join(format!("{safe}.adjoint.s2p"));
        let (_, mut args) = self.common_solve_args(spec, &settings)?;
        args.insert(0, "adjoint".to_owned());
        args.extend([
            "--params".to_owned(),
            path_arg(params_json_path),
            "--out".to_owned(),
            path_arg(&grad_path),
            "--out-touchstone".to_owned(),
            path_arg(&staged_touch),
        ]);
        let json = self.run_rustems(&args, "adjoint")?;
        let num_ports = json
            .get("payload")
            .and_then(|p| p.get("num_ports"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .ok_or_else(|| {
                SchemError::SimFailed(format!("rustems adjoint for `{refdes}` reported no ports"))
            })?;
        let touchstone_path = out_dir.join(format!("{safe}.adjoint.s{num_ports}p"));
        if touchstone_path != staged_touch {
            fs::rename(&staged_touch, &touchstone_path)
                .map_err(|e| io_err(&touchstone_path, &e))?;
        }
        let limits = ResourceLimits::default();
        let net = crate::dataset::parse_touchstone_file(&touchstone_path, &limits)?;
        if net.num_ports != num_ports {
            return Err(SchemError::SimFailed(format!(
                "rustems adjoint Touchstone for `{refdes}` has {} ports, expected {num_ports}",
                net.num_ports
            )));
        }
        let grad_text = fs::read_to_string(&grad_path).map_err(|e| io_err(&grad_path, &e))?;
        let reports: Vec<EmsGradReport> = serde_json::from_str(&grad_text)
            .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", grad_path.display())))?;
        let n = num_ports;
        let nn = n * n;
        let mut gradients = Vec::with_capacity(reports.len());
        for rep in reports {
            if rep.per_freq.len() != net.frequencies_hz.len() {
                return Err(SchemError::SimFailed(format!(
                    "rustems adjoint `{}`: {} gradient frequencies vs {} Touchstone frequencies",
                    rep.name,
                    rep.per_freq.len(),
                    net.frequencies_hz.len()
                )));
            }
            let mut entry = EmParamGradEntry {
                param_name: rep.name.clone(),
                frequencies_hz: Vec::with_capacity(rep.per_freq.len()),
                num_ports: n,
                ds_dp: Vec::with_capacity(rep.per_freq.len()),
                dz_dp: Vec::with_capacity(rep.per_freq.len()),
                dy_dp: Vec::with_capacity(rep.per_freq.len()),
                dl_nh_dp: Vec::with_capacity(rep.per_freq.len()),
                dq_dp: Vec::with_capacity(rep.per_freq.len()),
            };
            for (fi, pf) in rep.per_freq.iter().enumerate() {
                let f_ts = net.frequencies_hz[fi];
                if (pf.freq_hz - f_ts).abs() > 1e-9 * f_ts.abs().max(1.0) {
                    return Err(SchemError::SimFailed(format!(
                        "rustems adjoint `{}`: gradient frequency {} Hz != Touchstone {} Hz",
                        rep.name, pf.freq_hz, f_ts
                    )));
                }
                if pf.ds_dp.len() != nn || pf.dz_dp.len() != nn {
                    return Err(SchemError::SimFailed(format!(
                        "rustems adjoint `{}`: expected {nn} matrix entries",
                        rep.name
                    )));
                }
                let dz: Vec<Complex64> = pf
                    .dz_dp
                    .iter()
                    .map(|c| Complex64::new(c.re, c.im))
                    .collect();
                // `Y = Z^{-1}` taken directly as `y0 (I - S)(I + S)^{-1}` (best conditioned).
                let y = s_to_y_matrix(&net.s_matrices[fi], n, net.z0_ohm)?;
                let dy = dy_from_y_and_dz(&y, &dz, n);
                entry.frequencies_hz.push(f_ts);
                entry
                    .ds_dp
                    .push(pf.ds_dp.iter().map(|c| (c.re, c.im)).collect());
                entry.dz_dp.push(dz.iter().map(|c| (c.re, c.im)).collect());
                entry.dy_dp.push(dy.iter().map(|c| (c.re, c.im)).collect());
                entry.dl_nh_dp.push(pf.dl_nh_dp);
                entry.dq_dp.push(pf.dq_dp);
            }
            gradients.push(entry);
        }
        Ok(RustEmsAdjointResult {
            refdes: refdes.to_owned(),
            touchstone_path: touchstone_path.canonicalize().unwrap_or(touchstone_path),
            gradients,
        })
    }
}

/// `true` when `name` is a single normal path component (no separators, `.`/`..`, or NUL).
fn is_plain_file_name(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(std::path::Component::Normal(_)))
        && comps.next().is_none()
        && !name.contains(['/', '\\', '\0'])
}

/// Replace every non `[A-Za-z0-9_]` character with `_` (SPICE / file-name safe identifier).
#[must_use]
pub fn sanitize_ident(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() { "_".to_owned() } else { out }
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

/// Exact complex `N x N` inverse via Gauss-Jordan elimination with partial pivoting.
pub fn invert_matrix(a: &[Complex64], n: usize) -> SchemResult<Vec<Complex64>> {
    if a.len() != n * n || n == 0 {
        return Err(SchemError::InvalidOp(format!(
            "matrix inverse expects {n}x{n} entries, got {}",
            a.len()
        )));
    }
    let mut m = a.to_vec();
    let mut inv = vec![Complex64::new(0.0, 0.0); n * n];
    for i in 0..n {
        inv[i * n + i] = Complex64::new(1.0, 0.0);
    }
    let scale = a.iter().map(|c| c.norm()).fold(0.0_f64, f64::max);
    if !scale.is_finite() || scale == 0.0 {
        return Err(SchemError::InvalidOp(
            "singular or non-finite matrix".to_owned(),
        ));
    }
    for col in 0..n {
        let pivot = (col..n)
            .max_by(|&r1, &r2| m[r1 * n + col].norm().total_cmp(&m[r2 * n + col].norm()))
            .unwrap_or(col);
        if m[pivot * n + col].norm() <= scale * 1e-14 {
            return Err(SchemError::InvalidOp("singular matrix".to_owned()));
        }
        if pivot != col {
            for j in 0..n {
                m.swap(col * n + j, pivot * n + j);
                inv.swap(col * n + j, pivot * n + j);
            }
        }
        let d = m[col * n + col];
        for j in 0..n {
            m[col * n + j] /= d;
            inv[col * n + j] /= d;
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let f = m[r * n + col];
            if f == Complex64::new(0.0, 0.0) {
                continue;
            }
            for j in 0..n {
                let mv = m[col * n + j];
                let iv = inv[col * n + j];
                m[r * n + j] -= f * mv;
                inv[r * n + j] -= f * iv;
            }
        }
    }
    if inv.iter().any(|c| !c.is_finite()) {
        return Err(SchemError::InvalidOp(
            "non-finite matrix inverse".to_owned(),
        ));
    }
    Ok(inv)
}

/// Row-major complex matrix product `A * B` (`N x N`).
pub fn mat_mul(a: &[Complex64], b: &[Complex64], n: usize) -> Vec<Complex64> {
    let mut out = vec![Complex64::new(0.0, 0.0); n * n];
    for i in 0..n {
        for k in 0..n {
            let aik = a[i * n + k];
            if aik == Complex64::new(0.0, 0.0) {
                continue;
            }
            for j in 0..n {
                out[i * n + j] += aik * b[k * n + j];
            }
        }
    }
    out
}

/// `Z = z0 (I + S)(I - S)^{-1}` for a uniform real reference impedance `z0`.
pub fn s_to_z_matrix(s: &[Complex64], n: usize, z0: f64) -> SchemResult<Vec<Complex64>> {
    if s.len() != n * n {
        return Err(SchemError::InvalidOp(format!(
            "S-matrix expects {n}x{n} entries, got {}",
            s.len()
        )));
    }
    let mut i_plus = s.to_vec();
    let mut i_minus: Vec<Complex64> = s.iter().map(|c| -c).collect();
    for i in 0..n {
        i_plus[i * n + i] += 1.0;
        i_minus[i * n + i] += 1.0;
    }
    let inv = invert_matrix(&i_minus, n)?;
    Ok(mat_mul(&i_plus, &inv, n)
        .into_iter()
        .map(|c| c * z0)
        .collect())
}

/// `Y = (1/z0) (I - S)(I + S)^{-1}` for a uniform real reference impedance `z0`.
pub fn s_to_y_matrix(s: &[Complex64], n: usize, z0: f64) -> SchemResult<Vec<Complex64>> {
    if s.len() != n * n || !(z0.is_finite() && z0 > 0.0) {
        return Err(SchemError::InvalidOp(format!(
            "S-matrix expects {n}x{n} entries and z0 > 0, got {} entries, z0 = {z0}",
            s.len()
        )));
    }
    let mut i_plus = s.to_vec();
    let mut i_minus: Vec<Complex64> = s.iter().map(|c| -c).collect();
    for i in 0..n {
        i_plus[i * n + i] += 1.0;
        i_minus[i * n + i] += 1.0;
    }
    let inv = invert_matrix(&i_plus, n)?;
    Ok(mat_mul(&i_minus, &inv, n)
        .into_iter()
        .map(|c| c / z0)
        .collect())
}

/// `dY/dp = -Y (dZ/dp) Y` for a known admittance matrix `Y`.
pub(crate) fn dy_from_y_and_dz(y: &[Complex64], dz_dp: &[Complex64], n: usize) -> Vec<Complex64> {
    let tmp = mat_mul(y, dz_dp, n);
    mat_mul(&tmp, y, n).into_iter().map(|c| -c).collect()
}

/// Helper computing exact `dY/dp = -Y * (dZ/dp) * Y` for an `N x N` row-major complex matrix,
/// with `Y = Z^{-1}` obtained by exact pivoted Gauss-Jordan inversion.
pub fn compute_dy_from_dz(
    z: &[Complex64],
    dz_dp: &[Complex64],
    n: usize,
) -> SchemResult<Vec<Complex64>> {
    if dz_dp.len() != n * n {
        return Err(SchemError::InvalidOp(format!(
            "dZ/dp expects {n}x{n} entries, got {}",
            dz_dp.len()
        )));
    }
    let y = invert_matrix(z, n)?;
    Ok(dy_from_y_and_dz(&y, dz_dp, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(re: f64, im: f64) -> Complex64 {
        Complex64::new(re, im)
    }

    #[test]
    fn dy_from_dz_matches_central_difference() {
        let n = 3;
        let z = vec![
            c(10.0, 5.0),
            c(2.0, -1.0),
            c(0.5, 0.2),
            c(2.0, -1.0),
            c(8.0, 3.0),
            c(1.0, 0.7),
            c(0.5, 0.2),
            c(1.0, 0.7),
            c(6.0, -2.0),
        ];
        let dz = vec![
            c(0.3, 0.1),
            c(-0.2, 0.05),
            c(0.0, 0.4),
            c(-0.2, 0.05),
            c(0.7, -0.3),
            c(0.1, 0.1),
            c(0.0, 0.4),
            c(0.1, 0.1),
            c(-0.5, 0.2),
        ];
        let dy = compute_dy_from_dz(&z, &dz, n).expect("dy");
        let h = 1e-6;
        let zp: Vec<_> = z.iter().zip(&dz).map(|(a, b)| a + b * h).collect();
        let zm: Vec<_> = z.iter().zip(&dz).map(|(a, b)| a - b * h).collect();
        let yp = invert_matrix(&zp, n).expect("yp");
        let ym = invert_matrix(&zm, n).expect("ym");
        for k in 0..n * n {
            let fd = (yp[k] - ym[k]) / (2.0 * h);
            assert!(
                (fd - dy[k]).norm() <= 1e-8 * dy[k].norm().max(1e-6),
                "k={k}"
            );
        }
        let y = invert_matrix(&z, n).expect("y");
        let id = mat_mul(&z, &y, n);
        for i in 0..n {
            for j in 0..n {
                let expect = if i == j { 1.0 } else { 0.0 };
                assert!((id[i * n + j] - c(expect, 0.0)).norm() < 1e-12);
            }
        }
    }

    #[test]
    fn s_to_z_of_series_resistor() {
        // Series 50-ohm resistor between two 50-ohm ports: S11 = S22 = 1/3, S21 = S12 = 2/3.
        let s = vec![
            c(1.0 / 3.0, 0.0),
            c(2.0 / 3.0, 0.0),
            c(2.0 / 3.0, 0.0),
            c(1.0 / 3.0, 0.0),
        ];
        // Z is singular for a pure series element; invert through Y instead.
        assert!(s_to_z_matrix(&s, 2, 50.0).is_err());
        let s_shunt = vec![
            c(-1.0 / 3.0, 0.0),
            c(2.0 / 3.0, 0.0),
            c(2.0 / 3.0, 0.0),
            c(-1.0 / 3.0, 0.0),
        ];
        let z = s_to_z_matrix(&s_shunt, 2, 50.0).expect("shunt Z");
        for v in z {
            assert!((v - c(50.0, 0.0)).norm() < 1e-9);
        }
        // Series 50-ohm element: Y = [[1/50, -1/50], [-1/50, 1/50]].
        let y = s_to_y_matrix(&s, 2, 50.0).expect("series Y");
        let g = 1.0 / 50.0;
        for (k, expect) in [g, -g, -g, g].into_iter().enumerate() {
            assert!((y[k] - c(expect, 0.0)).norm() < 1e-12);
        }
    }

    #[test]
    fn subckt_name_and_ident() {
        assert_eq!(
            first_subckt_name("* c\n.SUBCKT LB p1 p2 gnd\nR1 p1 p2 1\n.ends LB\n").as_deref(),
            Some("LB")
        );
        assert_eq!(sanitize_ident("L_g/1"), "L_g_1");
    }
}
