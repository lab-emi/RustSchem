// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified Agent-first `rustschem` CLI binary emitting deterministic `rusteda.v1` JSON envelopes.
//!
//! Exit codes: `0` success / clean / identical, `1` electrical check failed (ERC errors,
//! structural differences found), `2` invalid input, resource limit, or revision conflict.

#![allow(clippy::print_stdout)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand, ValueEnum};
use rusteda_compute::device::DeviceChoice;
use rustschem_core::{
    Diagnostic, EditBatch, ErcReport, ResourceLimits, SchemError, SchemResult, SchematicDb,
    Severity, TransactionLog, resolve_all_params,
};
use rustschem_formats::{
    ImportResult, NetlistDialect, NetlistOptions, PdkKind, ProcessCorner, export_xschem_str,
    generate_netlist, import_qucs_str, import_spice_str, import_xschem_str, read_rschem_file,
    write_rschem_file,
};
use rustschem_layout::{
    AutoLayoutConfig, AutoLayoutReport, InstanceDiff, RouteStats, SchematicDiff,
    auto_layout_schematic, diff_schematics, route_schematic_astar, run_sheet_erc,
};
use rustschem_render::{
    CrossingStyle, DeviceOpBadge, DisplayList, ErcOverlayMarker, GpuContext, GpuRenderer,
    OverlayData, RenderOptions, ThemePalette, Viewport, build_display_list, render_cpu_rgba,
    write_pdf_file, write_svg_file,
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

  # Apply an atomic semantic edit batch (rustschem.edit.v1) guarded by optimistic concurrency:
  rustschem edit amp.rschem --ops ops.json --base-rev sha256:... --auto-route --format json

  # Symmetry-aware Razavi auto-placement + Manhattan A* routing of a coordinate-free sheet:
  rustschem auto-layout amp.rschem --style razavi --symmetry auto --route astar --out amp_placed.rschem

  # Electrical rule check (exit 1 on errors, or on warnings with --strict):
  rustschem erc amp_placed.rschem --strict --format json

  # Structural electrical diff with a visual overlay of added/modified/removed devices:
  rustschem diff amp.rschem amp_v2.rschem --out amp_diff.svg --format json

  # Render publication-grade Vector SVG, Vector PDF, or high-DPI PNG:
  rustschem render fixtures/canonical/diff_amp.rschem --out diff_amp.pdf --theme paper-light

  # Probe native (RustSpice/RustEMS) and external simulators:
  rustschem simulators probe --format json

  # Netlist a sheet for ngspice / Xyce / Spectre / CDL (LVS) / Verilog:
  rustschem netlist amp.rschem --dialect ngspice --out amp.cir --format json

  # Import xschem / Qucs-S schematics or SPICE / CDL netlists (refuses TCL, never overwrites):
  rustschem import --from xschem amp.sch --out amp.rschem --format json
  rustschem import --from spice amp.cir --out amp.rschem --auto-layout --format json

  # Export to xschem, a netlist dialect, or a publication figure:
  rustschem export amp.rschem --to xschem --out amp.sch --format json";

const METADATA_ON_CPU: &str = "metadata command runs on CPU";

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum LayoutStyle {
    /// Razavi textbook style: VDD top, VSS bottom, signal left-to-right, mirrored pairs.
    #[default]
    Razavi,
}

impl LayoutStyle {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Razavi => "razavi",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum SymmetryMode {
    /// Detect diff pairs / current mirrors and place them with exact mirror symmetry.
    #[default]
    Auto,
    /// Disable symmetry constraints.
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum RouteMode {
    /// Obstacle-avoiding orthogonal Manhattan A* routing.
    #[default]
    Astar,
    /// Place only; leave nets unrouted (semantic `pin_nets` only).
    #[value(name = "none")]
    Unrouted,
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
    /// Apply an atomic `rustschem.edit.v1` batch (all-or-nothing, `--base-rev` guarded).
    Edit {
        /// Path to the `.rschem` sheet to edit in place.
        sheet: PathBuf,
        /// Path to the `rustschem.edit.v1` JSON batch.
        #[arg(long)]
        ops: PathBuf,
        /// Expected current revision (`sha256:<hex>`); overrides the batch `base_rev`.
        #[arg(long)]
        base_rev: Option<String>,
        /// Run symmetry-aware auto-layout + A* routing after the batch commits.
        #[arg(long, default_value_t = false)]
        auto_route: bool,
        /// Validate and report the resulting revision without writing the sheet.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Analog symmetry-aware Razavi auto-placement and obstacle-avoiding Manhattan routing.
    AutoLayout {
        /// Path to the input `.rschem` sheet (coordinates may be absent / all at the origin).
        sheet: PathBuf,
        /// Placement style.
        #[arg(long, value_enum, default_value_t = LayoutStyle::Razavi)]
        style: LayoutStyle,
        /// Mirror-symmetry constraints for recognized diff pairs and current mirrors.
        #[arg(long, value_enum, default_value_t = SymmetryMode::Auto)]
        symmetry: SymmetryMode,
        /// Routing engine.
        #[arg(long, value_enum, default_value_t = RouteMode::Astar)]
        route: RouteMode,
        /// Output `.rschem` path (may equal the input; written atomically).
        #[arg(long)]
        out: PathBuf,
    },
    /// Run the 12-rule electrical rule check.
    Erc {
        /// Path to the `.rschem` sheet.
        sheet: PathBuf,
        /// Treat warnings as failures (exit code `1`).
        #[arg(long, default_value_t = false)]
        strict: bool,
    },
    /// Structural electrical diff of two sheets with optional visual diff overlay.
    Diff {
        /// Baseline `.rschem` sheet.
        sheet_a: PathBuf,
        /// Revised `.rschem` sheet.
        sheet_b: PathBuf,
        /// Optional visual diff of `sheet_b` (`.svg`, `.pdf`, or `.png`).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Theme for the visual diff.
        #[arg(long, default_value = "paper-light")]
        theme: String,
        /// Visual diff width in pixels (PNG) or logical reference width (SVG/PDF).
        #[arg(long, default_value_t = 2400)]
        width: u32,
        /// Visual diff height in pixels (PNG) or logical reference height (SVG/PDF).
        #[arg(long, default_value_t = 1600)]
        height: u32,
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
    /// Generate a deterministic SPICE-family, Spectre, CDL, or Verilog netlist from a sheet.
    Netlist {
        /// Path to the input `.rschem` schematic file.
        sheet: PathBuf,
        /// Target netlist dialect.
        #[arg(long, value_enum)]
        dialect: DialectArg,
        /// Process corner (`tt`, `ss`, `ff`, `sf`, `fs`).
        #[arg(long, default_value = "tt")]
        corner: String,
        /// Override the sheet PDK (`ihp-sg13g2`, `sky130A`, `gf180mcuD`).
        #[arg(long)]
        pdk: Option<String>,
        /// Emit the PDK model `.lib` / `.include` cards for the selected corner.
        #[arg(long, default_value_t = false)]
        include_pdk_libs: bool,
        /// Omit analysis cards (`.op`, `.ac`, `.tran`, ...).
        #[arg(long, default_value_t = false)]
        no_analyses: bool,
        /// Write the netlist to this file (atomically) instead of inlining it in the envelope.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Import an xschem / Qucs-S schematic or a SPICE / CDL netlist into a `.rschem` sheet.
    Import {
        /// Source format.
        #[arg(long, value_enum)]
        from: ImportFormat,
        /// Input file.
        input: PathBuf,
        /// Output `.rschem` path (written atomically).
        #[arg(long)]
        out: PathBuf,
        /// Sheet name (default: the name recorded by a RustSchem xschem export, else the input file stem).
        #[arg(long)]
        name: Option<String>,
        /// Run Razavi auto-placement + A* routing after import (for coordinate-free netlists).
        #[arg(long, default_value_t = false)]
        auto_layout: bool,
        /// Overwrite an existing output file.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Export a sheet to xschem, a netlist dialect, or a vector/raster figure.
    Export {
        /// Path to the input `.rschem` schematic file.
        sheet: PathBuf,
        /// Target format.
        #[arg(long, value_enum)]
        to: ExportFormat,
        /// Output file (written atomically for text formats).
        #[arg(long)]
        out: PathBuf,
        /// Process corner for netlist exports.
        #[arg(long, default_value = "tt")]
        corner: String,
        /// Theme for figure exports (`paper-light`, `publication-bw`, `signal-forge-dark`).
        #[arg(long, default_value = "paper-light")]
        theme: String,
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

impl Commands {
    /// Stable `rusteda.v1` command name and the CPU-fallback reason used in error envelopes.
    fn meta(&self) -> (&'static str, &'static str) {
        match self {
            Self::New { .. } => ("new", METADATA_ON_CPU),
            Self::Inspect { .. } => ("inspect", METADATA_ON_CPU),
            Self::Edit { .. } => ("edit", "schematic editing runs on CPU"),
            Self::AutoLayout { .. } => ("auto-layout", "auto-layout runs on CPU"),
            Self::Erc { .. } => ("erc", "ERC runs on CPU"),
            Self::Diff { .. } => ("diff", "structural diff runs on CPU"),
            Self::Render { .. } => ("render", METADATA_ON_CPU),
            Self::Netlist { .. } => ("netlist", "netlisting runs on CPU"),
            Self::Import { .. } => ("import", "format import runs on CPU"),
            Self::Export { .. } => ("export", "format export runs on CPU"),
            Self::Symbols {
                action: SymbolsAction::List { .. },
            } => ("symbols.list", METADATA_ON_CPU),
            Self::Simulators {
                action: SimulatorsAction::List,
            } => ("simulators.list", METADATA_ON_CPU),
            Self::Simulators {
                action: SimulatorsAction::Probe,
            } => ("simulators.probe", METADATA_ON_CPU),
        }
    }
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

/// Serializable mirror of [`RouteStats`] for `rusteda.v1` receipts.
#[derive(Debug, Serialize)]
struct RouteSummary {
    routed_nets: usize,
    wire_segments: usize,
    junctions: usize,
    body_crossings: usize,
}

impl From<RouteStats> for RouteSummary {
    fn from(s: RouteStats) -> Self {
        Self {
            routed_nets: s.routed_nets,
            wire_segments: s.wire_segments,
            junctions: s.junctions,
            body_crossings: s.body_crossings,
        }
    }
}

#[derive(Debug, Serialize)]
struct EditPayload {
    sheet: String,
    dry_run: bool,
    written: bool,
    prev_rev: String,
    new_rev: String,
    ops_applied: usize,
    /// `full` (auto-place + route) or `route_only`, when post-edit layout ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    layout_mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_layout: Option<AutoLayoutReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<RouteSummary>,
}

#[derive(Debug, Serialize)]
struct AutoLayoutPayload {
    sheet: String,
    input: String,
    out: String,
    style: &'static str,
    symmetry: bool,
    route: bool,
    prev_rev: String,
    new_rev: String,
    report: AutoLayoutReport,
}

#[derive(Debug, Serialize)]
struct ErcPayload {
    sheet: String,
    strict: bool,
    #[serde(flatten)]
    report: ErcReport,
}

#[derive(Debug, Serialize)]
struct VisualDiff {
    out: String,
    format: &'static str,
}

#[derive(Debug, Serialize)]
struct DiffPayload {
    sheet_a: String,
    sheet_b: String,
    #[serde(flatten)]
    diff: SchematicDiff,
    #[serde(skip_serializing_if = "Option::is_none")]
    visual: Option<VisualDiff>,
}

/// Failed command: coded error plus the device report to attach (CPU fallback if `None`).
#[derive(Debug)]
struct CmdError {
    err: SchemError,
    device: Option<DeviceReport>,
}

impl From<SchemError> for CmdError {
    fn from(err: SchemError) -> Self {
        Self { err, device: None }
    }
}

type CmdResult = Result<ExitCode, CmdError>;

/// Global per-invocation context shared by every subcommand.
#[derive(Debug)]
struct Ctx {
    format: OutputFormat,
    quiet: bool,
    timing: bool,
    t0: Instant,
    device: DeviceChoice,
    limits: ResourceLimits,
}

impl Ctx {
    fn wall_ms(&self) -> Option<f64> {
        self.timing.then(|| self.t0.elapsed().as_secs_f64() * 1e3)
    }

    fn cpu(&self, reason: &'static str) -> DeviceReport {
        DeviceReport::cpu_only(self.device, reason)
    }

    /// Human-readable text output requested (and not silenced by `--quiet`).
    fn text(&self) -> bool {
        self.format == OutputFormat::Text && !self.quiet
    }

    /// Emit a `rusteda.v1` envelope when `--format json` is selected.
    fn emit<T: Serialize>(
        &self,
        command: &'static str,
        ok: bool,
        status: &'static str,
        device: DeviceReport,
        payload: T,
    ) {
        if self.format == OutputFormat::Json {
            emit_json(&Envelope {
                schema: "rusteda.v1",
                ok,
                status,
                command,
                device,
                wall_ms: self.wall_ms(),
                payload: Some(payload),
                diagnostic: None,
            });
        }
    }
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

fn io_err(path: &Path, e: &std::io::Error) -> SchemError {
    SchemError::Io(format!("{}: {e}", path.display()))
}

/// Write canonical `.rschem` JSON atomically (synced sibling temp file + `rename`), so a failed
/// or interrupted write never leaves a torn sheet behind.
fn write_rschem_atomic(path: &Path, db: &SchematicDb) -> SchemResult<()> {
    let json = db.to_canonical_json()?;
    let file_name = path.file_name().ok_or_else(|| {
        SchemError::InvalidOp(format!("output path `{}` has no file name", path.display()))
    })?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| io_err(dir, &e))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let result = fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(json.as_bytes())?;
            f.sync_all()
        })
        .map_err(|e| io_err(&tmp, &e))
        .and_then(|()| fs::rename(&tmp, path).map_err(|e| io_err(path, &e)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Read and parse a `rustschem.edit.v1` batch (schema version is validated on apply).
fn read_edit_batch(path: &Path, limits: &ResourceLimits) -> SchemResult<EditBatch> {
    let meta = fs::metadata(path).map_err(|e| io_err(path, &e))?;
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    limits.check_usize("file_bytes", size, limits.max_file_bytes)?;
    let text = fs::read_to_string(path).map_err(|e| io_err(path, &e))?;
    serde_json::from_str(&text)
        .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", path.display())))
}

/// Post-edit layout requested by `--auto-route` or the batch `auto_layout` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditLayout {
    Full,
    RouteOnly,
}

fn resolve_edit_layout(
    batch_mode: Option<&str>,
    auto_route: bool,
) -> SchemResult<Option<EditLayout>> {
    match batch_mode {
        Some("route_only") => Ok(Some(EditLayout::RouteOnly)),
        Some("incremental" | "full" | "razavi") => Ok(Some(EditLayout::Full)),
        Some(other) => Err(SchemError::InvalidOp(format!(
            "unsupported auto_layout mode `{other}` (expected `incremental`, `full`, `razavi`, or `route_only`)"
        ))),
        None => Ok(auto_route.then_some(EditLayout::Full)),
    }
}

/// Export a display list by output extension (`.svg`, `.pdf`, `.png`).
///
/// Single-frame headless PNG defaults to fast Rayon CPU under `--device auto` (avoids GPU
/// cold-start latency); explicit `--device gpu|metal` uses the wgpu SDF renderer.
fn export_display_list(
    out: &Path,
    dl: &DisplayList,
    vp: &Viewport,
    device: DeviceChoice,
) -> Result<(&'static str, DeviceReport), CmdError> {
    let ext = out
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => {
            write_svg_file(out, dl, vp)?;
            Ok((
                "svg",
                DeviceReport::cpu_only(device, "vector SVG export runs on CPU"),
            ))
        }
        "pdf" => {
            write_pdf_file(out, dl, vp)?;
            Ok((
                "pdf",
                DeviceReport::cpu_only(device, "vector PDF export runs on CPU"),
            ))
        }
        "png" => {
            let (img, rep) = if matches!(device, DeviceChoice::Gpu | DeviceChoice::Metal) {
                let img = GpuContext::new_headless()
                    .and_then(GpuRenderer::new)
                    .and_then(|mut r| r.render_rgba(dl, vp))?;
                let rep = DeviceReport {
                    requested: DeviceReport::requested_str(device),
                    selected: "gpu",
                    gpu_used: true,
                    fallback_reason: None,
                };
                (img, rep)
            } else {
                let rep = DeviceReport::cpu_only(
                    device,
                    "CUDA unavailable; single-frame rasterization ran on Rayon CPU",
                );
                (render_cpu_rgba(dl, vp), rep)
            };
            img.save_png(out).map_err(|err| CmdError {
                err,
                device: Some(rep.clone()),
            })?;
            Ok(("png", rep))
        }
        other => Err(SchemError::InvalidOp(format!(
            "unsupported render output extension `.{other}` (expected `.svg`, `.pdf`, or `.png`)"
        ))
        .into()),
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
    let ctx = Ctx {
        format: cli.format,
        quiet: cli.quiet,
        timing: cli.timing,
        t0,
        device: CliDevice::resolve(cli.device),
        limits: ResourceLimits::default(),
    };
    if cli.verbose {
        eprintln!(
            "rustschem: requested_device={} threads={}",
            DeviceReport::requested_str(ctx.device),
            cli.threads
        );
    }

    let (command, cpu_reason) = cli.command.meta();
    let result = match cli.command {
        Commands::New {
            path,
            name,
            pdk,
            force,
        } => run_new(&ctx, &path, name, pdk, force),
        Commands::Inspect {
            sheet,
            hierarchy,
            em,
        } => run_inspect(&ctx, &sheet, hierarchy, em),
        Commands::Edit {
            sheet,
            ops,
            base_rev,
            auto_route,
            dry_run,
        } => run_edit(&ctx, &sheet, &ops, base_rev, auto_route, dry_run),
        Commands::AutoLayout {
            sheet,
            style,
            symmetry,
            route,
            out,
        } => run_auto_layout(&ctx, &sheet, &out, style, symmetry, route),
        Commands::Erc { sheet, strict } => run_erc(&ctx, &sheet, strict),
        Commands::Diff {
            sheet_a,
            sheet_b,
            out,
            theme,
            width,
            height,
        } => run_diff(
            &ctx,
            &sheet_a,
            &sheet_b,
            out.as_deref(),
            &theme,
            width,
            height,
        ),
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
        } => run_render(
            &ctx,
            &RenderArgs {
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
            },
        ),
        Commands::Netlist {
            sheet,
            dialect,
            corner,
            pdk,
            include_pdk_libs,
            no_analyses,
            out,
        } => run_netlist(
            &ctx,
            &NetlistArgs {
                sheet,
                dialect,
                corner,
                pdk,
                include_pdk_libs,
                no_analyses,
                out,
            },
        ),
        Commands::Import {
            from,
            input,
            out,
            name,
            auto_layout,
            force,
        } => run_import(&ctx, from, &input, &out, name, auto_layout, force),
        Commands::Export {
            sheet,
            to,
            out,
            corner,
            theme,
        } => run_export(&ctx, &sheet, to, &out, &corner, &theme),
        Commands::Symbols {
            action: SymbolsAction::List { category },
        } => run_symbols_list(&ctx, category.as_deref()),
        Commands::Simulators {
            action: SimulatorsAction::List,
        } => run_simulators_list(&ctx),
        Commands::Simulators {
            action: SimulatorsAction::Probe,
        } => run_simulators_probe(&ctx),
    };
    result.unwrap_or_else(|e| {
        let device = e.device.unwrap_or_else(|| ctx.cpu(cpu_reason));
        emit_error(command, ctx.format, device, ctx.wall_ms(), &e.err)
    })
}

fn run_new(
    ctx: &Ctx,
    path: &Path,
    name: Option<String>,
    pdk: Option<String>,
    force: bool,
) -> CmdResult {
    if path.exists() && !force {
        return Err(SchemError::InvalidOp(format!(
            "refusing to overwrite existing file `{}` without `--force`",
            path.display()
        ))
        .into());
    }
    let sheet_name = name.unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("top")
            .to_owned()
    });
    let db = SchematicDb::new(sheet_name.clone(), pdk.clone());
    let rev = db.revision_sha256()?;
    write_rschem_file(path, &db)?;
    let payload = NewPayload {
        path: path.display().to_string(),
        name: sheet_name,
        pdk,
        rev,
    };
    if ctx.text() {
        println!("created {} ({})", payload.path, payload.rev);
    }
    ctx.emit("new", true, "ok", ctx.cpu(METADATA_ON_CPU), payload);
    Ok(ExitCode::SUCCESS)
}

fn run_inspect(ctx: &Ctx, sheet: &Path, hierarchy: bool, em: bool) -> CmdResult {
    let db = read_rschem_file(sheet, &ctx.limits)?;
    let rev = db.revision_sha256()?;
    let evaluated_params = resolve_all_params(&db.params, &ctx.limits)?;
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
    if ctx.text() {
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
    ctx.emit("inspect", true, "ok", ctx.cpu(METADATA_ON_CPU), payload);
    Ok(ExitCode::SUCCESS)
}

fn run_edit(
    ctx: &Ctx,
    sheet: &Path,
    ops: &Path,
    base_rev: Option<String>,
    auto_route: bool,
    dry_run: bool,
) -> CmdResult {
    let mut db = read_rschem_file(sheet, &ctx.limits)?;
    let mut batch = read_edit_batch(ops, &ctx.limits)?;
    if let Some(cli_rev) = base_rev {
        if let Some(batch_rev) = batch.base_rev.as_ref().filter(|r| **r != cli_rev) {
            return Err(SchemError::InvalidOp(format!(
                "`--base-rev` `{cli_rev}` disagrees with ops batch base_rev `{batch_rev}`"
            ))
            .into());
        }
        batch.base_rev = Some(cli_rev);
    }
    let layout = resolve_edit_layout(batch.auto_layout.as_deref(), auto_route)?;

    // Atomic: any failing op (or stale base_rev) returns before the sheet is touched.
    let receipt = TransactionLog::new(1).apply_batch(&mut db, &batch, &ctx.limits)?;
    let symbols = SymbolLibrary::builtin();
    let (auto_layout, route) = match layout {
        None => (None, None),
        Some(EditLayout::RouteOnly) => (
            None,
            Some(RouteSummary::from(route_schematic_astar(
                &mut db, &symbols,
            )?)),
        ),
        Some(EditLayout::Full) => (
            Some(auto_layout_schematic(
                &mut db,
                &symbols,
                &AutoLayoutConfig::default(),
            )?),
            None,
        ),
    };
    let new_rev = db.revision_sha256()?;
    if !dry_run {
        write_rschem_atomic(sheet, &db)?;
    }

    let payload = EditPayload {
        sheet: sheet.display().to_string(),
        dry_run,
        written: !dry_run,
        prev_rev: receipt.prev_rev,
        new_rev,
        ops_applied: receipt.ops_applied,
        layout_mode: layout.map(|l| match l {
            EditLayout::Full => "full",
            EditLayout::RouteOnly => "route_only",
        }),
        auto_layout,
        route,
    };
    if ctx.text() {
        println!(
            "{} {}: {} ops, {} -> {}",
            if dry_run { "dry-run" } else { "edited" },
            payload.sheet,
            payload.ops_applied,
            payload.prev_rev,
            payload.new_rev
        );
    }
    ctx.emit(
        "edit",
        true,
        "ok",
        ctx.cpu("schematic editing runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

fn run_auto_layout(
    ctx: &Ctx,
    sheet: &Path,
    out: &Path,
    style: LayoutStyle,
    symmetry: SymmetryMode,
    route: RouteMode,
) -> CmdResult {
    let mut db = read_rschem_file(sheet, &ctx.limits)?;
    let prev_rev = db.revision_sha256()?;
    let cfg = AutoLayoutConfig {
        style: style.as_str().to_owned(),
        symmetry: symmetry == SymmetryMode::Auto,
        route: route == RouteMode::Astar,
        avoid_label_collisions: true,
    };
    let report = auto_layout_schematic(&mut db, &SymbolLibrary::builtin(), &cfg)?;
    let new_rev = db.revision_sha256()?;
    write_rschem_atomic(out, &db)?;

    let payload = AutoLayoutPayload {
        sheet: db.name.clone(),
        input: sheet.display().to_string(),
        out: out.display().to_string(),
        style: style.as_str(),
        symmetry: cfg.symmetry,
        route: cfg.route,
        prev_rev,
        new_rev,
        report,
    };
    if ctx.text() {
        let r = &payload.report;
        println!(
            "auto-layout {} -> {}: {} instances, {} primitives, {} nets / {} segments routed, {} labels, {} body crossings",
            payload.input,
            payload.out,
            r.placed_instances,
            r.primitives.len(),
            r.routed_nets,
            r.wire_segments,
            r.labels_placed,
            r.body_crossings
        );
    }
    ctx.emit(
        "auto-layout",
        true,
        "ok",
        ctx.cpu("auto-layout runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

fn run_erc(ctx: &Ctx, sheet: &Path, strict: bool) -> CmdResult {
    let db = read_rschem_file(sheet, &ctx.limits)?;
    let report = run_sheet_erc(&db, &SymbolLibrary::builtin(), &ctx.limits, strict)?;
    let ok = report.ok;
    if ctx.text() {
        for d in &report.diagnostics {
            let sev = match d.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info => "info",
            };
            let at = match (&d.refdes, &d.pin, &d.net) {
                (Some(r), Some(p), _) => format!(" {r}.{p}"),
                (Some(r), None, _) => format!(" {r}"),
                (None, _, Some(n)) => format!(" net {n}"),
                _ => String::new(),
            };
            println!("{sev} [{}]{at}: {}", d.code, d.message);
        }
        println!(
            "erc {}: {} errors, {} warnings{}",
            if ok { "passed" } else { "FAILED" },
            report.error_count,
            report.warning_count,
            if report.truncated { " (truncated)" } else { "" }
        );
    }
    let payload = ErcPayload {
        sheet: db.name.clone(),
        strict,
        report,
    };
    let status = if ok { "ok" } else { "erc_failed" };
    ctx.emit("erc", ok, status, ctx.cpu("ERC runs on CPU"), payload);
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// Compact badge text for a modified instance, e.g. `~ w l G:net +2`.
fn modified_badge(m: &InstanceDiff) -> String {
    const MAX_KEYS: usize = 4;
    let mut keys: Vec<String> = Vec::new();
    if m.symbol_before != m.symbol_after {
        keys.push("symbol".to_owned());
    }
    keys.extend(
        m.param_changes
            .iter()
            .map(|c| c.key.trim_start_matches('@').to_owned()),
    );
    keys.extend(m.pin_net_changes.keys().map(|p| format!("{p}:net")));
    let shown = keys.len().min(MAX_KEYS);
    let mut badge = format!("~ {}", keys[..shown].join(" "));
    if keys.len() > shown {
        badge = format!("{badge} +{}", keys.len() - shown);
    }
    badge
}

/// Visual diff overlays on sheet B: added devices get a `+ added` badge, modified devices a
/// warning badge naming the changed keys (both outlined as selected), and removed devices a
/// red marker at their former sheet-A origin. Subsheet-scoped entries are summarized in JSON only.
fn visual_diff_overlays(db_a: &SchematicDb, diff: &SchematicDiff) -> OverlayData {
    let top_level = |r: &String| !r.contains('/');
    let mut overlays = OverlayData::default();
    for r in diff.added_instances.iter().filter(|r| top_level(r)) {
        overlays.device_ops.insert(
            r.clone(),
            DeviceOpBadge {
                summary: "+ added".to_owned(),
                warning: false,
            },
        );
    }
    for m in diff
        .modified_instances
        .iter()
        .filter(|m| top_level(&m.refdes))
    {
        overlays.device_ops.insert(
            m.refdes.clone(),
            DeviceOpBadge {
                summary: modified_badge(m),
                warning: true,
            },
        );
    }
    for r in diff.removed_instances.iter().filter(|r| top_level(r)) {
        let origin = db_a
            .find_instance(r)
            .and_then(|id| db_a.instances.get(id))
            .map(|inst| inst.origin);
        if let Some(pos) = origin {
            overlays.erc_markers.push(ErcOverlayMarker {
                pos,
                code: format!("- {r}"),
                is_error: true,
            });
        }
    }
    overlays
}

fn run_diff(
    ctx: &Ctx,
    sheet_a: &Path,
    sheet_b: &Path,
    out: Option<&Path>,
    theme: &str,
    width: u32,
    height: u32,
) -> CmdResult {
    let db_a = read_rschem_file(sheet_a, &ctx.limits)?;
    let db_b = read_rschem_file(sheet_b, &ctx.limits)?;
    let symbols = SymbolLibrary::builtin();
    let diff = diff_schematics(&db_a, &db_b, &symbols)?;

    let (visual, device) = match out {
        Some(path) => {
            let palette = ThemePalette::builtin(theme)?;
            let opts = RenderOptions {
                overlays: visual_diff_overlays(&db_a, &diff),
                selected_refdes: diff
                    .changed_refdes()
                    .into_iter()
                    .filter(|r| !r.contains('/'))
                    .collect(),
                ..RenderOptions::default()
            };
            let dl = build_display_list(&db_b, &symbols, &palette, &opts)?;
            let vp = Viewport::fit_bounds(dl.bounds_mgu, width.max(64), height.max(64), 0.08);
            let (format, device) = export_display_list(path, &dl, &vp, ctx.device)?;
            let visual = VisualDiff {
                out: path.display().to_string(),
                format,
            };
            (Some(visual), device)
        }
        None => (None, ctx.cpu("structural diff runs on CPU")),
    };

    let identical = diff.identical;
    if ctx.text() {
        if identical {
            println!("identical: no electrical differences");
        } else {
            println!(
                "differences: +{} / -{} / ~{} instances, +{} / -{} nets, {} sheet param changes",
                diff.added_instances.len(),
                diff.removed_instances.len(),
                diff.modified_instances.len(),
                diff.added_nets.len(),
                diff.removed_nets.len(),
                diff.sheet_param_changes.len()
            );
        }
        if let Some(v) = &visual {
            println!("visual diff -> {} ({})", v.out, v.format);
        }
    }
    let payload = DiffPayload {
        sheet_a: sheet_a.display().to_string(),
        sheet_b: sheet_b.display().to_string(),
        diff,
        visual,
    };
    let status = if identical { "identical" } else { "diff_found" };
    ctx.emit("diff", identical, status, device, payload);
    Ok(if identical {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

#[derive(Debug)]
struct RenderArgs {
    sheet: PathBuf,
    out: PathBuf,
    theme: String,
    annotate: Option<AnnotateMode>,
    results: Option<PathBuf>,
    width: u32,
    height: u32,
    no_grid: bool,
    white_bg: bool,
    bridge_hops: bool,
    strict_symbols: bool,
}

fn run_render(ctx: &Ctx, args: &RenderArgs) -> CmdResult {
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let palette = ThemePalette::builtin(&args.theme)?;
    let raw_overlays = match &args.results {
        Some(res_path) => {
            let text = fs::read_to_string(res_path).map_err(|e| io_err(res_path, &e))?;
            serde_json::from_str::<OverlayData>(&text)
                .map_err(|e| SchemError::InvalidJson(e.to_string()))?
        }
        None => OverlayData::default(),
    };
    let overlays = filter_overlays(raw_overlays, args.annotate.or(Some(AnnotateMode::All)));
    let opts = RenderOptions {
        show_grid: args.no_grid.then_some(false),
        pub_white_bg: args.white_bg,
        crossing_override: args.bridge_hops.then_some(CrossingStyle::BridgeHop),
        overlays,
        ..RenderOptions::default()
    };
    let symbols = SymbolLibrary::builtin();
    let dl = build_display_list(&db, &symbols, &palette, &opts)?;
    if args.strict_symbols && !dl.unknown_symbols.is_empty() {
        return Err(SchemError::NotFound {
            kind: "symbol",
            name: dl.unknown_symbols.join(", "),
        }
        .into());
    }

    let vp = Viewport::fit_bounds(dl.bounds_mgu, args.width.max(64), args.height.max(64), 0.08);
    let (fmt_label, render_device) = export_display_list(&args.out, &dl, &vp, ctx.device)?;

    let payload = RenderPayload {
        sheet: db.name.clone(),
        out: args.out.display().to_string(),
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
    if ctx.text() {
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
    ctx.emit("render", true, "ok", render_device, payload);
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------------------------
// Phase 3: netlist / import / export
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DialectArg {
    Rustspice,
    Ngspice,
    Xyce,
    Spectre,
    Cdl,
    Verilog,
}

impl DialectArg {
    const fn dialect(self) -> NetlistDialect {
        match self {
            Self::Rustspice => NetlistDialect::RustSpice,
            Self::Ngspice => NetlistDialect::Ngspice,
            Self::Xyce => NetlistDialect::Xyce,
            Self::Spectre => NetlistDialect::Spectre,
            Self::Cdl => NetlistDialect::Cdl,
            Self::Verilog => NetlistDialect::Verilog,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ImportFormat {
    Xschem,
    Qucs,
    Spice,
    Cdl,
}

impl ImportFormat {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Xschem => "xschem",
            Self::Qucs => "qucs",
            Self::Spice => "spice",
            Self::Cdl => "cdl",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ExportFormat {
    Xschem,
    Spice,
    Rustspice,
    Ngspice,
    Xyce,
    Cdl,
    Spectre,
    Verilog,
    Svg,
    Pdf,
    Png,
}

impl ExportFormat {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Xschem => "xschem",
            Self::Spice => "spice",
            Self::Rustspice => "rustspice",
            Self::Ngspice => "ngspice",
            Self::Xyce => "xyce",
            Self::Cdl => "cdl",
            Self::Spectre => "spectre",
            Self::Verilog => "verilog",
            Self::Svg => "svg",
            Self::Pdf => "pdf",
            Self::Png => "png",
        }
    }

    const fn dialect(self) -> Option<NetlistDialect> {
        match self {
            Self::Spice | Self::Rustspice => Some(NetlistDialect::RustSpice),
            Self::Ngspice => Some(NetlistDialect::Ngspice),
            Self::Xyce => Some(NetlistDialect::Xyce),
            Self::Cdl => Some(NetlistDialect::Cdl),
            Self::Spectre => Some(NetlistDialect::Spectre),
            Self::Verilog => Some(NetlistDialect::Verilog),
            Self::Xschem | Self::Svg | Self::Pdf | Self::Png => None,
        }
    }
}

#[derive(Debug)]
struct NetlistArgs {
    sheet: PathBuf,
    dialect: DialectArg,
    corner: String,
    pdk: Option<String>,
    include_pdk_libs: bool,
    no_analyses: bool,
    out: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct NetlistPayload {
    sheet: String,
    dialect: &'static str,
    corner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pdk: Option<String>,
    sha256: String,
    device_count: usize,
    subcircuit_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    netlist: Option<String>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
struct ImportPayload {
    from: &'static str,
    input: String,
    out: String,
    name: String,
    rev: String,
    instances: usize,
    wires: usize,
    labels: usize,
    ports: usize,
    junctions: usize,
    analyses: usize,
    params: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_layout: Option<AutoLayoutReport>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
struct ExportPayload {
    sheet: String,
    to: &'static str,
    out: String,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    theme: Option<String>,
    diagnostics: Vec<Diagnostic>,
}

/// Write a UTF-8 text artifact atomically (synced sibling temp file + `rename`).
fn write_text_atomic(path: &Path, text: &str) -> SchemResult<()> {
    let file_name = path.file_name().ok_or_else(|| {
        SchemError::InvalidOp(format!("output path `{}` has no file name", path.display()))
    })?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| io_err(dir, &e))?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let result = fs::File::create(&tmp)
        .and_then(|mut f| {
            f.write_all(text.as_bytes())?;
            f.sync_all()
        })
        .map_err(|e| io_err(&tmp, &e))
        .and_then(|()| fs::rename(&tmp, path).map_err(|e| io_err(path, &e)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Read a bounded UTF-8 input file (size checked against `max_file_bytes` before reading).
fn read_text_bounded(path: &Path, limits: &ResourceLimits) -> SchemResult<String> {
    let meta = fs::metadata(path).map_err(|e| io_err(path, &e))?;
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    limits.check_usize("file_bytes", size, limits.max_file_bytes)?;
    fs::read_to_string(path).map_err(|e| io_err(path, &e))
}

fn netlist_options(
    dialect: NetlistDialect,
    corner: &str,
    pdk: Option<&str>,
    include_pdk_libs: bool,
    include_analyses: bool,
) -> SchemResult<NetlistOptions> {
    Ok(NetlistOptions {
        dialect,
        corner: ProcessCorner::parse(corner)?,
        pdk_override: pdk.map(PdkKind::parse).transpose()?,
        include_analyses,
        include_pdk_libs,
        ..NetlistOptions::default()
    })
}

fn run_netlist(ctx: &Ctx, args: &NetlistArgs) -> CmdResult {
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let opts = netlist_options(
        args.dialect.dialect(),
        &args.corner,
        args.pdk.as_deref(),
        args.include_pdk_libs,
        !args.no_analyses,
    )?;
    let out = generate_netlist(&db, &SymbolLibrary::builtin(), &opts)?;
    if let Some(path) = &args.out {
        write_text_atomic(path, &out.text)?;
    }
    let payload = NetlistPayload {
        sheet: db.name.clone(),
        dialect: out.dialect.as_str(),
        corner: args.corner.to_ascii_lowercase(),
        pdk: args.pdk.clone().or_else(|| db.pdk.clone()),
        sha256: out.sha256,
        device_count: out.device_count,
        subcircuit_count: out.subcircuit_count,
        output_path: args.out.as_ref().map(|p| p.display().to_string()),
        netlist: args.out.is_none().then(|| out.text.clone()),
        diagnostics: out.diagnostics,
    };
    if ctx.text() {
        match &payload.output_path {
            Some(path) => println!(
                "netlisted {} -> {path} ({}, {} devices, {})",
                payload.sheet, payload.dialect, payload.device_count, payload.sha256
            ),
            None => print!("{}", out.text),
        }
    }
    ctx.emit(
        "netlist",
        true,
        "ok",
        ctx.cpu("netlisting runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

fn run_import(
    ctx: &Ctx,
    from: ImportFormat,
    input: &Path,
    out: &Path,
    name: Option<String>,
    auto_layout: bool,
    force: bool,
) -> CmdResult {
    if out.exists() && !force {
        return Err(SchemError::InvalidOp(format!(
            "refusing to overwrite existing file `{}` without `--force`",
            out.display()
        ))
        .into());
    }
    let text = read_text_bounded(input, &ctx.limits)?;
    let sheet_name = name.clone().unwrap_or_else(|| {
        input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("top")
            .to_owned()
    });
    let ImportResult {
        mut db,
        mut diagnostics,
    } = match from {
        ImportFormat::Xschem => import_xschem_str(&text, &sheet_name, &ctx.limits)?,
        ImportFormat::Qucs => import_qucs_str(&text, &sheet_name, &ctx.limits)?,
        ImportFormat::Spice | ImportFormat::Cdl => {
            import_spice_str(&text, &sheet_name, &ctx.limits)?
        }
    };
    if let Some(explicit) = name {
        db.name = explicit;
    }
    let report = if auto_layout {
        let cfg = AutoLayoutConfig {
            style: LayoutStyle::Razavi.as_str().to_owned(),
            symmetry: true,
            route: true,
            avoid_label_collisions: true,
        };
        Some(auto_layout_schematic(
            &mut db,
            &SymbolLibrary::builtin(),
            &cfg,
        )?)
    } else {
        None
    };
    diagnostics.truncate(ctx.limits.max_diagnostics);
    let rev = db.revision_sha256()?;
    write_rschem_atomic(out, &db)?;
    let payload = ImportPayload {
        from: from.as_str(),
        input: input.display().to_string(),
        out: out.display().to_string(),
        name: db.name.clone(),
        rev,
        instances: db.instances.len(),
        wires: db.wires.len(),
        labels: db.labels.len(),
        ports: db.ports.len(),
        junctions: db.junctions.len(),
        analyses: db.analyses.len(),
        params: db.params.len(),
        auto_layout: report,
        diagnostics,
    };
    if ctx.text() {
        println!(
            "imported {} ({}) -> {}: {} instances, {} wires, {} analyses, {} diagnostics ({})",
            payload.input,
            payload.from,
            payload.out,
            payload.instances,
            payload.wires,
            payload.analyses,
            payload.diagnostics.len(),
            payload.rev
        );
    }
    ctx.emit(
        "import",
        true,
        "ok",
        ctx.cpu("format import runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

fn run_export(
    ctx: &Ctx,
    sheet: &Path,
    to: ExportFormat,
    out: &Path,
    corner: &str,
    theme: &str,
) -> CmdResult {
    let db = read_rschem_file(sheet, &ctx.limits)?;
    let symbols = SymbolLibrary::builtin();
    let mut sha256 = None;
    let mut device_count = None;
    let mut used_theme = None;
    let mut diagnostics = Vec::new();
    let mut device = ctx.cpu("format export runs on CPU");
    match (to, to.dialect()) {
        (_, Some(dialect)) => {
            let opts = netlist_options(dialect, corner, None, false, true)?;
            let net = generate_netlist(&db, &symbols, &opts)?;
            write_text_atomic(out, &net.text)?;
            sha256 = Some(net.sha256);
            device_count = Some(net.device_count);
            diagnostics = net.diagnostics;
        }
        (ExportFormat::Xschem, None) => {
            let text = export_xschem_str(&db, &symbols)?;
            write_text_atomic(out, &text)?;
        }
        (fig, None) => {
            let ext = out
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext != fig.as_str() {
                return Err(SchemError::InvalidOp(format!(
                    "`--to {}` requires an output path ending in `.{}`",
                    fig.as_str(),
                    fig.as_str()
                ))
                .into());
            }
            let palette = ThemePalette::builtin(theme)?;
            let dl = build_display_list(&db, &symbols, &palette, &RenderOptions::default())?;
            let vp = Viewport::fit_bounds(dl.bounds_mgu, 2400, 1600, 0.08);
            let (_, rep) = export_display_list(out, &dl, &vp, ctx.device)?;
            device = rep;
            used_theme = Some(palette.name.clone());
        }
    }
    let bytes = fs::metadata(out).map_err(|e| io_err(out, &e))?.len();
    let payload = ExportPayload {
        sheet: db.name.clone(),
        to: to.as_str(),
        out: out.display().to_string(),
        bytes,
        sha256,
        device_count,
        theme: used_theme,
        diagnostics,
    };
    if ctx.text() {
        println!(
            "exported {} -> {} ({}, {} bytes)",
            payload.sheet, payload.out, payload.to, payload.bytes
        );
    }
    ctx.emit("export", true, "ok", device, payload);
    Ok(ExitCode::SUCCESS)
}

fn run_symbols_list(ctx: &Ctx, category: Option<&str>) -> CmdResult {
    let lib = SymbolLibrary::builtin();
    let items: Vec<SymbolListItem> = lib
        .list_ids()
        .into_iter()
        .filter_map(|id| lib.get(id))
        .filter(|sym| category.is_none_or(|cat| sym.category.eq_ignore_ascii_case(cat)))
        .map(|sym| SymbolListItem {
            id: sym.id.clone(),
            category: sym.category.clone(),
            display_name: sym.display_name.clone(),
            refdes_prefix: sym.refdes_prefix.clone(),
            pdk: sym.pdk.clone(),
            variants: sym.variants.keys().cloned().collect(),
            pins: sym.pins.len(),
        })
        .collect();
    if ctx.text() {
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
    ctx.emit("symbols.list", true, "ok", ctx.cpu(METADATA_ON_CPU), items);
    Ok(ExitCode::SUCCESS)
}

fn run_simulators_list(ctx: &Ctx) -> CmdResult {
    let items: Vec<SimulatorListItem> = builtin_simulator_manifests()
        .into_values()
        .map(|m| SimulatorListItem {
            name: m.name,
            display_name: m.display_name,
            kind: m.kind,
            netlist_dialect: m.netlist_dialect,
            capabilities: m.capabilities,
        })
        .collect();
    if ctx.text() {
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
    ctx.emit(
        "simulators.list",
        true,
        "ok",
        ctx.cpu(METADATA_ON_CPU),
        items,
    );
    Ok(ExitCode::SUCCESS)
}

fn run_simulators_probe(ctx: &Ctx) -> CmdResult {
    let reports: Vec<SimulatorProbeReport> = builtin_simulator_manifests()
        .values()
        .map(probe_simulator)
        .collect();
    if ctx.text() {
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
    ctx.emit(
        "simulators.probe",
        true,
        "ok",
        ctx.cpu(METADATA_ON_CPU),
        reports,
    );
    Ok(ExitCode::SUCCESS)
}
