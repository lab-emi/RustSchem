// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Deep RustEDA cross-probing: bidirectional `RustLayout --watch-focus`, one-click `RustLVS`
//! CDL verification with crimson mismatch back-annotation, `RustRCX` IEEE 1481 SPEF parasitic
//! annotation + pre-vs-post layout comparison, and `RustEMS` current-density overlay trigger.
//!
//! This module depends only on the headless engine crates (never on `egui`), so the
//! `rustschem` CLI compiles the very same source in `--no-default-features` builds.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustschem_core::{
    GRID_STEP_MGU, InstanceRec, PointI64, RectI64, ResourceLimits, SchemError, SchemResult,
    SchematicDb, extract_connectivity,
};
use rustschem_formats::{NetlistDialect, NetlistOptions, PdkKind, generate_netlist};
use rustschem_layout::resolve_sheet_pins;
use rustschem_render::{
    ComplexSeries, DeviceOpBadge, DualCursorSpec, ErcOverlayMarker, OverlayData, PlotKind,
    PlotMipMap, PlotSpec, RealSeries,
};
use rustschem_sim::{
    EmBlockArtifact, EmCacheConfig, ExprContext, ExprEvalLimits, ExprValue, RustEmsAdapter,
    SimDataset, evaluate_expr, parse_csv_str, parse_raw_file, parse_touchstone_file,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::state::{CrossProbeFocus, CrossProbeHighlight};

/// Environment variable naming an explicit `rustlvs` executable (authoritative when set).
pub const RUSTLVS_ENV: &str = "RUSTLVS_BIN";
/// Highlight color for devices pushed to `RustLayout` (crimson).
pub const DEVICE_HIGHLIGHT_COLOR: &str = "#C62828";
/// Highlight color for nets pushed to `RustLayout` (Paper & Ink teal).
pub const NET_HIGHLIGHT_COLOR: &str = "#00897B";
/// Schema of the `RustEMS` current-density overlay consumed by `RustLayout`.
pub const RUSTLAYOUT_OVERLAY_SCHEMA: &str = "rustlayout.overlay.v1";

/// Upper bound on highlight boxes emitted for one focus payload (keeps `RustLayout` snappy).
const MAX_FOCUS_HIGHLIGHTS: usize = 256;
/// Half-thickness of a wire highlight box (`mgu`).
const WIRE_HALO_MGU: i64 = 1_500;
/// Half-size of a pin / label highlight box (`mgu`).
const POINT_HALO_MGU: i64 = 2_500;
/// Context margin around the focused region (`mgu`).
const FOCUS_MARGIN_MGU: i64 = 2 * GRID_STEP_MGU;
/// Hottest current-density tiles highlighted in an EM focus payload.
const EM_HOTSPOT_TILES: usize = 5;

/// Structured mismatch entry parsed from `RustLVS compare --format json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LvsMismatchItem {
    pub kind: String,
    #[serde(default)]
    pub device: Option<String>,
    #[serde(default)]
    pub net: Option<String>,
    pub message: String,
    /// Offending device pin reported by `RustLVS` (`G`, `D`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// Schematic instance the mismatch was back-annotated onto (exact `refdes` spelling).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schematic_refdes: Option<String>,
    /// Integer schematic coordinate of the crimson marker (`mgu`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<PointI64>,
}

/// Complete report from running `RustLVS` against a schematic CDL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LvsRunReport {
    pub matched: bool,
    pub pdk: String,
    pub top: String,
    pub cdl_path: PathBuf,
    pub mismatches: Vec<LvsMismatchItem>,
    pub raw_stdout: String,
    pub overlay: OverlayData,
}

/// Per-net extracted parasitic RC summary parsed from an IEEE 1481 SPEF file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpefNetParasitics {
    pub net_name: String,
    pub total_cap_f: f64,
    pub total_res_ohm: f64,
    pub cap_count: usize,
    pub res_count: usize,
}

/// Parsed IEEE 1481 SPEF parasitic dataset.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpefDataset {
    pub design: String,
    pub cap_unit_f: f64,
    pub res_unit_ohm: f64,
    pub nets: BTreeMap<String, SpefNetParasitics>,
}

impl SpefDataset {
    /// Case-insensitive net lookup.
    #[must_use]
    pub fn net(&self, name: &str) -> Option<&SpefNetParasitics> {
        self.nets.get(name).or_else(|| {
            self.nets
                .values()
                .find(|n| n.net_name.eq_ignore_ascii_case(name))
        })
    }
}

/// Result of [`trigger_ems_overlay_and_focus`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmsOverlayFocusReport {
    pub refdes: String,
    pub artifact: EmBlockArtifact,
    pub overlay_path: PathBuf,
    pub tiles: usize,
    pub unit: String,
    pub peak_value: Option<f64>,
    pub focus_path: PathBuf,
    pub focus: CrossProbeFocus,
}

// ---------------------------------------------------------------------------------------------
// Shared formatting & I/O helpers
// ---------------------------------------------------------------------------------------------

/// Three-significant-digit SI formatting (`42.5 fF`, `18.2 Ω`, `1.20 kΩ`).
#[must_use]
pub fn fmt_si(value: f64, unit: &str) -> String {
    if !value.is_finite() {
        return format!("{value} {unit}");
    }
    const PREFIXES: [(f64, &str); 11] = [
        (1e12, "T"),
        (1e9, "G"),
        (1e6, "M"),
        (1e3, "k"),
        (1.0, ""),
        (1e-3, "m"),
        (1e-6, "\u{b5}"),
        (1e-9, "n"),
        (1e-12, "p"),
        (1e-15, "f"),
        (1e-18, "a"),
    ];
    let a = value.abs();
    if a == 0.0 {
        return format!("0 {unit}");
    }
    let (scale, prefix) = PREFIXES
        .iter()
        .copied()
        .find(|(s, _)| a >= *s * 0.999_5)
        .unwrap_or((1e-18, "a"));
    let v = value / scale;
    let digits = if v.abs() >= 99.95 {
        0
    } else if v.abs() >= 9.995 {
        1
    } else {
        2
    };
    format!("{v:.digits$} {prefix}{unit}")
}

/// Parasitic badge text for one net (`Cpar=42.5 fF, Rpar=18.2 Ω`).
#[must_use]
pub fn spef_badge_text(net: &SpefNetParasitics) -> String {
    format!(
        "Cpar={}, Rpar={}",
        fmt_si(net.total_cap_f, "F"),
        fmt_si(net.total_res_ohm, "\u{3a9}")
    )
}

fn io_err(path: &Path, e: &std::io::Error) -> SchemError {
    SchemError::Io(format!("{}: {e}", path.display()))
}

/// Write `text` atomically (sibling temporary file + `rename`), creating parent directories.
pub fn write_text_atomic(path: &Path, text: &str) -> SchemResult<()> {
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
    let result = fs::write(&tmp, text)
        .map_err(|e| io_err(&tmp, &e))
        .and_then(|()| fs::rename(&tmp, path).map_err(|e| io_err(path, &e)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Atomically publish a `RustLayout --watch-focus` payload.
pub fn write_focus_file(path: &Path, focus: &CrossProbeFocus) -> SchemResult<()> {
    let mut json =
        serde_json::to_string_pretty(focus).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    json.push('\n');
    write_text_atomic(path, &json)
}

/// Keep `[A-Za-z0-9_]`, replace everything else with `_` (SPICE element / file stems).
fn sanitize_ident(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if out.is_empty() { "_".to_owned() } else { out }
}

fn rect_around(p: PointI64, half: i64) -> RectI64 {
    RectI64 {
        min_x: p.x.saturating_sub(half),
        min_y: p.y.saturating_sub(half),
        max_x: p.x.saturating_add(half),
        max_y: p.y.saturating_add(half),
    }
}

fn grow(r: RectI64, margin: i64) -> RectI64 {
    RectI64 {
        min_x: r.min_x.saturating_sub(margin),
        min_y: r.min_y.saturating_sub(margin),
        max_x: r.max_x.saturating_add(margin),
        max_y: r.max_y.saturating_add(margin),
    }
}

const fn rect_array(r: RectI64) -> [i64; 4] {
    [r.min_x, r.min_y, r.max_x, r.max_y]
}

fn midpoint(a: PointI64, b: PointI64) -> PointI64 {
    let mid = |u: i64, v: i64| (i128::from(u) + i128::from(v)).div_euclid(2) as i64;
    PointI64::new(mid(a.x, b.x), mid(a.y, b.y))
}

// ---------------------------------------------------------------------------------------------
// Schematic geometry resolution (devices & nets)
// ---------------------------------------------------------------------------------------------

/// Accumulated geometry of one schematic net.
#[derive(Debug, Clone, Default)]
struct NetSite {
    /// Preferred spelling: a label / port name when one exists (the `node_voltages` key).
    display: Option<String>,
    /// `true` when a label or port carries `display` (the renderer shows its badge).
    labeled: bool,
    /// Longest wire `(length, midpoint)`.
    best_wire: Option<(u128, PointI64)>,
    label_pos: Option<PointI64>,
    first_point: Option<PointI64>,
    bbox: Option<RectI64>,
    /// Highlight boxes (wire segments, pins, labels).
    boxes: Vec<RectI64>,
}

impl NetSite {
    fn add_box(&mut self, r: RectI64) {
        self.bbox = Some(self.bbox.map_or(r, |b| b.union(r)));
        if self.boxes.len() < MAX_FOCUS_HIGHLIGHTS {
            self.boxes.push(r);
        }
    }

    fn add_point(&mut self, p: PointI64) {
        self.first_point.get_or_insert(p);
        self.add_box(rect_around(p, POINT_HALO_MGU));
    }

    fn add_wire(&mut self, p0: PointI64, p1: PointI64) {
        let len = p0.manhattan_dist(p1);
        if self.best_wire.is_none_or(|(l, _)| len > l) {
            self.best_wire = Some((len, midpoint(p0, p1)));
        }
        self.first_point.get_or_insert(p0);
        self.add_box(grow(RectI64::from_corners(p0, p1), WIRE_HALO_MGU));
    }

    fn add_label(&mut self, p: PointI64, name: &str) {
        self.label_pos.get_or_insert(p);
        if !self.labeled {
            self.display = Some(name.to_owned());
            self.labeled = true;
        }
        self.add_point(p);
    }

    fn name_hint(&mut self, name: &str) {
        if self.display.is_none() && !name.trim().is_empty() {
            self.display = Some(name.to_owned());
        }
    }

    fn merge(&mut self, other: &Self) {
        if !self.labeled && other.labeled {
            self.display.clone_from(&other.display);
            self.labeled = true;
        } else if self.display.is_none() {
            self.display.clone_from(&other.display);
        }
        if let Some((len, mid)) = other.best_wire {
            if self.best_wire.is_none_or(|(l, _)| len > l) {
                self.best_wire = Some((len, mid));
            }
        }
        if self.label_pos.is_none() {
            self.label_pos = other.label_pos;
        }
        if self.first_point.is_none() {
            self.first_point = other.first_point;
        }
        for &b in &other.boxes {
            self.add_box(b);
        }
        if let Some(b) = other.bbox {
            self.bbox = Some(self.bbox.map_or(b, |s| s.union(b)));
        }
    }

    /// Integer anchor of the net: midpoint of its longest wire, else a label, else a pin.
    fn anchor(&self) -> Option<PointI64> {
        self.best_wire
            .map(|(_, m)| m)
            .or(self.label_pos)
            .or(self.first_point)
    }
}

/// Map every (lower-cased) net alias of `db` to its geometry.
fn net_sites(db: &SchematicDb, symbols: &SymbolLibrary) -> BTreeMap<String, NetSite> {
    let pins = resolve_sheet_pins(db, symbols)
        .map(|(p, _)| p)
        .unwrap_or_default();
    let pin_pos: BTreeMap<(&str, &str), PointI64> = pins
        .iter()
        .map(|p| ((p.refdes.as_str(), p.pin.as_str()), p.pos))
        .collect();
    let hints: BTreeMap<(&str, &str), &str> = db
        .instances
        .iter()
        .flat_map(|(_, inst)| {
            inst.pin_nets
                .iter()
                .map(move |(pin, net)| ((inst.refdes.as_str(), pin.as_str()), net.as_str()))
        })
        .collect();
    let wires: Vec<_> = db.wires.iter().map(|(_, w)| (w.p0, w.p1)).collect();
    let mut sites: BTreeMap<String, NetSite> = BTreeMap::new();
    let mut covered: BTreeSet<(String, String)> = BTreeSet::new();

    if let Ok(graph) = extract_connectivity(db, &pins) {
        for net in graph.nets.values() {
            let mut names: BTreeSet<String> = net
                .explicit_names
                .iter()
                .chain(&net.port_names)
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty())
                .collect();
            for p in &net.pins {
                if let Some(h) = hints.get(&(p.refdes.as_str(), p.pin.as_str())) {
                    names.insert((*h).to_owned());
                }
            }
            if names.is_empty() {
                names.insert(net.name.clone());
            }
            let mut site = NetSite::default();
            for &i in &net.wire_indices {
                if let Some(&(p0, p1)) = wires.get(i) {
                    site.add_wire(p0, p1);
                }
            }
            for (_, l) in db.labels.iter() {
                if names.iter().any(|n| n.eq_ignore_ascii_case(l.name.trim())) {
                    site.add_label(l.pos, l.name.trim());
                }
            }
            for (_, p) in db.ports.iter() {
                if names.iter().any(|n| n.eq_ignore_ascii_case(p.name.trim())) {
                    site.add_label(p.pos, p.name.trim());
                }
            }
            for p in &net.pins {
                if let Some(&pos) = pin_pos.get(&(p.refdes.as_str(), p.pin.as_str())) {
                    covered.insert((p.refdes.clone(), p.pin.clone()));
                    site.add_point(pos);
                }
            }
            for n in &names {
                site.name_hint(n);
            }
            for n in names {
                sites
                    .entry(n.to_ascii_lowercase())
                    .and_modify(|s| s.merge(&site))
                    .or_insert_with(|| site.clone());
            }
        }
    }
    // Semantic `pin_nets` hints of pins the geometric graph did not see (unresolved symbols).
    for (_, inst) in db.instances.iter() {
        for (pin, net) in &inst.pin_nets {
            let key = (inst.refdes.as_str(), pin.as_str());
            if net.trim().is_empty() || covered.contains(&(inst.refdes.clone(), pin.clone())) {
                continue;
            }
            let pos = pin_pos.get(&key).copied().unwrap_or(inst.origin);
            let site = sites.entry(net.trim().to_ascii_lowercase()).or_default();
            site.name_hint(net.trim());
            site.add_point(pos);
        }
    }
    // Labels / ports never seen through connectivity (e.g. dangling names).
    for (name, pos) in db
        .labels
        .iter()
        .map(|(_, l)| (l.name.trim(), l.pos))
        .chain(db.ports.iter().map(|(_, p)| (p.name.trim(), p.pos)))
    {
        if name.is_empty() {
            continue;
        }
        let site = sites.entry(name.to_ascii_lowercase()).or_default();
        if site.label_pos.is_none() {
            site.add_label(pos, name);
        }
    }
    sites
}

/// Resolve a (case-insensitive, possibly `RustLVS`-prefixed or hierarchical) device name.
fn find_instance<'a>(db: &'a SchematicDb, name: &str) -> Option<&'a InstanceRec> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let exact = |n: &str| {
        db.instances
            .iter()
            .map(|(_, i)| i)
            .find(|i| i.refdes.eq_ignore_ascii_case(n))
    };
    if let Some(i) = exact(name) {
        return Some(i);
    }
    // Hierarchical `x1/m2` / `x1.m2`: annotate the top-level instance.
    if let Some(head) = name.split(['/', '.', ':']).next().filter(|h| *h != name) {
        if let Some(i) = exact(head) {
            return Some(i);
        }
    }
    // SPICE element-letter prefix added by the netlister (`MM1` -> `M1`, `XC_L` -> `C_L`).
    let mut chars = name.chars();
    chars.next();
    let rest = chars.as_str();
    (!rest.is_empty()).then(|| exact(rest)).flatten()
}

fn device_bbox(db: &SchematicDb, symbols: &SymbolLibrary, inst: &InstanceRec) -> RectI64 {
    symbols
        .instance_body_bbox_world(db, inst)
        .ok()
        .flatten()
        .unwrap_or_else(|| rect_around(inst.origin, GRID_STEP_MGU))
}

/// Typical `RustLayout` layer specs (`layer/datatype`) that render devices and nets per PDK.
fn pdk_layers(pdk: Option<PdkKind>, device: bool, net: bool) -> Vec<String> {
    let Some(kind) = pdk else {
        return Vec::new();
    };
    let (dev, routing): (&[&str], &[&str]) = match kind {
        // Activ, GatPoly / Metal1, Metal2.
        PdkKind::IhpSg13g2 => (&["1/0", "5/0"], &["8/0", "10/0"]),
        // diff, poly / li1, met1, met2.
        PdkKind::Sky130A => (&["65/20", "66/20"], &["67/20", "68/20", "69/20"]),
        // COMP, Poly2 / Metal1, Metal2.
        PdkKind::Gf180mcuD => (&["22/0", "30/0"], &["34/0", "36/0"]),
    };
    let mut layers: Vec<String> = Vec::new();
    if device {
        layers.extend(dev.iter().map(|s| (*s).to_owned()));
    }
    if device || net {
        layers.extend(routing.iter().map(|s| (*s).to_owned()));
    }
    layers.dedup();
    layers
}

// ---------------------------------------------------------------------------------------------
// RustLayout focus
// ---------------------------------------------------------------------------------------------

/// Build a `RustLayout --watch-focus` payload targeting a schematic instance or net.
#[must_use]
pub fn focus_for_schematic_item(
    db: &SchematicDb,
    refdes: Option<&str>,
    net: Option<&str>,
) -> CrossProbeFocus {
    focus_for_schematic_item_with(db, &SymbolLibrary::builtin(), refdes, net)
}

/// [`focus_for_schematic_item`] with an explicit symbol library (no rebuild per click).
#[must_use]
pub fn focus_for_schematic_item_with(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    refdes: Option<&str>,
    net: Option<&str>,
) -> CrossProbeFocus {
    let mut highlights = Vec::new();
    let mut parts = Vec::new();
    let mut missing = Vec::new();
    let refdes = refdes.map(str::trim).filter(|r| !r.is_empty());
    let net = net.map(str::trim).filter(|n| !n.is_empty());
    if let Some(r) = refdes {
        match find_instance(db, r) {
            Some(inst) => {
                highlights.push(CrossProbeHighlight {
                    bbox_dbu: rect_array(device_bbox(db, symbols, inst)),
                    label: format!("DEV: {}", inst.refdes),
                    color: Some(DEVICE_HIGHLIGHT_COLOR.to_owned()),
                });
                let model = inst.symbol.rsplit(':').next().unwrap_or(&inst.symbol);
                parts.push(format!("device {} ({model})", inst.refdes));
            }
            None => missing.push(format!("device `{r}`")),
        }
    }
    if let Some(n) = net {
        let sites = net_sites(db, symbols);
        match sites.get(&n.to_ascii_lowercase()) {
            Some(site) if !site.boxes.is_empty() => {
                let name = site.display.clone().unwrap_or_else(|| n.to_owned());
                let label = format!("NET: {name}");
                highlights.extend(site.boxes.iter().map(|b| CrossProbeHighlight {
                    bbox_dbu: rect_array(*b),
                    label: label.clone(),
                    color: Some(NET_HIGHLIGHT_COLOR.to_owned()),
                }));
                parts.push(format!("net {name}"));
            }
            _ => missing.push(format!("net `{n}`")),
        }
    }
    highlights.truncate(MAX_FOCUS_HIGHLIGHTS);
    let bbox = highlights
        .iter()
        .map(|h| {
            let [x0, y0, x1, y1] = h.bbox_dbu;
            RectI64::from_corners(PointI64::new(x0, y0), PointI64::new(x1, y1))
        })
        .reduce(RectI64::union)
        .map(|r| rect_array(grow(r, FOCUS_MARGIN_MGU)));
    let mut message = if parts.is_empty() {
        format!("RustSchem `{}`: nothing to focus", db.name)
    } else {
        format!("RustSchem `{}` cross-probe: {}", db.name, parts.join(" + "))
    };
    if !missing.is_empty() {
        let _ = write!(message, " ({} not found)", missing.join(", "));
    }
    let has_device = highlights.iter().any(|h| h.label.starts_with("DEV:"));
    let has_net = highlights.iter().any(|h| h.label.starts_with("NET:"));
    CrossProbeFocus {
        bbox_dbu: bbox,
        layers: if bbox.is_some() {
            pdk_layers(sheet_pdk(db), has_device, has_net)
        } else {
            Vec::new()
        },
        highlights,
        message: Some(message),
    }
}

// ---------------------------------------------------------------------------------------------
// RustLVS
// ---------------------------------------------------------------------------------------------

/// PDK of a sheet: its `pdk` field, else the first PDK-scoped symbol library (`ihp:`,
/// `sky130:`, `gf180:`); `None` for technology-independent sheets.
#[must_use]
pub fn sheet_pdk(db: &SchematicDb) -> Option<PdkKind> {
    if let Some(pdk) = db.pdk.as_deref().and_then(|p| PdkKind::parse(p).ok()) {
        return Some(pdk);
    }
    db.instances.iter().find_map(|(_, inst)| {
        let lib = inst.symbol.split(':').next()?.to_ascii_lowercase();
        if lib.starts_with("sky130") {
            Some(PdkKind::Sky130A)
        } else if lib.starts_with("gf180") {
            Some(PdkKind::Gf180mcuD)
        } else if lib.starts_with("ihp") || lib.starts_with("sg13") {
            Some(PdkKind::IhpSg13g2)
        } else {
            None
        }
    })
}

/// PDK used for LVS: [`sheet_pdk`], else IHP SG13G2.
#[must_use]
pub fn infer_sheet_pdk(db: &SchematicDb) -> PdkKind {
    sheet_pdk(db).unwrap_or(PdkKind::IhpSg13g2)
}

/// Locate the real `rustlvs` binary: `$RUSTLVS_BIN` (authoritative when set), else
/// `.work/target/RustLVS/release/rustlvs` in an ancestor of the current directory or of this
/// executable, else `$PATH`.
pub fn discover_rustlvs() -> SchemResult<PathBuf> {
    let exe_name = format!("rustlvs{}", env::consts::EXE_SUFFIX);
    if let Some(v) = env::var_os(RUSTLVS_ENV).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(v);
        return if p.is_file() {
            Ok(p)
        } else {
            Err(SchemError::SimUnavailable(format!(
                "rustlvs (${RUSTLVS_ENV} does not name a file)"
            )))
        };
    }
    let rel = Path::new(".work")
        .join("target")
        .join("RustLVS")
        .join("release")
        .join(&exe_name);
    let bases = [
        env::current_dir().ok(),
        env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf)),
    ];
    for base in bases.iter().flatten() {
        for ancestor in base.ancestors() {
            let candidate = ancestor.join(&rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(SchemError::SimUnavailable("rustlvs".to_owned()))
}

#[derive(Debug, Deserialize)]
struct RawLvsError {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct RawLvsProperty {
    name: String,
    #[serde(default)]
    expected: Option<f64>,
    #[serde(default)]
    actual: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawLvsMismatch {
    kind: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    layout_device: Option<String>,
    #[serde(default)]
    schematic_device: Option<String>,
    #[serde(default)]
    layout_net: Option<String>,
    #[serde(default)]
    schematic_net: Option<String>,
    #[serde(default)]
    schematic_path: Vec<String>,
    #[serde(default)]
    pin: Option<String>,
    #[serde(default)]
    properties: Vec<RawLvsProperty>,
}

#[derive(Debug, Deserialize)]
struct RawLvsReport {
    #[serde(default)]
    verdict: String,
    #[serde(default)]
    mismatches: Vec<RawLvsMismatch>,
    #[serde(default)]
    error: Option<RawLvsError>,
}

/// `true` for mismatch kinds that concern a net (marker at the net anchor as well).
fn is_net_kind(kind: &str) -> bool {
    kind.contains("Net") || matches!(kind, "PinSwap" | "PortMismatch")
}

fn device_badge(m: &RawLvsMismatch) -> String {
    let props: Vec<String> = m
        .properties
        .iter()
        .map(|p| {
            let v = |x: Option<f64>| {
                x.map_or_else(|| "-".to_owned(), |x| fmt_si(x, "").replace(' ', ""))
            };
            format!("{} {} \u{2260} {}", p.name, v(p.expected), v(p.actual))
        })
        .collect();
    let mut text = format!("LVS {}", m.kind);
    if let Some(pin) = &m.pin {
        let _ = write!(text, " ({pin})");
    }
    if !props.is_empty() {
        let _ = write!(text, ": {}", props.join(", "));
    }
    text
}

/// Back-annotate parsed `RustLVS` mismatches onto `db`'s integer coordinates.
fn back_annotate(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    raw: &[RawLvsMismatch],
) -> (Vec<LvsMismatchItem>, OverlayData) {
    let sites = net_sites(db, symbols);
    let mut overlay = OverlayData::default();
    let mut seen: BTreeSet<(i64, i64, String)> = BTreeSet::new();
    let mut push_marker = |overlay: &mut OverlayData, pos: PointI64, code: &str| {
        if seen.insert((pos.x, pos.y, code.to_owned())) {
            overlay.erc_markers.push(ErcOverlayMarker {
                pos,
                code: code.to_owned(),
                is_error: true,
            });
        }
    };
    let mut items = Vec::with_capacity(raw.len());
    for m in raw {
        let code = format!("LVS_{}", m.kind);
        let device_name = m
            .schematic_device
            .clone()
            .or_else(|| m.layout_device.clone());
        let net_name = m.schematic_net.clone().or_else(|| m.layout_net.clone());
        let inst = device_name
            .as_deref()
            .and_then(|d| find_instance(db, d))
            .or_else(|| {
                m.schematic_path
                    .first()
                    .and_then(|head| find_instance(db, head))
            });
        let mut location = None;
        if let Some(inst) = inst {
            location = Some(inst.origin);
            push_marker(&mut overlay, inst.origin, &code);
            let text = device_badge(m);
            overlay
                .device_ops
                .entry(inst.refdes.clone())
                .and_modify(|b| {
                    if !b.summary.contains(&text) {
                        b.summary.push_str("; ");
                        b.summary.push_str(&text);
                    }
                })
                .or_insert(DeviceOpBadge {
                    summary: text,
                    warning: true,
                });
        }
        if inst.is_none() || is_net_kind(&m.kind) {
            if let Some(site) = net_name
                .as_deref()
                .and_then(|n| sites.get(&n.trim().to_ascii_lowercase()))
            {
                if let Some(anchor) = site.anchor() {
                    location.get_or_insert(anchor);
                    push_marker(&mut overlay, anchor, &code);
                    let key = site
                        .display
                        .clone()
                        .or_else(|| net_name.clone())
                        .unwrap_or_default();
                    let text = format!("LVS {}", m.kind);
                    overlay
                        .node_voltages
                        .entry(key)
                        .and_modify(|t| {
                            if !t.contains(&text) {
                                t.push_str("; ");
                                t.push_str(&text);
                            }
                        })
                        .or_insert(text);
                }
            }
        }
        items.push(LvsMismatchItem {
            kind: m.kind.clone(),
            device: device_name,
            net: net_name,
            message: m.message.clone(),
            pin: m.pin.clone(),
            schematic_refdes: inst.map(|i| i.refdes.clone()),
            location,
        });
    }
    (items, overlay)
}

fn tail(text: &str, max: usize) -> &str {
    let t = text.trim();
    match t.char_indices().rev().nth(max) {
        Some((i, _)) => &t[i..],
        None => t,
    }
}

/// Run real `rustlvs compare` on `db`'s CDL netlist vs `layout_spice` and back-annotate
/// any mismatches as crimson red markers in [`OverlayData`].
///
/// # Errors
/// `SimUnavailable` when no `rustlvs` binary is found, `NotFound` / `InvalidOp` for invalid
/// input (missing layout netlist, bad top cell, `rustlvs` input errors), and I/O errors.
pub fn run_rustlvs_and_back_annotate(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    layout_spice: &Path,
    pdk: PdkKind,
    top: Option<&str>,
    work_dir: &Path,
) -> SchemResult<LvsRunReport> {
    if !layout_spice.is_file() {
        return Err(SchemError::NotFound {
            kind: "layout_netlist",
            name: layout_spice.display().to_string(),
        });
    }
    let top = top
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(db.name.as_str())
        .to_owned();
    if top.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(SchemError::InvalidOp(format!(
            "LVS top cell `{top}` must not contain whitespace"
        )));
    }
    let opts = NetlistOptions {
        dialect: NetlistDialect::Cdl,
        pdk_override: Some(pdk),
        include_analyses: false,
        ..NetlistOptions::default()
    };
    let cdl = generate_netlist(db, symbols, &opts)?;
    let cdl_path = work_dir.join(format!("{}.cdl", sanitize_ident(&top)));
    write_text_atomic(&cdl_path, &cdl.text)?;
    let exe = discover_rustlvs()?;
    let output = Command::new(&exe)
        .arg("compare")
        .arg("--layout")
        .arg(layout_spice)
        .arg("--schematic")
        .arg(&cdl_path)
        .args(["--pdk", pdk.canonical_name(), "--top", &top])
        .args(["--format", "json"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| SchemError::Io(format!("failed to launch rustlvs: {e}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = output.status.code();
    let parsed = serde_json::from_str::<RawLvsReport>(stdout.trim());
    let raw = match (code, parsed) {
        (Some(0 | 1), Ok(raw)) if raw.error.is_none() => raw,
        (_, Ok(RawLvsReport { error: Some(e), .. })) => {
            return Err(SchemError::InvalidOp(format!(
                "rustlvs {}: {}",
                e.code, e.message
            )));
        }
        (_, parsed) => {
            let detail = parsed.err().map(|e| e.to_string()).unwrap_or_default();
            return Err(SchemError::InvalidOp(format!(
                "rustlvs exited with {}: {} {}",
                code.map_or_else(|| "a signal".to_owned(), |c| format!("code {c}")),
                tail(&stderr, 400),
                detail
            )));
        }
    };
    let (mismatches, overlay) = back_annotate(db, symbols, &raw.mismatches);
    let matched = code == Some(0) && raw.verdict == "pass" && mismatches.is_empty();
    Ok(LvsRunReport {
        matched,
        pdk: pdk.canonical_name().to_owned(),
        top,
        cdl_path,
        mismatches,
        raw_stdout: stdout,
        overlay,
    })
}

// ---------------------------------------------------------------------------------------------
// IEEE 1481 SPEF
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpefSection {
    Header,
    NameMap,
    Skip,
    Conn,
    Cap,
    Res,
    NetOther,
}

#[derive(Debug)]
struct OpenNet {
    name: String,
    declared_total: f64,
    cap_sum: f64,
    res_sum: f64,
    cap_count: usize,
    res_count: usize,
    line: usize,
}

fn spef_err(line: usize, msg: impl std::fmt::Display) -> SchemError {
    SchemError::InvalidOp(format!("SPEF line {line}: {msg}"))
}

/// Parse a SPEF numeric value (`1.5`, `2e-3`, or a `min:typ:max` triplet -> `typ`).
fn spef_value(tok: &str, line: usize) -> SchemResult<f64> {
    let parts: Vec<&str> = tok.split(':').collect();
    let pick = match parts.len() {
        1 => parts[0],
        3 => parts[1],
        _ => return Err(spef_err(line, format!("invalid value `{tok}`"))),
    };
    pick.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| spef_err(line, format!("invalid value `{tok}`")))
}

fn spef_unit(num: &str, unit: &str, line: usize, caps: bool) -> SchemResult<f64> {
    let n = spef_value(num, line)?;
    let scale = match (caps, unit.to_ascii_uppercase().as_str()) {
        (true, "F") => 1.0,
        (true, "MF") => 1e-3,
        (true, "UF") => 1e-6,
        (true, "NF") => 1e-9,
        (true, "PF") => 1e-12,
        (true, "FF") => 1e-15,
        (false, "OHM") => 1.0,
        (false, "KOHM") => 1e3,
        (false, "MOHM") => 1e6,
        (_, other) => {
            return Err(spef_err(
                line,
                format!(
                    "unsupported {} unit `{other}`",
                    if caps { "*C_UNIT" } else { "*R_UNIT" }
                ),
            ));
        }
    };
    let v = n * scale;
    if v > 0.0 {
        Ok(v)
    } else {
        Err(spef_err(line, "unit multiplier must be positive"))
    }
}

/// Remove SPEF escapes (`a\/b` -> `a/b`).
fn spef_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Decode a SPEF net / instance token through the `*NAME_MAP`.
fn spef_name(tok: &str, map: &BTreeMap<u64, String>, line: usize) -> SchemResult<String> {
    if let Some(idx) = tok.strip_prefix('*') {
        let idx: u64 = idx
            .parse()
            .map_err(|_| spef_err(line, format!("invalid name reference `{tok}`")))?;
        return map
            .get(&idx)
            .cloned()
            .ok_or_else(|| spef_err(line, format!("`{tok}` is not in *NAME_MAP")));
    }
    Ok(spef_unescape(tok))
}

fn strip_quotes(s: &str) -> String {
    s.trim().trim_matches('"').to_owned()
}

/// Parse an IEEE 1481 SPEF string (`*CAP`, `*RES`, `*D_NET`) into [`SpefDataset`].
///
/// Supports `*DESIGN`, `*C_UNIT` / `*R_UNIT`, `*NAME_MAP` aliases, `*D_NET` / `*R_NET` blocks
/// with `*CONN`, grounded and coupling `*CAP` entries, `*RES` entries, `min:typ:max` triplets,
/// escaped names, and `//` comments. Per-net totals are exact sums of the listed elements
/// (the declared `*D_NET` total is used only when a net lists no `*CAP` entries).
///
/// # Errors
/// Returns `InvalidOp` with the offending line number for malformed input.
pub fn parse_spef_str(spef: &str) -> SchemResult<SpefDataset> {
    let mut ds = SpefDataset {
        design: String::new(),
        cap_unit_f: 1e-12,
        res_unit_ohm: 1.0,
        nets: BTreeMap::new(),
    };
    let mut name_map: BTreeMap<u64, String> = BTreeMap::new();
    let mut section = SpefSection::Header;
    let mut open: Option<OpenNet> = None;
    let mut saw_header = false;
    let mut finished: Vec<OpenNet> = Vec::new();

    for (idx, raw_line) in spef.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.split("//").next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let toks: Vec<&str> = line.split_whitespace().collect();
        let head = toks[0];
        let is_keyword = head.starts_with('*')
            && head[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic());
        if !is_keyword {
            match section {
                SpefSection::NameMap => {
                    let (Some(idx), Some(name)) = (head.strip_prefix('*'), toks.get(1)) else {
                        return Err(spef_err(line_no, "malformed *NAME_MAP entry"));
                    };
                    let idx: u64 = idx
                        .parse()
                        .map_err(|_| spef_err(line_no, "malformed *NAME_MAP index"))?;
                    name_map.insert(idx, spef_unescape(name));
                }
                SpefSection::Cap => {
                    let net = open
                        .as_mut()
                        .ok_or_else(|| spef_err(line_no, "*CAP entry outside *D_NET"))?;
                    let body: Vec<&str> = toks[1..]
                        .iter()
                        .copied()
                        .take_while(|t| !t.starts_with("*SC"))
                        .collect();
                    let value = match body.len() {
                        2 | 3 => spef_value(body[body.len() - 1], line_no)?,
                        _ => return Err(spef_err(line_no, "malformed *CAP entry")),
                    };
                    net.cap_sum += value;
                    net.cap_count += 1;
                }
                SpefSection::Res => {
                    let net = open
                        .as_mut()
                        .ok_or_else(|| spef_err(line_no, "*RES entry outside *D_NET"))?;
                    if toks.len() < 4 {
                        return Err(spef_err(line_no, "malformed *RES entry"));
                    }
                    net.res_sum += spef_value(toks[3], line_no)?;
                    net.res_count += 1;
                }
                SpefSection::Conn
                | SpefSection::NetOther
                | SpefSection::Skip
                | SpefSection::Header => {}
            }
            continue;
        }
        let kw = head.to_ascii_uppercase();
        match kw.as_str() {
            "*SPEF" => saw_header = true,
            "*DESIGN" => {
                ds.design = strip_quotes(line[head.len()..].trim());
                section = SpefSection::Header;
            }
            "*C_UNIT" | "*R_UNIT" => {
                let (Some(n), Some(u)) = (toks.get(1), toks.get(2)) else {
                    return Err(spef_err(line_no, format!("malformed {kw}")));
                };
                let caps = kw == "*C_UNIT";
                let v = spef_unit(n, u, line_no, caps)?;
                if caps {
                    ds.cap_unit_f = v;
                } else {
                    ds.res_unit_ohm = v;
                }
                section = SpefSection::Header;
            }
            "*NAME_MAP" => section = SpefSection::NameMap,
            "*D_NET" | "*R_NET" => {
                if let Some(prev) = &open {
                    return Err(spef_err(
                        line_no,
                        format!("*D_NET opened before *END of net from line {}", prev.line),
                    ));
                }
                let (Some(n), Some(total)) = (toks.get(1), toks.get(2)) else {
                    return Err(spef_err(line_no, format!("malformed {kw}")));
                };
                open = Some(OpenNet {
                    name: spef_name(n, &name_map, line_no)?,
                    declared_total: spef_value(total, line_no)?,
                    cap_sum: 0.0,
                    res_sum: 0.0,
                    cap_count: 0,
                    res_count: 0,
                    line: line_no,
                });
                section = SpefSection::NetOther;
            }
            "*CONN" => section = SpefSection::Conn,
            "*CAP" => section = SpefSection::Cap,
            "*RES" => section = SpefSection::Res,
            "*END" => {
                let net = open
                    .take()
                    .ok_or_else(|| spef_err(line_no, "*END without *D_NET"))?;
                finished.push(net);
                section = SpefSection::Skip;
            }
            // Connection entries and other per-net records.
            "*P" | "*I" | "*N" | "*D" | "*C" | "*L" | "*S" => {
                if open.is_none() {
                    return Err(spef_err(line_no, format!("{kw} outside *D_NET")));
                }
            }
            _ => {
                section = if open.is_some() {
                    SpefSection::NetOther
                } else {
                    SpefSection::Skip
                };
            }
        }
    }
    if let Some(net) = open {
        return Err(spef_err(
            net.line,
            format!("unterminated *D_NET `{}` (missing *END)", net.name),
        ));
    }
    if !saw_header && finished.is_empty() {
        return Err(SchemError::InvalidOp(
            "not an IEEE 1481 SPEF document (no *SPEF header or *D_NET)".to_owned(),
        ));
    }
    for net in finished {
        let caps = if net.cap_count > 0 {
            net.cap_sum
        } else {
            net.declared_total
        };
        let entry = ds
            .nets
            .entry(net.name.clone())
            .or_insert_with(|| SpefNetParasitics {
                net_name: net.name.clone(),
                total_cap_f: 0.0,
                total_res_ohm: 0.0,
                cap_count: 0,
                res_count: 0,
            });
        entry.total_cap_f += caps * ds.cap_unit_f;
        entry.total_res_ohm += net.res_sum * ds.res_unit_ohm;
        entry.cap_count += net.cap_count;
        entry.res_count += net.res_count;
    }
    Ok(ds)
}

/// Build schematic `OverlayData` annotating nets with extracted `$C_{\text{par}}$` / `$R_{\text{par}}$`.
#[must_use]
pub fn build_spef_overlay(db: &SchematicDb, spef: &SpefDataset) -> OverlayData {
    build_spef_overlay_with(db, &SymbolLibrary::builtin(), spef)
}

/// [`build_spef_overlay`] with an explicit symbol library.
#[must_use]
pub fn build_spef_overlay_with(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    spef: &SpefDataset,
) -> OverlayData {
    let sites = net_sites(db, symbols);
    let mut overlay = OverlayData::default();
    for net in spef.nets.values() {
        let Some(site) = sites.get(&net.net_name.trim().to_ascii_lowercase()) else {
            continue;
        };
        let text = spef_badge_text(net);
        let key = site.display.clone().unwrap_or_else(|| net.net_name.clone());
        if let Some(anchor) = site.anchor() {
            overlay.erc_markers.push(ErcOverlayMarker {
                pos: anchor,
                code: if site.labeled {
                    format!("SPEF {key}")
                } else {
                    format!("{key}: {text}")
                },
                is_error: false,
            });
        }
        overlay.node_voltages.insert(key, text);
    }
    overlay
}

/// Generate a SPICE parasitic RC network snippet for post-layout simulation comparison.
///
/// Each net's extracted capacitance (grounded + coupling, conservatively lumped to ground) is
/// attached as `C_par_<net> <net> 0 <C>`; the lumped series wire resistance `R_par_<net>` is
/// recorded as a comment because inserting it requires splitting the net between its driver and
/// load pins.
#[must_use]
pub fn build_post_layout_rc_snippet(spef: &SpefDataset) -> String {
    let mut out = String::new();
    let design = if spef.design.is_empty() {
        "<unnamed>"
    } else {
        spef.design.as_str()
    };
    let _ = writeln!(
        out,
        "* RustSchem post-layout parasitic RC snippet (IEEE 1481 SPEF design `{design}`)"
    );
    let _ = writeln!(
        out,
        "* Append to the pre-layout deck before `.end` for a pre- vs post-layout comparison."
    );
    for net in spef.nets.values() {
        let elem = sanitize_ident(&net.net_name);
        let node = if net.net_name.chars().any(char::is_whitespace) {
            elem.clone()
        } else {
            net.net_name.clone()
        };
        let _ = writeln!(
            out,
            "* net {}: Cpar = {:.6e} F ({} caps), Rpar = {:.6e} Ohm ({} res)",
            net.net_name, net.total_cap_f, net.cap_count, net.total_res_ohm, net.res_count
        );
        if net.total_cap_f > 0.0 {
            let _ = writeln!(out, "C_par_{elem} {node} 0 {:.9e}", net.total_cap_f);
        }
        if net.total_res_ohm > 0.0 {
            let _ = writeln!(
                out,
                "* R_par_{elem} {node} {node}_load {:.9e}  (series lumped wire resistance)",
                net.total_res_ohm
            );
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// RustEMS current-density overlay -> RustLayout focus
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EmOverlayTile {
    bbox_dbu: [i64; 4],
    value: f64,
}

#[derive(Debug, Deserialize)]
struct EmOverlayHeatmap {
    #[serde(default)]
    unit: String,
    #[serde(default)]
    tiles: Vec<EmOverlayTile>,
}

#[derive(Debug, Deserialize)]
struct EmOverlayMarker {
    bbox_dbu: [i64; 4],
    #[serde(default)]
    severity: String,
    #[serde(default)]
    label: String,
}

#[derive(Debug, Deserialize)]
struct EmOverlayDoc {
    schema: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    heatmap: Option<EmOverlayHeatmap>,
    #[serde(default)]
    markers: Vec<EmOverlayMarker>,
}

fn rect_of(b: [i64; 4]) -> RectI64 {
    RectI64::from_corners(PointI64::new(b[0], b[1]), PointI64::new(b[2], b[3]))
}

/// Extract a `rustlayout.overlay.v1` current-density heatmap of EM block `refdes` through
/// `RustEmsAdapter::extract_block(.., need_overlay = true)` (SHA-256 cached) and publish a
/// matching `RustLayout --watch-focus` payload at `focus_path`.
///
/// # Errors
/// `NotFound` for an unknown / non-EM instance, `SimUnavailable` without `rustems`, solver or
/// I/O failures, and `InvalidJson` for a malformed overlay document.
pub fn trigger_ems_overlay_and_focus(
    db: &SchematicDb,
    refdes: &str,
    cache_cfg: EmCacheConfig,
    focus_path: &Path,
) -> SchemResult<EmsOverlayFocusReport> {
    let inst = find_instance(db, refdes).ok_or_else(|| SchemError::NotFound {
        kind: "instance",
        name: refdes.to_owned(),
    })?;
    let spec = inst.em_block.as_ref().ok_or_else(|| SchemError::NotFound {
        kind: "em_block",
        name: inst.refdes.clone(),
    })?;
    let adapter = RustEmsAdapter::discover(cache_cfg)?;
    let artifact = adapter.extract_block(&inst.refdes, spec, false, true)?;
    let overlay_path = artifact.overlay_path.clone().ok_or_else(|| {
        SchemError::SimFailed(format!("rustems produced no overlay for `{}`", inst.refdes))
    })?;
    let text = fs::read_to_string(&overlay_path).map_err(|e| io_err(&overlay_path, &e))?;
    let doc: EmOverlayDoc = serde_json::from_str(&text)
        .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", overlay_path.display())))?;
    if doc.schema != RUSTLAYOUT_OVERLAY_SCHEMA {
        return Err(SchemError::UnsupportedSchema {
            expected: RUSTLAYOUT_OVERLAY_SCHEMA.to_owned(),
            found: doc.schema,
        });
    }
    let (unit, mut tiles) = doc.heatmap.map(|h| (h.unit, h.tiles)).unwrap_or_default();
    tiles.retain(|t| t.value.is_finite());
    let peak_value = tiles.iter().map(|t| t.value).reduce(f64::max);
    let bbox = tiles
        .iter()
        .map(|t| rect_of(t.bbox_dbu))
        .chain(doc.markers.iter().map(|m| rect_of(m.bbox_dbu)))
        .reduce(RectI64::union);
    let mut highlights: Vec<CrossProbeHighlight> = doc
        .markers
        .iter()
        .map(|m| CrossProbeHighlight {
            bbox_dbu: rect_array(rect_of(m.bbox_dbu)),
            label: if m.label.is_empty() {
                "EM hotspot".to_owned()
            } else {
                m.label.clone()
            },
            color: Some(
                match m.severity.to_ascii_lowercase().as_str() {
                    "error" | "critical" => DEVICE_HIGHLIGHT_COLOR,
                    "warning" | "warn" => "#F9A825",
                    _ => "#1565C0",
                }
                .to_owned(),
            ),
        })
        .collect();
    let mut hottest: Vec<&EmOverlayTile> = tiles.iter().collect();
    hottest.sort_by(|a, b| b.value.total_cmp(&a.value));
    highlights.extend(
        hottest
            .iter()
            .take(EM_HOTSPOT_TILES)
            .map(|t| CrossProbeHighlight {
                bbox_dbu: rect_array(rect_of(t.bbox_dbu)),
                label: format!("J={:.3e} {unit}", t.value),
                color: Some(DEVICE_HIGHLIGHT_COLOR.to_owned()),
            }),
    );
    highlights.truncate(MAX_FOCUS_HIGHLIGHTS);
    let title = if doc.title.is_empty() {
        format!("RustEMS {}", inst.refdes)
    } else {
        doc.title
    };
    let focus = CrossProbeFocus {
        bbox_dbu: bbox.map(rect_array),
        layers: Vec::new(),
        highlights,
        message: Some(match peak_value {
            Some(p) => format!(
                "{title}: peak current density {p:.3e} {unit} over {} tiles",
                tiles.len()
            ),
            None => format!("{title}: no current-density tiles"),
        }),
    };
    write_focus_file(focus_path, &focus)?;
    Ok(EmsOverlayFocusReport {
        refdes: inst.refdes.clone(),
        artifact,
        overlay_path,
        tiles: tiles.len(),
        unit,
        peak_value,
        focus_path: focus_path.to_path_buf(),
        focus,
    })
}

// ---------------------------------------------------------------------------------------------
// Dataset -> PlotSpec (shared, egui-free: the Plot dock and `rustschem plot`)
// ---------------------------------------------------------------------------------------------

/// Traces longer than this carry a pre-decimated min-max envelope ([`PlotMipMap`]).
pub const ENVELOPE_THRESHOLD: usize = 20_000;
/// Upper bound on simultaneously plotted traces.
pub const MAX_PLOT_TRACES: usize = 16;
/// Upper bound on uniformly resampled FFT records.
const FFT_MAX_POINTS: usize = 1 << 16;
/// Resampled points per unit interval for eye folding.
const EYE_SAMPLES_PER_UI: f64 = 64.0;
/// Upper bound on resampled eye samples.
const EYE_MAX_POINTS: usize = 1 << 20;

/// Inputs of the shared dataset -> [`PlotSpec`] builder.
#[derive(Debug, Clone, PartialEq)]
pub struct PlotRequest {
    pub kind: PlotKind,
    /// `rustschem-expr` formulas; empty selects [`default_expressions`].
    pub expressions: Vec<String>,
    /// Dataset plot block; `None` selects [`select_plot_index`] for `kind`.
    pub plot: Option<usize>,
    pub width_px: u32,
    pub height_px: u32,
    /// Figure title; `None` derives `"<Kind>: <plot name>"`.
    pub title: Option<String>,
    /// Dual cursors `(x1, x2)` (Waveform / Sweep), clamped to the common data range.
    pub cursors: Option<(f64, f64)>,
    /// Eye unit interval (s); `None` estimates it from mid-level crossings.
    pub eye_ui_s: Option<f64>,
    pub hist_bins: usize,
    pub hist_spec_low: Option<f64>,
    pub hist_spec_high: Option<f64>,
    pub smith_show_admittance: bool,
}

impl Default for PlotRequest {
    fn default() -> Self {
        Self {
            kind: PlotKind::Waveform,
            expressions: Vec::new(),
            plot: None,
            width_px: 1200,
            height_px: 720,
            title: None,
            cursors: None,
            eye_ui_s: None,
            hist_bins: 24,
            hist_spec_low: None,
            hist_spec_high: None,
            smith_show_admittance: true,
        }
    }
}

/// Result of [`build_plot_spec_from_dataset`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlotBuild {
    pub spec: PlotSpec,
    /// Per-formula evaluation errors (`"<expr>: <reason>"`); failed traces are skipped.
    pub errors: Vec<String>,
    /// Dataset plot block the formulas were evaluated against.
    pub plot_index: Option<usize>,
    /// Formulas actually evaluated (defaults included).
    pub expressions: Vec<String>,
}

/// Evaluate `req.expressions` on `dataset` and assemble a render-ready [`PlotSpec`]: AC /
/// Touchstone data become complex series for Bode / Smith, everything else real series (`|z|`
/// of complex vectors); FFT and eye data are uniformly resampled, long traces gain a
/// [`PlotMipMap`] min-max envelope, and cursors are clamped to the data.
#[must_use]
pub fn build_plot_spec_from_dataset(dataset: Option<&SimDataset>, req: &PlotRequest) -> PlotBuild {
    let kind = req.kind;
    let mut spec = PlotSpec {
        kind,
        title: format!("RustSchem {}", kind_label(kind)),
        width_px: req.width_px.max(64),
        height_px: req.height_px.max(64),
        smith_show_admittance: req.smith_show_admittance,
        hist_bins: req.hist_bins.clamp(2, 4_096),
        hist_spec_low: req.hist_spec_low,
        hist_spec_high: req.hist_spec_high,
        ..PlotSpec::default()
    };
    let Some(ds) = dataset else {
        return PlotBuild {
            spec,
            errors: Vec::new(),
            plot_index: None,
            expressions: Vec::new(),
        };
    };
    let plot_idx = req
        .plot
        .filter(|i| *i < ds.plots.len())
        .or_else(|| select_plot_index(ds, kind));
    let exprs = if req.expressions.is_empty() {
        default_expressions(ds, plot_idx, kind)
    } else {
        req.expressions.clone()
    };
    let mut ctx = ExprContext::from_dataset(ds.clone());
    ctx.active_plot = plot_idx.unwrap_or(0);
    let plot = plot_idx.and_then(|i| ds.plots.get(i));
    let x_name = plot.and_then(|p| p.x_name.clone());
    let freq_axis = x_name
        .as_deref()
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("freq"))
        || (plot.is_none() && ds.touchstone.is_some());
    spec.x_label = match (&x_name, freq_axis) {
        (_, true) => "Frequency".to_owned(),
        (Some(n), false) => capitalize(n),
        (None, false) => "x".to_owned(),
    };
    if let Some(p) = plot {
        spec.title = format!("{}: {}", kind_label(kind), p.plot_name);
    } else if ds.touchstone.is_some() {
        spec.title = format!("{}: Touchstone network", kind_label(kind));
    }
    if let Some(t) = &req.title {
        spec.title.clone_from(t);
    }
    spec.z0_ohm = if ctx.z0_ohm > 0.0 { ctx.z0_ohm } else { 50.0 };
    let limits = ExprEvalLimits::default();
    let mut errors = Vec::new();
    for expr in exprs.iter().take(MAX_PLOT_TRACES) {
        let value = match evaluate_with_fallback(expr, &ctx, &limits) {
            Ok(v) => v,
            Err(e) => {
                errors.push(format!("{expr}: {e}"));
                continue;
            }
        };
        if matches!(kind, PlotKind::Bode | PlotKind::Smith) {
            match to_complex_series(expr, value) {
                Some(c) => spec.complex_series.push(c),
                None => errors.push(format!("{expr}: scalar result cannot be plotted")),
            }
        } else {
            match to_real_series(expr, value) {
                Some(r) => spec.real_series.push(r),
                None => errors.push(format!("{expr}: scalar result cannot be plotted")),
            }
        }
    }
    finish_spec(&mut spec, freq_axis, req.eye_ui_s, req.cursors);
    PlotBuild {
        spec,
        errors,
        plot_index: plot_idx,
        expressions: exprs,
    }
}

/// Load a RustSpice / ngspice `.raw`, Touchstone `.sNp`, or `.csv` dataset (by extension).
pub fn load_dataset_file(path: &Path) -> SchemResult<SimDataset> {
    let limits = ResourceLimits::default();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ext.len() >= 3 && ext.starts_with('s') && ext.ends_with('p') {
        Ok(SimDataset {
            touchstone: Some(parse_touchstone_file(path, &limits)?),
            ..SimDataset::default()
        })
    } else if ext == "csv" {
        let text = fs::read_to_string(path)
            .map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
        parse_csv_str(&text, &limits)
    } else {
        parse_raw_file(path, &limits)
    }
}

/// Toolbar label for a plot mode.
#[must_use]
pub const fn kind_label(kind: PlotKind) -> &'static str {
    match kind {
        PlotKind::Waveform => "Waveform",
        PlotKind::Bode => "Bode",
        PlotKind::Smith => "Smith",
        PlotKind::Fft => "FFT",
        PlotKind::Eye => "Eye",
        PlotKind::Sweep => "Sweep",
        PlotKind::Histogram => "Histogram",
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| {
        f.to_uppercase().collect::<String>() + c.as_str()
    })
}

/// Index of the dataset plot block best suited to `kind` (AC for Bode / Smith, transient for
/// time-domain modes).
#[must_use]
pub fn select_plot_index(ds: &SimDataset, kind: PlotKind) -> Option<usize> {
    let named = |needle: &str| {
        ds.plots
            .iter()
            .position(|p| p.plot_name.to_ascii_lowercase().contains(needle) && p.num_points > 0)
    };
    let swept = || {
        ds.plots
            .iter()
            .position(|p| p.x_name.is_some() && p.num_points > 1)
    };
    match kind {
        PlotKind::Bode | PlotKind::Smith => ds
            .plots
            .iter()
            .position(|p| p.is_complex && p.num_points > 0)
            .or_else(|| named("ac"))
            .or_else(swept),
        PlotKind::Waveform
        | PlotKind::Fft
        | PlotKind::Eye
        | PlotKind::Sweep
        | PlotKind::Histogram => named("tran").or_else(swept),
    }
    .or_else(|| (!ds.plots.is_empty()).then_some(0))
}

/// Default traces when no formula was entered: node voltages of the selected plot (preferring
/// `v(out)`), or `S11` / `S22` for a Touchstone network.
#[must_use]
pub fn default_expressions(ds: &SimDataset, plot: Option<usize>, kind: PlotKind) -> Vec<String> {
    let want = match kind {
        PlotKind::Waveform | PlotKind::Sweep => 4,
        PlotKind::Bode | PlotKind::Smith => 2,
        PlotKind::Fft | PlotKind::Eye | PlotKind::Histogram => 1,
    };
    if let Some(p) = plot.and_then(|i| ds.plots.get(i)) {
        let x = p.x_name.as_deref().unwrap_or_default();
        let mut names: Vec<String> = p
            .variables
            .iter()
            .map(|v| v.name.clone())
            .filter(|n| !n.eq_ignore_ascii_case(x))
            .collect();
        names.sort_by_key(|n| {
            let l = n.to_ascii_lowercase();
            (
                !(l == "v(out)" || l.ends_with("out)")),
                !l.starts_with("v("),
                l.clone(),
            )
        });
        names.truncate(want);
        return names;
    }
    if let Some(t) = &ds.touchstone {
        return match (kind, t.num_ports) {
            (PlotKind::Smith, n) if n >= 2 => vec!["s11".to_owned(), "s22".to_owned()],
            (PlotKind::Smith, _) => vec!["s11".to_owned()],
            (_, n) if n >= 2 => vec!["s21".to_owned(), "s11".to_owned()],
            _ => vec!["s11".to_owned()],
        };
    }
    Vec::new()
}

/// Evaluate `expr`; a `i(inst.pin)` probe that the dataset does not carry falls back to the
/// device branch current `i(inst)`.
pub fn evaluate_with_fallback(
    expr: &str,
    ctx: &ExprContext,
    limits: &ExprEvalLimits,
) -> SchemResult<ExprValue> {
    match evaluate_expr(expr, ctx, limits) {
        Ok(v) => Ok(v),
        Err(e) => {
            let t = expr.trim();
            let inner = t
                .strip_prefix("i(")
                .or_else(|| t.strip_prefix("I("))
                .and_then(|r| r.strip_suffix(')'));
            match inner.and_then(|i| i.split_once('.')) {
                Some((inst, _)) if !inst.is_empty() => {
                    evaluate_expr(&format!("i({inst})"), ctx, limits).map_err(|_| e)
                }
                _ => Err(e),
            }
        }
    }
}

/// Physical unit implied by a formula (`v(..)` -> `V`, `i(..)` -> `A`, `db*` -> `dB`).
#[must_use]
pub fn unit_for_expr(expr: &str) -> &'static str {
    let l = expr.trim().to_ascii_lowercase();
    if l.starts_with("db") {
        "dB"
    } else if l.starts_with("phase") {
        "\u{b0}"
    } else if l.starts_with("v(") {
        "V"
    } else if l.starts_with("i(") {
        "A"
    } else {
        ""
    }
}

/// Real trace from a formula result (`|z|` of complex vectors); scalars yield `None`.
#[must_use]
pub fn to_real_series(name: &str, value: ExprValue) -> Option<RealSeries> {
    let (name, x, y) = match value {
        ExprValue::VecReal { x, y } => (name.to_owned(), x, y),
        ExprValue::VecComplex { x, y } => {
            (format!("|{name}|"), x, y.iter().map(|c| c.norm()).collect())
        }
        ExprValue::ScalarReal(_) | ExprValue::ScalarComplex(_) => return None,
    };
    (!y.is_empty() && x.len() == y.len()).then(|| RealSeries {
        unit_y: unit_for_expr(&name).to_owned(),
        name,
        x,
        y,
        envelope: Vec::new(),
        axis_group: 0,
    })
}

/// Complex trace (Bode transfer function / reflection coefficient) from a formula result.
#[must_use]
pub fn to_complex_series(name: &str, value: ExprValue) -> Option<ComplexSeries> {
    let (freq_hz, values): (Vec<f64>, Vec<(f64, f64)>) = match value {
        ExprValue::VecComplex { x, y } => (x, y.iter().map(|c| (c.re, c.im)).collect()),
        ExprValue::VecReal { x, y } => (x, y.iter().map(|&v| (v, 0.0)).collect()),
        ExprValue::ScalarReal(_) | ExprValue::ScalarComplex(_) => return None,
    };
    (!values.is_empty() && freq_hz.len() == values.len()).then(|| ComplexSeries {
        name: name.to_owned(),
        freq_hz,
        values,
    })
}

/// Uniformly resample a monotone trace to `n` points (linear interpolation).
#[must_use]
pub fn resample_uniform(x: &[f64], y: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let len = x.len().min(y.len());
    if len < 2 || n < 2 {
        return (x[..len].to_vec(), y[..len].to_vec());
    }
    let (x0, x1) = (x[0], x[len - 1]);
    let step = (x1 - x0) / (n - 1) as f64;
    let mut xs = Vec::with_capacity(n);
    let mut ys = Vec::with_capacity(n);
    let mut j = 0usize;
    for i in 0..n {
        let t = if i + 1 == n { x1 } else { x0 + step * i as f64 };
        while j + 2 < len && x[j + 1] < t {
            j += 1;
        }
        let (xa, xb) = (x[j], x[j + 1]);
        let f = if xb > xa {
            ((t - xa) / (xb - xa)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        xs.push(t);
        ys.push(y[j] + f * (y[j + 1] - y[j]));
    }
    (xs, ys)
}

/// Estimate a unit interval as the shortest spacing between mid-level crossings.
#[must_use]
pub fn estimate_unit_interval(x: &[f64], y: &[f64]) -> Option<f64> {
    let (lo, hi) = y
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &v| {
            (a.min(v), b.max(v))
        });
    if hi.partial_cmp(&lo) != Some(std::cmp::Ordering::Greater) {
        return None;
    }
    let mid = 0.5 * (lo + hi);
    let mut crossings = Vec::new();
    for i in 1..x.len().min(y.len()) {
        let (a, b) = (y[i - 1], y[i]);
        if (a < mid) != (b < mid) && b != a {
            crossings.push(x[i - 1] + (x[i] - x[i - 1]) * ((mid - a) / (b - a)));
        }
    }
    crossings
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|d| *d > 0.0 && d.is_finite())
        .reduce(f64::min)
}

/// Mode-specific post-processing shared by the panel (and mirrored by the CLI): FFT / eye
/// resampling, min-max envelopes for long traces, log axes, cursor clamping, and labels.
fn finish_spec(
    spec: &mut PlotSpec,
    freq_axis: bool,
    eye_ui: Option<f64>,
    cursors: Option<(f64, f64)>,
) {
    match spec.kind {
        PlotKind::Bode => {
            spec.x_label = "Frequency".to_owned();
            spec.log_x = true;
            spec.y_label = "Magnitude".to_owned();
        }
        PlotKind::Smith => spec.y_label = "Reflection coefficient".to_owned(),
        PlotKind::Fft => {
            if !freq_axis {
                for s in &mut spec.real_series {
                    let n = s.x.len().next_power_of_two().clamp(8, FFT_MAX_POINTS);
                    let (x, y) = resample_uniform(&s.x, &s.y, n);
                    s.x = x;
                    s.y = y;
                }
            }
            spec.y_label = "Spectrum".to_owned();
        }
        PlotKind::Eye => {
            spec.real_series.truncate(1);
            if let Some(s) = spec.real_series.first_mut() {
                let ui = eye_ui
                    .filter(|u| *u > 0.0 && u.is_finite())
                    .or_else(|| estimate_unit_interval(&s.x, &s.y));
                if let (Some(ui), Some(&x0), Some(&x1)) = (ui, s.x.first(), s.x.last()) {
                    let n = ((x1 - x0) / ui * EYE_SAMPLES_PER_UI).ceil() as usize;
                    let n = n.clamp(s.x.len().max(2), EYE_MAX_POINTS);
                    let (x, y) = resample_uniform(&s.x, &s.y, n);
                    s.x = x;
                    s.y = y;
                }
                spec.eye_unit_interval_s = ui;
                spec.y_label = s.name.clone();
            }
        }
        PlotKind::Histogram => {
            spec.real_series.truncate(1);
            if let Some(s) = spec.real_series.first() {
                spec.x_label = s.name.clone();
            }
            spec.y_label = "Samples".to_owned();
        }
        PlotKind::Waveform | PlotKind::Sweep => {
            spec.log_x = freq_axis;
            let width = spec.width_px.max(64) as usize;
            for s in &mut spec.real_series {
                if s.x.len() > ENVELOPE_THRESHOLD {
                    let mip = PlotMipMap::build(&s.x, &s.y);
                    let (x0, x1) = (s.x[0], s.x[s.x.len() - 1]);
                    s.envelope = mip.query(x0.min(x1), x0.max(x1), 2 * width);
                }
            }
            spec.y_label = axis_quantity(&spec.real_series);
            if let Some((a, b)) = cursors {
                let range = spec
                    .real_series
                    .iter()
                    .filter_map(|s| Some((*s.x.first()?, *s.x.last()?)))
                    .map(|(p, q)| (p.min(q), p.max(q)))
                    .reduce(|(p, q), (r, s)| (p.max(r), q.min(s)));
                if let Some((lo, hi)) = range.filter(|(lo, hi)| lo <= hi) {
                    spec.cursors = Some(DualCursorSpec {
                        x1: a.clamp(lo, hi),
                        x2: b.clamp(lo, hi),
                    });
                }
            }
        }
    }
}

fn axis_quantity(series: &[RealSeries]) -> String {
    let units: Vec<&str> = series.iter().map(|s| s.unit_y.as_str()).collect();
    match units.first() {
        Some(&"V") if units.iter().all(|u| *u == "V") => "Voltage".to_owned(),
        Some(&"A") if units.iter().all(|u| *u == "A") => "Current".to_owned(),
        Some(&"dB") if units.iter().all(|u| *u == "dB") => "Magnitude".to_owned(),
        _ => series
            .first()
            .map_or_else(|| "y".to_owned(), |s| s.name.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEF: &str = r#"*SPEF "IEEE 1481-1999"
*DESIGN "rc_lowpass"
*DIVIDER /
*DELIMITER :
*C_UNIT 1 FF
*R_UNIT 1 KOHM

*NAME_MAP
*1 out
*2 in
*3 a\/b

*D_NET *1 101.5
*CONN
*P out O
*I *2:N I
*CAP
1 *1:1 50.0
2 *1:2 50.2
3 *1:1 *2:1 1.0 // coupling
*RES
1 *1:1 *1:2 0.010
2 *1:2 out 0.0025
*END

*D_NET *3 2:3:4
*END
"#;

    #[test]
    fn spef_units_name_map_coupling_and_triplets() {
        let ds = parse_spef_str(SPEF).unwrap();
        assert_eq!(ds.design, "rc_lowpass");
        assert!((ds.cap_unit_f - 1e-15).abs() < 1e-30);
        assert!((ds.res_unit_ohm - 1e3).abs() < 1e-9);
        let out = ds.net("OUT").unwrap();
        assert_eq!((out.cap_count, out.res_count), (3, 2));
        assert!((out.total_cap_f - 101.2e-15).abs() < 1e-24);
        assert!((out.total_res_ohm - 12.5).abs() < 1e-9);
        let ab = ds.net("a/b").unwrap();
        assert!((ab.total_cap_f - 3e-15).abs() < 1e-24);
        assert_eq!(spef_badge_text(out), "Cpar=101 fF, Rpar=12.5 \u{3a9}");
        let snippet = build_post_layout_rc_snippet(&ds);
        assert!(
            snippet.contains("C_par_out out 0 1.012000000e-13"),
            "{snippet}"
        );
        assert!(
            snippet.contains("* R_par_out out out_load 1.250000000e1"),
            "{snippet}"
        );
    }

    #[test]
    fn spef_rejects_malformed_documents() {
        assert!(parse_spef_str("hello").is_err());
        assert!(parse_spef_str("*SPEF \"x\"\n*D_NET n 1\n*CAP\n1 n:1 x\n*END\n").is_err());
        assert!(parse_spef_str("*SPEF \"x\"\n*D_NET n 1\n*CAP\n1 n:1 1\n").is_err());
        assert!(parse_spef_str("*SPEF \"x\"\n*C_UNIT 1 XF\n").is_err());
        assert!(parse_spef_str("*SPEF \"x\"\n*D_NET *9 1\n*END\n").is_err());
    }

    #[test]
    fn si_formatting() {
        assert_eq!(fmt_si(42.5e-15, "F"), "42.5 fF");
        assert_eq!(fmt_si(18.2, "\u{3a9}"), "18.2 \u{3a9}");
        assert_eq!(fmt_si(1_200.0, "\u{3a9}"), "1.20 k\u{3a9}");
        assert_eq!(fmt_si(0.0, "F"), "0 F");
    }
}
