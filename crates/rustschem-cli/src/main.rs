// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Unified Agent-first `rustschem` CLI binary emitting deterministic `rusteda.v1` JSON envelopes.
//!
//! Exit codes: `0` success / clean / identical, `1` electrical check failed (ERC errors,
//! structural differences found), `2` invalid input, resource limit, or revision conflict.

#![deny(unsafe_code)]
#![allow(clippy::print_stdout)]

mod mixed;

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
    Severity, TransactionLog, parse_si_number, resolve_all_params,
};
use rustschem_formats::{
    ImportResult, NetlistDialect, NetlistOptions, PdkKind, ProcessCorner, export_xschem_str,
    generate_netlist, import_qucs_str, import_spice_str, import_xschem_str, read_rschem_file,
    write_rschem_file,
};
use rustschem_layout::{
    AutoLayoutConfig, AutoLayoutReport, InstanceDiff, RouteStats, SchematicDiff,
    auto_layout_schematic, diff_schematics, resolve_sheet_pins, route_schematic_astar,
    run_sheet_erc,
};
use rustschem_render::{
    ContourSet, CrossingStyle, DeviceOpBadge, DisplayList, ErcOverlayMarker, GpuContext,
    GpuRenderer, OverlayData, PlotKind, PlotSpec, PlotSummary as FigureSummary, RealSeries,
    RenderOptions, RfPlotData, ThemePalette, Viewport, build_display_list, render_cpu_rgba,
    write_pdf_file, write_plot_file, write_svg_file,
};
use rustschem_sim::bus::ChainedEmGradient;
use rustschem_sim::plugin::{
    ManifestSource, load_all_simulator_manifests_with_source, validate_plugin_manifest,
};
use rustschem_sim::rustems::EmCacheConfig;
use rustschem_sim::rustspice::{
    DcAdjointEntry, OpDeviceMetrics, RustSpiceAdapter, RustSpiceRunOptions,
};
use rustschem_sim::{
    AdjointRequest, EmBlockArtifact, EmExtractOptions, ExprContext, ExprEvalLimits, ExprValue,
    RF_SWEEP_SCHEMA_V1, RfSweepJson, SimDataset, SimRequest, SimulationBus, SimulatorProbeReport,
    apply_analysis_filter, evaluate_expr, peek_json_schema, probe_simulator,
};
use rustschem_symbols::SymbolLibrary;
use serde::Serialize;

// The cross-probe / plot-spec engine is egui-free and shared with the desktop workbench. GUI
// builds link it from `rustschem-app`; headless (`--no-default-features`) builds compile the very
// same source file, so `plot`, `lvs`, and `spef-annotate` behave identically in both.
#[cfg(feature = "gui")]
use rustschem_app::cross_probe;

#[cfg(not(feature = "gui"))]
#[allow(dead_code)]
#[path = "../../rustschem-app/src/cross_probe.rs"]
mod cross_probe;

/// Headless stand-in for `rustschem_app::state`: the RustLayout-compatible cross-probe payload
/// (field-for-field identical JSON) used by the shared cross-probe engine.
#[cfg(not(feature = "gui"))]
#[allow(dead_code)]
mod state {
    use serde::{Deserialize, Serialize};

    /// Highlight box compatible 1:1 with `RustLayout --watch-focus <focus.json>`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CrossProbeHighlight {
        pub bbox_dbu: [i64; 4],
        #[serde(default)]
        pub label: String,
        #[serde(default)]
        pub color: Option<String>,
    }

    /// Bidirectional cross-probe JSON payload compatible 1:1 with `RustLayout --watch-focus`.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CrossProbeFocus {
        #[serde(default)]
        pub bbox_dbu: Option<[i64; 4]>,
        #[serde(default)]
        pub layers: Vec<String>,
        #[serde(default)]
        pub highlights: Vec<CrossProbeHighlight>,
        #[serde(default)]
        pub message: Option<String>,
    }
}

const AFTER_HELP: &str = "\
Getting Started:
  # Create a new canonical schematic sheet:
  rustschem new amp.rschem --pdk ihp-sg13g2 --format json

  # Inspect structure, revision hash, coordinate-invariant elec_rev, evaluated parameters:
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
  rustschem export amp.rschem --to xschem --out amp.sch --format json

  # Simulate natively on RustSpice with cached RustEMS EM co-simulation (.sp Touchstone + .tran Vector-Fit):
  rustschem sim fixtures/canonical/lna_28ghz_em.rschem --with-em --fit-passive-em --format json

  # Extract / cache EM blocks, chained EM+SPICE adjoint, and dataset measurements:
  rustschem em-extract amp.rschem --refdes L_g --fit-spice --overlay --format json
  rustschem adjoint amp.rschem --target 'db(s21)' --with-em --em-params L_g=params.json --format json
  rustschem measure out.raw --expr 'max(db(v(out)))' --format json

  # Publication scientific plots (waveform, bode, smith, fft, eye, sweep, histogram) to SVG/PDF/PNG:
  rustschem plot rc.raw --kind bode --expr 'v(out)' --out rc_bode.pdf --format json
  rustschem plot L_b.s2p --kind smith --expr s11 --expr s22 --out smith.png --format json

  # RustLVS layout-vs-schematic with crimson back-annotation (exit 1 on mismatch):
  rustschem lvs ota.rschem --layout ota_layout.spice --pdk ihp-sg13g2 --out-svg ota_lvs.svg --format json

  # RustRCX SPEF parasitic badges and a post-layout RC deck snippet:
  rustschem spef-annotate ota.rschem --spef ota.spef --out-svg ota_rc.svg --out-rc ota_rc.inc --format json

  # Interactive Paper & Ink desktop workbench (winit + wgpu + egui_dock), RustLayout cross-probe:
  rustschem view fixtures/canonical/diff_amp.rschem --theme paper-light --watch-focus focus.json

  # Headless Retina GPU frame benchmark (scripted pan/zoom over generated hierarchical sheets):
  rustschem bench --devices 1000,25000 --frames 600 --width 3024 --height 1964 --format json";

const METADATA_ON_CPU: &str = "metadata command runs on CPU";
const SIM_DELEGATED: &str =
    "orchestration runs on CPU; device selection is delegated to the simulator subprocess";
const EM_DELEGATED: &str =
    "orchestration runs on CPU; device selection is delegated to the rustems subprocess";
const LVS_DELEGATED: &str =
    "netlisting runs on CPU; comparison is delegated to the rustlvs subprocess";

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
    #[command(flatten)]
    Mixed(mixed::Action),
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
        /// Theme for the visual diff (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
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
        /// Theme name (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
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
        /// Restrict analyses (`op,dc,ac,tran,noise,sp` or analysis ids). RF ports follow the
        /// deck: `.sp` emits S-parameter port cards, any other deck exact Thevenin z0 ports.
        #[arg(long, value_delimiter = ',')]
        analysis: Vec<String>,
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
        /// Theme for figure exports (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
        #[arg(long, default_value = "paper-light")]
        theme: String,
    },
    /// Inspect built-in clean-room Razavi, RF/EM, and PDK symbol library.
    Symbols {
        #[command(subcommand)]
        action: SymbolsAction,
    },
    /// List or probe registered circuit, EM, and digital simulators (built-in + TOML plugins).
    Simulators {
        #[command(subcommand)]
        action: SimulatorsAction,
    },
    /// Netlist and simulate a sheet on native RustSpice or a TOML simulator plugin, with optional
    /// cached RustEMS EM co-simulation.
    Sim(Box<SimArgs>),
    /// Extract (or fetch from the SHA-256 cache) RustEMS models of EM-backed instances.
    EmExtract {
        /// Path to the `.rschem` sheet.
        sheet: PathBuf,
        /// Only extract this EM-backed instance.
        #[arg(long)]
        refdes: Option<String>,
        /// Also synthesize a strictly passive Vector-Fit SPICE `.subckt` macromodel.
        #[arg(long, default_value_t = false)]
        fit_spice: bool,
        /// Also export a current-density overlay JSON.
        #[arg(long, default_value_t = false)]
        overlay: bool,
        /// EM cache directory (default `.work/rustschem-cache/em`).
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Per-solve timeout in seconds.
        #[arg(long, default_value_t = 900)]
        timeout_secs: u64,
        /// Also write the payload JSON to this file.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// DC node-voltage adjoint or chained EM + circuit S-parameter adjoint sensitivities.
    Adjoint(Box<AdjointArgs>),
    /// Evaluate `rustschem-expr` formulas on .raw, .sp.json, Touchstone or CSV data.
    #[command(
        after_help = "Signals    v(n), v(a,b), i(v), i(V_DD.P), i(V_DD.N)\nTraces     db20, db10, mag, phase, phase_deg, re, im, deriv, integ, at_x\nMeasures   min, max, pp, pk2pk, freq, period, rms, avg, cross, rise_time, fall_time, delay\nAC / FFT   bw3db, ugbw, pm, gm, gm_margin, fft, thd, thd_db, snr_db, sfdr_db, enob\nRF         s11, s12, s21, s22, s(r,c), rollett_k, nf_db, nf_min_db, mag_msg_db\nExample    --expr 'at_x(db20(s21),28G)'"
    )]
    Measure {
        /// Dataset file (`mixed_dataset.json`, `run.json`, `.raw`, `.sp.json`, `.sNp`, `.csv`).
        dataset: PathBuf,
        /// Formula to evaluate (repeatable).
        #[arg(long = "expr", required = true)]
        exprs: Vec<String>,
        /// Active plot by index or (case-insensitive) name substring.
        #[arg(long)]
        plot: Option<String>,
    },
    /// Plot mixed, .raw, .sp.json, Touchstone or CSV data to SVG, PDF or PNG.
    Plot(Box<PlotArgs>),
    /// Run RustLVS (layout GDSII or SPICE vs. the sheet's CDL) and back-annotate mismatches (exit 1).
    Lvs(Box<LvsArgs>),
    /// Annotate RustRCX SPEF per-net parasitic C / R on the sheet; emit a post-layout RC snippet.
    SpefAnnotate(Box<SpefAnnotateArgs>),
    /// Launch the interactive Paper & Ink desktop workbench (requires the default `gui` feature).
    View {
        /// Sheet to open (`.rschem`, or an xschem / Qucs-S `.sch` / SPICE deck to import).
        sheet: Option<PathBuf>,
        /// UI theme (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted, as are `light` / `dark`).
        #[arg(long, default_value = "paper-light")]
        theme: String,
        /// RustLayout-compatible cross-probe focus JSON polled for changes (every 25 ms).
        #[arg(long, value_name = "FOCUS.json")]
        watch_focus: Option<PathBuf>,
        /// Keyboard shortcut preset (`modern` or `xschem` / `virtuoso`).
        #[arg(long, default_value = "modern")]
        keymap: String,
    },
    /// Headless GPU frame benchmark over generated hierarchical analog sheets.
    Bench {
        /// Leaf device counts to benchmark, comma-separated with no spaces (e.g. `100,500`).
        #[arg(long, value_delimiter = ',', default_value = "1000,25000")]
        devices: Vec<usize>,
        /// Scripted pan / zoom frames per device count (each synchronized with the GPU).
        #[arg(long, default_value_t = 600)]
        frames: usize,
        /// Render target width in physical pixels.
        #[arg(long, default_value_t = 3024)]
        width: u32,
        /// Render target height in physical pixels.
        #[arg(long, default_value_t = 1964)]
        height: u32,
        /// Render theme (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
        #[arg(long, default_value = "paper-light")]
        theme: String,
        /// Also write the `rusteda.v1` JSON report to this file.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Synthesize and rank RF/mmWave impedance matching networks (`L`/`Pi`/`T`/stub/transformer/trap).
    Match(Box<MatchArgs>),
}

#[derive(clap::Args, Debug)]
struct MatchArgs {
    /// Source impedance (e.g. `18+12j`, `50`, `(20,-10)`).
    #[arg(long)]
    z_src: Option<String>,
    /// Load impedance (e.g. `50`, `25-15j`).
    #[arg(long)]
    z_load: Option<String>,
    /// Design center frequency with optional SI suffix (e.g. `28G`, `5.8G`, `28e9`).
    #[arg(long)]
    f0: Option<String>,
    /// Read optimum load impedance `Z_opt` from a `rusteda.rf-sweep.v1` load-pull JSON file.
    #[arg(long)]
    from_loadpull: Option<PathBuf>,
    /// Metric selected from `--from-loadpull` (`pae`, `pout`, or `gain`).
    #[arg(long, default_value = "pae")]
    lp_metric: String,
    /// Read port impedance from a `RustSpice` `--sp-json` file at `--f0`.
    #[arg(long)]
    from_sp: Option<PathBuf>,
    /// 1-based port index inside `--from-sp`.
    #[arg(long, default_value_t = 1)]
    sp_port: usize,
    /// Take the complex conjugate `Z_port*` when reading `--from-sp` (default `true`).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    conjugate_sp: bool,
    /// Reference impedance (ohm) used when converting `Gamma` / `S_ii` to `Z`.
    #[arg(long, default_value_t = 50.0)]
    z0: f64,
    /// Topology family (`auto`, `l_section`, `pi`, `tee`, `tline_single_stub`, `tline_double_stub`, `quarter_wave`, `transformer_l_cap`, `transformer_balun`, `harmonic_trap_2f0_3f0`).
    #[arg(long, default_value = "auto")]
    topology: String,
    /// Optional target loaded `Q` for `pi` / `tee` networks.
    #[arg(long)]
    q_target: Option<f64>,
    /// Target PDK for physical PCell sizing estimates (`ihp-sg13g2`, `sky130A`, `gf180mcuD`).
    #[arg(long, default_value = "ihp-sg13g2")]
    pdk: String,
    /// Inductor quality factor at `f0` (`0` = lossless).
    #[arg(long, default_value_t = 20.0)]
    ql: f64,
    /// Capacitor quality factor at `f0` (`0` = lossless).
    #[arg(long, default_value_t = 80.0)]
    qc: f64,
    /// Transmission-line attenuation `alpha` at `f0` in Np/m (`0` = lossless).
    #[arg(long, default_value_t = 12.0)]
    alpha: f64,
    /// Default transmission-line `Z0` (ohm).
    #[arg(long, default_value_t = 50.0)]
    tl_z0: f64,
    /// Transmission-line effective permittivity `eps_eff`.
    #[arg(long, default_value_t = 3.9)]
    eps_eff: f64,
    /// Coupled-transformer coupling factor `k` (`1.0` = ideal).
    #[arg(long, default_value_t = 0.95)]
    xfmr_k: f64,
    /// 0-based ranked candidate index used when exporting edit batches.
    #[arg(long, default_value_t = 0)]
    index: usize,
    /// Optional output path for the ranked `rustschem.match.v1` JSON report.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Optional output path for a ready-to-apply `rustschem.edit.v1` batch.
    #[arg(long)]
    out_schem_edit: Option<PathBuf>,
    /// Optional output path for a ready-to-apply `rustlayout.edit.v1` PCell batch.
    #[arg(long)]
    out_layout_edit: Option<PathBuf>,
    #[arg(long)]
    schem_base_rev: Option<String>,
    #[arg(long)]
    layout_base_rev: Option<String>,
    #[arg(long, default_value = "IN")]
    in_net: String,
    #[arg(long, default_value = "OUT")]
    out_net: String,
    #[arg(long, default_value = "0")]
    gnd_net: String,
    #[arg(long, default_value = "MATCH_NET")]
    cell: String,
}

#[derive(clap::Args, Debug)]
struct SimArgs {
    /// Path to the `.rschem` sheet.
    sheet: PathBuf,
    /// Auto-select RustSpice or rusteda-ams, or request a named backend.
    #[arg(long, default_value = "auto")]
    backend: String,
    /// Mixed-signal or RF extracted view selection.
    #[arg(long,default_value="functional",value_parser=["functional","transistor","timed","extracted","rf_extracted"])]
    config: String,
    /// Directory containing `rf_extracted_freq.sp` / `rf_extracted_tran.sp` (for `--config rf_extracted`).
    #[arg(long)]
    rf_extract_dir: Option<PathBuf>,
    /// Extract EM-backed instances with RustEMS (cached) and co-simulate them.
    #[arg(long, default_value_t = false)]
    with_em: bool,
    /// Also synthesize passive Vector-Fit `.subckt` macromodels for EM blocks.
    #[arg(long, default_value_t = false)]
    fit_passive_em: bool,
    /// Process corner (`tt`, `ss`, `ff`, `sf`, `fs`).
    #[arg(long, default_value = "tt")]
    corner: String,
    /// Override the sheet PDK.
    #[arg(long)]
    pdk: Option<String>,
    /// Emit the PDK model `.lib` / `.include` cards (the default whenever the sheet declares a
    /// `pdk`; kept for backward compatibility).
    #[arg(long, default_value_t = false, conflicts_with = "no_pdk_libs")]
    include_pdk_libs: bool,
    /// Do not emit the PDK model cards even though the sheet declares a `pdk`.
    #[arg(long, default_value_t = false)]
    no_pdk_libs: bool,
    /// Restrict analyses (`op,dc,ac,tran,noise,sp` or analysis ids).
    #[arg(long, value_delimiter = ',')]
    analysis: Vec<String>,
    /// Netlist parameter override `KEY=VALUE` (`R1.r=2k`, `VDD=1.8`; repeatable).
    #[arg(long = "param", value_name = "KEY=VALUE")]
    params: Vec<String>,
    /// Extra OpenVAF `.osdi` compact model (repeatable).
    #[arg(long)]
    osdi: Vec<PathBuf>,
    /// Extra SPICE `.include` file, e.g. `.model` cards (repeatable).
    #[arg(long)]
    include: Vec<PathBuf>,
    /// Run directory for decks and results (default `.work/rustschem/sim/<sheet>`).
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// EM cache directory (default `.work/rustschem-cache/em`).
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Project directory searched for `.rustschem/simulators/*.toml` plugins (default: CWD).
    #[arg(long)]
    project_dir: Option<PathBuf>,
    /// AMS run directory, or a payload JSON summary for SPICE-only runs.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Per-subprocess timeout in seconds.
    #[arg(long, default_value_t = 300)]
    timeout_secs: u64,
    /// Include exact `.sp` circuit adjoints `dS/dY_EM` in the RustSpice `--sp-json` output.
    #[arg(long, default_value_t = false)]
    sp_adjoint: bool,
    /// `RustSpice` SOA PDK preset (e.g. `ihp-sg13g2`).
    #[arg(long)]
    soa_pdk: Option<String>,
    /// Exit unsuccessfully when `RustSpice` reports error-level SOA violations.
    #[arg(long, default_value_t = false)]
    strict_soa: bool,
}

#[derive(clap::Args, Debug)]
struct PlotArgs {
    /// Dataset file (`mixed_dataset.json`, `run.json`, `.raw`, `.sp.json`, `.sNp`, `.csv`).
    dataset: PathBuf,
    /// Plot mode (`mixed`, `waveform`, `bode`, `smith`, `fft`, `eye`, `sweep`, `histogram`,
    /// `load_pull_smith`, `stability_circles`, `dynamic_load_line`, `pa_power_sweep`, `polar`).
    #[arg(long, default_value = "waveform")]
    kind: String,
    /// `rustschem-expr` trace formula (repeatable; default: node voltages, or S11 / S22).
    #[arg(long = "expr", visible_alias = "trace", allow_hyphen_values = true)]
    exprs: Vec<String>,
    /// Single-bit logic signal (repeatable).
    #[arg(long)]
    digital: Vec<String>,
    /// Packed bus name (repeatable).
    #[arg(long)]
    bus: Vec<String>,
    #[arg(long,default_value="hex",value_parser=["hex","binary","signed","unsigned"])]
    bus_format: String,
    /// Draw individual lanes below each packed bus.
    #[arg(long)]
    expanded: bool,
    /// Active plot block by index or (case-insensitive) name substring.
    #[arg(long)]
    plot: Option<String>,
    /// Figure theme (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
    #[arg(long, default_value = "paper-light")]
    theme: String,
    /// Figure title (default `<Kind>: <plot name>`).
    #[arg(long)]
    title: Option<String>,
    /// Figure width in pixels.
    #[arg(long, default_value_t = 1200)]
    width: u32,
    /// Figure height in pixels.
    #[arg(long, default_value_t = 720)]
    height: u32,
    /// Dual cursor X1 (SI suffixes allowed, e.g. `2u`); requires `--x2`.
    #[arg(long, allow_hyphen_values = true)]
    x1: Option<String>,
    /// Dual cursor X2; requires `--x1`.
    #[arg(long, allow_hyphen_values = true)]
    x2: Option<String>,
    /// Eye-diagram unit interval in seconds (default: estimated from mid-level crossings).
    #[arg(long)]
    ui: Option<String>,
    /// Histogram bin count.
    #[arg(long, default_value_t = 24)]
    bins: usize,
    /// Histogram lower specification limit (yield / Cpk).
    #[arg(long, allow_hyphen_values = true)]
    spec_low: Option<String>,
    /// Histogram upper specification limit (yield / Cpk).
    #[arg(long, allow_hyphen_values = true)]
    spec_high: Option<String>,
    /// Hide the Smith-chart admittance (Y) grid.
    #[arg(long, default_value_t = false)]
    no_admittance: bool,
    /// Input power slice (dBm) for `load_pull_smith` on a `rusteda.rf-sweep.v1` JSON (default: peak-metric slice).
    #[arg(long, allow_hyphen_values = true)]
    pin: Option<f64>,
    /// Load/source reflection coefficient slice `re,im` for `pa_power_sweep` on a `rusteda.rf-sweep.v1` JSON.
    #[arg(long, allow_hyphen_values = true)]
    gamma: Option<String>,
    /// Contour metrics for `load_pull_smith` (repeatable, default: `pae_pct`, `pout_dbm`).
    #[arg(long = "metric")]
    metrics: Vec<String>,
    /// Interpret `dataset` directly as a serialized `PlotSpec` JSON document.
    #[arg(long, default_value_t = false)]
    spec_json: bool,
    /// Output figure (`.svg`, `.pdf`, or `.png`).
    #[arg(long)]
    out: PathBuf,
}

#[derive(clap::Args, Debug)]
struct LvsArgs {
    /// Path to the `.rschem` sheet (netlisted to CDL for the schematic side).
    sheet: PathBuf,
    /// GDSII (.gds, .gds.gz) or extracted SPICE/CDL layout.
    #[arg(long)]
    layout: PathBuf,
    /// Cell CDL library for hierarchical LVS (repeatable).
    #[arg(long)]
    cell_cdl: Vec<PathBuf>,
    /// PDK (`ihp-sg13g2`, `sky130A`, `gf180mcuD`; default: the sheet's PDK).
    #[arg(long)]
    pdk: Option<String>,
    /// Top cell compared by RustLVS (default: the sheet name).
    #[arg(long)]
    top: Option<String>,
    /// Directory for the generated CDL (default `.work/rustschem/lvs/<sheet>`).
    #[arg(long)]
    work_dir: Option<PathBuf>,
    /// Write the back-annotation overlay JSON (`rustschem render --results` compatible).
    #[arg(long)]
    out_overlay: Option<PathBuf>,
    /// Render the annotated sheet (`.svg`, `.pdf`, or `.png`).
    #[arg(long)]
    out_svg: Option<PathBuf>,
    /// Render theme for `--out-svg` (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
    #[arg(long, default_value = "paper-light")]
    theme: String,
}

#[derive(clap::Args, Debug)]
struct SpefAnnotateArgs {
    /// Path to the `.rschem` sheet.
    sheet: PathBuf,
    /// IEEE 1481 SPEF file (e.g. from RustRCX).
    #[arg(long)]
    spef: PathBuf,
    /// Write the badge overlay JSON (`rustschem render --results` compatible).
    #[arg(long)]
    out_overlay: Option<PathBuf>,
    /// Render the annotated sheet (`.svg`, `.pdf`, or `.png`).
    #[arg(long)]
    out_svg: Option<PathBuf>,
    /// Write a SPICE snippet with lumped `C_par_<net>` caps (and series `R_par` notes).
    #[arg(long)]
    out_rc: Option<PathBuf>,
    /// Render theme for `--out-svg` (`paper-light`, `publication-bw`, `signal-forge-dark`; `_` spellings are also accepted).
    #[arg(long, default_value = "paper-light")]
    theme: String,
}

#[derive(clap::Args, Debug)]
struct AdjointArgs {
    /// Path to the `.rschem` sheet.
    sheet: PathBuf,
    /// Node voltage (`v(out)` / `out`), `.sp` RF figure of merit (`s21`, `db(s21)`, `s(1,1)`,
    /// `s11_db`, `rollett_k`, `mu_1`, `mu_2`, `msg_db`, `mag_msg_db`, `nf_db`, `sdd21`, `cmrr_db`,
    /// `imb_amp_db`, `imb_phase_deg`), or `.hb` PA metric (`pae_pct`, `pout_dbm`, `gain_db`,
    /// `de_pct`, `am_pm_deg`, `imd3_dbc`, `oip3_dbm`, `max_dt_k`, `vce_pk`, `vce_pk:<dev>`).
    #[arg(long)]
    target: String,
    /// Chain RustEMS geometry/material adjoints through the RustSpice `.sp` circuit adjoint.
    #[arg(long, default_value_t = false)]
    with_em: bool,
    /// `REFDES=params.json` (`rustems.params.v1`) for an EM block to differentiate (repeatable).
    #[arg(long = "em-params", value_name = "REFDES=PARAMS.json")]
    em_params: Vec<String>,
    /// Circuit parameter `DEV.PARAM` to differentiate in `.sp`/`.hb` adjoints (repeatable or
    /// comma-separated, e.g. `Vb1.dc,Lc.l,Xq1.Nx`).
    #[arg(long = "adjoint-params", value_delimiter = ',')]
    adjoint_params: Vec<String>,
    /// Optional real HB dimension above which `RustSpice` switches from direct LU to GMRES.
    #[arg(long)]
    hb_gmres_threshold: Option<usize>,
    /// Process corner.
    #[arg(long, default_value = "tt")]
    corner: String,
    /// Override the sheet PDK.
    #[arg(long)]
    pdk: Option<String>,
    /// Emit the PDK model `.lib` / `.include` cards (the default whenever the sheet declares a
    /// `pdk`; kept for backward compatibility).
    #[arg(long, default_value_t = false, conflicts_with = "no_pdk_libs")]
    include_pdk_libs: bool,
    /// Do not emit the PDK model cards even though the sheet declares a `pdk`.
    #[arg(long, default_value_t = false)]
    no_pdk_libs: bool,
    /// Pre-sensitivity netlist parameter override `KEY=VALUE` applied before differentiating
    /// (e.g. `VDD=1.3`, `R1.r=2k`; repeatable). It does not select the differentiated variable.
    #[arg(long = "param", value_name = "KEY=VALUE")]
    params: Vec<String>,
    /// Extra OpenVAF `.osdi` compact model (repeatable).
    #[arg(long)]
    osdi: Vec<PathBuf>,
    /// Extra SPICE `.include` file (repeatable).
    #[arg(long)]
    include: Vec<PathBuf>,
    /// Run directory (default `.work/rustschem/adjoint/<sheet>`).
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// EM cache directory (default `.work/rustschem-cache/em`).
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    /// Also write the payload JSON report to this file.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Per-subprocess timeout in seconds.
    #[arg(long, default_value_t = 900)]
    timeout_secs: u64,
}

impl Commands {
    /// Stable `rusteda.v1` command name and the CPU-fallback reason used in error envelopes.
    fn meta(&self) -> (&'static str, &'static str) {
        match self {
            Self::Mixed(action) => (action.name(), METADATA_ON_CPU),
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
            Self::Symbols {
                action: SymbolsAction::Show { .. },
            } => ("symbols.show", METADATA_ON_CPU),
            Self::Simulators {
                action: SimulatorsAction::List,
            } => ("simulators.list", METADATA_ON_CPU),
            Self::Simulators {
                action: SimulatorsAction::Probe,
            } => ("simulators.probe", METADATA_ON_CPU),
            Self::Sim(_) => ("sim", SIM_DELEGATED),
            Self::EmExtract { .. } => ("em-extract", EM_DELEGATED),
            Self::Adjoint(_) => ("adjoint", SIM_DELEGATED),
            Self::Measure { .. } => ("measure", "measurement evaluation runs on CPU"),
            Self::Plot(_) => ("plot", "scientific plot rendering runs on CPU"),
            Self::Lvs(_) => ("lvs", LVS_DELEGATED),
            Self::SpefAnnotate(_) => ("spef-annotate", "SPEF annotation runs on CPU"),
            Self::View { .. } => ("view", "interactive workbench renders through wgpu"),
            Self::Bench { .. } => ("bench", "GPU benchmark requires a wgpu adapter"),
            Self::Match(_) => ("match", "matching synthesis runs on CPU"),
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
    /// Show one symbol's pins (MGU offsets from the origin), parameters, and netlist templates.
    Show {
        /// Symbol ID, e.g. `ihp:npn13G2` (see `rustschem symbols list`).
        id: String,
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
    /// Coordinate-invariant electrical revision: moving symbols, re-routing wires without
    /// changing connectivity, or editing notes never changes it.
    elec_rev: String,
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
struct SymbolShowPayload {
    id: String,
    category: String,
    display_name: String,
    refdes_prefix: String,
    pdk: Option<String>,
    default_variant: String,
    variants: Vec<String>,
    /// Pin positions are MGU offsets from the instance origin (untransformed).
    pins: Vec<rustschem_core::SymbolPinDef>,
    params: Vec<rustschem_core::ParamSchema>,
    netlist_templates: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct SimulatorListItem {
    name: String,
    display_name: String,
    kind: rustschem_sim::SimulatorKind,
    netlist_dialect: String,
    capabilities: Vec<String>,
    source: ManifestSource,
    /// Whether the manifest passes the static `argv`-only sandbox policy.
    sandbox_ok: bool,
    /// `analog-sim`, `digital-verilog`, `em-only` or `mixed-signal`.
    role: &'static str,
    /// Whether `rustschem sim --backend <name>` can run analog analyses on this backend.
    sim_backend: bool,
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
    verbose: bool,
    quiet: bool,
    timing: bool,
    t0: Instant,
    device: DeviceChoice,
    threads: usize,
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
        verbose: cli.verbose,
        quiet: cli.quiet,
        timing: cli.timing,
        t0,
        device: CliDevice::resolve(cli.device),
        threads: cli.threads,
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
        Commands::Mixed(action) => mixed::run(&ctx, action),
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
            analysis,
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
                analysis,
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
        Commands::Symbols {
            action: SymbolsAction::Show { id },
        } => run_symbols_show(&ctx, &id),
        Commands::Simulators {
            action: SimulatorsAction::List,
        } => run_simulators_list(&ctx),
        Commands::Simulators {
            action: SimulatorsAction::Probe,
        } => run_simulators_probe(&ctx),
        Commands::Sim(args) => run_sim(&ctx, &args),
        Commands::EmExtract {
            sheet,
            refdes,
            fit_spice,
            overlay,
            cache_dir,
            timeout_secs,
            out,
        } => run_em_extract(
            &ctx,
            &EmExtractArgs {
                sheet,
                refdes,
                fit_spice,
                overlay,
                cache_dir,
                timeout_secs,
                out,
            },
        ),
        Commands::Adjoint(args) => run_adjoint(&ctx, &args),
        Commands::Measure {
            dataset,
            exprs,
            plot,
        } => run_measure(&ctx, &dataset, &exprs, plot.as_deref()),
        Commands::Plot(args) => run_plot(&ctx, &args),
        Commands::Lvs(args) => run_lvs(&ctx, &args),
        Commands::SpefAnnotate(args) => run_spef_annotate(&ctx, &args),
        Commands::View {
            sheet,
            theme,
            watch_focus,
            keymap,
        } => run_view(&ctx, sheet, &theme, watch_focus, &keymap),
        Commands::Bench {
            devices,
            frames,
            width,
            height,
            theme,
            out,
        } => run_bench(
            &ctx,
            &BenchArgs {
                devices,
                frames,
                width,
                height,
                theme,
                out,
            },
        ),
        Commands::Match(args) => run_match(&ctx, &args),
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
    if let Some(doc) = mixed::read_v2(ctx, sheet)? {
        return mixed::inspect(ctx, &doc);
    }
    let db = read_rschem_file(sheet, &ctx.limits)?;
    let rev = db.revision_sha256()?;
    let symbols = SymbolLibrary::builtin();
    let elec_rev = db.electrical_revision_sha256_with(&|sheet: &SchematicDb| {
        resolve_sheet_pins(sheet, &symbols)
            .ok()
            .map(|(pins, _)| pins)
    });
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
        elec_rev,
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
            "sheet={} rev={} elec_rev={} instances={} wires={} ports={} analyses={} em_blocks={}",
            payload.name,
            payload.rev,
            payload.elec_rev,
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
    if let Some(doc) = mixed::read_v2(ctx, sheet)? {
        return mixed::edit(ctx, sheet, doc, ops, base_rev, auto_route, dry_run);
    }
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
    if let Some(doc) = mixed::read_v2(ctx, sheet)? {
        return mixed::erc(ctx, &doc, strict);
    }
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
    let (db, symbols) = if let Some(doc) = mixed::read_v2(ctx, &args.sheet)? {
        rustschem_symbols::mixed::for_render(&doc, &ctx.limits)?
    } else {
        (
            read_rschem_file(&args.sheet, &ctx.limits)?,
            SymbolLibrary::builtin(),
        )
    };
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
    analysis: Vec<String>,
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
    let mut db = read_rschem_file(&args.sheet, &ctx.limits)?;
    apply_analysis_filter(&mut db, &args.analysis)?;
    let mut opts = netlist_options(
        args.dialect.dialect(),
        &args.corner,
        args.pdk.as_deref(),
        args.include_pdk_libs,
        !args.no_analyses,
    )?;
    if args.analysis.iter().flat_map(|s| s.split(',')).any(|tok| {
        let t = tok.trim();
        t.eq_ignore_ascii_case("sp")
            || t.eq_ignore_ascii_case("hb")
            || t.eq_ignore_ascii_case("pss")
    }) {
        opts.force_rf_ports = true;
    }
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

fn run_symbols_show(ctx: &Ctx, id: &str) -> CmdResult {
    let lib = SymbolLibrary::builtin();
    let sym = lib
        .get(id)
        .or_else(|| {
            // Accept case-insensitive IDs such as `ihp:NPN13G2`.
            lib.list_ids()
                .into_iter()
                .find(|known| known.eq_ignore_ascii_case(id))
                .and_then(|known| lib.get(known))
        })
        .ok_or_else(|| SchemError::NotFound {
            kind: "symbol (see `rustschem symbols list`)",
            name: id.to_owned(),
        })?;
    let payload = SymbolShowPayload {
        id: sym.id.clone(),
        category: sym.category.clone(),
        display_name: sym.display_name.clone(),
        refdes_prefix: sym.refdes_prefix.clone(),
        pdk: sym.pdk.clone(),
        default_variant: sym.default_variant.clone(),
        variants: sym.variants.keys().cloned().collect(),
        pins: sym.pins.clone(),
        params: sym.params.clone(),
        netlist_templates: sym.netlist_templates.clone(),
    };
    if ctx.text() {
        println!("{}  {}", payload.id, payload.display_name);
        println!(
            "  category={} prefix={} pdk={} variants={} (default {})",
            payload.category,
            payload.refdes_prefix,
            payload.pdk.as_deref().unwrap_or("-"),
            payload.variants.join(","),
            payload.default_variant
        );
        println!("  pins (MGU offset from origin, R0):");
        for pin in &payload.pins {
            println!(
                "    {:<6} ({:>3}, {:>3})  {:?}{}",
                pin.name,
                pin.pos.x,
                pin.pos.y,
                pin.direction,
                if pin.optional_bulk {
                    "  optional bulk"
                } else {
                    ""
                }
            );
        }
        if payload.params.is_empty() {
            println!("  params: none");
        } else {
            println!("  params:");
            for p in &payload.params {
                let unit = p.unit.as_deref().unwrap_or("");
                let desc = p
                    .description
                    .as_deref()
                    .map(|d| format!("  {d}"))
                    .unwrap_or_default();
                println!("    {:<10} = {}{unit}{desc}", p.key, p.default_value);
            }
        }
        if !payload.netlist_templates.is_empty() {
            println!("  netlist templates:");
            for (dialect, template) in &payload.netlist_templates {
                println!("    {dialect:<8} {template}");
            }
        }
    }
    ctx.emit(
        "symbols.show",
        true,
        "ok",
        ctx.cpu(METADATA_ON_CPU),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

fn current_dir() -> SchemResult<PathBuf> {
    std::env::current_dir().map_err(|e| SchemError::Io(format!("current directory: {e}")))
}

fn run_simulators_list(ctx: &Ctx) -> CmdResult {
    let cwd = current_dir()?;
    let items: Vec<SimulatorListItem> = load_all_simulator_manifests_with_source(Some(&cwd))?
        .into_values()
        .map(|(m, source)| SimulatorListItem {
            sandbox_ok: source == ManifestSource::Builtin || validate_plugin_manifest(&m).is_ok(),
            role: m.kind.role(),
            sim_backend: m.kind.runs_analog_sim(),
            name: m.name,
            display_name: m.display_name,
            kind: m.kind,
            netlist_dialect: m.netlist_dialect,
            capabilities: m.capabilities,
            source,
        })
        .collect();
    if ctx.text() {
        for item in &items {
            println!(
                "{:<12} role={:<16} sim={:<3} dialect={} caps={} source={:?}",
                item.name,
                item.role,
                if item.sim_backend { "yes" } else { "no" },
                item.netlist_dialect,
                item.capabilities.join(","),
                item.source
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

#[derive(Debug, Serialize)]
struct SimulatorProbeItem {
    #[serde(flatten)]
    report: SimulatorProbeReport,
    /// `analog-sim`, `digital-verilog`, `em-only` or `mixed-signal`.
    role: &'static str,
    /// Whether `rustschem sim --backend <name>` can run analog analyses on this backend.
    sim_backend: bool,
    source: ManifestSource,
    sandbox_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejected: Option<String>,
}

fn run_simulators_probe(ctx: &Ctx) -> CmdResult {
    let cwd = current_dir()?;
    let manifests = load_all_simulator_manifests_with_source(Some(&cwd))?;
    let reports: Vec<SimulatorProbeItem> = manifests
        .values()
        .map(|(m, source)| {
            // Never spawn a plugin that fails the static sandbox policy, not even to probe it.
            let rejected = (*source != ManifestSource::Builtin)
                .then(|| validate_plugin_manifest(m).err())
                .flatten()
                .map(|e| e.to_diagnostic().message);
            let report = if rejected.is_some() {
                SimulatorProbeReport {
                    name: m.name.clone(),
                    display_name: m.display_name.clone(),
                    kind: m.kind,
                    netlist_dialect: m.netlist_dialect.clone(),
                    capabilities: m.capabilities.clone(),
                    available: false,
                    resolved_via: None,
                    version: None,
                }
            } else {
                probe_simulator(m)
            };
            SimulatorProbeItem {
                role: m.kind.role(),
                sim_backend: m.kind.runs_analog_sim(),
                report,
                source: *source,
                sandbox_ok: rejected.is_none(),
                rejected,
            }
        })
        .collect();
    if ctx.text() {
        for item in &reports {
            let r = &item.report;
            let status = if r.available { "OK" } else { "MISSING" };
            println!(
                "{:<12} {:<7} role={:<16} via={:<22} version={}",
                r.name,
                status,
                item.role,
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

// ---------------------------------------------------------------------------------------------
// Phase 4: simulation, EM extraction, adjoint, and measurement.
// ---------------------------------------------------------------------------------------------

fn path_str(p: &Path) -> String {
    p.display().to_string()
}

/// Parse repeatable `KEY=VALUE` overrides.
fn parse_kv(items: &[String], what: &str) -> SchemResult<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for item in items {
        let (k, v) = item.split_once('=').ok_or_else(|| {
            SchemError::InvalidOp(format!("{what} `{item}` must have the form KEY=VALUE"))
        })?;
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() || v.is_empty() {
            return Err(SchemError::InvalidOp(format!(
                "{what} `{item}` must have a non-empty key and value"
            )));
        }
        out.insert(k.to_owned(), v.to_owned());
    }
    Ok(out)
}

/// Canonical directory of the sheet file and the nearest enclosing Cargo workspace / repository.
fn sheet_context(sheet: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let dir = sheet
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let root = dir.as_ref().and_then(|d| {
        d.ancestors()
            .find(|a| a.join("Cargo.toml").is_file() || a.join(".git").exists())
            .map(Path::to_path_buf)
    });
    (dir, root)
}

/// `sim` / `adjoint` emit the PDK model cards by default whenever the sheet (or `--pdk`)
/// names a PDK: a sheet that declares `"pdk": "ihp-sg13g2"` cannot simulate without them.
fn wants_pdk_libs(
    db: &SchematicDb,
    pdk_override: Option<&str>,
    include: bool,
    exclude: bool,
) -> bool {
    !exclude
        && (include
            || pdk_override.is_some()
            || db.pdk.as_deref().is_some_and(|p| !p.trim().is_empty()))
}

fn default_run_dir(kind: &str, sheet_name: &str) -> PathBuf {
    PathBuf::from(".work")
        .join("rustschem")
        .join(kind)
        .join(rustschem_sim::rustems::sanitize_ident(sheet_name))
}

fn default_cache_dir() -> PathBuf {
    EmCacheConfig::default().cache_dir
}

fn device_str(ctx: &Ctx) -> &'static str {
    DeviceReport::requested_str(ctx.device)
}

#[derive(Debug, Serialize)]
struct PlotSummary {
    index: usize,
    plot_name: String,
    num_points: usize,
    is_complex: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    x_name: Option<String>,
    variables: Vec<String>,
}

fn plot_summaries(ds: &SimDataset) -> Vec<PlotSummary> {
    ds.plots
        .iter()
        .enumerate()
        .map(|(index, p)| PlotSummary {
            index,
            plot_name: p.plot_name.clone(),
            num_points: p.num_points,
            is_complex: p.is_complex,
            x_name: p.x_name.clone(),
            variables: p.variables.iter().map(|v| v.name.clone()).collect(),
        })
        .collect()
}

#[derive(Debug, Serialize)]
struct EmSummary {
    blocks: usize,
    cache_hits: usize,
    cache_misses: usize,
    cache_hit_rate: f64,
    artifacts: Vec<EmBlockArtifact>,
}

fn em_summary(artifacts: &[EmBlockArtifact]) -> EmSummary {
    let hits = artifacts.iter().filter(|a| a.cache_hit).count();
    EmSummary {
        blocks: artifacts.len(),
        cache_hits: hits,
        cache_misses: artifacts.len() - hits,
        cache_hit_rate: if artifacts.is_empty() {
            0.0
        } else {
            hits as f64 / artifacts.len() as f64
        },
        artifacts: artifacts.to_vec(),
    }
}

#[derive(Debug, Serialize)]
struct SpSummary {
    num_ports: usize,
    num_frequencies: usize,
    f_start_hz: f64,
    f_stop_hz: f64,
    z0_ohm: Vec<f64>,
    all_finite: bool,
    /// Largest `|S_ij|` over all entries and frequencies.
    max_abs_s: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    s21_db_max: Option<f64>,
    s11_db_min: f64,
}

fn sp_summary(sp: &rustschem_sim::SpAnalysisJson) -> SpSummary {
    let n = sp.num_ports;
    let mag = |c: (f64, f64)| c.0.hypot(c.1);
    let to_db = |m: f64| 20.0 * m.max(1e-300).log10();
    let all_finite = sp
        .s_matrices
        .iter()
        .flatten()
        .all(|c| c.0.is_finite() && c.1.is_finite());
    let max_abs_s = sp
        .s_matrices
        .iter()
        .flatten()
        .map(|&c| mag(c))
        .fold(0.0_f64, f64::max);
    let s21_db_max = (n >= 2).then(|| {
        sp.s_matrices
            .iter()
            .filter_map(|m| m.get(n).copied())
            .map(|c| to_db(mag(c)))
            .fold(f64::NEG_INFINITY, f64::max)
    });
    let s11_db_min = sp
        .s_matrices
        .iter()
        .filter_map(|m| m.first().copied())
        .map(|c| to_db(mag(c)))
        .fold(f64::INFINITY, f64::min);
    SpSummary {
        num_ports: n,
        num_frequencies: sp.frequencies.len(),
        f_start_hz: sp.frequencies.first().copied().unwrap_or(0.0),
        f_stop_hz: sp.frequencies.last().copied().unwrap_or(0.0),
        z0_ohm: sp.z0_ohm.clone(),
        all_finite,
        max_abs_s,
        s21_db_max,
        s11_db_min,
    }
}

#[derive(Debug, Serialize)]
struct PluginSummary {
    simulator: String,
    executable: String,
    exit_code: i32,
}

#[derive(Debug, Serialize)]
struct SimPayload {
    sheet: String,
    backend: String,
    corner: String,
    netlist_path: String,
    netlist_paths: Vec<String>,
    netlist_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_path: Option<String>,
    raw_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sp_json_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hb_json_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pss_json_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sweep_json_path: Option<String>,
    osdi: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    em: Option<EmSummary>,
    plots: Vec<PlotSummary>,
    op_nodes: BTreeMap<String, f64>,
    op_devices: BTreeMap<String, OpDeviceMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sp: Option<SpSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin: Option<PluginSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    diagnostics: Vec<Diagnostic>,
}

fn write_payload_json<T: Serialize>(path: &Path, payload: &T) -> SchemResult<()> {
    let mut text = serde_json::to_string_pretty(payload)
        .map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    text.push('\n');
    write_text_atomic(path, &text)
}

fn run_sim_rf_extracted(ctx: &Ctx, args: &SimArgs) -> CmdResult {
    let dir = args.rf_extract_dir.as_deref().ok_or_else(|| {
        SchemError::InvalidOp("--config rf_extracted requires --rf-extract-dir <DIR>".into())
    })?;
    let mut db = read_rschem_file(&args.sheet, &ctx.limits)?;
    apply_analysis_filter(&mut db, &args.analysis)?;
    let symbols = SymbolLibrary::builtin();
    let corner = ProcessCorner::parse(&args.corner)?;
    let pdk_override = args.pdk.as_deref().map(PdkKind::parse).transpose()?;
    let pdk = pdk_override.or_else(|| db.pdk.as_deref().and_then(|s| PdkKind::parse(s).ok()));
    let mut osdi_paths = args.osdi.clone();
    if osdi_paths.is_empty()
        && wants_pdk_libs(
            &db,
            args.pdk.as_deref(),
            args.include_pdk_libs,
            args.no_pdk_libs,
        )
    {
        let pdk_ctx = rustschem_formats::resolve_pdk_context(pdk, corner);
        for p in pdk_ctx.osdi_paths {
            if !osdi_paths.contains(&p) {
                osdi_paths.push(p);
            }
        }
    }
    let work_dir = args
        .out_dir
        .clone()
        .unwrap_or_else(|| default_run_dir("sim-rf-extracted", &db.name));
    fs::create_dir_all(&work_dir).map_err(|e| io_err(&work_dir, &e))?;
    // Extract enabled analysis cards from the schematic netlist to append to the stitched RF deck.
    let net_opts = NetlistOptions {
        dialect: NetlistDialect::RustSpice,
        corner,
        pdk_override,
        include_analyses: true,
        include_pdk_libs: false,
        ..NetlistOptions::default()
    };
    let sch_net = generate_netlist(&db, &symbols, &net_opts)?;
    let mut freq_cards = Vec::new();
    let mut tran_cards = Vec::new();
    for line in sch_net.text.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if low.starts_with(".sp ")
            || low.starts_with(".ac ")
            || low.starts_with(".noise ")
            || low.starts_with(".hb ")
            || low.starts_with(".op")
            || low.starts_with(".dc ")
            || low.starts_with(".loadpull ")
            || low.starts_with(".sourcepull ")
            || low.starts_with(".step ")
        {
            freq_cards.push(t.to_owned());
        } else if low.starts_with(".tran ") || low.starts_with(".pss ") {
            tran_cards.push(t.to_owned());
        }
    }
    let mut decks = Vec::new();
    let freq_src = dir.join("rf_extracted_freq.sp");
    let tran_src = dir.join("rf_extracted_tran.sp");
    let stage = |src: &Path, suffix: &str, cards: &[String]| -> SchemResult<PathBuf> {
        let mut body = fs::read_to_string(src).map_err(|e| io_err(src, &e))?;
        let trimmed = body.trim_end();
        if let Some(stripped) = trimmed
            .strip_suffix(".end")
            .or_else(|| trimmed.strip_suffix(".END"))
        {
            body = stripped.to_owned();
        }
        body.push('\n');
        for inc in &args.include {
            body.push_str(&format!(".include \"{}\"\n", inc.display()));
        }
        for c in cards {
            body.push_str(c);
            body.push('\n');
        }
        body.push_str(".end\n");
        let dst = work_dir.join(format!("{}_{suffix}.sp", db.name));
        write_text_atomic(&dst, &body)?;
        Ok(dst)
    };
    if freq_src.is_file() && (!freq_cards.is_empty() || !tran_src.is_file()) {
        decks.push(stage(&freq_src, "rf_freq", &freq_cards)?);
    }
    if tran_src.is_file() && !tran_cards.is_empty() {
        decks.push(stage(&tran_src, "rf_tran", &tran_cards)?);
    }
    if decks.is_empty() {
        return Err(SchemError::NotFound {
            kind: "rf_extracted deck",
            name: path_str(dir),
        }
        .into());
    }
    let adapter = RustSpiceAdapter::discover()?;
    let ropts = RustSpiceRunOptions {
        device: device_str(ctx).to_owned(),
        threads: ctx.threads,
        osdi_paths: osdi_paths.clone(),
        sp_adjoint: args.sp_adjoint,
        corner,
        pdk_override,
        include_pdk_libs: false,
        timeout_secs: args.timeout_secs,
        soa_pdk: args.soa_pdk.clone(),
        strict_soa: args.strict_soa,
        ..RustSpiceRunOptions::default()
    };
    let mut dataset = SimDataset::default();
    let mut raw_paths = Vec::new();
    let mut sp = None;
    let mut sp_json_path = None;
    let mut hb_json_path = None;
    let mut pss_json_path = None;
    let mut sweep_json_path = None;
    let mut op_nodes = BTreeMap::new();
    let mut elapsed_ms = 0u64;
    for deck in &decks {
        let res = adapter.run_deck(deck, &work_dir, &ropts, None)?;
        elapsed_ms = elapsed_ms.saturating_add(res.elapsed_ms);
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
    }
    let payload = SimPayload {
        sheet: db.name.clone(),
        backend: "rustspice".into(),
        corner: corner.as_str().to_owned(),
        netlist_path: path_str(&decks[0]),
        netlist_paths: decks.iter().map(|p| path_str(p)).collect(),
        netlist_sha256: db.electrical_revision_sha256(),
        raw_path: raw_paths.first().map(|p| path_str(p)),
        raw_paths: raw_paths.iter().map(|p| path_str(p)).collect(),
        sp_json_path: sp_json_path.as_deref().map(path_str),
        hb_json_path: hb_json_path.as_deref().map(path_str),
        pss_json_path: pss_json_path.as_deref().map(path_str),
        sweep_json_path: sweep_json_path.as_deref().map(path_str),
        osdi: osdi_paths.iter().map(|p| path_str(p)).collect(),
        em: None,
        plots: plot_summaries(&dataset),
        op_nodes,
        op_devices: BTreeMap::new(),
        sp: sp.as_ref().map(sp_summary),
        plugin: None,
        elapsed_ms: ctx.timing.then_some(elapsed_ms),
        diagnostics: vec![],
    };
    if let Some(out) = &args.out {
        write_payload_json(out, &payload)?;
    }
    if ctx.text() {
        println!(
            "simulated {} (rf_extracted) on rustspice ({} deck(s), {} plot(s))",
            payload.sheet,
            payload.netlist_paths.len(),
            payload.plots.len()
        );
    }
    ctx.emit("sim", true, "ok", ctx.cpu(SIM_DELEGATED), payload);
    Ok(ExitCode::SUCCESS)
}

fn run_sim(ctx: &Ctx, args: &SimArgs) -> CmdResult {
    if args.backend == "rusteda-ams" || SimulationBus::requires_ams(&args.sheet, &ctx.limits)? {
        let out = args
            .out_dir
            .clone()
            .or_else(|| args.out.clone())
            .unwrap_or_else(|| {
                default_run_dir(
                    "sim",
                    args.sheet
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("mixed"),
                )
            });
        let req = SimRequest {
            backend: args.backend.clone(),
            work_dir: out.clone(),
            param_overrides: parse_kv(&args.params, "--param")?,
            timeout_secs: args.timeout_secs,
            threads: ctx.threads,
            corner: ProcessCorner::parse(&args.corner)?,
            pdk_override: args.pdk.as_deref().map(PdkKind::parse).transpose()?,
            osdi_paths: args.osdi.clone(),
            extra_includes: args.include.clone(),
            ..Default::default()
        };
        let ds = SimulationBus::new().run_mixed(&args.sheet, &args.config, &req, &ctx.limits)?;
        let payload = serde_json::json!({"backend":"rusteda-ams","sheet":ds.name,"config":args.config,"run":out.join("run.json"),
            "mixed_dataset":out.join("mixed_dataset.json"),"raw_path":out.join("analog.raw"),"digest_sha256":ds.digest_sha256,
            "analog_rows":ds.stats.analog_rows,"digital_signals":ds.digital_signals.keys().collect::<Vec<_>>(),"bridge_events":ds.bridge_events.len()});
        if args.out_dir.is_some()
            && let Some(path) = &args.out
            && path != &out
        {
            write_payload_json(path, &payload)?;
        }
        if ctx.text() {
            println!("Simulated {} on rusteda-ams in {}", ds.name, out.display())
        }
        ctx.emit("sim", true, "ok", ctx.cpu(SIM_DELEGATED), payload);
        return Ok(ExitCode::SUCCESS);
    }
    if args.config == "rf_extracted" {
        return run_sim_rf_extracted(ctx, args);
    }
    if args.config != "functional" {
        return Err(SchemError::InvalidOp("--config requires a mixed v2 sheet".into()).into());
    }
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let symbols = SymbolLibrary::builtin();
    let (sheet_dir, workspace_root) = sheet_context(&args.sheet);
    let cwd = current_dir()?;
    let req = SimRequest {
        backend: if args.backend == "auto" {
            "rustspice".into()
        } else {
            args.backend.clone()
        },
        with_em: args.with_em,
        fit_passive_em: args.fit_passive_em,
        include_pdk_libs: wants_pdk_libs(
            &db,
            args.pdk.as_deref(),
            args.include_pdk_libs,
            args.no_pdk_libs,
        ),
        corner: ProcessCorner::parse(&args.corner)?,
        pdk_override: args.pdk.as_deref().map(PdkKind::parse).transpose()?,
        device: device_str(ctx).to_owned(),
        threads: ctx.threads,
        work_dir: args
            .out_dir
            .clone()
            .unwrap_or_else(|| default_run_dir("sim", &db.name)),
        cache_dir: args.cache_dir.clone().unwrap_or_else(default_cache_dir),
        workspace_root,
        sheet_dir,
        project_dir: Some(args.project_dir.clone().unwrap_or(cwd)),
        param_overrides: parse_kv(&args.params, "--param")?,
        osdi_paths: args.osdi.clone(),
        sp_adjoint: args.sp_adjoint,
        analyses_filter: args.analysis.clone(),
        extra_includes: args.include.clone(),
        timeout_secs: args.timeout_secs,
        cancel: None,
        soa_pdk: args.soa_pdk.clone(),
        strict_soa: args.strict_soa,
    };
    let resp = SimulationBus::new().run_sim(&db, &symbols, &req)?;
    // Keep the existing rusteda.v1 JSON spelling for the SAT badge.
    let mut op_devices = resp.op_devices;
    for metrics in op_devices.values_mut() {
        if metrics.region.as_deref() == Some("sat") {
            metrics.region = Some("saturation".into());
        }
    }
    let payload = SimPayload {
        sheet: db.name.clone(),
        backend: resp.backend.clone(),
        corner: req.corner.as_str().to_owned(),
        netlist_path: path_str(&resp.netlist_path),
        netlist_paths: resp.netlist_paths.iter().map(|p| path_str(p)).collect(),
        netlist_sha256: resp.netlist_sha256.clone(),
        raw_path: resp.raw_path.as_deref().map(path_str),
        raw_paths: resp.raw_paths.iter().map(|p| path_str(p)).collect(),
        sp_json_path: resp.sp_json_path.as_deref().map(path_str),
        hb_json_path: resp.hb_json_path.as_deref().map(path_str),
        pss_json_path: resp.pss_json_path.as_deref().map(path_str),
        sweep_json_path: resp.sweep_json_path.as_deref().map(path_str),
        osdi: resp.osdi_paths.iter().map(|p| path_str(p)).collect(),
        em: (!resp.em_artifacts.is_empty()).then(|| em_summary(&resp.em_artifacts)),
        plots: plot_summaries(&resp.dataset),
        op_nodes: resp.op_nodes.clone(),
        op_devices,
        sp: resp.sp.as_ref().map(sp_summary),
        plugin: resp.plugin.as_ref().map(|p| PluginSummary {
            simulator: p.simulator.clone(),
            executable: p.executable.clone(),
            exit_code: p.exit_code,
        }),
        elapsed_ms: ctx.timing.then_some(resp.elapsed_ms),
        diagnostics: resp.diagnostics.clone(),
    };
    if let Some(out) = &args.out {
        write_payload_json(out, &payload)?;
    }
    if ctx.text() {
        println!(
            "simulated {} on {} ({} deck(s), {} plot(s))",
            payload.sheet,
            payload.backend,
            payload.netlist_paths.len(),
            payload.plots.len()
        );
        if let Some(em) = &payload.em {
            println!(
                "EM blocks: {} (cache hits {}/{})",
                em.blocks, em.cache_hits, em.blocks
            );
        }
        for (node, v) in &payload.op_nodes {
            if !ctx.verbose && node.contains('.') {
                continue;
            }
            println!("  v({node}) = {v:.6e}");
        }
        if let Some(sp) = &payload.sp {
            println!(
                "  .sp: {}-port, {} points, max|S| = {:.4}",
                sp.num_ports, sp.num_frequencies, sp.max_abs_s
            );
        }
    }
    ctx.emit("sim", true, "ok", ctx.cpu(SIM_DELEGATED), payload);
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug)]
struct EmExtractArgs {
    sheet: PathBuf,
    refdes: Option<String>,
    fit_spice: bool,
    overlay: bool,
    cache_dir: Option<PathBuf>,
    timeout_secs: u64,
    out: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct EmExtractPayload {
    sheet: String,
    cache_dir: String,
    #[serde(flatten)]
    em: EmSummary,
}

fn run_em_extract(ctx: &Ctx, args: &EmExtractArgs) -> CmdResult {
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let (sheet_dir, workspace_root) = sheet_context(&args.sheet);
    let cache_dir = args.cache_dir.clone().unwrap_or_else(default_cache_dir);
    let opts = EmExtractOptions {
        cache: EmCacheConfig {
            cache_dir: cache_dir.clone(),
            workspace_root,
            sheet_dir,
            device: device_str(ctx).to_owned(),
            threads: ctx.threads,
            timeout_secs: args.timeout_secs,
        },
        fit_passive_subckt: args.fit_spice,
        export_overlay: args.overlay,
        target_refdes: args.refdes.clone(),
    };
    let report = SimulationBus::new().extract_em(&db, &opts)?;
    let payload = EmExtractPayload {
        sheet: db.name.clone(),
        cache_dir: path_str(&cache_dir),
        em: em_summary(&report.artifacts),
    };
    if let Some(out) = &args.out {
        write_payload_json(out, &payload)?;
    }
    if ctx.text() {
        if payload.em.artifacts.is_empty() {
            println!(
                "0 EM blocks found in {} (no instance carries an `em_block`)",
                payload.sheet
            );
        }
        for a in &payload.em.artifacts {
            println!(
                "{:<10} {} key={} -> {}",
                a.refdes,
                if a.cache_hit { "HIT " } else { "MISS" },
                &a.cache_key[..16.min(a.cache_key.len())],
                a.touchstone_path.display()
            );
        }
    }
    ctx.emit("em-extract", true, "ok", ctx.cpu(EM_DELEGATED), payload);
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Serialize)]
struct AdjointPayload {
    sheet: String,
    target: String,
    mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    netlist_path: Option<String>,
    num_ports: usize,
    frequencies_hz: Vec<f64>,
    dc_gradients: Vec<DcAdjointEntry>,
    chained_em_gradients: Vec<ChainedEmGradient>,
    em_artifacts: Vec<EmBlockArtifact>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    sp_param_gradients: BTreeMap<String, Vec<f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hb_adjoint: Option<serde_json::Value>,
}

fn run_adjoint(ctx: &Ctx, args: &AdjointArgs) -> CmdResult {
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let symbols = SymbolLibrary::builtin();
    let (sheet_dir, workspace_root) = sheet_context(&args.sheet);
    let em_params_files = parse_kv(&args.em_params, "--em-params")?
        .into_iter()
        .map(|(k, v)| (k, PathBuf::from(v)))
        .collect();
    let req = AdjointRequest {
        target: args.target.clone(),
        with_em: args.with_em,
        em_params_files,
        corner: ProcessCorner::parse(&args.corner)?,
        pdk_override: args.pdk.as_deref().map(PdkKind::parse).transpose()?,
        include_pdk_libs: wants_pdk_libs(
            &db,
            args.pdk.as_deref(),
            args.include_pdk_libs,
            args.no_pdk_libs,
        ),
        device: device_str(ctx).to_owned(),
        threads: ctx.threads,
        work_dir: args
            .out_dir
            .clone()
            .unwrap_or_else(|| default_run_dir("adjoint", &db.name)),
        cache_dir: args.cache_dir.clone().unwrap_or_else(default_cache_dir),
        workspace_root,
        sheet_dir,
        osdi_paths: args.osdi.clone(),
        param_overrides: parse_kv(&args.params, "--param")?,
        extra_includes: args.include.clone(),
        adjoint_params: args.adjoint_params.clone(),
        hb_gmres_threshold: args.hb_gmres_threshold,
        timeout_secs: args.timeout_secs,
    };
    let report = SimulationBus::new().run_adjoint(&db, &symbols, &req)?;
    let payload = AdjointPayload {
        sheet: db.name.clone(),
        target: report.target.clone(),
        mode: report.mode.clone(),
        netlist_path: report.netlist_path.as_deref().map(path_str),
        num_ports: report.num_ports,
        frequencies_hz: report.frequencies_hz.clone(),
        dc_gradients: report.dc_gradients.clone(),
        chained_em_gradients: report.chained_em_gradients.clone(),
        em_artifacts: report.em_artifacts.clone(),
        sp_param_gradients: report.sp_param_gradients.clone(),
        hb_adjoint: report.hb_adjoint.clone(),
    };
    if let Some(out) = &args.out {
        write_payload_json(out, &payload)?;
    }
    if ctx.text() {
        for g in &payload.dc_gradients {
            println!(
                "d{}/d({}.{}) = {:.6e}",
                payload.target, g.device, g.param, g.gradient
            );
        }
        for g in &payload.chained_em_gradients {
            if let Some(dt) = g.d_target_dp {
                let unit = g.target_units.as_deref().unwrap_or("linear");
                println!(
                    "{}.{} @ {:.4e} Hz: d({})/dp = {:.6e} [{}] (d|S21|dB/dp = {:.6e})",
                    g.em_block, g.param_name, g.freq_hz, payload.target, dt, unit, g.d_s21_db_dp
                );
            } else {
                println!(
                    "{}.{} @ {:.4e} Hz: d|S21|dB/dp = {:.6e}",
                    g.em_block, g.param_name, g.freq_hz, g.d_s21_db_dp
                );
            }
        }
    }
    ctx.emit("adjoint", true, "ok", ctx.cpu(SIM_DELEGATED), payload);
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Serialize)]
struct MeasureResult {
    expr: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    re: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    im: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    len: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    x_first: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    x_last: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y_max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y_first: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y_last: Option<f64>,
    /// Full `y` values (real part, or magnitude for complex vectors) for vectors up to 1024 points.
    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<Vec<f64>>,
}

#[derive(Debug, Serialize)]
struct MeasurePayload {
    dataset: String,
    format: &'static str,
    active_plot: usize,
    plots: Vec<PlotSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    touchstone_ports: Option<usize>,
    results: Vec<MeasureResult>,
}

const MEASURE_INLINE_VALUES: usize = 1024;

fn summarize_vec(expr: &str, kind: &'static str, x: &[f64], y: &[f64]) -> MeasureResult {
    let finite = || y.iter().copied().filter(|v| v.is_finite());
    MeasureResult {
        expr: expr.to_owned(),
        kind,
        value: None,
        re: None,
        im: None,
        len: Some(y.len()),
        x_first: x.first().copied(),
        x_last: x.last().copied(),
        y_min: finite().reduce(f64::min),
        y_max: finite().reduce(f64::max),
        y_first: y.first().copied(),
        y_last: y.last().copied(),
        values: (y.len() <= MEASURE_INLINE_VALUES).then(|| y.to_vec()),
    }
}

fn measure_result(expr: &str, value: &ExprValue) -> MeasureResult {
    let scalar = |kind, value, re, im| MeasureResult {
        expr: expr.to_owned(),
        kind,
        value,
        re,
        im,
        len: None,
        x_first: None,
        x_last: None,
        y_min: None,
        y_max: None,
        y_first: None,
        y_last: None,
        values: None,
    };
    match value {
        ExprValue::ScalarReal(v) => scalar("scalar_real", Some(*v), None, None),
        ExprValue::ScalarComplex(c) => {
            scalar("scalar_complex", Some(c.norm()), Some(c.re), Some(c.im))
        }
        ExprValue::VecReal { x, y } => summarize_vec(expr, "vec_real", x, y),
        ExprValue::VecComplex { x, y } => {
            let mags: Vec<f64> = y.iter().map(|c| c.norm()).collect();
            summarize_vec(expr, "vec_complex", x, &mags)
        }
    }
}

/// Resolve a plot block by index or (case-insensitive) name substring.
fn select_plot_block(ds: &SimDataset, sel: &str) -> SchemResult<usize> {
    let plots = &ds.plots;
    match sel.trim().parse::<usize>() {
        Ok(i) if i < plots.len() => Ok(i),
        Ok(i) => Err(SchemError::NotFound {
            kind: "plot",
            name: i.to_string(),
        }),
        Err(_) => {
            let low = sel.trim().to_ascii_lowercase();
            plots
                .iter()
                .position(|p| p.plot_name.to_ascii_lowercase().contains(&low))
                .ok_or_else(|| SchemError::NotFound {
                    kind: "plot",
                    name: sel.to_owned(),
                })
        }
    }
}

fn run_measure(ctx: &Ctx, dataset: &Path, exprs: &[String], plot: Option<&str>) -> CmdResult {
    let format = dataset_format(dataset);
    let mut expr_ctx = ExprContext::from_dataset(SimDataset::load_path(dataset, &ctx.limits)?);
    if let Some(sel) = plot {
        expr_ctx.active_plot = select_plot_block(&expr_ctx.dataset, sel)?;
    }
    let limits = ExprEvalLimits::default();
    let mut results = Vec::with_capacity(exprs.len());
    for e in exprs {
        let value = evaluate_expr(e, &expr_ctx, &limits).map_err(|err| match err {
            SchemError::InvalidOp(msg) => SchemError::InvalidOp(format!("`{e}`: {msg}")),
            other => other,
        })?;
        results.push(measure_result(e, &value));
    }
    let payload = MeasurePayload {
        dataset: path_str(dataset),
        format,
        active_plot: expr_ctx.active_plot,
        plots: plot_summaries(&expr_ctx.dataset),
        touchstone_ports: expr_ctx.dataset.touchstone.as_ref().map(|t| t.num_ports),
        results,
    };
    if ctx.text() {
        for r in &payload.results {
            match (r.value, r.len) {
                (Some(v), _) => println!("{} = {v:.9e}", r.expr),
                (None, Some(n)) => println!(
                    "{} = vector[{n}] min={:.6e} max={:.6e}",
                    r.expr,
                    r.y_min.unwrap_or(f64::NAN),
                    r.y_max.unwrap_or(f64::NAN)
                ),
                _ => println!("{} = ?", r.expr),
            }
        }
    }
    ctx.emit(
        "measure",
        true,
        "ok",
        ctx.cpu("measurement evaluation runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------------------------
// Phase 6: `plot`, `lvs`, `spef-annotate`
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct PlotTracePayload {
    name: String,
    points: usize,
    complex: bool,
    envelope_bins: usize,
}

#[derive(Debug, Serialize)]
struct PlotCmdPayload {
    dataset: String,
    format: &'static str,
    kind: &'static str,
    out: String,
    out_format: String,
    theme: String,
    width: u32,
    height: u32,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_plot: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plot_name: Option<String>,
    expressions: Vec<String>,
    traces: Vec<PlotTracePayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    eye_unit_interval_s: Option<f64>,
    summary: FigureSummary,
    /// Non-fatal plot caveats (e.g. a Smith chart of non-reflection data).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

/// Human-readable Bode metric: SI-scaled frequencies, fixed-point angles and gains,
/// and `-` (not Rust's `None`) when the crossing does not exist in the sweep.
fn fmt_metric(value: Option<f64>, unit: &str, si: bool) -> String {
    let Some(v) = value else {
        return "-".to_owned();
    };
    if !si {
        return format!("{v:.2} {unit}");
    }
    let prefixes = [(1e12, "T"), (1e9, "G"), (1e6, "M"), (1e3, "k"), (1.0, "")];
    let (scale, prefix) = prefixes
        .into_iter()
        .find(|&(scale, _)| v.abs() >= scale)
        .unwrap_or((1.0, ""));
    format!("{:.4} {prefix}{unit}", v / scale)
}

/// Whether a Smith-chart expression plausibly denotes a reflection coefficient.
fn reflection_like(expr: &str) -> bool {
    let e: String = expr
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    let bytes = e.as_bytes();
    (bytes.len() == 3 && bytes[0] == b's' && bytes[1].is_ascii_digit() && bytes[2].is_ascii_digit())
        || e.starts_with("s(")
        || ["gamma", "refl", "gopt", "gamma_opt", "z_to_s", "y_to_s"]
            .iter()
            .any(|k| e.contains(k))
}

fn dataset_format(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext.len() >= 3 && ext.starts_with('s') && ext.ends_with('p') {
        "touchstone"
    } else if matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("mixed_dataset.json" | "run.json")
    ) {
        "mixed"
    } else if ext == "json" {
        "sp.json"
    } else if ext == "csv" {
        "csv"
    } else {
        "raw"
    }
}

fn parse_si_arg(flag: &str, value: Option<&str>) -> SchemResult<Option<f64>> {
    value
        .map(|v| {
            parse_si_number(v.trim())
                .map_err(|e| SchemError::InvalidOp(format!("--{flag} `{v}`: {e}")))
                .and_then(|x| {
                    if x.is_finite() {
                        Ok(x)
                    } else {
                        Err(SchemError::InvalidOp(format!("--{flag} must be finite")))
                    }
                })
        })
        .transpose()
}

fn parse_gamma_pair(s: &str) -> SchemResult<[f64; 2]> {
    let (a, b) = s
        .split_once(',')
        .ok_or_else(|| SchemError::InvalidOp(format!("--gamma expects `re,im`, got `{s}`")))?;
    let re: f64 = a
        .trim()
        .parse()
        .map_err(|_| SchemError::InvalidOp(format!("invalid --gamma real part `{a}`")))?;
    let im: f64 = b
        .trim()
        .parse()
        .map_err(|_| SchemError::InvalidOp(format!("invalid --gamma imag part `{b}`")))?;
    if !re.is_finite() || !im.is_finite() {
        return Err(SchemError::InvalidOp(
            "--gamma values must be finite".into(),
        ));
    }
    Ok([re, im])
}

fn metric_meta(name: &str) -> (&'static str, &'static str, usize) {
    match name.trim().to_ascii_lowercase().as_str() {
        "pae" | "pae_pct" => ("PAE", "%", 1),
        "de" | "de_pct" => ("DE", "%", 2),
        "pout" | "pout_dbm" => ("Pout", "dBm", 0),
        "gain" | "gain_db" => ("Gain", "dB", 3),
        "gt" | "gt_db" => ("Gt", "dB", 3),
        "gp" | "gp_db" => ("Gp", "dB", 4),
        "am_pm" | "am_pm_deg" => ("AM-PM", "deg", 5),
        "imd3" | "imd3_dbc" => ("IMD3", "dBc", 4),
        "oip3" | "oip3_dbm" => ("OIP3", "dBm", 2),
        "dt" | "max_dt_k" => ("max ΔT", "K", 1),
        _ => ("Metric", "", 0),
    }
}

fn build_rf_sweep_plot_spec(
    sw: &RfSweepJson,
    kind: PlotKind,
    args: &PlotArgs,
) -> SchemResult<PlotSpec> {
    let mut spec = PlotSpec {
        kind,
        width_px: args.width.clamp(64, 16_384),
        height_px: args.height.clamp(64, 16_384),
        smith_show_admittance: !args.no_admittance,
        z0_ohm: 50.0,
        ..PlotSpec::default()
    };
    let freq_hz = sw
        .axes
        .freq_hz
        .first()
        .copied()
        .or_else(|| sw.points.iter().find_map(|p| p.freq_hz));
    match kind {
        PlotKind::LoadPullSmith => {
            let metrics: Vec<String> = if args.metrics.is_empty() {
                vec!["pae_pct".into(), "pout_dbm".into()]
            } else {
                args.metrics.clone()
            };
            let pin_slice = sw.pick_pin_slice(args.pin, &metrics[0]);
            let mut contours = Vec::new();
            let mut dots = Vec::new();
            let mut opt_gamma = None;
            let mut opt_label = None;
            for (mi, m) in metrics.iter().enumerate() {
                let (label, unit, slot) = metric_meta(m);
                let mut samples = Vec::new();
                for pt in &sw.points {
                    if !pt.converged {
                        continue;
                    }
                    if let (Some(ps), Some(pp)) = (pin_slice, pt.pin_dbm)
                        && (ps - pp).abs() > 1e-6
                    {
                        continue;
                    }
                    if let (Some(g), Some(v)) = (pt.gamma(), pt.metric(m))
                        && v.is_finite()
                    {
                        samples.push([g[0], g[1], v]);
                        if mi == 0 {
                            dots.push([g[0], g[1], pt.soa_severity()]);
                        }
                    }
                }
                if let Some(best) = samples.iter().max_by(|a, b| a[2].total_cmp(&b[2]))
                    && mi == 0
                {
                    opt_gamma = Some([best[0], best[1]]);
                    opt_label = Some(format!("{:.2} {unit} {label}", best[2]));
                }
                if !samples.is_empty() {
                    contours.push(ContourSet {
                        label: label.into(),
                        unit: unit.into(),
                        color_slot: slot,
                        levels: vec![],
                        samples,
                    });
                }
            }
            spec.title = args.title.clone().unwrap_or_else(|| {
                let trimmed = sw.design.trim_start_matches(['*', ' ']);
                let who = if trimmed.is_empty() { "RF" } else { trimmed };
                format!("{who} Load Pull")
            });
            spec.rf = Some(RfPlotData {
                contours,
                sample_dots: dots,
                gamma_opt: opt_gamma,
                opt_label,
                freq_hz,
                pin_dbm: pin_slice,
                ..RfPlotData::default()
            });
        }
        PlotKind::PaPowerSweep => {
            let gamma = match &args.gamma {
                Some(g) => parse_gamma_pair(g)?,
                None => sw
                    .optimum
                    .as_ref()
                    .and_then(|o| o.gamma_opt_pae)
                    .unwrap_or([0.0, 0.0]),
            };
            let pts = sw.pin_sweep_at_gamma(gamma);
            if pts.is_empty() {
                return Err(SchemError::InvalidOp(
                    "no converged pin-sweep points found in RF sweep JSON".into(),
                ));
            }
            let push_col =
                |series: &mut Vec<RealSeries>, name: &str, unit: &str, group: usize, key: &str| {
                    let mut x = Vec::new();
                    let mut y = Vec::new();
                    for pt in &pts {
                        if let (Some(pin), Some(val)) = (pt.pin_dbm, pt.metric(key))
                            && val.is_finite()
                        {
                            x.push(pin);
                            y.push(val);
                        }
                    }
                    if !x.is_empty() {
                        series.push(RealSeries {
                            name: name.into(),
                            x,
                            y,
                            envelope: vec![],
                            unit_y: unit.into(),
                            axis_group: group,
                        });
                    }
                };
            push_col(&mut spec.real_series, "Pout", "dBm", 0, "pout_dbm");
            push_col(&mut spec.real_series, "Gain", "dB", 0, "gain_db");
            push_col(&mut spec.real_series, "PAE", "%", 1, "pae_pct");
            push_col(&mut spec.real_series, "DE", "%", 1, "de_pct");
            push_col(&mut spec.real_series, "AM-PM", "deg", 2, "am_pm_deg");
            spec.x_label = "Pin (dBm)".into();
            spec.y_label = "Pout / Gain / PAE".into();
            spec.title = args.title.clone().unwrap_or_else(|| {
                let trimmed = sw.design.trim_start_matches(['*', ' ']);
                let who = if trimmed.is_empty() { "PA" } else { trimmed };
                format!("{who} Power Sweep (Γ={:.2}{:+.2}j)", gamma[0], gamma[1])
            });
            let max_dt = pts
                .iter()
                .filter_map(|p| p.max_dt_k)
                .filter(|v| v.is_finite())
                .reduce(f64::max);
            if max_dt.is_some() {
                spec.rf = Some(RfPlotData {
                    pa_markers: Some(rustschem_render::PaSweepMarkers {
                        max_dt_k: max_dt,
                        ..Default::default()
                    }),
                    ..RfPlotData::default()
                });
            }
        }
        _ => {
            return Err(SchemError::InvalidOp(format!(
                "plot kind `{}` does not accept direct RF sweep rendering",
                kind.as_str()
            )));
        }
    }
    Ok(spec)
}

fn emit_direct_plot(
    ctx: &Ctx,
    args: &PlotArgs,
    fmt: &'static str,
    spec: &PlotSpec,
    theme: &ThemePalette,
) -> CmdResult {
    let summary = write_plot_file(&args.out, spec, theme)?;
    let payload = PlotCmdPayload {
        dataset: path_str(&args.dataset),
        format: fmt,
        kind: spec.kind.as_str(),
        out: path_str(&args.out),
        out_format: args
            .out
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        theme: theme.name.clone(),
        width: spec.width_px,
        height: spec.height_px,
        title: spec.title.clone(),
        active_plot: Some(0),
        plot_name: Some(fmt.into()),
        expressions: vec![],
        traces: vec![],
        eye_unit_interval_s: spec.eye_unit_interval_s,
        summary,
        warnings: vec![],
    };
    if ctx.text() {
        println!(
            "plotted {} ({}) -> {} [theme={}]",
            payload.dataset, payload.kind, payload.out, payload.theme
        );
    }
    ctx.emit(
        "plot",
        true,
        "ok",
        ctx.cpu("scientific plot rendering runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

fn run_plot(ctx: &Ctx, args: &PlotArgs) -> CmdResult {
    let kind = PlotKind::parse(&args.kind)?;
    let theme = ThemePalette::builtin(&args.theme)?;
    if !args.dataset.is_file() {
        return Err(SchemError::NotFound {
            kind: "dataset",
            name: path_str(&args.dataset),
        }
        .into());
    }
    if args.spec_json {
        let text = fs::read_to_string(&args.dataset).map_err(|e| io_err(&args.dataset, &e))?;
        let mut spec: PlotSpec = serde_json::from_str(&text)
            .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", args.dataset.display())))?;
        if let Some(t) = &args.title {
            spec.title.clone_from(t);
        }
        return emit_direct_plot(ctx, args, "plot_spec_json", &spec, &theme);
    }
    if args
        .dataset
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        && matches!(kind, PlotKind::LoadPullSmith | PlotKind::PaPowerSweep)
        && let Ok(text) = fs::read_to_string(&args.dataset)
        && peek_json_schema(&text).as_deref() == Some(RF_SWEEP_SCHEMA_V1)
    {
        let sw = RfSweepJson::from_json_str(&text, &path_str(&args.dataset))?;
        let spec = build_rf_sweep_plot_spec(&sw, kind, args)?;
        return emit_direct_plot(ctx, args, "rf_sweep_json", &spec, &theme);
    }
    let ds = SimDataset::load_path(&args.dataset, &ctx.limits)?;
    let plot = args
        .plot
        .as_deref()
        .map(|sel| select_plot_block(&ds, sel))
        .transpose()?;
    let cursors = match (
        parse_si_arg("x1", args.x1.as_deref())?,
        parse_si_arg("x2", args.x2.as_deref())?,
    ) {
        (Some(a), Some(b)) => Some((a, b)),
        (None, None) => None,
        _ => {
            return Err(
                SchemError::InvalidOp("--x1 and --x2 must be given together".into()).into(),
            );
        }
    };
    let eye_ui_s = parse_si_arg("ui", args.ui.as_deref())?;
    if eye_ui_s.is_some_and(|u| u <= 0.0) {
        return Err(SchemError::InvalidOp("--ui must be positive".into()).into());
    }
    if !(2..=4_096).contains(&args.bins) {
        return Err(SchemError::InvalidOp("--bins must be within 2..=4096".into()).into());
    }
    let mut expressions = args.exprs.clone();
    if expressions.is_empty()
        && matches!(
            kind,
            PlotKind::Smith | PlotKind::Bode | PlotKind::StabilityCircles | PlotKind::Polar
        )
        && let Some(p) = ds.plots.get(plot.unwrap_or(0))
        && p.plot_name == "S-Parameter Analysis"
    {
        let defaults: &[&str] = match kind {
            PlotKind::Smith => &["s11", "s22"],
            PlotKind::StabilityCircles => &["s11", "s12", "s21", "s22"],
            _ => &["s21", "s11"],
        };
        expressions.extend(
            defaults
                .iter()
                .copied()
                .filter(|n| p.variable(n).is_some())
                .map(str::to_owned),
        );
    }
    let req = cross_probe::PlotRequest {
        kind,
        expressions,
        plot,
        width_px: args.width.clamp(64, 16_384),
        height_px: args.height.clamp(64, 16_384),
        title: args.title.clone(),
        cursors,
        eye_ui_s,
        hist_bins: args.bins,
        hist_spec_low: parse_si_arg("spec-low", args.spec_low.as_deref())?,
        hist_spec_high: parse_si_arg("spec-high", args.spec_high.as_deref())?,
        smith_show_admittance: !args.no_admittance,
    };
    let build = cross_probe::build_plot_spec_from_dataset(Some(&ds), &req);
    if !build.errors.is_empty() {
        return Err(SchemError::InvalidOp(format!(
            "plot formula error: {}",
            build.errors.join("; ")
        ))
        .into());
    }
    let mut spec = build.spec;
    if !args.digital.is_empty() || !args.bus.is_empty() {
        let mut selected = vec![];
        for (names, bus) in [(&args.digital, false), (&args.bus, true)] {
            for name in names {
                let d = spec
                    .digital_series
                    .iter()
                    .find(|d| d.name == *name && (d.width > 1) == bus)
                    .ok_or_else(|| {
                        SchemError::InvalidOp(format!(
                            "missing {} `{name}` in mixed plot",
                            if bus { "bus" } else { "digital bit" }
                        ))
                    })?;
                selected.push(d.clone());
            }
        }
        spec.digital_series = selected;
    }
    for d in &mut spec.digital_series {
        d.expanded = args.expanded;
        d.format = match args.bus_format.as_str() {
            "signed" => rustschem_render::BusFormat::Signed,
            "unsigned" => rustschem_render::BusFormat::Unsigned,
            "binary" => rustschem_render::BusFormat::Binary,
            _ => rustschem_render::BusFormat::Hex,
        };
    }
    if spec.real_series.is_empty() && spec.complex_series.is_empty() && spec.rf.is_none() {
        return Err(SchemError::InvalidOp(format!(
            "no plottable traces for `{}` in {} (pass --expr)",
            kind.as_str(),
            path_str(&args.dataset)
        ))
        .into());
    }
    let summary = write_plot_file(&args.out, &spec, &theme)?;
    let mut warnings = Vec::new();
    if kind == PlotKind::Smith && dataset_format(&args.dataset) != "touchstone" {
        let odd: Vec<_> = build
            .expressions
            .iter()
            .filter(|e| !reflection_like(e))
            .cloned()
            .collect();
        if !odd.is_empty() {
            warnings.push(format!(
                "Smith chart expects reflection coefficients (S11, S22, gamma); `{}` from a {} dataset is drawn as a raw complex value on a 50-ohm chart",
                odd.join("`, `"),
                dataset_format(&args.dataset)
            ));
        }
    }
    let traces = spec
        .real_series
        .iter()
        .map(|s| PlotTracePayload {
            name: s.name.clone(),
            points: s.y.len(),
            complex: false,
            envelope_bins: s.envelope.len(),
        })
        .chain(spec.complex_series.iter().map(|s| PlotTracePayload {
            name: s.name.clone(),
            points: s.values.len(),
            complex: true,
            envelope_bins: 0,
        }))
        .chain(spec.digital_series.iter().map(|d| PlotTracePayload {
            name: d.name.clone(),
            points: d.transitions.len(),
            complex: false,
            envelope_bins: 0,
        }))
        .collect();
    let payload = PlotCmdPayload {
        dataset: path_str(&args.dataset),
        format: dataset_format(&args.dataset),
        kind: kind.as_str(),
        out: path_str(&args.out),
        out_format: args
            .out
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase(),
        theme: theme.name.clone(),
        width: spec.width_px,
        height: spec.height_px,
        title: spec.title.clone(),
        active_plot: build.plot_index,
        plot_name: build
            .plot_index
            .and_then(|i| ds.plots.get(i))
            .map(|p| p.plot_name.clone()),
        expressions: build.expressions,
        traces,
        eye_unit_interval_s: spec.eye_unit_interval_s,
        summary,
        warnings,
    };
    if ctx.text() {
        println!(
            "plotted {} ({}) -> {} [{} trace(s), theme={}]",
            payload.dataset,
            payload.kind,
            payload.out,
            payload.traces.len(),
            payload.theme
        );
        if let Some(b) = &payload.summary.bode {
            println!(
                "  DC gain {:.3} dB, BW {}, UGBW {}, PM {}, GM {}",
                b.dc_gain_db,
                fmt_metric(b.bw_3db_hz, "Hz", true),
                fmt_metric(b.ugbw_hz, "Hz", true),
                fmt_metric(b.phase_margin_deg, "deg", false),
                fmt_metric(b.gain_margin_db, "dB", false)
            );
        }
        for w in &payload.warnings {
            eprintln!("warning: {w}");
        }
        for c in &payload.summary.cursors {
            println!(
                "  {}: dX={:.6e} dY={:.6e} RMS={:.6e} Avg={:.6e}",
                c.series_name, c.dx, c.dy, c.rms, c.avg
            );
        }
    }
    ctx.emit(
        "plot",
        true,
        "ok",
        ctx.cpu("scientific plot rendering runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

/// Render `db` with `overlays` to `out` (`.svg` / `.pdf` / `.png`).
fn render_annotated(
    ctx: &Ctx,
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    palette: &ThemePalette,
    overlays: &OverlayData,
    out: &Path,
) -> Result<&'static str, CmdError> {
    let opts = RenderOptions {
        overlays: overlays.clone(),
        ..RenderOptions::default()
    };
    let dl = build_display_list(db, symbols, palette, &opts)?;
    let vp = Viewport::fit_bounds(dl.bounds_mgu, 1600, 1000, 0.08);
    let (fmt_label, _) = export_display_list(out, &dl, &vp, ctx.device)?;
    Ok(fmt_label)
}

fn write_overlay_json(path: &Path, overlay: &OverlayData) -> SchemResult<()> {
    let mut json = serde_json::to_string_pretty(overlay)
        .map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    json.push('\n');
    write_text_atomic(path, &json)
}

#[derive(Debug, Serialize)]
struct LvsPayload {
    sheet: String,
    layout: String,
    pdk: String,
    top: String,
    matched: bool,
    verdict: &'static str,
    mismatch_count: usize,
    mismatches: Vec<cross_probe::LvsMismatchItem>,
    markers: Vec<ErcOverlayMarker>,
    cdl: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_overlay: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_svg: Option<String>,
    overlay: OverlayData,
    #[serde(skip_serializing_if = "Option::is_none")]
    rustlvs: Option<serde_json::Value>,
}

fn run_lvs(ctx: &Ctx, args: &LvsArgs) -> CmdResult {
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let palette = ThemePalette::builtin(&args.theme)?;
    let pdk = match &args.pdk {
        Some(p) => PdkKind::parse(p)?,
        None => cross_probe::infer_sheet_pdk(&db),
    };
    let work_dir = args.work_dir.clone().unwrap_or_else(|| {
        let stem = args
            .sheet
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("sheet");
        Path::new(".work").join("rustschem").join("lvs").join(stem)
    });
    let symbols = SymbolLibrary::builtin();
    let report = cross_probe::run_rustlvs_with_cells(
        &db,
        &symbols,
        &args.layout,
        pdk,
        args.top.as_deref(),
        &work_dir,
        &args.cell_cdl,
    )?;
    if let Some(path) = &args.out_overlay {
        write_overlay_json(path, &report.overlay)?;
    }
    if let Some(out) = &args.out_svg {
        render_annotated(ctx, &db, &symbols, &palette, &report.overlay, out)?;
    }
    let matched = report.matched;
    let payload = LvsPayload {
        sheet: path_str(&args.sheet),
        layout: path_str(&args.layout),
        pdk: report.pdk.clone(),
        top: report.top.clone(),
        matched,
        verdict: if matched { "clean" } else { "mismatch" },
        mismatch_count: report.mismatches.len(),
        markers: report.overlay.erc_markers.clone(),
        cdl: path_str(&report.cdl_path),
        out_overlay: args.out_overlay.as_deref().map(path_str),
        out_svg: args.out_svg.as_deref().map(path_str),
        rustlvs: serde_json::from_str(report.raw_stdout.trim()).ok(),
        mismatches: report.mismatches,
        overlay: report.overlay,
    };
    if ctx.text() {
        println!(
            "LVS {} vs {} ({} top {}): {}",
            payload.sheet,
            payload.layout,
            payload.pdk,
            payload.top,
            if matched {
                "CLEAN".to_owned()
            } else {
                format!("{} MISMATCH(ES)", payload.mismatch_count)
            }
        );
        for m in &payload.mismatches {
            println!("  {}: {}", m.kind, m.message);
        }
    }
    let status = if matched { "ok" } else { "lvs_mismatch" };
    ctx.emit("lvs", matched, status, ctx.cpu(LVS_DELEGATED), payload);
    Ok(if matched {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

#[derive(Debug, Serialize)]
struct SpefNetPayload {
    net: String,
    total_cap_f: f64,
    total_res_ohm: f64,
    cap_count: usize,
    res_count: usize,
    badge: String,
    on_sheet: bool,
}

#[derive(Debug, Serialize)]
struct SpefPayload {
    sheet: String,
    spef: String,
    design: String,
    cap_unit_f: f64,
    res_unit_ohm: f64,
    net_count: usize,
    annotated: usize,
    total_cap_f: f64,
    total_res_ohm: f64,
    nets: Vec<SpefNetPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_overlay: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_svg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out_rc: Option<String>,
}

fn run_spef_annotate(ctx: &Ctx, args: &SpefAnnotateArgs) -> CmdResult {
    let db = read_rschem_file(&args.sheet, &ctx.limits)?;
    let palette = ThemePalette::builtin(&args.theme)?;
    let text = read_text_bounded(&args.spef, &ctx.limits)?;
    let spef = cross_probe::parse_spef_str(&text)?;
    let symbols = SymbolLibrary::builtin();
    let overlay = cross_probe::build_spef_overlay_with(&db, &symbols, &spef);
    if let Some(path) = &args.out_overlay {
        write_overlay_json(path, &overlay)?;
    }
    if let Some(out) = &args.out_svg {
        render_annotated(ctx, &db, &symbols, &palette, &overlay, out)?;
    }
    if let Some(path) = &args.out_rc {
        write_text_atomic(path, &cross_probe::build_post_layout_rc_snippet(&spef))?;
    }
    let nets: Vec<SpefNetPayload> = spef
        .nets
        .values()
        .map(|n| SpefNetPayload {
            net: n.net_name.clone(),
            total_cap_f: n.total_cap_f,
            total_res_ohm: n.total_res_ohm,
            cap_count: n.cap_count,
            res_count: n.res_count,
            badge: cross_probe::spef_badge_text(n),
            on_sheet: overlay
                .node_voltages
                .keys()
                .any(|k| k.eq_ignore_ascii_case(n.net_name.trim())),
        })
        .collect();
    let payload = SpefPayload {
        sheet: path_str(&args.sheet),
        spef: path_str(&args.spef),
        design: spef.design.clone(),
        cap_unit_f: spef.cap_unit_f,
        res_unit_ohm: spef.res_unit_ohm,
        net_count: nets.len(),
        annotated: nets.iter().filter(|n| n.on_sheet).count(),
        total_cap_f: nets.iter().map(|n| n.total_cap_f).sum(),
        total_res_ohm: nets.iter().map(|n| n.total_res_ohm).sum(),
        nets,
        out_overlay: args.out_overlay.as_deref().map(path_str),
        out_svg: args.out_svg.as_deref().map(path_str),
        out_rc: args.out_rc.as_deref().map(path_str),
    };
    if ctx.text() {
        println!(
            "SPEF {} (`{}`): {} nets, {} annotated on {}",
            payload.spef, payload.design, payload.net_count, payload.annotated, payload.sheet
        );
        for n in &payload.nets {
            println!("  {}: {}", n.net, n.badge);
        }
    }
    ctx.emit(
        "spef-annotate",
        true,
        "ok",
        ctx.cpu("SPEF annotation runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------------------------
// `view`: interactive desktop workbench
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "gui")]
#[derive(Debug, Serialize)]
struct ViewPayload {
    sheet: Option<String>,
    theme: &'static str,
    keymap: &'static str,
    watch_focus: Option<String>,
}

fn gpu_report(choice: DeviceChoice) -> DeviceReport {
    DeviceReport {
        requested: DeviceReport::requested_str(choice),
        selected: "gpu",
        gpu_used: true,
        fallback_reason: matches!(choice, DeviceChoice::Cpu | DeviceChoice::Cuda)
            .then_some("rendering always runs on the wgpu adapter"),
    }
}

#[cfg(feature = "gui")]
fn run_view(
    ctx: &Ctx,
    sheet: Option<PathBuf>,
    theme: &str,
    watch_focus: Option<PathBuf>,
    keymap: &str,
) -> CmdResult {
    use rustschem_app::{KeymapProfile, LaunchConfig, UiThemePreset, run_app};

    let theme = UiThemePreset::parse(theme)?;
    let keymap = KeymapProfile::parse(keymap)?;
    if let Some(path) = &sheet
        && !path.is_file()
    {
        return Err(SchemError::NotFound {
            kind: "sheet",
            name: path.display().to_string(),
        }
        .into());
    }
    let payload = ViewPayload {
        sheet: sheet.as_deref().map(path_str),
        theme: theme.as_str(),
        keymap: match keymap {
            KeymapProfile::Modern => "modern",
            KeymapProfile::XschemVirtuoso => "xschem",
        },
        watch_focus: watch_focus.as_deref().map(path_str),
    };
    run_app(LaunchConfig {
        initial_file: sheet,
        theme,
        watch_focus,
        keymap,
    })
    .map_err(|err| CmdError {
        err,
        device: Some(gpu_report(ctx.device)),
    })?;
    ctx.emit("view", true, "ok", gpu_report(ctx.device), payload);
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(feature = "gui"))]
fn run_view(
    _ctx: &Ctx,
    _sheet: Option<PathBuf>,
    _theme: &str,
    _watch_focus: Option<PathBuf>,
    _keymap: &str,
) -> CmdResult {
    Err(SchemError::InvalidOp(
        "GUI support was disabled at build time (`--no-default-features`); rebuild \
         rustschem-cli with the default `gui` feature to use `rustschem view`"
            .to_owned(),
    )
    .into())
}

// ---------------------------------------------------------------------------------------------
// `bench`: headless GPU frame benchmark
// ---------------------------------------------------------------------------------------------

/// Leaf devices per generated analog cell (5T OTA + bias source + RC load).
const BENCH_CELL_DEVICES: usize = 8;
/// Upper bound on generated leaf devices per benchmark point.
const BENCH_MAX_DEVICES: usize = 250_000;
/// Upper bound on benchmark frames.
const BENCH_MAX_FRAMES: usize = 100_000;

#[derive(Debug)]
struct BenchArgs {
    devices: Vec<usize>,
    frames: usize,
    width: u32,
    height: u32,
    theme: String,
    out: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct BenchResult {
    devices: usize,
    instances: usize,
    hierarchical_blocks: usize,
    cells: usize,
    wires: usize,
    junctions: usize,
    labels: usize,
    primitives_count: usize,
    capsules: usize,
    circles: usize,
    triangles: usize,
    text_runs: usize,
    build_ms: f64,
    upload_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    mean_ms: f64,
    fps_p50: f64,
    adapter_name: String,
    backend: String,
}

#[derive(Debug, Clone, Serialize)]
struct BenchPayload {
    width: u32,
    height: u32,
    frames: usize,
    theme: String,
    adapter_name: String,
    backend: String,
    build_profile: &'static str,
    results: Vec<BenchResult>,
}

/// Counts of the generated benchmark sheet.
#[derive(Debug, Clone, Copy, Default)]
struct BenchSheetStats {
    devices: usize,
    hierarchical_blocks: usize,
    cells: usize,
}

const fn g(v: i64) -> i64 {
    v * rustschem_core::GRID_STEP_MGU
}

fn bench_pt(ox: i64, oy: i64, x: i64, y: i64) -> rustschem_core::PointI64 {
    rustschem_core::PointI64::new(ox + g(x), oy + g(y))
}

fn bench_device(
    refdes: String,
    symbol: &str,
    origin: rustschem_core::PointI64,
    transform: rustschem_core::TransformD4,
    params: &[(&str, &str)],
) -> rustschem_core::InstanceRec {
    rustschem_core::InstanceRec {
        refdes,
        symbol: symbol.to_owned(),
        subsheet: None,
        variant: None,
        origin,
        transform,
        params: params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        pin_nets: BTreeMap::new(),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}

fn bench_wire(db: &mut SchematicDb, ox: i64, oy: i64, pts: &[(i64, i64)]) {
    for w in pts.windows(2) {
        db.add_wire(rustschem_core::WireRec {
            p0: bench_pt(ox, oy, w[0].0, w[0].1),
            p1: bench_pt(ox, oy, w[1].0, w[1].1),
            net_hint: None,
            bus_width: 1,
            locked: false,
        });
    }
}

fn bench_label(
    db: &mut SchematicDb,
    name: String,
    pos: rustschem_core::PointI64,
    kind: rustschem_core::LabelKind,
) {
    db.add_label(rustschem_core::NetLabelRec {
        name,
        pos,
        kind,
        bus_width: 1,
        orientation: None,
    });
}

/// Add tiled analog cell number `k` (5T OTA `M`, bias `I`, `R`/`C` load) at `(ox, oy)`,
/// placing at most `limit` devices with flat sheet-wide annotation (`M1..M5` in cell 0,
/// `M6..M10` in cell 1, ...). Returns the devices placed.
fn add_bench_cell(
    db: &mut SchematicDb,
    k: usize,
    ox: i64,
    oy: i64,
    limit: usize,
) -> SchemResult<usize> {
    use rustschem_core::{JunctionRec, LabelKind, TransformD4};

    let mos_n = [("w", "4u"), ("l", "180n")];
    let mos_p = [("w", "8u"), ("l", "180n")];
    let devices: [(char, usize, &str, (i64, i64), TransformD4, &[(&str, &str)]);
        BENCH_CELL_DEVICES] = [
        (
            'M',
            1,
            "analog_basic:nmos_4t",
            (-3, 0),
            TransformD4::R0,
            &mos_n,
        ),
        (
            'M',
            2,
            "analog_basic:nmos_4t",
            (3, 0),
            TransformD4::My,
            &mos_n,
        ),
        (
            'M',
            3,
            "analog_basic:pmos_4t",
            (-3, 5),
            TransformD4::R0,
            &mos_p,
        ),
        (
            'M',
            4,
            "analog_basic:pmos_4t",
            (3, 5),
            TransformD4::My,
            &mos_p,
        ),
        (
            'M',
            5,
            "analog_basic:nmos_4t",
            (-1, -5),
            TransformD4::R0,
            &[("w", "8u"), ("l", "360n")],
        ),
        (
            'I',
            1,
            "analog_basic:idc",
            (-6, -3),
            TransformD4::R0,
            &[("dc", "20u")],
        ),
        (
            'R',
            1,
            "analog_basic:res",
            (8, 1),
            TransformD4::R0,
            &[("r", "10k")],
        ),
        (
            'C',
            1,
            "analog_basic:cap",
            (8, -4),
            TransformD4::R0,
            &[("c", "250f")],
        ),
    ];
    let placed = limit.min(BENCH_CELL_DEVICES);
    for (letter, n, symbol, (x, y), xf, params) in devices.iter().take(placed) {
        let per_cell = if *letter == 'M' { 5 } else { 1 };
        db.add_instance(bench_device(
            format!("{letter}{}", k * per_cell + n),
            symbol,
            bench_pt(ox, oy, *x, *y),
            *xf,
            params,
        ))?;
    }
    let prefix = k.to_string();
    // Drains to the PMOS mirror, the diode tie, the tail node and the output RC load.
    bench_wire(db, ox, oy, &[(-2, 2), (-2, 3)]);
    bench_wire(db, ox, oy, &[(2, 2), (2, 3)]);
    bench_wire(db, ox, oy, &[(-2, 3), (-5, 3), (-5, 5)]);
    bench_wire(db, ox, oy, &[(-5, 5), (-5, 9), (5, 9), (5, 5)]);
    bench_wire(db, ox, oy, &[(-2, -2), (2, -2)]);
    bench_wire(db, ox, oy, &[(0, -2), (0, -3)]);
    bench_wire(db, ox, oy, &[(2, 3), (8, 3)]);
    bench_wire(db, ox, oy, &[(8, -1), (8, -2)]);
    // Rails, bias and inputs.
    bench_wire(db, ox, oy, &[(-2, 7), (2, 7)]);
    bench_wire(db, ox, oy, &[(0, -7), (8, -7), (8, -6)]);
    bench_wire(db, ox, oy, &[(-3, -5), (-6, -5)]);
    bench_wire(db, ox, oy, &[(-5, 0), (-7, 0)]);
    bench_wire(db, ox, oy, &[(5, 0), (6, 0)]);
    for (x, y) in [(-2, 3), (0, -2), (2, 3)] {
        db.add_junction(JunctionRec {
            pos: bench_pt(ox, oy, x, y),
            explicit: true,
        });
    }
    bench_label(db, "VDD".into(), bench_pt(ox, oy, 0, 7), LabelKind::Supply);
    bench_label(
        db,
        "VDD".into(),
        bench_pt(ox, oy, -6, -1),
        LabelKind::Supply,
    );
    bench_label(db, "VSS".into(), bench_pt(ox, oy, 0, -7), LabelKind::Ground);
    // An OTA bank shares its differential input pair; each cell drives its own output net.
    bench_label(db, "VIP".into(), bench_pt(ox, oy, -7, 0), LabelKind::Local);
    bench_label(db, "VIN".into(), bench_pt(ox, oy, 6, 0), LabelKind::Local);
    bench_label(
        db,
        format!("out_{prefix}"),
        bench_pt(ox, oy, 6, 3),
        LabelKind::Local,
    );
    Ok(placed)
}

/// Generate a realistic hierarchical analog sheet with exactly `devices` leaf devices: a grid of
/// tiled 8-device OTA cells (wires, junctions, supply / local labels), plus one hierarchical
/// `sheet:OTA_CELL` block per row whose subsheet holds the same cell behind four ports.
fn generate_bench_sheet(
    devices: usize,
    width: u32,
    height: u32,
) -> SchemResult<(SchematicDb, BenchSheetStats)> {
    use rustschem_core::{PinDirection, PortRec};

    const PITCH_X: i64 = 20;
    const PITCH_Y: i64 = 22;
    let mut db = SchematicDb::new(format!("bench_{devices}"), Some("generic".into()));
    db.description = Some(format!(
        "Generated benchmark: {devices} leaf devices in tiled 5T-OTA cells"
    ));

    let mut cell = SchematicDb::new("OTA_CELL", Some("generic".into()));
    add_bench_cell(&mut cell, 0, 0, 0, BENCH_CELL_DEVICES)?;
    for (name, direction, (x, y)) in [
        ("INP", PinDirection::Input, (-7, 0)),
        ("INN", PinDirection::Input, (6, 0)),
        ("OUT", PinDirection::Output, (8, 3)),
        ("IB", PinDirection::Input, (-6, -1)),
    ] {
        cell.add_port(PortRec {
            name: name.into(),
            direction,
            pos: bench_pt(0, 0, x, y),
            bus_width: 1,
            orientation: None,
        });
    }
    db.subsheets.insert("OTA_CELL".into(), cell);

    let cells = devices.div_ceil(BENCH_CELL_DEVICES).max(1);
    let aspect = f64::from(width.max(1)) / f64::from(height.max(1));
    let cols = ((cells as f64 * aspect * PITCH_Y as f64 / PITCH_X as f64)
        .sqrt()
        .ceil() as usize)
        .clamp(1, cells);
    let mut stats = BenchSheetStats {
        cells,
        ..BenchSheetStats::default()
    };
    let mut remaining = devices;
    for k in 0..cells {
        let (col, row) = ((k % cols) as i64, (k / cols) as i64);
        let (ox, oy) = (g(col * PITCH_X), -g(row * PITCH_Y));
        let placed = add_bench_cell(&mut db, k, ox, oy, remaining)?;
        remaining -= placed;
        stats.devices += placed;
        if col as usize + 1 == cols || k + 1 == cells {
            // Hierarchical block at the end of each row, wired to the last cell's output.
            let bx = ox + g(PITCH_X);
            let mut block = bench_device(
                format!("X{row}"),
                "sheet:OTA_CELL",
                bench_pt(bx, oy, 0, 0),
                rustschem_core::TransformD4::R0,
                &[],
            );
            block.subsheet = Some("OTA_CELL".into());
            db.add_instance(block)?;
            stats.hierarchical_blocks += 1;
        }
    }
    Ok((db, stats))
}

fn run_bench(ctx: &Ctx, args: &BenchArgs) -> CmdResult {
    let gpu_err = |err: SchemError| CmdError {
        err,
        device: Some(gpu_report(ctx.device)),
    };
    if ctx.device == DeviceChoice::Cpu {
        return Err(SchemError::InvalidOp(
            "`rustschem bench` measures the wgpu renderer; `--device cpu` is not supported".into(),
        )
        .into());
    }
    if args.devices.is_empty()
        || args
            .devices
            .iter()
            .any(|&d| d == 0 || d > BENCH_MAX_DEVICES)
    {
        return Err(SchemError::InvalidOp(format!(
            "--devices expects counts in 1..={BENCH_MAX_DEVICES}"
        ))
        .into());
    }
    if args.frames == 0 || args.frames > BENCH_MAX_FRAMES {
        return Err(
            SchemError::InvalidOp(format!("--frames expects 1..={BENCH_MAX_FRAMES}")).into(),
        );
    }
    if !(16..=16_384).contains(&args.width) || !(16..=16_384).contains(&args.height) {
        return Err(
            SchemError::InvalidOp("--width / --height expect 16..=16384 pixels".into()).into(),
        );
    }
    let palette = ThemePalette::builtin(&args.theme)?;
    let opts = RenderOptions::default();
    let symbols = SymbolLibrary::builtin();
    let mut renderer = GpuContext::new_headless()
        .and_then(GpuRenderer::new)
        .map_err(gpu_err)?;
    let (adapter_name, backend) = (
        renderer.ctx.info.adapter_name.clone(),
        renderer.ctx.info.backend.clone(),
    );

    let mut results = Vec::with_capacity(args.devices.len());
    for &devices in &args.devices {
        let t_build = Instant::now();
        let (db, stats) = generate_bench_sheet(devices, args.width, args.height)?;
        let dl = build_display_list(&db, &symbols, &palette, &opts)?;
        let build_ms = t_build.elapsed().as_secs_f64() * 1e3;
        if !dl.unknown_symbols.is_empty() {
            return Err(SchemError::InvalidOp(format!(
                "benchmark sheet references unknown symbols: {:?}",
                dl.unknown_symbols
            ))
            .into());
        }
        let text_capsules = dl
            .expanded_capsules_with_text()
            .len()
            .saturating_sub(dl.capsules.len());
        let vp = Viewport::fit_bounds(dl.bounds_mgu, args.width, args.height, 0.04);
        let t_bench = Instant::now();
        let gpu = renderer
            .bench_gpu_frames(&dl, &vp, args.frames)
            .map_err(gpu_err)?;
        let wall_ms = t_bench.elapsed().as_secs_f64() * 1e3;
        let upload_ms = (wall_ms - gpu.mean_ms * args.frames as f64).max(0.0);
        let primitives_count =
            dl.capsules.len() + dl.circles.len() + dl.triangles.len() + text_capsules;
        results.push(BenchResult {
            devices: stats.devices,
            instances: db.instances.len(),
            hierarchical_blocks: stats.hierarchical_blocks,
            cells: stats.cells,
            wires: db.wires.len(),
            junctions: db.junctions.len(),
            labels: db.labels.len(),
            primitives_count,
            capsules: dl.capsules.len(),
            circles: dl.circles.len(),
            triangles: dl.triangles.len(),
            text_runs: dl.texts.len(),
            build_ms,
            upload_ms,
            p50_ms: gpu.p50_ms,
            p95_ms: gpu.p95_ms,
            mean_ms: gpu.mean_ms,
            fps_p50: if gpu.p50_ms > 0.0 {
                1_000.0 / gpu.p50_ms
            } else {
                f64::INFINITY
            },
            adapter_name: gpu.adapter_name,
            backend: gpu.backend,
        });
    }

    let payload = BenchPayload {
        width: args.width,
        height: args.height,
        frames: args.frames,
        theme: palette.name.clone(),
        adapter_name,
        backend,
        build_profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        results,
    };
    if let Some(out) = &args.out {
        let envelope = Envelope {
            schema: "rusteda.v1",
            ok: true,
            status: "ok",
            command: "bench",
            device: gpu_report(ctx.device),
            wall_ms: ctx.wall_ms(),
            payload: Some(&payload),
            diagnostic: None,
        };
        let json = serde_json::to_string_pretty(&envelope)
            .map_err(|e| SchemError::Io(format!("bench report JSON: {e}")))?;
        if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).map_err(|e| io_err(dir, &e))?;
        }
        fs::write(out, json).map_err(|e| io_err(out, &e))?;
    }
    if ctx.text() {
        println!(
            "GPU bench: {} ({}), {}x{} px, {} frames, theme {}, {} build",
            payload.adapter_name,
            payload.backend,
            payload.width,
            payload.height,
            payload.frames,
            payload.theme,
            payload.build_profile
        );
        println!(
            "{:>8} {:>10} {:>10} {:>10} {:>9} {:>9} {:>9} {:>9}",
            "devices", "prims", "build_ms", "upload_ms", "p50_ms", "p95_ms", "mean_ms", "fps_p50"
        );
        for r in &payload.results {
            println!(
                "{:>8} {:>10} {:>10.1} {:>10.1} {:>9.3} {:>9.3} {:>9.3} {:>9.0}",
                r.devices,
                r.primitives_count,
                r.build_ms,
                r.upload_ms,
                r.p50_ms,
                r.p95_ms,
                r.mean_ms,
                r.fps_p50
            );
        }
        if let Some(out) = &args.out {
            println!("report: {}", out.display());
        }
    }
    ctx.emit("bench", true, "ok", gpu_report(ctx.device), payload);
    Ok(ExitCode::SUCCESS)
}

fn run_match(ctx: &Ctx, args: &MatchArgs) -> CmdResult {
    use rustschem_rf_synth::{
        MatchRequest, MatchTopologyKind, build_layout_edit_batch, build_schematic_edit_batch,
        load_z_from_loadpull_json, load_z_from_sp_json, parse_complex_ohm, synthesize,
    };
    let map_err = |e: rustschem_rf_synth::SynthError| SchemError::InvalidOp(e.to_string());
    let mut f0_hz = args.f0.as_deref().map(parse_si_number).transpose()?;
    let mut z_load = args
        .z_load
        .as_deref()
        .map(parse_complex_ohm)
        .transpose()
        .map_err(map_err)?;
    let mut z_src = args
        .z_src
        .as_deref()
        .map(parse_complex_ohm)
        .transpose()
        .map_err(map_err)?;

    if let Some(lp_path) = &args.from_loadpull {
        let raw = fs::read_to_string(lp_path)
            .map_err(|e| SchemError::Io(format!("{}: {e}", lp_path.display())))?;
        let val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| SchemError::InvalidOp(format!("invalid load-pull JSON: {e}")))?;
        let (z_opt, f_opt) =
            load_z_from_loadpull_json(&val, &args.lp_metric, args.z0).map_err(map_err)?;
        if z_load.is_none() {
            z_load = Some(z_opt);
        } else if z_src.is_none() {
            z_src = Some(z_opt);
        }
        if f0_hz.is_none() {
            f0_hz = f_opt;
        }
    }
    let f0_hz = f0_hz.ok_or_else(|| SchemError::InvalidOp("missing `--f0` frequency".into()))?;
    if let Some(sp_path) = &args.from_sp {
        let raw = fs::read_to_string(sp_path)
            .map_err(|e| SchemError::Io(format!("{}: {e}", sp_path.display())))?;
        let val: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| SchemError::InvalidOp(format!("invalid sp-json: {e}")))?;
        let z_sp = load_z_from_sp_json(&val, args.sp_port, f0_hz, args.z0, args.conjugate_sp)
            .map_err(map_err)?;
        if z_src.is_none() {
            z_src = Some(z_sp);
        } else if z_load.is_none() {
            z_load = Some(z_sp);
        }
    }
    let z_src = z_src.unwrap_or([args.z0, 0.0]);
    let z_load = z_load.unwrap_or([args.z0, 0.0]);
    let topology = MatchTopologyKind::parse(&args.topology).map_err(map_err)?;
    let req = MatchRequest {
        z_src,
        z_load,
        f0_hz,
        q_target: args.q_target,
        pdk: args.pdk.clone(),
        topology,
        q_l: args.ql,
        q_c: args.qc,
        tl_alpha_np_per_m: args.alpha,
        tl_z0_ohm: args.tl_z0,
        tl_eps_eff: args.eps_eff,
        xfmr_k: args.xfmr_k,
    };
    let report = synthesize(&req).map_err(map_err)?;
    if let Some(out) = &args.out {
        let bytes =
            serde_json::to_vec_pretty(&report).map_err(|e| SchemError::InvalidOp(e.to_string()))?;
        fs::write(out, bytes).map_err(|e| SchemError::Io(format!("{}: {e}", out.display())))?;
    }
    let mut schem_edit_path = None;
    let mut layout_edit_path = None;
    if args.out_schem_edit.is_some() || args.out_layout_edit.is_some() {
        let cand = report.candidates.get(args.index).ok_or_else(|| {
            SchemError::InvalidOp(format!(
                "--index {} out of range ({} candidates)",
                args.index,
                report.candidates.len()
            ))
        })?;
        if let Some(p) = &args.out_schem_edit {
            let batch = build_schematic_edit_batch(
                cand,
                args.schem_base_rev.as_deref(),
                &args.in_net,
                &args.out_net,
                &args.gnd_net,
            );
            fs::write(p, serde_json::to_vec_pretty(&batch).unwrap())
                .map_err(|e| SchemError::Io(format!("{}: {e}", p.display())))?;
            schem_edit_path = Some(p.display().to_string());
        }
        if let Some(p) = &args.out_layout_edit {
            let batch = build_layout_edit_batch(cand, args.layout_base_rev.as_deref(), &args.cell);
            fs::write(p, serde_json::to_vec_pretty(&batch).unwrap())
                .map_err(|e| SchemError::Io(format!("{}: {e}", p.display())))?;
            layout_edit_path = Some(p.display().to_string());
        }
    }
    if ctx.text() {
        println!(
            "match @ {:.4} GHz (Zs={:+.3}{:+.3}j, ZL={:+.3}{:+.3}j, {} candidates):",
            f0_hz * 1e-9,
            z_src[0],
            z_src[1],
            z_load[0],
            z_load[1],
            report.candidates.len()
        );
        for (i, c) in report.candidates.iter().take(10).enumerate() {
            println!(
                "  [{i}] {:<30} IL={:.3} dB  S11={:.2} dB  BW10={:.3} GHz  ({} elems)",
                c.variant,
                c.il_db,
                c.s11_db,
                c.bw_10db_ghz,
                c.elements.len()
            );
        }
    }
    let payload = serde_json::json!({
        "report": report,
        "selected_index": args.index,
        "schematic_edit_batch": schem_edit_path,
        "layout_edit_batch": layout_edit_path,
    });
    ctx.emit(
        "match",
        true,
        "ok",
        ctx.cpu("matching synthesis runs on CPU"),
        payload,
    );
    Ok(ExitCode::SUCCESS)
}
