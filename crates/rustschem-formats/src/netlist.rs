// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Deterministic multi-dialect hierarchical netlister (`RustSpice`, `ngspice`, `Xyce`,
//! `Spectre`, LVS-clean `CDL`, and structural `Verilog`).

#![deny(unsafe_code)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use rayon::prelude::*;
use sha2::{Digest, Sha256};

use rustschem_core::{
    AnalysisKind, AnalysisRec, Diagnostic, InstanceRec, PinDirection, ResolvedPin, SchemError,
    SchemResult, SchematicDb, Severity, SymbolDoc, connectivity::extract_connectivity,
    erc::rail_kind, parse_si_number,
};
use rustschem_symbols::{SymbolLibrary, build_subsheet_symbol};
use serde::{Deserialize, Serialize};

use crate::pdk::{PdkKind, ProcessCorner, resolve_pdk_context};

/// Target netlist dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetlistDialect {
    RustSpice,
    Ngspice,
    Xyce,
    Spectre,
    Cdl,
    Verilog,
}

impl NetlistDialect {
    pub fn parse(s: &str) -> SchemResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rustspice" | "spice" => Ok(Self::RustSpice),
            "ngspice" => Ok(Self::Ngspice),
            "xyce" => Ok(Self::Xyce),
            "spectre" => Ok(Self::Spectre),
            "cdl" | "lvs" | "rustlvs" => Ok(Self::Cdl),
            "verilog" | "v" => Ok(Self::Verilog),
            other => Err(SchemError::NotFound {
                kind: "netlist_dialect",
                name: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RustSpice => "rustspice",
            Self::Ngspice => "ngspice",
            Self::Xyce => "xyce",
            Self::Spectre => "spectre",
            Self::Cdl => "cdl",
            Self::Verilog => "verilog",
        }
    }
}

/// Options governing netlist generation.
#[derive(Debug, Clone)]
pub struct NetlistOptions {
    pub dialect: NetlistDialect,
    pub corner: ProcessCorner,
    pub pdk_override: Option<PdkKind>,
    pub include_analyses: bool,
    pub include_pdk_libs: bool,
    /// Optional parameter overrides (e.g. `M1.w -> 20u` or sheet param `VDD -> 1.8`).
    pub param_overrides: BTreeMap<String, String>,
    /// Optional map `refdes -> file_path` for EM-backed blocks (Touchstone `.sNp` or passive `.subckt`).
    pub em_resolved_files: BTreeMap<String, String>,
    /// Optional map `refdes -> subckt_name` when transient passive Vector-Fit `.subckt` is used.
    pub em_subckt_names: BTreeMap<String, String>,
    /// Optional extra SPICE `.include` paths (e.g. Vector-Fit macromodel files).
    pub extra_includes: Vec<String>,
}

impl Default for NetlistOptions {
    fn default() -> Self {
        Self {
            dialect: RustSpice,
            corner: ProcessCorner::Tt,
            pdk_override: None,
            include_analyses: true,
            include_pdk_libs: false,
            param_overrides: BTreeMap::new(),
            em_resolved_files: BTreeMap::new(),
            em_subckt_names: BTreeMap::new(),
            extra_includes: Vec::new(),
        }
    }
}

/// Generated netlist text, deterministic SHA-256 digest, and non-silent diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetlistOutput {
    pub dialect: NetlistDialect,
    pub text: String,
    pub sha256: String,
    /// Emitted schematic instances, including hierarchical calls, counted once per definition.
    pub device_count: usize,
    /// Subcircuit definitions, including the top-level wrapper in CDL.
    pub subcircuit_count: usize,
    pub diagnostics: Vec<Diagnostic>,
}

use NetlistDialect::{Cdl, Ngspice, RustSpice, Spectre, Verilog, Xyce};

fn master(inst: &InstanceRec) -> Option<&str> {
    inst.subsheet
        .as_deref()
        .or_else(|| inst.symbol.strip_prefix("sheet:"))
}

/// Topologically order both nested definitions and flat SPICE libraries. The longest
/// call path is computed in the same pass, without recursing through untrusted input.
pub(crate) fn sheet_order(db: &SchematicDb) -> SchemResult<(Vec<&SchematicDb>, usize)> {
    let mut pending = vec![db];
    let mut sheets = BTreeMap::new();
    let mut parents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut remaining = BTreeMap::new();
    let mut ready = BTreeSet::new();
    while let Some(sheet) = pending.pop() {
        let name = sheet.name.as_str();
        if sheets.insert(name, sheet).is_some() {
            return Err(SchemError::CyclicHierarchy(name.into()));
        }
        pending.extend(sheet.subsheets.values());
        let deps: BTreeSet<_> = sheet
            .subsheets
            .keys()
            .map(String::as_str)
            .chain(sheet.instances.iter().filter_map(|(_, inst)| master(inst)))
            .collect();
        if deps.is_empty() {
            ready.insert(name);
        }
        remaining.insert(name, deps.len());
        for sub in deps {
            parents.entry(sub).or_default().push(name);
        }
    }
    for &sub in parents.keys() {
        if !sheets.contains_key(sub) {
            return Err(SchemError::NotFound {
                kind: "subsheet",
                name: sub.into(),
            });
        }
    }
    let mut order = Vec::new();
    let mut depths = BTreeMap::new();
    while let Some(name) = ready.pop_first() {
        order.push(sheets[name]);
        let depth = depths.get(name).copied().unwrap_or(0);
        for parent in parents.remove(name).unwrap_or_default() {
            let longest = depths.entry(parent).or_insert(0);
            *longest = (*longest).max(depth + 1);
            let count = remaining.entry(parent).or_default();
            *count -= 1;
            if *count == 0 {
                ready.insert(parent);
            }
        }
    }
    if let Some((name, _)) = remaining.into_iter().find(|(_, count)| *count != 0) {
        return Err(SchemError::CyclicHierarchy(name.into()));
    }
    Ok((order, depths.get(db.name.as_str()).copied().unwrap_or(0)))
}

type Sheets<'a> = BTreeMap<&'a str, &'a SchematicDb>;
type Params = BTreeMap<String, String>;

/// Generate a deterministic hierarchical netlist from `db`.
pub fn generate_netlist(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    opts: &NetlistOptions,
) -> SchemResult<NetlistOutput> {
    let (order, _) = sheet_order(db)?;
    let sheets: Sheets = order.iter().map(|&s| (s.name.as_str(), s)).collect();
    let sp = opts.include_analyses
        && db
            .analyses
            .iter()
            .any(|(_, a)| a.enabled && a.kind == AnalysisKind::Sp);
    let dialect = opts.dialect;
    let mut diagnostics = Vec::new();
    let mut text = match dialect {
        Spectre => "simulator lang=spectre\n".to_string(),
        Verilog => String::new(),
        _ => format!("* RustSchem {} netlist: {}\n", dialect.as_str(), db.name),
    };
    let pdk = opts
        .pdk_override
        .or_else(|| db.pdk.as_deref().and_then(|s| PdkKind::parse(s).ok()));
    if !matches!(dialect, Cdl | Verilog) {
        if opts.include_pdk_libs {
            let context = resolve_pdk_context(pdk, opts.corner);
            if context.include_lines.is_empty() {
                diagnostics.push(Diagnostic::warning(
                    "RSCHEM_PDK_NOT_FOUND",
                    "No installed model library for the selected PDK",
                ));
            } else {
                if dialect == Spectre {
                    text.push_str("simulator lang=spice\n");
                }
                for line in context.include_lines {
                    writeln!(text, "{line}").unwrap();
                }
                if dialect == Spectre {
                    text.push_str("simulator lang=spectre\n");
                }
            }
        }
        for file in &opts.extra_includes {
            let keyword = if dialect == Spectre {
                "include"
            } else {
                ".include"
            };
            writeln!(text, "{keyword} \"{file}\"").unwrap();
        }
    }

    // Indexed Rayon collection retains the topological order (and, within each
    // sheet, the sorted refdes order), even when a later job finishes first.
    let results: Vec<_> = order
        .par_iter()
        .map(|sheet| {
            render_sheet(
                sheet,
                sheet.name == db.name,
                &sheets,
                symbols,
                opts,
                sp,
                pdk,
            )
        })
        .collect();
    let mut device_count = 0;
    for result in results {
        let sheet = result?;
        text.push_str(&sheet.text);
        device_count += sheet.count;
        diagnostics.extend(sheet.diagnostics);
    }
    if !matches!(dialect, Cdl | Verilog) {
        if opts.include_analyses {
            let mut analyses: Vec<_> = db
                .analyses
                .iter()
                .filter_map(|(_, a)| a.enabled.then_some(a))
                .collect();
            analyses.sort_by_key(|a| &a.id);
            for analysis in analyses {
                if let Some(line) = render_analysis(analysis, dialect) {
                    writeln!(text, "{line}").unwrap();
                } else {
                    diagnostics.push(Diagnostic::warning(
                        "RSCHEM_UNSUPPORTED_ANALYSIS",
                        format!("Unsupported analysis {}", analysis.id),
                    ));
                }
            }
        }
        if dialect != Spectre {
            text.push_str(".end\n");
        }
    }
    Ok(NetlistOutput {
        dialect,
        sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
        text,
        device_count,
        subcircuit_count: order.len() - 1 + usize::from(dialect == Cdl),
        diagnostics,
    })
}

#[derive(Default)]
struct Rendered {
    text: String,
    count: usize,
    diagnostics: Vec<Diagnostic>,
}

struct Device<'a> {
    inst: &'a InstanceRec,
    doc: Cow<'a, SymbolDoc>,
    pins: Vec<(String, String)>,
}

fn symbol<'a>(
    inst: &InstanceRec,
    db: &SchematicDb,
    sheets: &Sheets<'_>,
    symbols: &'a SymbolLibrary,
) -> Option<Cow<'a, SymbolDoc>> {
    if let Some(name) = master(inst) {
        return Some(Cow::Owned(build_subsheet_symbol(name, sheets[name])));
    }
    if inst.symbol == "rf_ems:snp_nport" {
        return symbols.resolve_instance(db, inst).map(Cow::Owned);
    }
    // Threshold variants have the same terminals and sizing parameters.
    // Use their model names even with a library containing only base symbols.
    if matches!(
        inst.symbol.as_str(),
        "sky130:nfet_01v8_lvt" | "sky130:pfet_01v8_hvt"
    ) && symbols.get(&inst.symbol).is_none()
    {
        let (base, suffix) = inst.symbol.rsplit_once('_')?;
        let mut doc = symbols.get(base)?.clone();
        doc.id.clone_from(&inst.symbol);
        let model = format!("sky130_fd_pr__{}", base.strip_prefix("sky130:")?);
        for template in doc.netlist_templates.values_mut() {
            *template = template.replace(&model, &format!("{model}_{suffix}"));
        }
        return Some(Cow::Owned(doc));
    }
    let id = match inst.symbol.as_str() {
        "rf_ems:gnd_rf" => "analog_basic:gnd",
        "analog_basic:vsrc" => "analog_basic:vdc",
        "analog_basic:isrc" => "analog_basic:idc",
        "analog_basic:nmos4" => "analog_basic:nmos_4t",
        "analog_basic:pmos4" => "analog_basic:pmos_4t",
        other => other,
    };
    symbols.get(id).map(Cow::Borrowed)
}

fn ground(s: &str) -> bool {
    s == "0" || s.eq_ignore_ascii_case("gnd")
}

fn resolve_devices<'a>(
    db: &'a SchematicDb,
    sheets: &Sheets<'_>,
    symbols: &'a SymbolLibrary,
    dialect: NetlistDialect,
    diagnostics: &mut Vec<Diagnostic>,
) -> SchemResult<Vec<Device<'a>>> {
    let mut instances: Vec<_> = db.instances.iter().map(|(_, i)| i).collect();
    instances.sort_by_key(|i| &i.refdes);
    let mut world = Vec::new();
    let mut devices = Vec::new();
    let mut rails = BTreeMap::new();
    let mut grounded = BTreeSet::new();
    let spice = !matches!(dialect, Verilog | Cdl);
    // In a coordinate-free import all symbol origins coincide. Such pins do not
    // actually touch, even when the deck has a formal list of ports.
    let unplaced = db.wires.is_empty()
        && db.labels.is_empty()
        && instances.iter().all(|i| i.origin == Default::default());
    for inst in instances {
        let ignore = if dialect == Cdl {
            inst.lvs_ignore
        } else {
            inst.spice_ignore
        };
        if ignore {
            continue;
        }
        let Some(doc) = symbol(inst, db, sheets, symbols) else {
            return Err(SchemError::NotFound {
                kind: "symbol",
                name: inst.symbol.clone(),
            });
        };
        let mut defs: Vec<_> = doc.pins.iter().collect();
        if let Some(variant) = SymbolLibrary::resolve_variant(&doc, inst.variant.as_deref()) {
            defs.extend(&variant.extra_pins);
        }
        defs.sort_by_key(|p| p.netlist_order);
        for pin in &defs {
            world.push(ResolvedPin {
                refdes: inst.refdes.clone(),
                pin: pin.name.clone(),
                pos: inst.transform.apply_to_world(pin.pos, inst.origin)?,
                direction: pin.direction,
                optional_bulk: pin.optional_bulk,
                is_mos_gate_or_bjt_base: false,
            });
        }
        if doc.category.ends_with("/connectivity") {
            if matches!(
                doc.id.as_str(),
                "analog_basic:gnd" | "analog_basic:vdd" | "analog_basic:vss"
            ) {
                rails.insert(inst.refdes.as_str(), doc.pins[0].name.clone());
                if doc.id == "analog_basic:gnd" {
                    grounded.extend(inst.pin_nets.values().cloned());
                }
            }
            continue;
        }
        if dialect == Cdl
            && doc
                .netlist_templates
                .get("cdl")
                .is_some_and(|s| s.trim_start().starts_with('*'))
        {
            continue;
        }
        let pins = if let Some(name) = master(inst) {
            sheets[name]
                .ports
                .iter()
                .map(|(_, p)| (p.name.clone(), String::new()))
                .collect()
        } else {
            defs.into_iter()
                .map(|p| (p.name.clone(), String::new()))
                .collect()
        };
        devices.push(Device { inst, doc, pins });
    }
    let graph = extract_connectivity(db, &world)?;
    let mut names = BTreeMap::new();
    for net in graph.nets.values() {
        let power: Vec<_> = net
            .pins
            .iter()
            .filter_map(|p| rails.get(p.refdes.as_str()))
            .collect();
        let name = if net.explicit_names.is_empty() {
            power.first().copied().unwrap_or(&net.name)
        } else {
            &net.name
        };
        if power.iter().any(|s| ground(s)) || net.explicit_names.iter().any(|s| ground(s)) {
            grounded.insert(name.clone());
        }
        if net.explicit_names.len() > 1 {
            diagnostics.push(Diagnostic::warning(
                "RSCHEM_NET_ALIASES",
                format!(
                    "{}: joined names {}",
                    db.name,
                    net.explicit_names.join(", ")
                ),
            ));
        }
        names.insert(net.name.as_str(), name);
    }
    for device in &mut devices {
        let inst = device.inst;
        for (pin, value) in &mut device.pins {
            let key = (inst.refdes.clone(), pin.clone());
            let net = &graph.nets[&graph.pin_to_net[&key]];
            let isolated =
                net.pins.len() == 1 && net.explicit_names.is_empty() && net.wire_indices.is_empty();
            let hint = inst.pin_nets.get(pin).filter(|s| !s.is_empty());
            let name = if unplaced || isolated {
                hint.unwrap_or(&net.name)
            } else {
                names[net.name.as_str()]
            };
            // An unconnected reference pin, or an optional substrate/bulk pin (e.g. the IHP
            // `bn` of npn13G2 / rhigh), is tied to the simulator reference like a global
            // `sub!` net instead of being left as a floating SPICE node.
            let optional_bulk = device
                .doc
                .pins
                .iter()
                .any(|p| p.optional_bulk && p.name == *pin);
            let default_reference =
                (pin == "REF" || optional_bulk) && (isolated || unplaced) && hint.is_none();
            *value = if spice && (default_reference || ground(name) || grounded.contains(name)) {
                "0".into()
            } else {
                name.clone()
            };
        }
    }
    Ok(devices)
}

fn render_sheet(
    db: &SchematicDb,
    top: bool,
    sheets: &Sheets<'_>,
    symbols: &SymbolLibrary,
    opts: &NetlistOptions,
    sp: bool,
    pdk: Option<PdkKind>,
) -> SchemResult<Rendered> {
    let mut result = Rendered::default();
    let dialect = opts.dialect;
    let devices = resolve_devices(db, sheets, symbols, dialect, &mut result.diagnostics)?;
    let mut ports: Vec<_> = db.ports.iter().map(|(_, p)| p.name.as_str()).collect();
    let nets: BTreeSet<_> = devices
        .iter()
        .flat_map(|d| d.pins.iter().map(|(_, n)| n.as_str()))
        .collect();
    if dialect == Cdl && top && ports.is_empty() {
        ports.extend(nets.iter().copied().filter(|n| rail_kind(n).is_some()));
    }
    let name = &db.name;
    let text = &mut result.text;
    let wrapped = !top || dialect == Cdl;
    let mut params = db.params.clone();
    for (key, value) in &mut params {
        if let Some(v) = opts.param_overrides.get(key) {
            value.clone_from(v);
        }
    }
    if dialect == Verilog {
        let names = ports
            .iter()
            .map(|p| verilog_id(p))
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(text, "module {}({names});", verilog_id(name)).unwrap();
        for (_, p) in db.ports.iter() {
            let dir = match p.direction {
                PinDirection::Input => "input",
                PinDirection::Output => "output",
                _ => "inout",
            };
            writeln!(text, "  {dir} {};", verilog_id(&p.name)).unwrap();
        }
        let external: BTreeSet<_> = ports.iter().copied().collect();
        for net in nets.difference(&external) {
            writeln!(text, "  wire {};", verilog_id(net)).unwrap();
        }
    } else {
        if wrapped {
            let keyword = if dialect == Spectre {
                "subckt"
            } else {
                ".SUBCKT"
            };
            write!(text, "{keyword} {name}").unwrap();
            for port in &ports {
                let port = if dialect != Cdl && ground(port) {
                    "0"
                } else {
                    *port
                };
                write!(text, " {port}").unwrap();
            }
            if dialect != Spectre && !params.is_empty() {
                write!(text, " params:{}", assignments(&params)).unwrap();
            }
            text.push('\n');
        }
        if dialect == Spectre && !params.is_empty() {
            writeln!(text, "parameters{}", assignments(&params)).unwrap();
        } else if !wrapped {
            for (key, value) in &params {
                writeln!(text, ".param {key}={value}").unwrap();
            }
        }
    }
    let lines: Vec<_> = devices
        .par_iter()
        .map(|device| device.render(opts, sp, pdk))
        .collect();
    for line in lines {
        let (card, diagnostic) = line?;
        writeln!(text, "{card}").unwrap();
        result.count += 1;
        result.diagnostics.extend(diagnostic);
    }
    match dialect {
        Verilog => text.push_str("endmodule\n"),
        Spectre if wrapped => writeln!(text, "ends {name}").unwrap(),
        _ if wrapped => writeln!(text, ".ENDS {name}").unwrap(),
        _ => {}
    }
    Ok(result)
}

fn assignments(params: &Params) -> String {
    let mut out = String::new();
    for (key, value) in params {
        write!(out, " {key}={value}").unwrap();
    }
    out
}

pub(crate) fn verilog_id(s: &str) -> String {
    if s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
        && !matches!(
            s,
            "input"
                | "output"
                | "inout"
                | "wire"
                | "module"
                | "endmodule"
                | "reg"
                | "assign"
                | "always"
                | "buf"
                | "not"
                | "and"
                | "or"
                | "xor"
                | "supply0"
                | "supply1"
        )
    {
        s.into()
    } else {
        format!("\\{s} ")
    }
}

fn prefixed(prefix: &str, name: &str) -> String {
    if name
        .get(..prefix.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    {
        name.into()
    } else {
        format!("{prefix}{name}")
    }
}

// SKY130 model cards apply scale=1u. Convert SI dimensions once, at
// emission time, leaving imported micrometre literals and the sheet intact.
fn sky130_dimension(value: &str) -> String {
    let value = value.trim();
    let expr = value
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(value)
        .trim();
    match parse_si_number(expr) {
        Ok(metres) if metres.abs() < 1e-3 => {
            let um = format!("{:.12}", metres * 1e6);
            um.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        Ok(_) => value.to_owned(),
        Err(_) if expr.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
            format!("{{{expr}*1e6}}")
        }
        Err(_) => format!("{{({expr})*1e6}}"),
    }
}

impl Device<'_> {
    fn params(&self, opts: &NetlistOptions) -> Params {
        let mut params: Params = self
            .doc
            .params
            .iter()
            .map(|p| (p.key.clone(), p.default_value.clone()))
            .collect();
        let set = |params: &mut Params, key: &str, value: &String| {
            let key = self
                .doc
                .params
                .iter()
                .find(|p| p.key.eq_ignore_ascii_case(key))
                .map_or(key, |p| p.key.as_str());
            params.insert(key.to_owned(), value.clone());
        };
        for (key, value) in &self.inst.params {
            set(&mut params, key, value);
        }
        let target = format!("{}.", self.inst.refdes);
        for (key, value) in opts.param_overrides.range(target.clone()..) {
            let Some(param) = key.strip_prefix(&target) else {
                break;
            };
            set(&mut params, param, value);
        }
        params
    }

    fn render(
        &self,
        opts: &NetlistOptions,
        sp: bool,
        pdk: Option<PdkKind>,
    ) -> SchemResult<(String, Option<Diagnostic>)> {
        let inst = self.inst;
        let name = &inst.refdes;
        let dialect = opts.dialect;
        if dialect == Verilog {
            let cell = master(inst)
                .unwrap_or_else(|| inst.symbol.rsplit(':').next().unwrap_or(&inst.symbol));
            let ports = self
                .pins
                .iter()
                .map(|(pin, net)| format!(".{}({})", verilog_id(pin), verilog_id(net)))
                .collect::<Vec<_>>()
                .join(", ");
            return Ok((
                format!("  {} {}({ports});", verilog_id(cell), verilog_id(name)),
                None,
            ));
        }
        let mut params = self.params(opts);
        if pdk == Some(PdkKind::Sky130A)
            && matches!(dialect, RustSpice | Ngspice | Xyce)
            && inst.symbol.starts_with("sky130:")
        {
            for key in ["w", "l"] {
                if let Some(value) = params.get_mut(key) {
                    *value = sky130_dimension(value);
                }
            }
        }
        // ngspice substitutes bare DC parameters, but waveform arguments
        // inside SIN(...) and PULSE(...) require expression delimiters.
        if dialect == Ngspice
            && matches!(
                inst.symbol.as_str(),
                "analog_basic:vsin" | "analog_basic:isin" | "analog_basic:vpulse"
            )
        {
            for key in [
                "vo", "va", "freq", "phase", "v1", "v2", "td", "tr", "tf", "pw", "per",
            ] {
                if let Some(v) = params.get_mut(key)
                    && parse_si_number(v).is_err()
                    && !v.trim().starts_with('{')
                {
                    *v = format!("{{{v}}}");
                }
            }
        }
        let pins = self
            .pins
            .iter()
            .map(|(_, n)| n.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let call = |sub: &str| {
            if dialect == Spectre {
                format!("{name} ({pins}) {sub}")
            } else {
                format!("{} {pins} {sub}", prefixed("X", name))
            }
        };
        if let Some(sub) = master(inst) {
            return Ok((call(sub) + &assignments(&params), None));
        }
        let id = self.doc.id.as_str();
        let mut diagnostic = None;
        if dialect != Cdl
            && (inst.em_block.is_some() || id.starts_with("rf_ems:em_") || id == "rf_ems:snp_nport")
        {
            if let Some(model) = opts.em_subckt_names.get(name) {
                return Ok((call(model), None));
            }
            if let Some(path) = opts
                .em_resolved_files
                .get(name)
                .or_else(|| inst.params.get("file"))
            {
                let file = path.replace('"', "\\\"");
                // N-port symbols already include the reference as their final pin.
                let terminals = if self.pins.last().is_some_and(|(pin, _)| pin == "REF") {
                    pins.clone()
                } else {
                    format!("{pins} 0")
                };
                match dialect {
                    RustSpice => {
                        return Ok((
                            format!("{} {terminals} file=\"{file}\"", prefixed("Y", name)),
                            None,
                        ));
                    }
                    Spectre => {
                        return Ok((format!("{name} ({terminals}) nport file=\"{file}\""), None));
                    }
                    Ngspice | Xyce => {
                        diagnostic = Some(Diagnostic::warning(
                            "RSCHEM_EM_UNSUPPORTED",
                            format!(
                                "{name}: {} Touchstone export unavailable, using nominal model",
                                dialect.as_str()
                            ),
                        ))
                    }
                    _ => {}
                }
            }
            let mut diag = diagnostic.unwrap_or_else(|| {
                let mut d = Diagnostic::warning(
                    "RSCHEM_EM_NOMINAL",
                    format!("{name}: using nominal model without EM data"),
                );
                d.severity = Severity::Info;
                d
            });
            diag.refdes = Some(name.clone());
            diagnostic = Some(diag);
            if let Some(l) = params.get("l_nom")
                && self.pins.len() == 2
            {
                let card = if dialect == Spectre {
                    format!("{name} ({pins}) inductor l={l}")
                } else {
                    format!("{} {pins} {l}", prefixed("L", name))
                };
                return Ok((card, diagnostic));
            }
        }
        let dialect_key = if dialect == Xyce {
            "rustspice"
        } else {
            dialect.as_str()
        };
        let template = match (id, dialect) {
            ("rf_ems:rf_port", RustSpice) if sp => "P{num} {P} {N} portnum={num} z0={z0}",
            ("rf_ems:rf_port", RustSpice | Ngspice | Xyce) => "V{refdes} {P} {N} DC 0 AC 1",
            ("analog_basic:cccs", Spectre) if params.contains_key("probe") => {
                "{refdes} ({P} {N}) cccs probe={probe} gain={gain}"
            }
            ("analog_basic:ccvs", Spectre) if params.contains_key("probe") => {
                "{refdes} ({P} {N}) ccvs probe={probe} rm={rm}"
            }
            ("analog_basic:cccs", _) if params.contains_key("probe") => {
                "{refdes} {P} {N} {probe} {gain}"
            }
            ("analog_basic:ccvs", _) if params.contains_key("probe") => {
                "{refdes} {P} {N} {probe} {rm}"
            }
            ("analog_basic:idc", Spectre) if params.contains_key("ac_mag") => {
                "{refdes} ({P} {N}) isource dc={dc} mag={ac_mag} phase={ac_phase}"
            }
            ("analog_basic:idc", _) if params.contains_key("ac_mag") => {
                "{refdes} {P} {N} DC {dc} AC {ac_mag} {ac_phase}"
            }
            _ => self
                .doc
                .netlist_templates
                .get(dialect_key)
                .or_else(|| {
                    matches!(dialect, Ngspice | Xyce)
                        .then(|| self.doc.netlist_templates.get("rustspice"))
                        .flatten()
                })
                .ok_or_else(|| SchemError::NotFound {
                    kind: "netlist template",
                    name: format!("{id}/{dialect_key}"),
                })?,
        };
        let mut line = self.expand(template, &pins, &params, dialect)?;
        // Preserve additional device properties such as AS, PD or a non-default
        // area from imported cards. Hidden symbol defaults are not SPICE properties.
        if !id.starts_with("rf_ems:") && !template.contains('\n') {
            for (key, value) in &params {
                if !self.doc.params.iter().any(|p| p.key == *key)
                    && !template.contains(&format!("{{{key}}}"))
                {
                    write!(line, " {key}={value}").unwrap();
                }
            }
        }
        Ok((line, diagnostic))
    }

    fn expand(
        &self,
        mut template: &str,
        pins: &str,
        params: &Params,
        dialect: NetlistDialect,
    ) -> SchemResult<String> {
        let mut out = String::new();
        let name = &self.inst.refdes;
        // Parse the template once. Never rescan substituted expressions as placeholders.
        while let Some((literal, rest)) = template.split_once('{') {
            out.push_str(literal);
            let Some((key, tail)) = rest.split_once('}') else {
                return Err(SchemError::InvalidOp(format!(
                    "{}: unclosed netlist placeholder",
                    self.doc.id
                )));
            };
            match key {
                "refdes" => {
                    let before = out.rsplit(char::is_whitespace).next().unwrap_or_default();
                    if before.len() == 1
                        && name
                            .get(..1)
                            .is_some_and(|c| c.eq_ignore_ascii_case(before))
                    {
                        out.push_str(&name[1..]);
                    } else if before.is_empty()
                        && dialect != Spectre
                        && self.doc.refdes_prefix == "M"
                    {
                        out.push_str(&prefixed("M", name));
                    } else {
                        out.push_str(name);
                    }
                }
                "pins" => out.push_str(pins),
                _ => {
                    let value = self
                        .pins
                        .iter()
                        .find(|(pin, _)| pin == key)
                        .map(|(_, n)| n)
                        .or_else(|| params.get(key))
                        .ok_or_else(|| SchemError::UnresolvedParam(format!("{name}.{key}")))?;
                    out.push_str(value);
                }
            }
            template = tail;
        }
        out.push_str(template);
        Ok(out)
    }
}

fn render_analysis(a: &AnalysisRec, dialect: NetlistDialect) -> Option<String> {
    let get = |key: &str, default: &str| {
        a.config
            .get(key)
            .map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                _ => v.to_string(),
            })
            .unwrap_or_else(|| default.into())
    };
    let enabled = |key: &str| a.config.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    let spectre = dialect == Spectre;
    let id = &a.id;
    let line = match a.kind {
        AnalysisKind::Op if spectre => format!("{id} dc"),
        AnalysisKind::Op => ".op".into(),
        AnalysisKind::Dc => {
            let source = get("sweep", &get("source", "V1"));
            let (start, stop, step) = (get("start", "0"), get("stop", "1"), get("step", "0.01"));
            if spectre {
                let target = if source.eq_ignore_ascii_case("temp") {
                    "param=temp".into()
                } else {
                    format!("dev={source} param=dc")
                };
                format!("{id} dc {target} start={start} stop={stop} step={step}")
            } else {
                format!(".dc {source} {start} {stop} {step}")
            }
        }
        AnalysisKind::Tran => {
            let step = get("t_step", &get("step", "1n"));
            let stop = get("t_stop", &get("stop", "1u"));
            let start = get("t_start", "0");
            let max = get("t_max", "");
            if spectre {
                let mut line = format!("{id} tran start={start} stop={stop} step={step}");
                if !max.is_empty() {
                    write!(line, " maxstep={max}").unwrap();
                }
                if enabled("uic") {
                    line.push_str(" skipdc=yes");
                }
                line
            } else {
                let mut line = format!(".tran {step} {stop}");
                if a.config.contains_key("t_start") || !max.is_empty() {
                    write!(line, " {start}").unwrap();
                }
                if !max.is_empty() {
                    write!(line, " {max}").unwrap();
                }
                if enabled("uic") {
                    line.push_str(" uic");
                }
                line
            }
        }
        AnalysisKind::Noise | AnalysisKind::Ac | AnalysisKind::Sp => {
            let freq = |key: &str, default: &str| {
                let ghz = format!("{key}_ghz");
                if let Some(v) = a.config.get(&ghz) {
                    let value = v
                        .as_f64()
                        .map(|x| x.to_string())
                        .unwrap_or_else(|| get(&ghz, ""));
                    format!("{value}G")
                } else {
                    get(key, default)
                }
            };
            let (start, stop) = (freq("f_start", "1"), freq("f_stop", "1G"));
            let sweep = get(
                "sweep",
                if a.kind == AnalysisKind::Sp {
                    "lin"
                } else {
                    "dec"
                },
            );
            let points = get("points", &get("points_per_decade", "10"));
            let output = get("output", "v(out)");
            let input = get("input_source", "V1");
            if spectre {
                let kind = match a.kind {
                    AnalysisKind::Noise => {
                        let node = output
                            .strip_prefix("v(")
                            .and_then(|s| s.strip_suffix(')'))
                            .unwrap_or(&output);
                        format!("({}) noise iprobe={input}", node.replace(',', " "))
                    }
                    AnalysisKind::Sp => "sp".into(),
                    _ => "ac".into(),
                };
                format!("{id} {kind} start={start} stop={stop} {sweep}={points}")
            } else {
                let mut line = match a.kind {
                    AnalysisKind::Noise => format!(".noise {output} {input}"),
                    AnalysisKind::Sp => ".sp".into(),
                    _ => ".ac".into(),
                };
                write!(line, " {sweep} {points} {start} {stop}").unwrap();
                if a.kind == AnalysisKind::Sp && enabled("noise") {
                    line.push_str(" 1");
                }
                if a.kind == AnalysisKind::Noise && a.config.contains_key("interval") {
                    write!(line, " {}", get("interval", "")).unwrap();
                }
                line
            }
        }
        _ => return None,
    };
    let mut statements = String::new();
    for keyword in ["ic", "nodeset"] {
        if let Some(nodes) = a.config.get(keyword).and_then(|v| v.as_object())
            && !nodes.is_empty()
        {
            if !spectre {
                statements.push('.');
            }
            statements.push_str(keyword);
            for (node, v) in nodes {
                let value = v.as_str().map_or_else(|| v.to_string(), String::from);
                if spectre {
                    write!(statements, " {node}={value}").unwrap();
                } else {
                    write!(statements, " V({node})={value}").unwrap();
                }
            }
            statements.push('\n');
        }
    }
    statements.push_str(&line);
    Some(statements)
}
