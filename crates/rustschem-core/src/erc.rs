// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Real-time 12-rule Electrical Rule Checker (ERC) operating in `< 2 ms` on 1k-device sheets.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::connectivity::{ConnectivityGraph, ResolvedPin};
use crate::db::SchematicDb;
use crate::error::{Diagnostic, SchemResult, Severity};
use crate::limits::ResourceLimits;
use crate::{LabelKind, PinDirection, eval_param_expr, resolve_all_params};

/// Stable ERC rule codes required by Phase 2.
pub const ERC_FLOATING_INPUT: &str = "ERC_FLOATING_INPUT";
pub const ERC_UNCONNECTED_PIN: &str = "ERC_UNCONNECTED_PIN";
pub const ERC_SUPPLY_SHORT: &str = "ERC_SUPPLY_SHORT";
pub const ERC_DUPLICATE_REFDES: &str = "ERC_DUPLICATE_REFDES";
pub const ERC_BUS_WIDTH_MISMATCH: &str = "ERC_BUS_WIDTH_MISMATCH";
pub const ERC_MISSING_BULK: &str = "ERC_MISSING_BULK";
pub const ERC_UNRESOLVED_PARAM: &str = "ERC_UNRESOLVED_PARAM";
pub const ERC_UNKNOWN_MODEL: &str = "ERC_UNKNOWN_MODEL";
pub const ERC_CYCLIC_HIERARCHY: &str = "ERC_CYCLIC_HIERARCHY";
pub const ERC_DANGLING_WIRE: &str = "ERC_DANGLING_WIRE";
pub const ERC_CONFLICTING_NET_NAMES: &str = "ERC_CONFLICTING_NET_NAMES";
pub const ERC_EM_PORT_MISMATCH: &str = "ERC_EM_PORT_MISMATCH";
/// Warning: a net reaches exactly one device pin (a dead end behind a wire stub or label).
pub const ERC_FLOATING_NET: &str = "ERC_FLOATING_NET";
/// Warning: SPICE analyses are enabled but nothing ties the circuit to reference node `0`.
pub const ERC_NO_GROUND: &str = "ERC_NO_GROUND";

/// Symbol/instance metadata supplied to the symbol-agnostic ERC kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErcInstanceInfo {
    pub refdes: String,
    pub symbol: String,
    pub symbol_known: bool,
    pub expected_em_ports: Option<usize>,
    pub valid_pin_names: Vec<String>,
}

/// Complete ERC report with bounded diagnostic truncation flag.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErcReport {
    pub ok: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub truncated: bool,
    pub diagnostics: Vec<Diagnostic>,
}

impl ErcReport {
    /// Count errors/warnings and compute `ok` (`strict` treats warnings as failure).
    #[must_use]
    pub fn from_diagnostics(
        mut diagnostics: Vec<Diagnostic>,
        max_diagnostics: usize,
        strict: bool,
    ) -> Self {
        let truncated = diagnostics.len() > max_diagnostics;
        let error_count = diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count();
        let warning_count = diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .count();
        diagnostics.truncate(max_diagnostics);
        let ok = error_count == 0 && (!strict || warning_count == 0);
        Self {
            ok,
            error_count,
            warning_count,
            truncated,
            diagnostics,
        }
    }
}

/// Conventional rail names shared by ERC, placement and routing. A suffix
/// distinguishes domains (e.g. VDD_1V2 and VDD_3V3) without folding their names.
#[must_use]
pub fn rail_kind(name: &str) -> Option<LabelKind> {
    let name = name.trim().trim_end_matches('!');
    let stem = name.split(['_', '-']).next().unwrap_or_default();
    if [
        "0", "gnd", "vss", "agnd", "dgnd", "avss", "dvss", "vgnd", "vee",
    ]
    .iter()
    .any(|s| stem.eq_ignore_ascii_case(s))
    {
        Some(LabelKind::Ground)
    } else if ["vdd", "vcc", "avdd", "dvdd", "vdda", "vddd", "vpwr", "vbat"]
        .iter()
        .any(|s| stem.eq_ignore_ascii_case(s))
    {
        Some(LabelKind::Supply)
    } else {
        None
    }
}

/// Parameters whose values are names or identifiers rather than numeric expressions
/// (e.g. a net label's `net = vout`, a port's `name = vout`, a PDK `corner = tt`).
fn string_parameter(key: &str) -> bool {
    [
        "model",
        "file",
        "ports",
        "type",
        "corner",
        "stackup",
        "tier",
        "source",
        "path",
        "library",
        "section",
        "net",
        "name",
        "label",
        "netname",
        "net_name",
        "pin",
        "port",
        "text",
        "direction",
        "kind",
        "dialect",
        "variant",
        "pdk",
        "em_model",
        "subckt",
    ]
    .iter()
    .any(|k| key.eq_ignore_ascii_case(k))
}

/// SPICE reference node names (`0` / `gnd`), as the netlister maps them.
#[must_use]
pub fn is_reference_net_name(name: &str) -> bool {
    let name = name.trim();
    name == "0" || name.eq_ignore_ascii_case("gnd")
}

/// True when the sheet is tied to SPICE reference node `0`: a ground symbol, a net named
/// `0`/`gnd`, or (for coordinate-free imports) a `0`/`gnd` pin-net hint.
fn has_reference_node(db: &SchematicDb, graph: &ConnectivityGraph) -> bool {
    graph.nets.values().any(|n| {
        is_reference_net_name(&n.name) || n.explicit_names.iter().any(|s| is_reference_net_name(s))
    }) || db.instances.iter().any(|(_, inst)| {
        matches!(inst.symbol.as_str(), "analog_basic:gnd" | "rf_ems:gnd_rf")
            || inst.pin_nets.values().any(|s| is_reference_net_name(s))
    })
}

/// Analyses that require a DC reference node in the generated SPICE deck.
fn needs_reference(kind: crate::AnalysisKind) -> bool {
    use crate::AnalysisKind::{Ac, Dc, Hb, Noise, Op, Pss, Sp, Tran};
    matches!(kind, Op | Dc | Ac | Tran | Noise | Sp | Hb | Pss)
}

// Traverse instantiation edges, not ownership of nested sheet definitions.
// An explicit stack avoids recursion even for deeply chained sibling sheets.
fn cycle(db: &SchematicDb) -> Option<&str> {
    let mut sheets = vec![db];
    let mut by_name = FxHashMap::default();
    let mut i = 0;
    while i < sheets.len() {
        let sheet = sheets[i];
        by_name.insert(sheet.name.as_str(), i);
        sheets.extend(sheet.subsheets.values());
        i += 1;
    }
    let mut state = vec![0; sheets.len()];
    let mut stack = Vec::new();
    for start in 0..sheets.len() {
        stack.push((start, false));
        while let Some((id, exit)) = stack.pop() {
            if exit {
                state[id] = 2;
                continue;
            }
            if state[id] == 2 {
                continue;
            }
            if state[id] == 1 {
                return Some(&sheets[id].name);
            }
            state[id] = 1;
            stack.push((id, true));
            for (_, inst) in sheets[id].instances.iter() {
                if let Some(target) = inst
                    .subsheet
                    .as_deref()
                    .or_else(|| inst.symbol.strip_prefix("sheet:"))
                    && let Some(&next) = by_name.get(target)
                {
                    stack.push((next, false));
                }
            }
        }
    }
    None
}

fn instance_error(code: &str, refdes: &str, message: String) -> Diagnostic {
    let mut d = Diagnostic::error(code, message);
    d.refdes = Some(refdes.to_owned());
    d
}

fn net_error(code: &str, net: &str, message: String) -> Diagnostic {
    let mut d = Diagnostic::error(code, message);
    d.net = Some(net.to_owned());
    d
}

/// Check an already resolved sheet. The caller can reuse symbol and net data
/// across edits (for example changing a bias parameter or EM port mapping).
pub fn check_erc(
    db: &SchematicDb,
    graph: &ConnectivityGraph,
    pins: &[ResolvedPin],
    inst_infos: &[ErcInstanceInfo],
    limits: &ResourceLimits,
    strict: bool,
) -> SchemResult<ErcReport> {
    let mut diagnostics = Vec::new();
    let mut errors = 0;
    let mut emit = |mut d: Diagnostic| {
        errors += usize::from(d.severity == Severity::Error);
        if diagnostics.len() < limits.max_diagnostics {
            d.sheet = Some(db.name.clone());
            diagnostics.push(d);
        }
    };
    let mut infos = FxHashMap::default();
    infos.reserve(inst_infos.len());
    let mut duplicates = FxHashSet::default();
    for info in inst_infos {
        if infos.insert(info.refdes.as_str(), info).is_some() && duplicates.insert(&info.refdes) {
            emit(instance_error(
                ERC_DUPLICATE_REFDES,
                &info.refdes,
                format!("Duplicate reference {}", info.refdes),
            ));
        }
        if !info.symbol_known {
            emit(instance_error(
                ERC_UNKNOWN_MODEL,
                &info.refdes,
                format!("Unknown symbol {}", info.symbol),
            ));
        }
    }

    let mut net_by_pin = FxHashMap::default();
    net_by_pin.reserve(pins.len());
    for net in graph.nets.values() {
        for p in &net.pins {
            net_by_pin.insert((p.refdes.as_str(), p.pin.as_str()), net);
        }
    }
    for p in pins {
        let net = net_by_pin.get(&(p.refdes.as_str(), p.pin.as_str()));
        if net.is_some_and(|n| {
            n.pins.len() > 1
                || !n.port_names.is_empty()
                || n.is_supply
                || n.is_ground
                || n.label_kinds.contains(&LabelKind::Global)
        }) {
            continue;
        }
        let mut fault = |code: &str, reason: &str| {
            let mut d = instance_error(code, &p.refdes, format!("{}.{} {reason}", p.refdes, p.pin));
            d.pin = Some(p.pin.clone());
            d.location = Some(p.pos);
            d.net = net.map(|n| n.name.clone());
            emit(d);
        };
        let floating_input = p.direction == PinDirection::Input || p.is_mos_gate_or_bjt_base;
        if floating_input {
            fault(ERC_FLOATING_INPUT, "has no driver or external connection");
        }
        if let Some(n) = net.filter(|n| !n.wire_indices.is_empty() || !n.label_kinds.is_empty()) {
            // A wire stub or a lone label makes a pin look connected, but the net still
            // reaches no other pin or port: a dead end (e.g. `Rc n2 n2r` with `n2r` unused).
            if !floating_input && !p.optional_bulk {
                let mut d = Diagnostic::warning(
                    ERC_FLOATING_NET,
                    format!(
                        "Net {} is a dead end: it only reaches {}.{}",
                        n.name, p.refdes, p.pin
                    ),
                );
                d.refdes = Some(p.refdes.clone());
                d.pin = Some(p.pin.clone());
                d.net = Some(n.name.clone());
                d.location = Some(p.pos);
                emit(d);
            }
        } else {
            let mos_bulk = p.pin.eq_ignore_ascii_case("B")
                && infos.get(p.refdes.as_str()).is_some_and(|i| {
                    i.valid_pin_names.len() >= 4
                        && i.valid_pin_names
                            .iter()
                            .any(|pin| pin.eq_ignore_ascii_case("G"))
                });
            if mos_bulk
                || (p.optional_bulk
                    && infos
                        .get(p.refdes.as_str())
                        .is_none_or(|i| i.symbol.contains("mos") || i.symbol.contains("fet")))
            {
                fault(ERC_MISSING_BULK, "needs a bulk connection");
            } else if !p.optional_bulk {
                fault(ERC_UNCONNECTED_PIN, "is unconnected");
            }
        }
    }

    let rails: FxHashSet<_> = db
        .labels
        .iter()
        .filter(|(_, l)| matches!(l.kind, LabelKind::Supply | LabelKind::Ground))
        .map(|(_, l)| l.name.trim())
        .collect();
    let rail = |name: &str| rails.contains(name) || rail_kind(name).is_some();
    for n in graph.nets.values() {
        if (n.is_ground && n.is_supply)
            || n.explicit_names.iter().filter(|s| rail(s)).nth(1).is_some()
        {
            emit(net_error(
                ERC_SUPPLY_SHORT,
                &n.name,
                format!("Supply rails shorted on {}", n.name),
            ));
        }
    }
    for (name, names) in &graph.conflicting_name_nets {
        if !names.iter().all(|n| rail(n)) {
            emit(net_error(
                ERC_CONFLICTING_NET_NAMES,
                name,
                format!("Conflicting names {}", names.join(", ")),
            ));
        }
    }
    for (name, widths) in &graph.bus_width_mismatches {
        emit(net_error(
            ERC_BUS_WIDTH_MISMATCH,
            name,
            format!("Inconsistent bus widths {widths:?}"),
        ));
    }
    for &pos in &graph.dangling_wire_endpoints {
        let mut d = Diagnostic::error(ERC_DANGLING_WIRE, "Wire ends without a connection");
        d.location = Some(pos);
        emit(d);
    }
    let mut numeric;
    let params = if db.params.keys().any(|k| string_parameter(k)) {
        numeric = db.params.clone();
        numeric.retain(|k, _| !string_parameter(k));
        &numeric
    } else {
        &db.params
    };
    if let Err(e) = resolve_all_params(params, limits) {
        emit(Diagnostic::error(ERC_UNRESOLVED_PARAM, e.to_string()));
    }
    // Evaluate repeated expressions only once per environment and pass.
    let mut expressions = FxHashMap::default();
    let mut seen = FxHashSet::default();
    seen.reserve(db.instances.len());
    for (_, inst) in db.instances.iter() {
        if !seen.insert(&inst.refdes) && duplicates.insert(&inst.refdes) {
            emit(instance_error(
                ERC_DUPLICATE_REFDES,
                &inst.refdes,
                format!("Duplicate reference {}", inst.refdes),
            ));
        }
        for (key, value) in &inst.params {
            if string_parameter(key) {
                continue;
            }
            if let Some(reason) = expressions.entry(value).or_insert_with(|| {
                eval_param_expr(value, params, limits)
                    .err()
                    .map(|e| e.to_string())
            }) {
                emit(instance_error(
                    ERC_UNRESOLVED_PARAM,
                    &inst.refdes,
                    format!("{key} = {value} ({reason})"),
                ));
            }
        }
        if let Some(em) = &inst.em_block {
            let invalid = em.source.trim().is_empty()
                || (!em.port_map.is_empty()
                    && infos.get(inst.refdes.as_str()).is_none_or(|i| {
                        i.expected_em_ports.is_some_and(|n| n != em.port_map.len())
                            || em.port_map.keys().any(|k| !i.valid_pin_names.contains(k))
                    }));
            if invalid {
                emit(instance_error(
                    ERC_EM_PORT_MISMATCH,
                    &inst.refdes,
                    "Missing EM source or inconsistent schematic port mapping".to_owned(),
                ));
            }
        }
    }
    if db
        .analyses
        .iter()
        .any(|(_, a)| a.enabled && needs_reference(a.kind))
        && !db.instances.is_empty()
        && !has_reference_node(db, graph)
    {
        emit(Diagnostic::warning(
            ERC_NO_GROUND,
            "SPICE analyses are enabled but no net is tied to reference node 0: \
             place an analog_basic:gnd symbol (or name a net `gnd`/`0`), e.g. a 0 V source \
             from `vss` to ground"
                .to_owned(),
        ));
    }
    if let Some(name) = cycle(db) {
        emit(Diagnostic::error(
            ERC_CYCLIC_HIERARCHY,
            format!("Recursive instantiation of sheet {name}"),
        ));
    }
    let mut report = ErcReport::from_diagnostics(diagnostics, limits.max_diagnostics, strict);
    // The limit bounds retained messages, never the number of faults or the verdict.
    report.truncated |= errors > report.error_count;
    report.error_count = errors;
    report.ok &= errors == 0;
    Ok(report)
}
