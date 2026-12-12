// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified Agent-first `rustschem` CLI binary emitting deterministic `rusteda.v1` JSON envelopes.

#![allow(clippy::print_stdout)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use rusteda_compute::device::DeviceChoice;
use rustschem_core::{Diagnostic, ResourceLimits, SchemError, SchematicDb, resolve_all_params};
use rustschem_formats::{read_rschem_file, write_rschem_file};
use rustschem_render::{
    CrossingStyle, GpuContext, GpuRenderer, OverlayData, RenderOptions, ThemePalette, Viewport,
    build_display_list, render_cpu_rgba, write_pdf_file, write_svg_file,
};
use rustschem_sim::{SimulatorProbeReport, builtin_simulator_manifests, probe_simulator};
use rustschem_symbols::SymbolLibrary;
use serde::Serialize;

const AFTER_HELP: &str = "\
Getting Started:
  # Create a new canonical schematic sheet:
  rustschem new amp.rschem --pdk ihp-sg13g2 --format json

  # Inspect structure, revision hash, evaluated parameters, and analyses:
  rustschem inspect fixtures/canonical/diff_amp.rschem --format json

  # Render publication-grade Vector SVG, Vector PDF, or high-DPI PNG:
  rustschem render fixtures/canonical/diff_amp.rschem --out diff_amp.pdf --theme paper-light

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum AnnotateMode {
    Op,
    Erc,
    Adjoint,
    All,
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
    fn cpu_only(choice: DeviceChoice, reason: &'static str) -> Self {
        let (requested, fallback_reason) = match choice {
            DeviceChoice::Auto => ("auto", None),
            DeviceChoice::Cpu => ("cpu", None),
            DeviceChoice::Gpu => ("gpu", Some(reason)),
            DeviceChoice::Metal => ("metal", Some(reason)),
            DeviceChoice::Cuda => ("cuda", Some("CUDA unavailable; running on CPU")),
        };
        Self {
            requested,
            selected: "cpu",
            gpu_used: false,
            fallback_reason,
        }
    }

    fn requested_str(choice: DeviceChoice) -> &'static str {
        match choice {
            DeviceChoice::Auto => "auto",
            DeviceChoice::Cpu => "cpu",
            DeviceChoice::Gpu => "gpu",
            DeviceChoice::Metal => "metal",
            DeviceChoice::Cuda => "cuda",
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
    /// Headless publication-grade render to Vector SVG, Vector PDF, or high-DPI PNG.
    Render {
        /// Path to the input `.rschem` schematic file.
        sheet: PathBuf,
        /// Output file path (extension determines backend: `.svg`, `.pdf`, `.png`).
        #[arg(long)]
        out: PathBuf,
        /// Theme name (`paper-light`, `publication-bw`, `signal-forge-dark`).
        #[arg(long, default_value = "paper-light")]
        theme: String,
        /// Optional annotation overlay filter (`op`, `erc`, `adjoint`, `all`).
        #[arg(long, value_enum)]
        annotate: Option<AnnotateMode>,
        /// Optional overlay JSON file providing OP voltages, device ops, ERC markers, or adjoint badges.
        #[arg(long)]
        results: Option<PathBuf>,
        /// Output width in pixels (PNG) or logical viewport reference width (SVG/PDF).
        #[arg(long, default_value_t = 2400)]
        width: u32,
        /// Output height in pixels (PNG) or logical viewport reference height (SVG/PDF).
        #[arg(long, default_value_t = 1600)]
        height: u32,
        /// Suppress background dot grid.
        #[arg(long, default_value_t = false)]
        no_grid: bool,
        /// Force pure white `#FFFFFF` background (for publication print).
        #[arg(long, default_value_t = false)]
        white_bg: bool,
        /// Draw semicircular bridge hops on non-connecting wire crossings.
        #[arg(long, default_value_t = false)]
        bridge_hops: bool,
        /// Fail with exit code 2 if any instance references an unknown symbol ID.
        #[arg(long, default_value_t = false)]
        strict_symbols: bool,
    },
    /// Inspect built-in clean-room Razavi, RF/EM, and PDK symbol library.
    Symbols {
        #[command(subcommand)]
        action: SymbolsAction,
    },
    /// List or probe registered circuit, EM, and digital simulators.
    Simulators {
        #[command(subcommand)]
        action: SimulatorsAction,
    },
}

#[derive(Subcommand, Debug)]
enum SymbolsAction {
    /// List all registered clean-room symbols.
    List {
        /// Optional category filter (`analog_basic`, `rf_ems`, `ihp`, `sky130`, `gf180`).
        #[arg(long)]
        category: Option<String>,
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
struct RenderPayload {
    sheet: String,
    out: String,
    format: &'static str,
    theme: String,
    width: u32,
    height: u32,
    capsules: usize,
    circles: usize,
    triangles: usize,
    texts: usize,
    unknown_symbols: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SymbolListItem {
    id: String,
    category: String,
    display_name: String,
    refdes_prefix: String,
    pdk: Option<String>,
    variants: Vec<String>,
    pins: usize,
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

fn filter_overlays(mut data: OverlayData, mode: Option<AnnotateMode>) -> OverlayData {
    match mode {
        None => OverlayData::default(),
        Some(AnnotateMode::All) => data,
        Some(AnnotateMode::Op) => {
            data.erc_markers.clear();
            data.adjoint_badges.clear();
            data
        }
        Some(AnnotateMode::Erc) => {
            data.node_voltages.clear();
            data.device_ops.clear();
            data.adjoint_badges.clear();
            data
        }
        Some(AnnotateMode::Adjoint) => {
            data.node_voltages.clear();
            data.device_ops.clear();
            data.erc_markers.clear();
            data
        }
    }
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
    let cpu_device_report = DeviceReport::cpu_only(device_choice, "metadata command runs on CPU");
    let limits = ResourceLimits::default();

    if cli.verbose {
        eprintln!(
            "rustschem: requested_device={} threads={}",
            DeviceReport::requested_str(device_choice),
            cli.threads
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
                return emit_error("new", cli.format, cpu_device_report, wall_ms, &err);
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
                    return emit_error("new", cli.format, cpu_device_report, wall_ms, &e);
                }
            };
            if let Err(e) = write_rschem_file(&path, &db) {
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                return emit_error("new", cli.format, cpu_device_report, wall_ms, &e);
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
                    device: cpu_device_report,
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
                    return emit_error("inspect", cli.format, cpu_device_report, wall_ms, &e);
                }
            };
            let rev = match db.revision_sha256() {
                Ok(r) => r,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("inspect", cli.format, cpu_device_report, wall_ms, &e);
                }
            };
            let evaluated_params = match resolve_all_params(&db.params, &limits) {
                Ok(p) => p,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("inspect", cli.format, cpu_device_report, wall_ms, &e);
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
                    device: cpu_device_report,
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
        Commands::Render {
            sheet,
            out,
            theme,
            annotate,
            results,
            width,
            height,
            no_grid,
            white_bg,
            bridge_hops,
            strict_symbols,
        } => {
            let db = match read_rschem_file(&sheet, &limits) {
                Ok(db) => db,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("render", cli.format, cpu_device_report, wall_ms, &e);
                }
            };
            let palette = match ThemePalette::builtin(&theme) {
                Ok(t) => t,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("render", cli.format, cpu_device_report, wall_ms, &e);
                }
            };
            let raw_overlays = if let Some(res_path) = results {
                match fs::read_to_string(&res_path)
                    .map_err(|e| SchemError::Io(format!("{}: {e}", res_path.display())))
                    .and_then(|s| {
                        serde_json::from_str::<OverlayData>(&s)
                            .map_err(|e| SchemError::InvalidJson(e.to_string()))
                    }) {
                    Ok(o) => o,
                    Err(e) => {
                        let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                        return emit_error("render", cli.format, cpu_device_report, wall_ms, &e);
                    }
                }
            } else {
                OverlayData::default()
            };
            let overlays = filter_overlays(raw_overlays, annotate.or(Some(AnnotateMode::All)));
            let opts = RenderOptions {
                show_grid: no_grid.then_some(false),
                pub_white_bg: white_bg,
                crossing_override: bridge_hops.then_some(CrossingStyle::BridgeHop),
                overlays,
                ..RenderOptions::default()
            };
            let symbols = SymbolLibrary::builtin();
            let dl = match build_display_list(&db, &symbols, &palette, &opts) {
                Ok(d) => d,
                Err(e) => {
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("render", cli.format, cpu_device_report, wall_ms, &e);
                }
            };
            if strict_symbols && !dl.unknown_symbols.is_empty() {
                let err = SchemError::NotFound {
                    kind: "symbol",
                    name: dl.unknown_symbols.join(", "),
                };
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                return emit_error("render", cli.format, cpu_device_report, wall_ms, &err);
            }

            let vp = Viewport::fit_bounds(dl.bounds_mgu, width.max(64), height.max(64), 0.08);
            let ext = out
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();

            let (fmt_label, render_device) = match ext.as_str() {
                "svg" => {
                    if let Err(e) = write_svg_file(&out, &dl, &vp) {
                        let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                        return emit_error("render", cli.format, cpu_device_report, wall_ms, &e);
                    }
                    (
                        "svg",
                        DeviceReport::cpu_only(device_choice, "vector SVG export runs on CPU"),
                    )
                }
                "pdf" => {
                    if let Err(e) = write_pdf_file(&out, &dl, &vp) {
                        let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                        return emit_error("render", cli.format, cpu_device_report, wall_ms, &e);
                    }
                    (
                        "pdf",
                        DeviceReport::cpu_only(device_choice, "vector PDF export runs on CPU"),
                    )
                }
                "png" => {
                    // Single-frame headless PNG defaults to fast Rayon CPU under `--device auto`
                    // (avoids GPU cold-start latency); explicit `--device gpu|metal` uses wgpu SDF.
                    let want_gpu = matches!(device_choice, DeviceChoice::Gpu | DeviceChoice::Metal);
                    let (img, dev_rep) = if want_gpu {
                        match GpuContext::new_headless()
                            .and_then(GpuRenderer::new)
                            .and_then(|mut r| r.render_rgba(&dl, &vp))
                        {
                            Ok(img) => (
                                img,
                                DeviceReport {
                                    requested: DeviceReport::requested_str(device_choice),
                                    selected: "gpu",
                                    gpu_used: true,
                                    fallback_reason: None,
                                },
                            ),
                            Err(e) => {
                                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                                return emit_error(
                                    "render",
                                    cli.format,
                                    cpu_device_report,
                                    wall_ms,
                                    &e,
                                );
                            }
                        }
                    } else {
                        let img = render_cpu_rgba(&dl, &vp);
                        let rep = DeviceReport::cpu_only(
                            device_choice,
                            "CUDA unavailable; single-frame rasterization ran on Rayon CPU",
                        );
                        (img, rep)
                    };
                    if let Err(e) = img.save_png(&out) {
                        let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                        return emit_error("render", cli.format, dev_rep, wall_ms, &e);
                    }
                    ("png", dev_rep)
                }
                other => {
                    let err = SchemError::InvalidOp(format!(
                        "unsupported render output extension `.{other}` (expected `.svg`, `.pdf`, or `.png`)"
                    ));
                    let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                    return emit_error("render", cli.format, cpu_device_report, wall_ms, &err);
                }
            };

            let payload = RenderPayload {
                sheet: db.name.clone(),
                out: out.display().to_string(),
                format: fmt_label,
                theme: palette.name.clone(),
                width: vp.width_px,
                height: vp.height_px,
                capsules: dl.capsules.len(),
                circles: dl.circles.len(),
                triangles: dl.triangles.len(),
                texts: dl.texts.len(),
                unknown_symbols: dl.unknown_symbols,
            };
            let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
            match cli.format {
                OutputFormat::Json => emit_json(&Envelope {
                    schema: "rusteda.v1",
                    ok: true,
                    status: "ok",
                    command: "render",
                    device: render_device,
                    wall_ms,
                    payload: Some(payload),
                    diagnostic: None,
                }),
                OutputFormat::Text if !cli.quiet => {
                    println!(
                        "rendered {} -> {} ({} {}x{}, theme={})",
                        payload.sheet,
                        payload.out,
                        payload.format,
                        payload.width,
                        payload.height,
                        payload.theme
                    );
                }
                OutputFormat::Text => {}
            }
            ExitCode::SUCCESS
        }
        Commands::Symbols { action } => match action {
            SymbolsAction::List { category } => {
                let lib = SymbolLibrary::builtin();
                let mut items = Vec::new();
                for id in lib.list_ids() {
                    if let Some(sym) = lib.get(id) {
                        if let Some(cat) = &category {
                            if !sym.category.eq_ignore_ascii_case(cat) {
                                continue;
                            }
                        }
                        items.push(SymbolListItem {
                            id: sym.id.clone(),
                            category: sym.category.clone(),
                            display_name: sym.display_name.clone(),
                            refdes_prefix: sym.refdes_prefix.clone(),
                            pdk: sym.pdk.clone(),
                            variants: sym.variants.keys().cloned().collect(),
                            pins: sym.pins.len(),
                        });
                    }
                }
                let wall_ms = cli.timing.then(|| t0.elapsed().as_secs_f64() * 1e3);
                match cli.format {
                    OutputFormat::Json => emit_json(&Envelope {
                        schema: "rusteda.v1",
                        ok: true,
                        status: "ok",
                        command: "symbols.list",
                        device: cpu_device_report,
                        wall_ms,
                        payload: Some(items),
                        diagnostic: None,
                    }),
                    OutputFormat::Text if !cli.quiet => {
                        for it in &items {
                            println!(
                                "{:<26} [{}] pins={} variants={}",
                                it.id,
                                it.category,
                                it.pins,
                                it.variants.join(",")
                            );
                        }
                    }
                    OutputFormat::Text => {}
                }
                ExitCode::SUCCESS
            }
        },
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
                        device: cpu_device_report,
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
                        device: cpu_device_report,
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
