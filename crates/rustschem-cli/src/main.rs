// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified Agent-first `rustschem` CLI binary emitting deterministic `rusteda.v1` JSON envelopes.

#![allow(clippy::print_stdout)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use rusteda_compute::device::DeviceChoice;
use rustschem_core::{Diagnostic, ResourceLimits, SchemError, SchematicDb, resolve_all_params};
use rustschem_formats::{read_rschem_file, write_rschem_file};
use rustschem_sim::{SimulatorProbeReport, builtin_simulator_manifests, probe_simulator};
use serde::Serialize;

const AFTER_HELP: &str = "\
Getting Started:
  # Create a new canonical schematic sheet:
  rustschem new amp.rschem --pdk ihp-sg13g2 --format json

  # Inspect structure, revision hash, evaluated parameters, and analyses:
  rustschem inspect fixtures/canonical/diff_amp.rschem --format json

  # Probe native (RustSpice/RustEMS) and external simulators:
  rustschem simulators probe --format json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum CliDevice {
    Auto,
    Cpu,
    Gpu,
    Metal,
    Cuda,
}

impl CliDevice {
    fn resolve(cli: Option<Self>) -> DeviceChoice {
        if let Some(d) = cli {
            return match d {
                Self::Auto => DeviceChoice::Auto,
                Self::Cpu => DeviceChoice::Cpu,
                Self::Gpu => DeviceChoice::Gpu,
                Self::Metal => DeviceChoice::Metal,
                Self::Cuda => DeviceChoice::Cuda,
            };
        }
        match std::env::var("RUSTEDA_DEVICE")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("cpu") => DeviceChoice::Cpu,
            Some("gpu") => DeviceChoice::Gpu,
            Some("metal" | "mps") => DeviceChoice::Metal,
            Some("cuda" | "cuda-native") => DeviceChoice::Cuda,
            _ => DeviceChoice::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    #[default]
    Text,
    Json,
}

#[derive(Debug, Clone, Serialize)]
struct DeviceReport {
    requested: &'static str,
    selected: &'static str,
    gpu_used: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<&'static str>,
}

impl DeviceReport {
    fn resolve(choice: DeviceChoice) -> Self {
        let (requested, fallback_reason) = match choice {
            DeviceChoice::Auto => ("auto", None),
            DeviceChoice::Cpu => ("cpu", None),
            DeviceChoice::Gpu => ("gpu", Some("metadata command runs on CPU")),
            DeviceChoice::Metal => ("metal", Some("metadata command runs on CPU")),
            DeviceChoice::Cuda => (
                "cuda",
                Some("CUDA unavailable; metadata command runs on CPU"),
            ),
        };
        Self {
            requested,
            selected: "cpu",
            gpu_used: false,
            fallback_reason,
        }
    }
}

#[derive(Debug, Serialize)]
struct Envelope<T: Serialize> {
    schema: &'static str,
    ok: bool,
    status: &'static str,
    command: &'static str,
    device: DeviceReport,
    wall_ms: Option<f64>,
    payload: Option<T>,
    diagnostic: Option<Diagnostic>,
}

#[derive(Parser, Debug)]
#[command(
    name = "rustschem",
    version,
    about = "Pure-Rust publication-grade schematic capture, auto-layout, multi-simulator & EM co-simulation toolkit",
    after_help = AFTER_HELP
)]
struct Cli {
    /// Compute device selector (`auto`, `cpu`, `gpu`, `metal`, `cuda`; reads `$RUSTEDA_DEVICE`).
    #[arg(long, global = true, value_enum)]
    device: Option<CliDevice>,

    /// CPU worker threads (`0` = all logical cores).
    #[arg(long, global = true, default_value_t = 0)]
    threads: usize,

    /// Output format (`text` or `json`).
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,

    /// Include wall-clock timing (`wall_ms` is `null` by default for determinism).
    #[arg(long, global = true, default_value_t = false)]
    timing: bool,

    /// Suppress non-essential human-readable output.
    #[arg(short, long, global = true, default_value_t = false)]
    quiet: bool,

    /// Emit verbose diagnostics to stderr.
    #[arg(short, long, global = true, default_value_t = false)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Create a new canonical `.rschem` schematic sheet.
    New {
        /// Output `.rschem` file path.
        path: PathBuf,
        /// Optional sheet name (defaults to file stem).
        #[arg(long)]
        name: Option<String>,
        /// Optional PDK context (`ihp-sg13g2`, `sky130A`, `gf180mcuD`).
        #[arg(long)]
        pdk: Option<String>,
        /// Overwrite an existing file at `path`.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Inspect a `.rschem` schematic sheet and emit deterministic structured metadata.
    Inspect {
        /// Path to the input `.rschem` file.
        sheet: PathBuf,
        /// Include subsheet hierarchy summary.
        #[arg(long)]
        hierarchy: bool,
        /// Include EM-backed instance summary.
        #[arg(long)]
        em: bool,
    },
    /// List or probe registered circuit, EM, and digital simulators.
    Simulators {
        #[command(subcommand)]
        action: SimulatorsAction,
    },
}

#[derive(Subcommand, Debug)]
enum SimulatorsAction {
    /// List all built-in simulator manifests without executing subprocesses.
    List,
    /// Probe host availability and versions of registered simulators.
    Probe,
}

#[derive(Debug, Serialize)]
struct NewPayload {
    path: String,
    name: String,
    pdk: Option<String>,
    rev: String,
}

#[derive(Debug, Serialize)]
struct InspectPayload {
    name: String,
    pdk: Option<String>,
    rev: String,
    grid_mgu: i64,
    instance_count: usize,
    wire_count: usize,
    junction_count: usize,
    label_count: usize,
    port_count: usize,
    analysis_count: usize,
    em_block_count: usize,
    subsheet_count: usize,
    evaluated_params: BTreeMap<String, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subsheets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    em_blocks: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct SimulatorListItem {
    name: String,
    display_name: String,
    kind: rustschem_sim::SimulatorKind,
    netlist_dialect: String,
    capabilities: Vec<String>,
}

fn emit_json<T: Serialize>(envelope: &Envelope<T>) {
    if let Ok(s) = serde_json::to_string_pretty(envelope) {
        println!("{s}");
    }
}

fn emit_error(
    command: &'static str,
    format: OutputFormat,
    device: DeviceReport,
    wall_ms: Option<f64>,
    err: &SchemError,
) -> ExitCode {
    let diag = err.to_diagnostic();
    match format {
        OutputFormat::Json => {
            let env: Envelope<()> = Envelope {
                schema: "rusteda.v1",
                ok: false,
                status: "error",
                command,
                device,
                wall_ms,
                payload: None,
                diagnostic: Some(diag),
            };
            emit_json(&env);
        }
        OutputFormat::Text => {
            eprintln!("error [{}]: {}", diag.code, diag.message);
        }
    }
    ExitCode::from(err.exit_code())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let t0 = Instant::now();
    if cli.threads > 0 {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(cli.threads)
            .build_global();
    }
    let device_choice = CliDevice::resolve(cli.device);
    let device_report = DeviceReport::resolve(device_choice);
    let limits = ResourceLimits::default();

    if cli.verbose {
        eprintln!(
            "rustschem: device={} threads={}",
            device_report.selected, cli.threads
        );
    }

    match cli.command {
        Commands::New {
            path,
            name,
            pdk,
            force,
        } => {
            if path.exists() && !force {
                let err = SchemError::InvalidOp(format!(
                    "refusing to overwrite existing file `{}` without `--force`",
                    path.display()
                ));
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                return emit_error("new", cli.format, device_report, wall_ms, &err);
            }
            let sheet_name = name.unwrap_or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("top")
                    .to_owned()
            });
            let db = SchematicDb::new(sheet_name.clone(), pdk.clone());
            let rev = match db.revision_sha256() {
                Ok(r) => r,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("new", cli.format, device_report, wall_ms, &e);
                }
            };
            if let Err(e) = write_rschem_file(&path, &db) {
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                return emit_error("new", cli.format, device_report, wall_ms, &e);
            }
            let payload = NewPayload {
                path: path.display().to_string(),
                name: sheet_name,
                pdk,
                rev,
            };
            let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
            match cli.format {
                OutputFormat::Json => emit_json(&Envelope {
                    schema: "rusteda.v1",
                    ok: true,
                    status: "ok",
                    command: "new",
                    device: device_report,
                    wall_ms,
                    payload: Some(payload),
                    diagnostic: None,
                }),
                OutputFormat::Text if !cli.quiet => {
                    println!("created {} ({})", payload.path, payload.rev);
                }
                OutputFormat::Text => {}
            }
            ExitCode::SUCCESS
        }
        Commands::Inspect {
            sheet,
            hierarchy,
            em,
        } => {
            let db = match read_rschem_file(&sheet, &limits) {
                Ok(db) => db,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("inspect", cli.format, device_report, wall_ms, &e);
                }
            };
            let rev = match db.revision_sha256() {
                Ok(r) => r,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("inspect", cli.format, device_report, wall_ms, &e);
                }
            };
            let evaluated_params = match resolve_all_params(&db.params, &limits) {
                Ok(p) => p,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("inspect", cli.format, device_report, wall_ms, &e);
                }
            };
            let mut em_insts: Vec<String> = db
                .instances
                .iter()
                .filter(|(_, inst)| inst.em_block.is_some())
                .map(|(_, inst)| inst.refdes.clone())
                .collect();
            em_insts.sort();

            let payload = InspectPayload {
                name: db.name.clone(),
                pdk: db.pdk.clone(),
                rev,
                grid_mgu: db.grid_mgu,
                instance_count: db.instances.len(),
                wire_count: db.wires.len(),
                junction_count: db.junctions.len(),
                label_count: db.labels.len(),
                port_count: db.ports.len(),
                analysis_count: db.analyses.len(),
                em_block_count: em_insts.len(),
                subsheet_count: db.subsheets.len(),
                evaluated_params,
                subsheets: hierarchy.then(|| db.subsheets.keys().cloned().collect()),
                em_blocks: em.then_some(em_insts),
            };
            let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
            match cli.format {
                OutputFormat::Json => emit_json(&Envelope {
                    schema: "rusteda.v1",
                    ok: true,
                    status: "ok",
                    command: "inspect",
                    device: device_report,
                    wall_ms,
                    payload: Some(payload),
                    diagnostic: None,
                }),
                OutputFormat::Text if !cli.quiet => {
                    println!(
                        "sheet={} rev={} instances={} wires={} ports={} analyses={} em_blocks={}",
                        payload.name,
                        payload.rev,
                        payload.instance_count,
                        payload.wire_count,
                        payload.port_count,
                        payload.analysis_count,
                        payload.em_block_count,
                    );
                }
                OutputFormat::Text => {}
            }
            ExitCode::SUCCESS
        }
        Commands::Simulators { action } => match action {
            SimulatorsAction::List => {
                let manifests = builtin_simulator_manifests();
                let items: Vec<SimulatorListItem> = manifests
                    .into_values()
                    .map(|m| SimulatorListItem {
                        name: m.name,
                        display_name: m.display_name,
                        kind: m.kind,
                        netlist_dialect: m.netlist_dialect,
                        capabilities: m.capabilities,
                    })
                    .collect();
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                match cli.format {
                    OutputFormat::Json => emit_json(&Envelope {
                        schema: "rusteda.v1",
                        ok: true,
                        status: "ok",
                        command: "simulators.list",
                        device: device_report,
                        wall_ms,
                        payload: Some(items),
                        diagnostic: None,
                    }),
                    OutputFormat::Text if !cli.quiet => {
                        for item in &items {
                            println!(
                                "{:<12} [{:?}] dialect={} caps={}",
                                item.name,
                                item.kind,
                                item.netlist_dialect,
                                item.capabilities.join(",")
                            );
                        }
                    }
                    OutputFormat::Text => {}
                }
                ExitCode::SUCCESS
            }
            SimulatorsAction::Probe => {
                let manifests = builtin_simulator_manifests();
                let reports: Vec<SimulatorProbeReport> =
                    manifests.values().map(probe_simulator).collect();
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                match cli.format {
                    OutputFormat::Json => emit_json(&Envelope {
                        schema: "rusteda.v1",
                        ok: true,
                        status: "ok",
                        command: "simulators.probe",
                        device: device_report,
                        wall_ms,
                        payload: Some(reports),
                        diagnostic: None,
                    }),
                    OutputFormat::Text if !cli.quiet => {
                        for r in &reports {
                            let status = if r.available { "OK" } else { "MISSING" };
                            println!(
                                "{:<12} {:<7} via={:<22} version={}",
                                r.name,
                                status,
                                r.resolved_via.as_deref().unwrap_or("-"),
                                r.version.as_deref().unwrap_or("-")
                            );
                        }
                    }
                    OutputFormat::Text => {}
                }
                ExitCode::SUCCESS
            }
        },
    }
}
