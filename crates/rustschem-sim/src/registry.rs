// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Simulator manifest schema (`rustschem.simulator.v1`), single-source TOML loading,
//! discovery, and bounded black-box probing. Never uses hardcoded local machine paths.

use std::collections::BTreeMap;
use std::env;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use rustschem_core::{SIMULATOR_SCHEMA_V1, SchemError, SchemResult};
use serde::{Deserialize, Serialize};

const BUILTIN_TOMLS: [&str; 8] = [
    include_str!("../../../assets/simulators/ngspice.toml"),
    include_str!("../../../assets/simulators/openems.toml"),
    include_str!("../../../assets/simulators/palace.toml"),
    include_str!("../../../assets/simulators/rustems.toml"),
    include_str!("../../../assets/simulators/rustsim.toml"),
    include_str!("../../../assets/simulators/rustspice.toml"),
    include_str!("../../../assets/simulators/spectre.toml"),
    include_str!("../../../assets/simulators/xyce.toml"),
];

/// Category of simulation backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimulatorKind {
    Circuit,
    Em,
    Digital,
    Mixed,
}

impl SimulatorKind {
    /// Human-facing role of the backend: what `rustschem` can actually use it for.
    #[must_use]
    pub const fn role(self) -> &'static str {
        match self {
            Self::Circuit => "analog-sim",
            Self::Em => "em-only",
            Self::Digital => "digital-verilog",
            Self::Mixed => "mixed-signal",
        }
    }

    /// Whether `rustschem sim --backend <name>` can run the sheet's analog analyses on it.
    #[must_use]
    pub const fn runs_analog_sim(self) -> bool {
        matches!(self, Self::Circuit | Self::Mixed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvocationSpec {
    pub args: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_max_output_mib")]
    pub max_output_mib: usize,
}

fn default_timeout_secs() -> u64 {
    300
}

fn default_max_output_mib() -> usize {
    512
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSpec {
    pub format: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeSpec {
    pub version_args: Vec<String>,
    #[serde(default)]
    pub version_regex: Option<String>,
}

/// Declarative TOML simulator plugin manifest (`rustschem.simulator.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulatorManifest {
    pub schema: String,
    pub name: String,
    pub display_name: String,
    pub kind: SimulatorKind,
    pub executable: String,
    #[serde(default)]
    pub env_override: Option<String>,
    #[serde(default)]
    pub work_target_rel: Option<String>,
    pub netlist_dialect: String,
    pub capabilities: Vec<String>,
    pub invocation: InvocationSpec,
    pub output: OutputSpec,
    pub probe: ProbeSpec,
}

impl SimulatorManifest {
    /// Parse and validate a TOML `rustschem.simulator.v1` manifest.
    pub fn from_toml_str(input: &str) -> SchemResult<Self> {
        let m: Self = toml::from_str(input)
            .map_err(|e| SchemError::InvalidJson(format!("invalid simulator TOML: {e}")))?;
        if m.schema != SIMULATOR_SCHEMA_V1 {
            return Err(SchemError::UnsupportedSchema {
                expected: SIMULATOR_SCHEMA_V1.to_owned(),
                found: m.schema,
            });
        }
        if m.name.trim().is_empty() || m.executable.trim().is_empty() {
            return Err(SchemError::InvalidOp(
                "simulator manifest requires non-empty `name` and `executable`".to_owned(),
            ));
        }
        if let Some(pat) = &m.probe.version_regex {
            Regex::new(pat).map_err(|e| {
                SchemError::InvalidOp(format!("invalid probe version_regex `{pat}`: {e}"))
            })?;
        }
        Ok(m)
    }
}

/// Result of probing a simulator executable on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulatorProbeReport {
    pub name: String,
    pub display_name: String,
    pub kind: SimulatorKind,
    pub netlist_dialect: String,
    pub capabilities: Vec<String>,
    pub available: bool,
    pub resolved_via: Option<String>,
    pub version: Option<String>,
}

/// Built-in simulator manifests loaded from `assets/simulators/*.toml` (single source of truth).
#[must_use]
pub fn builtin_simulator_manifests() -> BTreeMap<String, SimulatorManifest> {
    let mut map = BTreeMap::new();
    for raw in BUILTIN_TOMLS {
        let manifest =
            SimulatorManifest::from_toml_str(raw).expect("embedded simulator manifest is valid");
        map.insert(manifest.name.clone(), manifest);
    }
    map
}

/// Resolve an executable path and how it was discovered.
///
/// If an explicit `env_override` variable is set to a non-empty value, it is authoritative
/// (a missing override path does NOT silently fall back to `$PATH`).
pub fn resolve_simulator_executable(manifest: &SimulatorManifest) -> Option<(PathBuf, String)> {
    if let Some(env_key) = &manifest.env_override {
        if let Ok(val) = env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                return p.is_file().then(|| (p, format!("env:{env_key}")));
            }
        }
    }

    if let Some(rel) = &manifest.work_target_rel {
        if let Some(found) = find_in_workspace_ancestors(rel) {
            return Some(found);
        }
    }

    find_in_path(&manifest.executable).map(|p| (p, "PATH".to_owned()))
}

/// Look for a companion binary under `<ancestor>/<rel>` (e.g. `.work/target/RustSpice/release/rustspice`),
/// first walking up from the current directory, then from the running `rustschem` executable, so a
/// workspace build is found even when `rustschem` is launched from an unrelated directory.
fn find_in_workspace_ancestors(rel: &str) -> Option<(PathBuf, String)> {
    let starts = [
        (env::current_dir().ok(), "workspace:.work/target"),
        (
            env::current_exe()
                .ok()
                .map(|p| p.canonicalize().unwrap_or(p))
                .and_then(|p| p.parent().map(Path::to_path_buf)),
            "exe:.work/target",
        ),
    ];
    for (start, via) in starts {
        let Some(start) = start else { continue };
        // `<root>/.work/target/<Module>/release/<bin>` sits 4 levels below the workspace root,
        // and the CWD may be a few levels inside it: bound the walk instead of scanning to `/`.
        for ancestor in start.ancestors().take(8) {
            let candidate = ancestor.join(rel);
            if candidate.is_file() {
                return Some((candidate, via.to_owned()));
            }
        }
    }
    None
}

fn find_in_path(exe: &str) -> Option<PathBuf> {
    let direct = Path::new(exe);
    if direct.components().count() > 1 && direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Probe a simulator manifest with a bounded 3-second timeout and zero leaked local paths.
#[must_use]
pub fn probe_simulator(manifest: &SimulatorManifest) -> SimulatorProbeReport {
    let resolved = resolve_simulator_executable(manifest);
    let mut available = false;
    let mut resolved_via = None;
    let mut version = None;

    if let Some((path, source)) = resolved {
        resolved_via = Some(source);
        if let Ok(mut child) = Command::new(&path)
            .args(&manifest.probe.version_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            let deadline = Instant::now() + Duration::from_secs(3);
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Some(st),
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                }
            };
            if let Some(st) = status {
                let mut stdout_buf = Vec::new();
                let mut stderr_buf = Vec::new();
                if let Some(out) = child.stdout.take() {
                    let _ = out.take(65_536).read_to_end(&mut stdout_buf);
                }
                if let Some(err) = child.stderr.take() {
                    let _ = err.take(65_536).read_to_end(&mut stderr_buf);
                }
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&stdout_buf),
                    String::from_utf8_lossy(&stderr_buf)
                );
                let matched = manifest.probe.version_regex.as_deref().and_then(|pat| {
                    Regex::new(pat)
                        .ok()
                        .and_then(|re| re.captures(&combined))
                        .and_then(|caps| caps.get(1))
                        .map(|m| m.as_str().to_owned())
                });
                available = st.success() || matched.is_some();
                version = matched.or_else(|| {
                    combined
                        .lines()
                        .map(|l| l.trim().trim_start_matches('*').trim())
                        .find(|l| !l.is_empty())
                        .map(|l| l.chars().take(64).collect())
                });
            }
        }
    }

    SimulatorProbeReport {
        name: manifest.name.clone(),
        display_name: manifest.display_name.clone(),
        kind: manifest.kind,
        netlist_dialect: manifest.netlist_dialect.clone(),
        capabilities: manifest.capabilities.clone(),
        available,
        resolved_via,
        version,
    }
}
