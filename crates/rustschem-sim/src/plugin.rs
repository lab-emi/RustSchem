// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Safe `argv`-only TOML simulator plugin discovery and sandboxed subprocess execution.
//!
//! Security model:
//! - Plugins are spawned strictly via [`Command::new`] with an expanded `argv` array. No shell
//!   (`sh -c`, `cmd /C`, ...) is ever involved, and shell interpreters are refused as executables.
//! - Only whitelisted `{placeholder}` tokens may appear in `invocation.args` / `output.path`.
//! - The declared `output.path` must stay inside the per-run `work_dir` (no `..`, no foreign
//!   absolute paths).
//! - Every run is bounded by a wall-clock timeout (the child is killed on expiry) and by a byte
//!   cap on captured stdout/stderr and on the produced output file.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustschem_core::{SchemError, SchemResult};
use serde::{Deserialize, Serialize};

use crate::registry::{SimulatorManifest, builtin_simulator_manifests};

/// Placeholders that plugin manifests may reference in `invocation.args` and `output.path`.
pub const PLUGIN_PLACEHOLDERS: [&str; 8] = [
    "netlist", "raw_out", "log_out", "work_dir", "threads", "device", "osdi", "sp_json",
];

/// Executables refused as plugin entry points because they would re-introduce a shell.
const SHELL_INTERPRETERS: [&str; 15] = [
    "sh",
    "bash",
    "zsh",
    "dash",
    "ash",
    "ksh",
    "csh",
    "tcsh",
    "fish",
    "nu",
    "elvish",
    "cmd",
    "command",
    "powershell",
    "pwsh",
];

/// Maximum size of a single plugin TOML manifest.
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
/// Maximum number of plugin manifests read from a single directory.
const MAX_MANIFESTS_PER_DIR: usize = 256;
/// Poll interval while waiting on a plugin child process.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Result of executing a simulator plugin subprocess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRunOutput {
    pub simulator: String,
    pub executable: String,
    pub args: Vec<String>,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub raw_output_path: Option<PathBuf>,
    pub log_output_path: Option<PathBuf>,
    pub elapsed_ms: u64,
}

/// Origin of a loaded simulator manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestSource {
    Builtin,
    User,
    Project,
}

/// User-level plugin directory: `$XDG_CONFIG_HOME/rustschem/simulators` or
/// `$HOME/.config/rustschem/simulators`.
#[must_use]
pub fn user_simulator_dir() -> Option<PathBuf> {
    let non_empty = |key: &str| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    non_empty("XDG_CONFIG_HOME")
        .or_else(|| non_empty("HOME").map(|h| h.join(".config")))
        .map(|base| base.join("rustschem").join("simulators"))
}

/// Project-level plugin directory: `<project_dir>/.rustschem/simulators`.
#[must_use]
pub fn project_simulator_dir(project_dir: &Path) -> PathBuf {
    project_dir.join(".rustschem").join("simulators")
}

fn valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Read every `*.toml` manifest in `dir`, sorted deterministically by file name.
fn read_manifest_dir(dir: &Path) -> SchemResult<Vec<SimulatorManifest>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| SchemError::Io(format!("{}: {e}", dir.display())))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("toml"))
        })
        .collect();
    files.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    if files.len() > MAX_MANIFESTS_PER_DIR {
        return Err(SchemError::ResourceLimit {
            resource: "simulator_manifests",
            actual: files.len(),
            limit: MAX_MANIFESTS_PER_DIR,
        });
    }
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let len = fs::metadata(&path)
            .map_err(|e| SchemError::Io(format!("{file_name}: {e}")))?
            .len();
        if len > MAX_MANIFEST_BYTES {
            return Err(SchemError::ResourceLimit {
                resource: "simulator_manifest_bytes",
                actual: usize::try_from(len).unwrap_or(usize::MAX),
                limit: usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX),
            });
        }
        let text =
            fs::read_to_string(&path).map_err(|e| SchemError::Io(format!("{file_name}: {e}")))?;
        let manifest = SimulatorManifest::from_toml_str(&text).map_err(|e| match e {
            SchemError::InvalidJson(msg) => SchemError::InvalidJson(format!("{file_name}: {msg}")),
            SchemError::InvalidOp(msg) => SchemError::InvalidOp(format!("{file_name}: {msg}")),
            other => other,
        })?;
        if !valid_plugin_name(&manifest.name) {
            return Err(SchemError::InvalidOp(format!(
                "{file_name}: simulator name `{}` must match [A-Za-z0-9_.-]{{1,64}}",
                manifest.name
            )));
        }
        out.push(manifest);
    }
    Ok(out)
}

/// Load built-in simulator manifests merged with optional user (`~/.config/rustschem/simulators/*.toml`)
/// and project (`<project_dir>/.rustschem/simulators/*.toml`) TOML plugin manifests, tagged with
/// their origin. Later layers (user, then project) override earlier ones by `name`.
pub fn load_all_simulator_manifests_with_source(
    project_dir: Option<&Path>,
) -> SchemResult<BTreeMap<String, (SimulatorManifest, ManifestSource)>> {
    let mut map: BTreeMap<String, (SimulatorManifest, ManifestSource)> =
        builtin_simulator_manifests()
            .into_iter()
            .map(|(k, m)| (k, (m, ManifestSource::Builtin)))
            .collect();
    if let Some(dir) = user_simulator_dir() {
        for m in read_manifest_dir(&dir)? {
            map.insert(m.name.clone(), (m, ManifestSource::User));
        }
    }
    if let Some(project) = project_dir {
        for m in read_manifest_dir(&project_simulator_dir(project))? {
            map.insert(m.name.clone(), (m, ManifestSource::Project));
        }
    }
    Ok(map)
}

/// Load built-in simulator manifests merged with optional user (`~/.config/rustschem/simulators/*.toml`)
/// and project (`<project_dir>/.rustschem/simulators/*.toml`) TOML plugin manifests.
pub fn load_all_simulator_manifests(
    project_dir: Option<&Path>,
) -> SchemResult<BTreeMap<String, SimulatorManifest>> {
    Ok(load_all_simulator_manifests_with_source(project_dir)?
        .into_iter()
        .map(|(k, (m, _))| (k, m))
        .collect())
}

fn is_shell_name(path_like: &str) -> bool {
    let base = path_like
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path_like)
        .to_ascii_lowercase();
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".com"))
        .or_else(|| base.strip_suffix(".bat"))
        .or_else(|| base.strip_suffix(".cmd"))
        .unwrap_or(&base);
    SHELL_INTERPRETERS.contains(&stem)
}

/// Split a template into literal / placeholder segments, rejecting unknown or unclosed placeholders.
fn template_placeholders(template: &str) -> SchemResult<Vec<&str>> {
    let mut keys = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            return Err(SchemError::InvalidOp(format!(
                "plugin template `{template}` has an unclosed `{{` placeholder"
            )));
        };
        let key = &after[..end];
        if !PLUGIN_PLACEHOLDERS.contains(&key) {
            return Err(SchemError::InvalidOp(format!(
                "plugin template `{template}` uses unknown placeholder `{{{key}}}` (allowed: {})",
                PLUGIN_PLACEHOLDERS
                    .iter()
                    .map(|k| format!("{{{k}}}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        keys.push(key);
        rest = &after[end + 1..];
    }
    Ok(keys)
}

fn expand_template(template: &str, values: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) => {
                let key = &after[..end];
                out.push_str(values.get(key).map_or("", String::as_str));
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Lexically normalize `path` (resolving `.`; refusing `..`).
fn normalize_no_parent(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => return None,
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// Static security validation of a plugin manifest, performed before anything is spawned.
///
/// Rejects shell interpreters, NUL bytes, unknown placeholders, and `output.path` templates that
/// could escape the run directory. Returns `RSCHEM_INVALID_OP` (exit code `2`) on violation.
pub fn validate_plugin_manifest(manifest: &SimulatorManifest) -> SchemResult<()> {
    let name = &manifest.name;
    let exe = manifest.executable.trim();
    if exe.is_empty() || exe.contains('\0') {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` executable is empty or contains NUL bytes"
        )));
    }
    if is_shell_name(exe) {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` executable `{exe}` is a shell interpreter; \
             plugins run argv-only without a shell"
        )));
    }
    // `env sh -c ...` would be a shell trampoline: inspect the program `env` would exec.
    let exe_base = exe.rsplit(['/', '\\']).next().unwrap_or(exe);
    if exe_base.eq_ignore_ascii_case("env")
        && manifest
            .invocation
            .args
            .iter()
            .find(|a| !a.starts_with('-') && !a.contains('='))
            .is_some_and(|a| is_shell_name(a))
    {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` uses `env` to launch a shell interpreter"
        )));
    }
    for arg in &manifest.invocation.args {
        if arg.contains('\0') {
            return Err(SchemError::InvalidOp(format!(
                "RSCHEM_PLUGIN_REJECTED: plugin `{name}` argument contains NUL bytes"
            )));
        }
        template_placeholders(arg).map_err(|e| {
            SchemError::InvalidOp(format!("RSCHEM_PLUGIN_REJECTED: plugin `{name}`: {e}"))
        })?;
    }
    let out_tmpl = manifest.output.path.trim();
    if out_tmpl.is_empty() || out_tmpl.contains('\0') {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` output.path is empty or contains NUL bytes"
        )));
    }
    template_placeholders(out_tmpl).map_err(|e| {
        SchemError::InvalidOp(format!("RSCHEM_PLUGIN_REJECTED: plugin `{name}`: {e}"))
    })?;
    // Static traversal check on the literal template itself (before expansion).
    let literal = expand_template(out_tmpl, &BTreeMap::new());
    if Path::new(&literal)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` output.path `{out_tmpl}` escapes the work directory"
        )));
    }
    let starts_with_placeholder = out_tmpl.starts_with('{');
    if !starts_with_placeholder && Path::new(out_tmpl).is_absolute() {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` output.path `{out_tmpl}` is an absolute path outside the work directory"
        )));
    }
    if manifest.invocation.timeout_secs == 0 {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{name}` timeout_secs must be >= 1"
        )));
    }
    Ok(())
}

/// Resolve the expanded `output.path` and require it to stay strictly inside `work_dir`.
fn resolve_output_path(
    manifest: &SimulatorManifest,
    work_dir: &Path,
    values: &BTreeMap<String, String>,
) -> SchemResult<PathBuf> {
    let expanded = expand_template(manifest.output.path.trim(), values);
    let candidate = Path::new(&expanded);
    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        work_dir.join(candidate)
    };
    let escape = || {
        SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{}` output.path resolves outside the work directory",
            manifest.name
        ))
    };
    let normalized = normalize_no_parent(&joined).ok_or_else(escape)?;
    let root = normalize_no_parent(work_dir).ok_or_else(escape)?;
    if normalized == root || !normalized.starts_with(&root) {
        return Err(escape());
    }
    Ok(normalized)
}

/// Read a child pipe up to `cap` bytes; returns `(bytes, overflowed)`.
fn spawn_capped_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
    cap: u64,
    tx: mpsc::Sender<(u8, Vec<u8>, bool)>,
    tag: u8,
) {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut overflow = false;
        if let Some(p) = pipe {
            let mut limited = p.take(cap.saturating_add(1));
            let _ = limited.read_to_end(&mut buf);
            if buf.len() as u64 > cap {
                overflow = true;
                buf.truncate(usize::try_from(cap).unwrap_or(usize::MAX));
            }
        }
        let _ = tx.send((tag, buf, overflow));
    });
}

/// Outcome of a bounded subprocess wait.
#[derive(Debug)]
pub(crate) enum BoundedExit {
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    Cancelled,
    OutputOverflow {
        bytes: u64,
    },
}

fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        // Best-effort termination of the whole process group (the child is its own group
        // leader). Uses the `kill` utility via argv (never a shell).
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Spawn `cmd` (stdin null, stdout/stderr piped, own process group) and wait with a wall-clock
/// deadline, a captured-output cap, and an optional cancellation predicate.
pub(crate) fn run_bounded(
    mut cmd: Command,
    timeout: Duration,
    output_cap_bytes: u64,
    cancelled: &dyn Fn() -> bool,
) -> SchemResult<BoundedExit> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    if cancelled() {
        return Ok(BoundedExit::Cancelled);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| SchemError::Io(format!("failed to spawn subprocess: {e}")))?;
    let (tx, rx) = mpsc::channel();
    spawn_capped_reader(child.stdout.take(), output_cap_bytes, tx.clone(), 0);
    spawn_capped_reader(child.stderr.take(), output_cap_bytes, tx, 1);
    let deadline = Instant::now() + timeout;
    let mut stdout = None;
    let mut stderr = None;
    loop {
        while let Ok((tag, buf, overflow)) = rx.try_recv() {
            if overflow {
                kill_tree(&mut child);
                return Ok(BoundedExit::OutputOverflow {
                    bytes: output_cap_bytes.saturating_add(1),
                });
            }
            if tag == 0 {
                stdout = Some(buf);
            } else {
                stderr = Some(buf);
            }
        }
        if cancelled() {
            kill_tree(&mut child);
            return Ok(BoundedExit::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Drain the readers (bounded by the remaining deadline).
                while stdout.is_none() || stderr.is_none() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(remaining.max(Duration::from_millis(50))) {
                        Ok((tag, buf, overflow)) => {
                            if overflow {
                                return Ok(BoundedExit::OutputOverflow {
                                    bytes: output_cap_bytes.saturating_add(1),
                                });
                            }
                            if tag == 0 {
                                stdout = Some(buf);
                            } else {
                                stderr = Some(buf);
                            }
                        }
                        Err(_) => break,
                    }
                }
                return Ok(BoundedExit::Exited {
                    code: status.code().unwrap_or(-1),
                    stdout: stdout.unwrap_or_default(),
                    stderr: stderr.unwrap_or_default(),
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_tree(&mut child);
                    return Ok(BoundedExit::TimedOut);
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(e) => {
                kill_tree(&mut child);
                return Err(SchemError::Io(format!("failed to wait on subprocess: {e}")));
            }
        }
    }
}

fn mib_to_bytes(mib: usize) -> u64 {
    (mib.max(1) as u64).saturating_mul(1024 * 1024)
}

/// Execute a validated TOML [`SimulatorManifest`] strictly via `Command::new` (`argv`-only,
/// never a shell), expanding whitelisted placeholders and enforcing timeout and output byte limits.
///
/// Default placeholder values: `{netlist}` = `netlist_path`, `{work_dir}` = `work_dir`,
/// `{raw_out}` = `<work_dir>/<name>.raw`, `{log_out}` = `<work_dir>/<name>.log`,
/// `{sp_json}` = `<work_dir>/<name>.sp.json`, `{threads}` = `0`, `{device}` = `auto`,
/// `{osdi}` = empty. An argument consisting solely of placeholders that expand to an empty string
/// is dropped. Non-zero exit codes are reported in [`PluginRunOutput::exit_code`].
pub fn run_plugin_manifest(
    manifest: &SimulatorManifest,
    netlist_path: &Path,
    work_dir: &Path,
    placeholders: &BTreeMap<String, String>,
) -> SchemResult<PluginRunOutput> {
    run_plugin_with_models(manifest, netlist_path, work_dir, placeholders, None)
}

/// Use a fresh private cwd for the built-in ngspice batch job. ngspice
/// reads .spiceinit before parsing the deck. Its "osdi" command treats
/// quotes literally, so keep all user paths out of the command language.
fn ngspice_init(work_dir: &Path, models: &[PathBuf], ihp: bool) -> SchemResult<tempfile::TempDir> {
    let io = |e| SchemError::Io(format!("ngspice initialization: {e}"));
    let dir = tempfile::Builder::new()
        .prefix("ngspice-")
        .tempdir_in(work_dir)
        .map_err(io)?;
    let mut init = String::new();
    if ihp {
        init.push_str("set ngbehavior=hsa\n");
    }
    for (index, model) in models.iter().enumerate() {
        let name = format!("model{index}.osdi");
        if !model.is_file() {
            return Err(SchemError::Io(format!(
                "missing OSDI file {}",
                model.display()
            )));
        }
        fs::copy(model, dir.path().join(&name)).map_err(io)?;
        init.push_str(&format!("osdi ./{name}\n"));
    }
    fs::write(dir.path().join(".spiceinit"), init).map_err(io)?;
    Ok(dir)
}

pub(crate) fn run_plugin_with_models(
    manifest: &SimulatorManifest,
    netlist_path: &Path,
    work_dir: &Path,
    placeholders: &BTreeMap<String, String>,
    ngspice: Option<(&[PathBuf], bool)>,
) -> SchemResult<PluginRunOutput> {
    validate_plugin_manifest(manifest)?;
    for key in placeholders.keys() {
        if !PLUGIN_PLACEHOLDERS.contains(&key.as_str()) {
            return Err(SchemError::InvalidOp(format!(
                "RSCHEM_PLUGIN_REJECTED: unknown placeholder value `{key}` supplied for plugin `{}`",
                manifest.name
            )));
        }
    }
    fs::create_dir_all(work_dir).map_err(|e| SchemError::Io(format!("work_dir: {e}")))?;
    let work_dir = work_dir
        .canonicalize()
        .map_err(|e| SchemError::Io(format!("work_dir: {e}")))?;
    let stem = &manifest.name;
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    let p2s = |p: &Path| p.to_string_lossy().into_owned();
    values.insert("netlist".into(), p2s(netlist_path));
    values.insert("work_dir".into(), p2s(&work_dir));
    values.insert("raw_out".into(), p2s(&work_dir.join(format!("{stem}.raw"))));
    values.insert("log_out".into(), p2s(&work_dir.join(format!("{stem}.log"))));
    values.insert(
        "sp_json".into(),
        p2s(&work_dir.join(format!("{stem}.sp.json"))),
    );
    values.insert("threads".into(), "0".into());
    values.insert("device".into(), "auto".into());
    values.insert("osdi".into(), String::new());
    for (k, v) in placeholders {
        if v.contains('\0') {
            return Err(SchemError::InvalidOp(format!(
                "RSCHEM_PLUGIN_REJECTED: placeholder `{k}` contains NUL bytes"
            )));
        }
        values.insert(k.clone(), v.clone());
    }

    let output_path = resolve_output_path(manifest, &work_dir, &values)?;
    let init = ngspice
        .map(|(paths, ihp)| ngspice_init(&work_dir, paths, ihp))
        .transpose()?;
    let log_path = PathBuf::from(&values["log_out"]);
    if let Some(dir) = &init {
        // ngspice 47 checks the *deck directory* before the cwd for .spiceinit.
        // Stage the deck there too, and publish outputs by rename so a stale
        // symlink in the destination directory cannot redirect simulator writes.
        if log_path.parent() != Some(&work_dir) || output_path.parent() != Some(&work_dir) {
            return Err(SchemError::InvalidOp(
                "invalid ngspice output directory".into(),
            ));
        }
        fs::copy(netlist_path, dir.path().join("input.sp"))
            .map_err(|e| SchemError::Io(format!("staging ngspice deck: {e}")))?;
        values.insert("netlist".into(), "input.sp".into());
        values.insert("raw_out".into(), "output.raw".into());
        values.insert("log_out".into(), "output.log".into());
    }

    let mut args = Vec::with_capacity(manifest.invocation.args.len());
    for tmpl in &manifest.invocation.args {
        let expanded = expand_template(tmpl, &values);
        let only_placeholders = expand_template(tmpl, &BTreeMap::new()).is_empty();
        if expanded.is_empty() && only_placeholders && !tmpl.is_empty() {
            continue;
        }
        args.push(expanded);
    }

    let (exe, _) = crate::registry::resolve_simulator_executable(manifest)
        .ok_or_else(|| SchemError::SimUnavailable(manifest.name.clone()))?;
    // Re-check the resolved binary (e.g. an env override or a symlink to a shell).
    let resolved_name = exe.canonicalize().unwrap_or_else(|_| exe.clone());
    if is_shell_name(&exe.to_string_lossy()) || is_shell_name(&resolved_name.to_string_lossy()) {
        return Err(SchemError::InvalidOp(format!(
            "RSCHEM_PLUGIN_REJECTED: plugin `{}` resolves to a shell interpreter",
            manifest.name
        )));
    }

    let cap = mib_to_bytes(manifest.invocation.max_output_mib);
    let timeout = Duration::from_secs(manifest.invocation.timeout_secs.max(1));
    let mut cmd = Command::new(&exe);
    cmd.args(&args).current_dir(&work_dir);
    if let Some(dir) = &init {
        cmd.current_dir(dir.path())
            .env("SPICE_USERINIT_DIR", dir.path());
    }
    let t0 = Instant::now();
    let outcome = run_bounded(cmd, timeout, cap, &|| false)?;
    let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (code, stdout, stderr) = match outcome {
        BoundedExit::Exited {
            code,
            stdout,
            stderr,
        } => (code, stdout, stderr),
        BoundedExit::TimedOut => {
            return Err(SchemError::InvalidOp(format!(
                "RSCHEM_PLUGIN_TIMEOUT: plugin `{}` exceeded timeout_secs = {} and was killed",
                manifest.name,
                timeout.as_secs()
            )));
        }
        BoundedExit::Cancelled => {
            return Err(SchemError::InvalidOp(format!(
                "RSCHEM_SIM_CANCELLED: plugin `{}` was cancelled",
                manifest.name
            )));
        }
        BoundedExit::OutputOverflow { bytes } => {
            return Err(SchemError::ResourceLimit {
                resource: "plugin_output_bytes",
                actual: usize::try_from(bytes).unwrap_or(usize::MAX),
                limit: usize::try_from(cap).unwrap_or(usize::MAX),
            });
        }
    };

    if let Some(dir) = &init {
        for (file, dest) in [("output.log", &log_path), ("output.raw", &output_path)] {
            let staged = dir.path().join(file);
            if staged.symlink_metadata().is_ok_and(|m| m.is_file()) {
                fs::rename(staged, dest)
                    .map_err(|e| SchemError::Io(format!("ngspice {file}: {e}")))?;
            } else if file == "output.raw" && code == 0 {
                return Err(SchemError::SimFailed(
                    "ngspice produced no raw output".into(),
                ));
            }
        }
    }
    let raw_output_path = if output_path.is_file() {
        let len = fs::metadata(&output_path)
            .map_err(|e| SchemError::Io(format!("plugin output: {e}")))?
            .len();
        if len > cap {
            let _ = fs::remove_file(&output_path);
            return Err(SchemError::ResourceLimit {
                resource: "plugin_output_file_bytes",
                actual: usize::try_from(len).unwrap_or(usize::MAX),
                limit: usize::try_from(cap).unwrap_or(usize::MAX),
            });
        }
        Some(output_path)
    } else {
        None
    };
    let log_output_path =
        (log_path.is_file() && log_path.starts_with(&work_dir)).then_some(log_path);

    Ok(PluginRunOutput {
        simulator: manifest.name.clone(),
        executable: exe.file_name().map_or_else(
            || manifest.executable.clone(),
            |s| s.to_string_lossy().into_owned(),
        ),
        args,
        exit_code: code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        raw_output_path,
        log_output_path,
        elapsed_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(exe: &str, args: &[&str], out: &str) -> SimulatorManifest {
        let toml = format!(
            r#"schema = "rustschem.simulator.v1"
name = "mock"
display_name = "Mock"
kind = "circuit"
executable = "{exe}"
netlist_dialect = "ngspice"
capabilities = ["op"]
[invocation]
args = [{}]
timeout_secs = 1
[output]
format = "spice_raw"
path = "{out}"
[probe]
version_args = ["--version"]
"#,
            args.iter()
                .map(|a| format!("\"{a}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        SimulatorManifest::from_toml_str(&toml).expect("valid manifest")
    }

    #[test]
    fn rejects_shells_unknown_placeholders_and_escapes() {
        for exe in ["sh", "/bin/bash", "zsh", "pwsh.exe", "cmd"] {
            let m = manifest(exe, &["{netlist}"], "{raw_out}");
            assert!(
                validate_plugin_manifest(&m).is_err(),
                "{exe} must be rejected"
            );
        }
        let m = manifest("env", &["sh", "-c", "echo"], "{raw_out}");
        assert!(validate_plugin_manifest(&m).is_err());
        let m = manifest("python3", &["{netlist}", "{evil}"], "{raw_out}");
        assert!(validate_plugin_manifest(&m).is_err());
        let m = manifest("python3", &["{netlist"], "{raw_out}");
        assert!(validate_plugin_manifest(&m).is_err());
        let m = manifest("python3", &["{netlist}"], "../../escape.raw");
        assert!(validate_plugin_manifest(&m).is_err());
        let m = manifest("python3", &["{netlist}"], "/etc/escape.raw");
        assert!(validate_plugin_manifest(&m).is_err());
        let m = manifest("python3", &["{netlist}"], "{work_dir}/../x.raw");
        assert!(validate_plugin_manifest(&m).is_err());
        let ok = manifest(
            "python3",
            &["run.py", "{netlist}", "{raw_out}"],
            "{raw_out}",
        );
        assert!(validate_plugin_manifest(&ok).is_ok());
    }

    #[test]
    fn output_path_must_stay_in_work_dir() {
        let m = manifest("python3", &["{netlist}"], "{raw_out}");
        let work = Path::new("/tmp/rustschem-plugin-work");
        let mut vals = BTreeMap::new();
        vals.insert("raw_out".to_owned(), "/tmp/elsewhere/x.raw".to_owned());
        assert!(resolve_output_path(&m, work, &vals).is_err());
        vals.insert(
            "raw_out".to_owned(),
            "/tmp/rustschem-plugin-work/out.raw".to_owned(),
        );
        assert!(resolve_output_path(&m, work, &vals).is_ok());
    }

    #[test]
    fn template_expansion_is_literal() {
        let mut vals = BTreeMap::new();
        vals.insert("netlist".to_owned(), "a {raw_out} b".to_owned());
        vals.insert("raw_out".to_owned(), "SHOULD_NOT_APPEAR".to_owned());
        assert_eq!(
            expand_template("--in={netlist}", &vals),
            "--in=a {raw_out} b"
        );
    }
}
