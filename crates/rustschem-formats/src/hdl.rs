// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! HDL interface codecs and non-destructive generated-symbol merge.
use regex::Regex;
use rustschem_core::{
    Diagnostic, LabelKind, ResourceLimits, SchemResult, erc::rail_kind, eval_param_expr, v2::*,
};
use rustschem_symbols::mixed::{artwork, block};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Shape {
    Scalar,
    Packed { left: i64, right: i64 },
}
#[derive(Debug, Deserialize)]
struct Port {
    name: String,
    direction: PortDirection,
    shape: Shape,
    width: u64,
    signed: bool,
}
#[derive(Debug, Deserialize)]
struct Interface {
    schema: String,
    ok: bool,
    module: String,
    ports: Vec<Port>,
    params: Vec<serde_json::Value>,
}

fn pin(name: &str, direction: PortDirection, discipline: Discipline) -> SymbolPinDef {
    let discipline = match rail_kind(name) {
        Some(LabelKind::Supply) => Discipline::Supply,
        Some(LabelKind::Ground) => Discipline::Ground,
        _ => discipline,
    };
    SymbolPinDef {
        port_id: name.into(),
        name: name.into(),
        direction,
        discipline,
        shape: PortShape::Scalar,
        signed: false,
        domain_id: None,
        pos: Default::default(),
        orientation: None,
    }
}
fn cell(name: &str, kind: CellKind, pins: Vec<SymbolPinDef>) -> SchemResult<Cell> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_$".contains(&b))
    {
        return Err(invalid("unsupported module name"));
    }
    let symbol = block(name, pins);
    Ok(Cell {
        schema: CELL_SCHEMA_V1.into(),
        id: name.into(),
        name: name.into(),
        kind,
        views: BTreeMap::new(),
        symbol: symbol.clone(),
        symbol_file: Some(format!("{name}.rsym")),
        symbol_file_sha256: None,
        generated: Some(symbol),
        rtl: None,
        va: None,
        parameters: vec![],
        requires_transient_qualification: false,
        dangling: vec![],
    })
}
pub fn rtl_interface(top: &str, json: &str, mut source: RtlSource) -> SchemResult<Cell> {
    let d: Interface = parse(json)?;
    check_schema(&d.schema, "rustsys.module-interface.v1")?;
    if !d.ok || d.module != top {
        return Err(invalid("RTL interface elaboration failed"));
    }
    let mut pins = Vec::new();
    for p in d.ports {
        let mut v = pin(&p.name, p.direction, Discipline::Logic);
        v.shape = match p.shape {
            Shape::Scalar => PortShape::Scalar,
            Shape::Packed { left, right } => PortShape::Packed { left, right },
        };
        if u64::from(v.shape.width()?) != p.width {
            return Err(invalid("inconsistent port width"));
        }
        v.signed = p.signed;
        pins.push(v)
    }
    let mut c = cell(top, CellKind::DigitalRtl, pins)?;
    source.parameters = d.params;
    source.interface_elaborated = true;
    c.views.insert(
        "rtl".into(),
        source
            .files
            .first()
            .ok_or_else(|| invalid("missing RTL file"))?
            .clone(),
    );
    c.rtl = Some(source);
    Ok(c)
}

pub fn strip_comments(text: &str) -> String {
    Regex::new(r#"(?s)"(?:\\.|[^"\\])*"|//[^\n]*|/\*.*?\*/"#)
        .unwrap()
        .replace_all(text, |caps: &regex::Captures<'_>| {
            if caps[0].starts_with('"') {
                caps[0].to_owned()
            } else {
                " ".to_owned()
            }
        })
        .into_owned()
}

/// Parse the declaration region, never the behavior. Unsupported expressions fail closed.
pub fn verilog_a(text: &str) -> SchemResult<Cell> {
    let text = strip_comments(text);
    let module = Regex::new(r"(?s)\bmodule\s+([a-zA-Z_]\w*)\s*\(([^()]*)\)\s*;").unwrap();
    let m = module
        .captures(&text)
        .ok_or_else(|| invalid("expected Verilog-A module header"))?;
    if module.find_iter(&text).count() != 1 {
        return Err(invalid("expected one Verilog-A module"));
    }
    let body = &text[m.get(0).unwrap().end()..];
    let declarations = Regex::new(r"\b(?:analog|endmodule)\b")
        .unwrap()
        .split(body)
        .next()
        .unwrap();
    let mut directions = BTreeMap::new();
    let mut electrical = BTreeSet::new();
    let mut names = Vec::new();
    let mut dir = None;
    let mut elec = false;
    for port in m[2].split(',') {
        let mut tokens = port.split_whitespace().collect::<Vec<_>>();
        let name = tokens.pop().ok_or_else(|| invalid("empty terminal"))?;
        if !tokens.is_empty() {
            dir = None;
            elec = false
        }
        for token in tokens {
            match token {
                "input" | "output" | "inout" => dir = Some(token),
                "electrical" => elec = true,
                _ => return Err(invalid(format!("unsupported terminal {token}"))),
            }
        }
        if let Some(d) = dir {
            directions.insert(name.to_string(), d.to_string());
        }
        if elec {
            electrical.insert(name.to_string());
        }
        names.push(name.to_string())
    }
    let mut parameters = Vec::new();
    let mut env = BTreeMap::new();
    let param=Regex::new(r"(?s)^parameter\s+(?:(real|integer|string)\s+)?(\w+)\s*=\s*(.+?)(\s+(?:from|exclude)\s+.*)?$").unwrap();
    for statement in declarations
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (kind, rest) = statement
            .split_once(char::is_whitespace)
            .unwrap_or((statement, ""));
        match kind {
            "input" | "output" | "inout" | "electrical" => {
                let rest = rest.trim();
                let both = rest.starts_with("electrical ");
                for n in rest
                    .trim_start_matches("electrical ")
                    .split(',')
                    .map(str::trim)
                {
                    if kind == "electrical" || both {
                        electrical.insert(n.to_string());
                    }
                    if kind != "electrical" {
                        directions.insert(n.into(), kind.into());
                    }
                }
            }
            "parameter" => {
                let p = param
                    .captures(statement)
                    .ok_or_else(|| invalid(format!("bad parameter {statement}")))?;
                let kind = p.get(1).map_or("real", |v| v.as_str());
                let name = p[2].to_string();
                let rhs = p[3].trim();
                let default = if kind == "string" {
                    ParamValue::Text(parse(rhs)?)
                } else {
                    let value = eval_param_expr(rhs, &env, &ResourceLimits::default())?;
                    env.insert(name.clone(), value.to_string());
                    if kind == "integer" {
                        if value.fract() != 0.0
                            || value < i32::MIN as f64
                            || value > i32::MAX as f64
                        {
                            return Err(invalid("invalid integer default"));
                        }
                        ParamValue::Integer(value as i64)
                    } else {
                        ParamValue::Real(value)
                    }
                };
                parameters.push(Parameter {
                    name,
                    kind: kind.into(),
                    default,
                    range: p.get(4).map(|s| s.as_str().trim().to_string()),
                })
            }
            _ => {}
        }
    }
    let mut pins = Vec::new();
    for n in names {
        if !electrical.contains(&n) {
            return Err(invalid(format!("non-electrical terminal {n}")));
        }
        let d = match directions.get(&n).map(String::as_str) {
            Some("input") => PortDirection::Input,
            Some("output") => PortDirection::Output,
            _ => PortDirection::Inout,
        };
        pins.push(pin(&n, d, Discipline::Electrical))
    }
    let mut cell = cell(&m[1], CellKind::VerilogA, pins)?;
    cell.parameters = parameters;
    cell.requires_transient_qualification =
        Regex::new(r"(\$bound_step|\b(cross|timer|transition|idt|absdelay|last_crossing))\s*\(")
            .unwrap()
            .is_match(body);
    Ok(cell)
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Merge {
    pub proposed_mappings: BTreeMap<String, Vec<String>>,
    pub dangling: Vec<Diagnostic>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}
/// Base is the previous generator output. Local owns artwork/placement and the new
/// generator owns electrical declarations. A rename is never applied heuristically.
pub fn merge_rtl(
    local: &mut Cell,
    new: Cell,
    wired: &BTreeSet<(String, Option<i64>)>,
) -> SchemResult<Merge> {
    let base = local
        .generated
        .as_ref()
        .ok_or_else(|| invalid("missing RTL baseline"))?;
    if base.id != new.id || local.symbol.id != new.id {
        return Err(invalid("cell identity changed"));
    }
    let mut report = Merge::default();
    let mut incoming = new.symbol.clone();
    let old: BTreeMap<_, _> = base.pins.iter().map(|p| (&p.port_id, p)).collect();
    let current: BTreeMap<_, _> = local.symbol.pins.iter().map(|p| (&p.port_id, p)).collect();
    let ids: BTreeSet<_> = incoming.pins.iter().map(|p| p.port_id.clone()).collect();
    let mut occupied: BTreeSet<_> = current.values().map(|p| p.pos).collect();
    for p in &mut incoming.pins {
        if let Some(prev) = old.get(&p.port_id) {
            let existing = current
                .get(&p.port_id)
                .ok_or_else(|| invalid(format!("missing local pin {}", p.port_id)))?;
            p.pos = existing.pos;
            p.orientation = existing.orientation;
            if existing.domain_id != prev.domain_id {
                p.domain_id = existing.domain_id.clone()
            }
            if existing.discipline != prev.discipline {
                p.discipline = existing.discipline
            }
            if prev.shape != p.shape {
                let next: BTreeSet<_> = p.shape.indices()?.into_iter().collect();
                for index in prev.shape.indices()? {
                    if !next.contains(&index) && wired.contains(&(p.port_id.clone(), index)) {
                        let mut d = Diagnostic::error(
                            "ERC_DANGLING_RTL_BIT",
                            format!(
                                "{} removed {}{}",
                                new.name,
                                p.name,
                                index.map_or_else(String::new, |i| format!("[{i}]"))
                            ),
                        );
                        d.pin = Some(p.port_id.clone());
                        d.net = Some(format!(
                            "{}{}",
                            p.name,
                            index.map_or_else(String::new, |i| format!("[{i}]"))
                        ));
                        report.dangling.push(d)
                    }
                }
            }
        } else {
            report.added.push(p.port_id.clone());
            while occupied.contains(&p.pos) {
                p.pos.y += 2 * rustschem_core::GRID_STEP_MGU
            }
            occupied.insert(p.pos);
        }
    }
    for prev in &base.pins {
        if !ids.contains(&prev.port_id) {
            report.removed.push(prev.port_id.clone());
            let mut d = Diagnostic::error(
                "ERC_DANGLING_RTL_PORT",
                format!("{} removed {}", new.name, prev.name),
            );
            d.pin = Some(prev.port_id.clone());
            if wired.iter().any(|(id, _)| id == &prev.port_id) {
                report.dangling.push(d);
            }
            let candidates: Vec<_> = incoming
                .pins
                .iter()
                .filter(|p| {
                    !old.contains_key(&p.port_id)
                        && prev.shape == p.shape
                        && prev.direction == p.direction
                })
                .map(|p| p.port_id.clone())
                .collect();
            if !candidates.is_empty() {
                report
                    .proposed_mappings
                    .insert(prev.port_id.clone(), candidates);
            }
        }
    }
    // Preserve visible order and all existing offsets even when the RTL list is reordered.
    let order: BTreeMap<_, _> = local
        .symbol
        .pins
        .iter()
        .enumerate()
        .map(|(i, p)| (&p.port_id, i))
        .collect();
    incoming
        .pins
        .sort_by_key(|p| order.get(&p.port_id).copied().unwrap_or(usize::MAX));
    let mut bbox = local.symbol.body.body_bbox;
    if !report.added.is_empty() {
        bbox = bbox.union(incoming.body.body_bbox);
    }
    incoming.body = if incoming.pins == local.symbol.pins || local.symbol.body != base.body {
        local.symbol.body.clone()
    } else {
        artwork(&incoming.pins, bbox)
    };
    let active = incoming
        .pins
        .iter()
        .map(|p| (&p.port_id, p.shape))
        .collect::<BTreeMap<_, _>>();
    local.dangling.retain(|d| {
        let Some(shape) = d.pin.as_ref().and_then(|id| active.get(id)) else {
            return true;
        };
        if d.code == "ERC_DANGLING_RTL_PORT" {
            return false;
        }
        let Some(signal) = d.net.as_deref().and_then(|n| n.parse::<SignalRef>().ok()) else {
            return true;
        };
        match (shape, signal) {
            (PortShape::Scalar, SignalRef::Whole(_)) => false,
            (&PortShape::Packed { left, right }, SignalRef::Bit { index, .. }) => {
                !(left.min(right)..=left.max(right)).contains(&index)
            }
            _ => true,
        }
    });
    local.symbol = incoming;
    local.generated = new.generated;
    local.rtl = new.rtl;
    local.dangling.extend(report.dangling.iter().cloned());
    Ok(report)
}
