// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room `Qucs-S` `.sch` XML-like tag format importer.
//!
//! Written from scratch against the publicly documented line-oriented syntax only; no `Qucs` /
//! `Qucs-S` source code or upstream fixture was consulted. Conventions:
//!
//! - **Sections**: `<Properties>`, `<Symbol>`, `<Components>`, `<Wires>`, `<Diagrams>`,
//!   `<Paintings>`; every entry is one `<...>` line with `"quoted"` values.
//! - **Coordinates**: 10 `Qucs` units = 1 grid step (`mgu = x * 1000`), `y` negated into the
//!   `+y`-up world.
//! - **Orientation**: `rotate` counts clockwise (on-screen) quarter turns and `mirror` flips the
//!   symbol across its horizontal axis before rotation: `T = R270^rotate ∘ Mx^mirror ∘ base`.
//! - **Two-terminal devices** (R, C, L, sources, Pac, diode) are horizontal at `rotate=0` with
//!   pin 1 (`+`) on the left and pins at ±30 units; `RustSchem` pins sit at ±2 grid steps, so a
//!   collinear 1-step stub from each `RustSchem` pin to its `Qucs` pin location is added. Wires,
//!   abutting pins, and ground symbols therefore connect exactly as drawn.
//! - **Zero silent drops**: every skipped section, property, or component yields a coded diagnostic.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rustschem_core::{
    AnalysisKind, AnalysisRec, InstanceRec, LabelKind, NetLabelRec, PinDirection, PointI64,
    PortRec, ResourceLimits, SchemError, SchemResult, SchematicDb, TransformD4, WireId, WireRec,
    parse_si_number,
};
use rustschem_symbols::SymbolLibrary;

use crate::xschem::{
    Diags, ImportResult, add_t_junctions, finalize_connectivity, materialize_wire_labels, unique_id,
};

/// `mgu` per `Qucs` coordinate unit (10 units = 1 grid step = 10_000 mgu).
const MGU_PER_UNIT: i64 = 1_000;
/// Distance of a `Qucs` two-terminal pin from the component origin, in `mgu` (30 units).
const QUCS_PIN_MGU: i64 = 30 * MGU_PER_UNIT;
/// Single-pulse period used to emulate `Vpulse` with a SPICE `PULSE` (relative to its end time).
const PULSE_PERIOD_FACTOR: f64 = 1.0e3;

fn syntax(line: usize, msg: &str) -> SchemError {
    SchemError::InvalidOp(format!("Qucs syntax error at line {line}: {msg}"))
}

/// One `<...>` entry split into bare words and `"quoted"` strings.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Bare(String),
    Quoted(String),
}

impl Tok {
    fn text(&self) -> &str {
        match self {
            Self::Bare(s) | Self::Quoted(s) => s,
        }
    }
}

fn tokenize(body: &str, line: usize) -> SchemResult<Vec<Tok>> {
    let mut out = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut s = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '"' {
                    closed = true;
                    break;
                }
                s.push(ch);
            }
            if !closed {
                return Err(syntax(line, "unterminated quoted string"));
            }
            out.push(Tok::Quoted(s));
        } else {
            let mut s = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() || ch == '"' {
                    break;
                }
                s.push(ch);
                chars.next();
            }
            out.push(Tok::Bare(s));
        }
    }
    Ok(out)
}

/// Strip the `<` `>` brackets of an entry line.
fn entry_body(line: &str) -> Option<&str> {
    line.strip_prefix('<')?.strip_suffix('>')
}

fn coord(tok: Option<&Tok>, line: usize, limits: &ResourceLimits) -> SchemResult<i64> {
    let t = tok.ok_or_else(|| syntax(line, "missing coordinate"))?;
    let v: i64 = t
        .text()
        .parse()
        .map_err(|_| syntax(line, &format!("invalid coordinate `{}`", t.text())))?;
    let m = v
        .checked_mul(MGU_PER_UNIT)
        .ok_or(SchemError::CoordOverflow {
            context: "qucs_import_coordinate",
        })?;
    limits.check_coord(m)?;
    Ok(m)
}

fn int(tok: Option<&Tok>) -> i64 {
    tok.and_then(|t| t.text().parse().ok()).unwrap_or(0)
}

/// Normalize a `Qucs` value with SI prefix and unit (`"1 kOhm"`, `"100 kHz"`, `"1 MHz"`) to a
/// SPICE number (`1k`, `100k`, `1meg`). Anything else (expressions, names) is kept verbatim.
pub(crate) fn qucs_value(raw: &str) -> String {
    let s = raw.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    if i == digits_start {
        return s.to_owned();
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        if j < bytes.len() && bytes[j].is_ascii_digit() {
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        }
    }
    let number = &s[..i];
    if number.parse::<f64>().is_err() {
        return s.to_owned();
    }
    let mut rest = s[i..].trim();
    const UNITS: [&str; 12] = [
        "Ohm", "ohm", "Ω", "Hz", "dBm", "F", "H", "V", "A", "s", "S", "W",
    ];
    for unit in UNITS {
        if let Some(stripped) = rest.strip_suffix(unit) {
            let p = stripped.trim();
            if p.is_empty() || prefix(p).is_some() {
                rest = p;
                break;
            }
        }
    }
    match prefix(rest) {
        Some(p) => format!("{number}{p}"),
        None if rest.is_empty() => number.to_owned(),
        None => s.to_owned(),
    }
}

fn prefix(p: &str) -> Option<&'static str> {
    Some(match p {
        "" => "",
        "E" => "e18",
        "P" => "e15",
        "T" => "t",
        "G" => "g",
        "M" => "meg",
        "k" => "k",
        "m" => "m",
        "u" | "µ" | "μ" => "u",
        "n" => "n",
        "p" => "p",
        "f" => "f",
        "a" => "a",
        _ => return None,
    })
}

/// Compact exact-enough decimal for derived values (time steps, pulse widths).
fn fmt_num(v: f64) -> String {
    let s = format!("{v:e}");
    match s.split_once('e') {
        Some((m, "0")) => m.to_owned(),
        _ => s,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// Horizontal two-terminal device with ±30-unit `Qucs` pins (`P` left).
    TwoTerminal,
    /// Pins placed by built-in geometry; reconciled by the generic stub pass.
    Other,
}

#[derive(Debug)]
struct Comp {
    ty: String,
    name: String,
    active: i64,
    origin: PointI64,
    mirror: bool,
    rotate: i64,
    props: Vec<String>,
    line: usize,
}

fn transform(rotate: i64, mirror: bool, shape: Shape) -> TransformD4 {
    let mut t = if shape == Shape::TwoTerminal {
        TransformD4::R90
    } else {
        TransformD4::R0
    };
    if mirror {
        t = TransformD4::Mx.compose(t);
    }
    for _ in 0..rotate.rem_euclid(4) {
        t = TransformD4::R270.compose(t);
    }
    t
}

#[derive(Debug)]
struct Builder<'l> {
    name: String,
    limits: &'l ResourceLimits,
    diags: Diags,
    wires: Vec<(PointI64, PointI64, Option<String>)>,
    instances: Vec<InstanceRec>,
    labels: Vec<NetLabelRec>,
    ports: Vec<PortRec>,
    params: BTreeMap<String, String>,
    analyses: Vec<AnalysisRec>,
    analysis_ids: BTreeSet<String>,
    refdes: BTreeSet<String>,
    auto: BTreeMap<String, usize>,
    adapted: usize,
    ignored_props: Vec<String>,
}

impl<'l> Builder<'l> {
    fn claim(&mut self, wanted: &str, prefix: &str) -> String {
        let base = if wanted.is_empty() || wanted == "*" {
            let n = self.auto.entry(prefix.to_owned()).or_insert(0);
            loop {
                *n += 1;
                let cand = format!("{prefix}{n}");
                if !self.refdes.contains(&cand) {
                    break cand;
                }
            }
        } else {
            wanted.to_owned()
        };
        let mut name = base.clone();
        let mut k = 2usize;
        while self.refdes.contains(&name) {
            name = format!("{base}_{k}");
            k += 1;
        }
        if name != base {
            self.diags.warn_at(
                "RSCHEM_QUCS_DUPLICATE_NAME",
                &name,
                format!("duplicate component name `{base}` renamed to `{name}`"),
            );
        }
        self.refdes.insert(name.clone());
        name
    }

    fn component(&mut self, c: Comp) -> SchemResult<()> {
        let p = |i: usize| c.props.get(i).map(String::as_str).unwrap_or_default();
        let v = |i: usize| qucs_value(p(i));
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        let note_ignored = |what: &str, ignored: &mut Vec<String>| {
            ignored.push(format!("{}.{what}", c.name));
        };
        let mut ignored = Vec::new();
        let (symbol, shape) = match c.ty.as_str() {
            "R" | "C" | "L" => {
                let (id, key) = match c.ty.as_str() {
                    "R" => ("analog_basic:res", "r"),
                    "C" => ("analog_basic:cap", "c"),
                    _ => ("analog_basic:ind", "l"),
                };
                params.insert(key.to_owned(), v(0));
                if matches!(c.ty.as_str(), "C" | "L") && !p(1).trim().is_empty() {
                    note_ignored("initial condition", &mut ignored);
                }
                (id, Shape::TwoTerminal)
            }
            "Vdc" => {
                params.insert("dc".to_owned(), v(0));
                ("analog_basic:vdc", Shape::TwoTerminal)
            }
            "Idc" => {
                params.insert("dc".to_owned(), v(0));
                ("analog_basic:idc", Shape::TwoTerminal)
            }
            "Vac" => {
                params.insert("ac_mag".to_owned(), v(0));
                if !p(2).trim().is_empty() {
                    params.insert("ac_phase".to_owned(), v(2));
                }
                note_ignored("f (large-signal frequency)", &mut ignored);
                if !matches!(p(3).trim(), "" | "0") {
                    self.diags.warn_at(
                        "RSCHEM_QUCS_PROPERTY_APPROXIMATED",
                        &c.name,
                        format!("Vac damping Theta=`{}` is not supported; ignored", p(3)),
                    );
                }
                ("analog_basic:vac", Shape::TwoTerminal)
            }
            "Vpulse" => {
                params.insert("v1".to_owned(), v(0));
                params.insert("v2".to_owned(), v(1));
                params.insert("td".to_owned(), v(2));
                params.insert("tr".to_owned(), v(4));
                params.insert("tf".to_owned(), v(5));
                match (parse_si_number(&v(2)), parse_si_number(&v(3))) {
                    (Ok(t1), Ok(t2)) if t2 >= t1 => {
                        params.insert("pw".to_owned(), fmt_num(t2 - t1));
                        params.insert(
                            "per".to_owned(),
                            fmt_num((t2.abs() + 1.0e-9) * PULSE_PERIOD_FACTOR),
                        );
                        self.diags.info(
                            "RSCHEM_QUCS_PULSE_MAPPED",
                            format!(
                                "{}: single Qucs pulse mapped to a SPICE PULSE with a period {PULSE_PERIOD_FACTOR}x its end time",
                                c.name
                            ),
                        );
                    }
                    _ => self.diags.warn_at(
                        "RSCHEM_QUCS_PROPERTY_APPROXIMATED",
                        &c.name,
                        format!(
                            "pulse window T1=`{}` T2=`{}` is not numeric; default width/period used",
                            p(2),
                            p(3)
                        ),
                    ),
                }
                ("analog_basic:vpulse", Shape::TwoTerminal)
            }
            "Pac" => {
                params.insert("num".to_owned(), v(0));
                params.insert("z0".to_owned(), v(1));
                if !p(3).trim().is_empty() {
                    params.insert("freq".to_owned(), v(3));
                }
                note_ignored("P (available power)", &mut ignored);
                ("rf_ems:rf_port", Shape::TwoTerminal)
            }
            "Diode" => {
                if !c.props.is_empty() {
                    self.diags.warn_at(
                        "RSCHEM_QUCS_MODEL_PARAMS_IGNORED",
                        &c.name,
                        "inline diode model parameters are not imported; the default `model` applies",
                    );
                }
                ("analog_basic:diode", Shape::TwoTerminal)
            }
            "BJT" | "_BJT" => {
                if c.props.len() > 1 {
                    self.diags.warn_at(
                        "RSCHEM_QUCS_MODEL_PARAMS_IGNORED",
                        &c.name,
                        "inline BJT model parameters are not imported; the default `model` applies",
                    );
                }
                if p(0).eq_ignore_ascii_case("pnp") {
                    ("analog_basic:pnp", Shape::Other)
                } else {
                    ("analog_basic:npn", Shape::Other)
                }
            }
            "MOSFET" | "_MOSFET" | "MOSFET_sub" => {
                if c.props.len() > 1 {
                    self.diags.warn_at(
                        "RSCHEM_QUCS_MODEL_PARAMS_IGNORED",
                        &c.name,
                        "inline MOSFET model parameters are not imported; the default `model` applies",
                    );
                }
                let pfet = p(0).eq_ignore_ascii_case("pfet");
                let four = c.ty == "MOSFET_sub";
                let id = match (pfet, four) {
                    (false, false) => "analog_basic:nmos_3t",
                    (true, false) => "analog_basic:pmos_3t",
                    (false, true) => "analog_basic:nmos_4t",
                    (true, true) => "analog_basic:pmos_4t",
                };
                (id, Shape::Other)
            }
            "OpAmp" => {
                params.insert("a0".to_owned(), v(0));
                if !p(1).trim().is_empty() {
                    note_ignored("Umax (output clamp)", &mut ignored);
                }
                ("analog_basic:opamp", Shape::Other)
            }
            "GND" => {
                let refdes = self.claim(if c.name == "*" { "" } else { &c.name }, "#GND");
                self.labels.push(NetLabelRec {
                    name: "gnd".to_owned(),
                    pos: c.origin,
                    kind: LabelKind::Ground,
                    bus_width: 1,
                    orientation: None,
                });
                return self.push(
                    c.line,
                    plain_instance(
                        refdes,
                        "analog_basic:gnd",
                        c.origin,
                        transform(c.rotate, c.mirror, Shape::Other),
                    ),
                );
            }
            "Port" => {
                let refdes = self.claim(&format!("#{}", c.name), "#P");
                self.ports.push(PortRec {
                    name: c.name.clone(),
                    direction: PinDirection::InOut,
                    pos: c.origin,
                    bus_width: 1,
                    orientation: None,
                });
                self.limits
                    .check_usize("ports", self.ports.len(), self.limits.max_ports)?;
                return self.push(
                    c.line,
                    plain_instance(
                        refdes,
                        "analog_basic:port_inout",
                        c.origin,
                        transform(c.rotate, c.mirror, Shape::Other),
                    ),
                );
            }
            "Eqn" => {
                self.equation(&c);
                return Ok(());
            }
            t if t.starts_with('.') => {
                self.analysis(&c);
                return Ok(());
            }
            other => {
                self.diags.warn_at(
                    "RSCHEM_QUCS_UNKNOWN_COMPONENT",
                    &c.name,
                    format!(
                        "line {}: component type `{other}` has no built-in equivalent; skipped",
                        c.line
                    ),
                );
                return Ok(());
            }
        };
        self.ignored_props.extend(ignored);
        let symbols = SymbolLibrary::builtin();
        let prefix = symbols
            .get(symbol)
            .map_or_else(|| "X".to_owned(), |d| d.refdes_prefix.clone());
        let refdes = self.claim(&c.name, &prefix);
        let t = transform(c.rotate, c.mirror, shape);
        let mut inst = plain_instance(refdes.clone(), symbol, c.origin, t);
        params.retain(|_, v| !v.is_empty());
        inst.params = params;
        match c.active {
            1 => {}
            0 => {
                inst.spice_ignore = true;
                self.diags.info(
                    "RSCHEM_QUCS_INACTIVE_COMPONENT",
                    format!("{refdes}: deactivated component imported with spice_ignore"),
                );
            }
            other => {
                inst.spice_ignore = true;
                self.diags.warn_at(
                    "RSCHEM_QUCS_PROPERTY_APPROXIMATED",
                    &refdes,
                    format!(
                        "component state `{other}` (e.g. shorted) approximated as spice_ignore"
                    ),
                );
            }
        }
        if shape == Shape::TwoTerminal {
            // Collinear stubs from the RustSchem pins (±2 grid) to the Qucs pins (±30 units).
            for (local_rs, local_q) in [
                (PointI64::new(0, 20_000), PointI64::new(0, QUCS_PIN_MGU)),
                (PointI64::new(0, -20_000), PointI64::new(0, -QUCS_PIN_MGU)),
            ] {
                let a = t.apply_to_world(local_rs, c.origin)?;
                let b = t.apply_to_world(local_q, c.origin)?;
                self.wires.push((a, b, None));
            }
            self.adapted += 1;
        }
        self.push(c.line, inst)
    }

    fn push(&mut self, _line: usize, inst: InstanceRec) -> SchemResult<()> {
        self.instances.push(inst);
        self.limits
            .check_usize("instances", self.instances.len(), self.limits.max_instances)
    }

    fn equation(&mut self, c: &Comp) {
        for (i, prop) in c.props.iter().enumerate() {
            match prop.split_once('=') {
                Some((k, v)) if valid_ident(k.trim()) && !v.trim().is_empty() => {
                    self.params
                        .insert(k.trim().to_owned(), qucs_value(v.trim()));
                }
                _ if i + 1 == c.props.len() && matches!(prop.as_str(), "yes" | "no") => {}
                _ => self.diags.warn_at(
                    "RSCHEM_QUCS_EQUATION_IGNORED",
                    &c.name,
                    format!("equation entry `{prop}` is not a `name=expr` binding; ignored"),
                ),
            }
        }
    }

    fn analysis(&mut self, c: &Comp) {
        let p = |i: usize| c.props.get(i).map(String::as_str).unwrap_or_default();
        let v = |i: usize| qucs_value(p(i));
        let id_base = {
            let lower = c.name.to_ascii_lowercase();
            if valid_ident(&lower) {
                lower
            } else {
                c.ty.trim_start_matches('.').to_ascii_lowercase()
            }
        };
        let mut cfg: BTreeMap<String, serde_json::Value> = BTreeMap::new();
        let bad = |diags: &mut Diags, why: &str| {
            diags.warn_at(
                "RSCHEM_QUCS_UNSUPPORTED_ANALYSIS",
                &c.name,
                format!("line {}: `{}` {why}; skipped", c.line, c.ty),
            );
        };
        let kind = match c.ty.as_str() {
            ".DC" => AnalysisKind::Op,
            ".AC" | ".SP" => {
                if !self.sweep(c, &mut cfg) {
                    return;
                }
                if c.ty == ".AC" {
                    AnalysisKind::Ac
                } else {
                    AnalysisKind::Sp
                }
            }
            ".TR" => {
                let (start, stop, n) = (v(1), v(2), p(3).trim().parse::<u64>().ok());
                let step = match (parse_si_number(&start), parse_si_number(&stop), n) {
                    (Ok(a), Ok(b), Some(n)) if n >= 2 && b > a => fmt_num((b - a) / (n - 1) as f64),
                    _ => {
                        bad(&mut self.diags, "has a non-numeric time window");
                        return;
                    }
                };
                cfg.insert("t_step".to_owned(), step.into());
                cfg.insert("t_stop".to_owned(), stop.into());
                if parse_si_number(&start).is_ok_and(|s| s != 0.0) {
                    cfg.insert("t_start".to_owned(), start.into());
                }
                if p(0) != "lin" {
                    self.diags.warn_at(
                        "RSCHEM_QUCS_PROPERTY_APPROXIMATED",
                        &c.name,
                        format!("transient grid `{}` approximated by a uniform step", p(0)),
                    );
                }
                if c.props.len() > 18 && p(18) == "no" {
                    cfg.insert("uic".to_owned(), true.into());
                }
                AnalysisKind::Tran
            }
            ".SW" => {
                let (start, stop, n) = (v(3), v(4), p(5).trim().parse::<u64>().ok());
                let step = match (parse_si_number(&start), parse_si_number(&stop), n) {
                    (Ok(a), Ok(b), Some(n)) if n >= 2 => fmt_num((b - a) / (n - 1) as f64),
                    _ => {
                        bad(&mut self.diags, "has a non-numeric sweep");
                        return;
                    }
                };
                cfg.insert("source".to_owned(), p(2).into());
                cfg.insert("start".to_owned(), start.into());
                cfg.insert("stop".to_owned(), stop.into());
                cfg.insert("step".to_owned(), step.into());
                AnalysisKind::Dc
            }
            _ => {
                bad(&mut self.diags, "has no RustSchem analysis equivalent");
                return;
            }
        };
        let id = unique_id(&id_base, &mut self.analysis_ids);
        self.analyses.push(AnalysisRec {
            id,
            kind,
            enabled: c.active != 0,
            config: cfg,
        });
    }

    /// `.AC` / `.SP` frequency sweep (`Type Start Stop Points`).
    fn sweep(&mut self, c: &Comp, cfg: &mut BTreeMap<String, serde_json::Value>) -> bool {
        let p = |i: usize| c.props.get(i).map(String::as_str).unwrap_or_default();
        let (start, stop) = (qucs_value(p(1)), qucs_value(p(2)));
        let Some(points) = p(3).trim().parse::<u64>().ok().filter(|n| *n >= 1) else {
            self.diags.warn_at(
                "RSCHEM_QUCS_UNSUPPORTED_ANALYSIS",
                &c.name,
                format!(
                    "`{}` point count `{}` is not an integer; skipped",
                    c.ty,
                    p(3)
                ),
            );
            return false;
        };
        cfg.insert("f_start".to_owned(), start.clone().into());
        cfg.insert("f_stop".to_owned(), stop.clone().into());
        match p(0) {
            "lin" => {
                cfg.insert("sweep".to_owned(), "lin".into());
                cfg.insert("points".to_owned(), points.into());
            }
            "log" => {
                let per_decade = match (parse_si_number(&start), parse_si_number(&stop)) {
                    (Ok(a), Ok(b)) if a > 0.0 && b > a && points >= 2 => {
                        let decades = (b / a).log10();
                        let exact = (points - 1) as f64 / decades;
                        let rounded = exact.round().max(1.0);
                        if (exact - rounded).abs() > 1e-9 {
                            self.diags.info(
                                "RSCHEM_QUCS_SWEEP_ROUNDED",
                                format!(
                                    "{}: {points} log points over {decades:.3} decades rounded to {rounded} points/decade",
                                    c.name
                                ),
                            );
                        }
                        rounded as u64
                    }
                    _ => {
                        self.diags.warn_at(
                            "RSCHEM_QUCS_UNSUPPORTED_ANALYSIS",
                            &c.name,
                            "log sweep needs numeric 0 < start < stop; skipped",
                        );
                        return false;
                    }
                };
                cfg.insert("sweep".to_owned(), "dec".into());
                cfg.insert("points_per_decade".to_owned(), per_decade.into());
                cfg.insert("qucs_points".to_owned(), points.into());
            }
            other => {
                self.diags.warn_at(
                    "RSCHEM_QUCS_UNSUPPORTED_ANALYSIS",
                    &c.name,
                    format!("`{other}` sweep type is not supported; skipped"),
                );
                return false;
            }
        }
        true
    }

    fn finish(mut self) -> SchemResult<ImportResult> {
        let mut db = SchematicDb::new(self.name.clone(), None);
        let mut labs: HashMap<WireId, String> = HashMap::new();
        for (p0, p1, lab) in std::mem::take(&mut self.wires) {
            let id = db.add_wire(WireRec {
                p0,
                p1,
                net_hint: None,
                bus_width: 1,
                locked: false,
            });
            if let Some(l) = lab {
                labs.insert(id, l);
            }
        }
        self.limits
            .check_usize("wires", db.wires.len(), self.limits.max_wires)?;
        add_t_junctions(&mut db, &HashSet::new());
        for l in std::mem::take(&mut self.labels) {
            db.add_label(l);
        }
        for p in std::mem::take(&mut self.ports) {
            db.add_port(p);
        }
        materialize_wire_labels(&mut db, labs)?;
        for inst in std::mem::take(&mut self.instances) {
            db.add_instance(inst)?;
        }
        db.params = std::mem::take(&mut self.params);
        for a in std::mem::take(&mut self.analyses) {
            db.upsert_analysis(a);
        }
        if self.adapted > 0 {
            self.diags.info(
                "RSCHEM_QUCS_PIN_ADAPTED",
                format!(
                    "{} two-terminal component(s) bridged from the Qucs ±30-unit pin pitch to RustSchem pins with collinear stubs",
                    self.adapted
                ),
            );
        }
        if !self.ignored_props.is_empty() {
            self.diags.info(
                "RSCHEM_QUCS_PROPERTY_IGNORED",
                format!(
                    "secondary properties without a RustSchem parameter not imported: {}",
                    self.ignored_props.join(", ")
                ),
            );
        }
        let symbols = SymbolLibrary::builtin();
        finalize_connectivity(
            &mut db,
            &symbols,
            &BTreeSet::new(),
            "RSCHEM_QUCS_PIN_STUB",
            &mut self.diags,
        )?;
        let db = SchematicDb::from_doc(&db.to_canonical_doc(), self.limits)?;
        Ok(ImportResult {
            db,
            diagnostics: self.diags.finish(),
        })
    }
}

fn plain_instance(
    refdes: String,
    symbol: &str,
    origin: PointI64,
    transform: TransformD4,
) -> InstanceRec {
    InstanceRec {
        refdes,
        symbol: symbol.to_owned(),
        subsheet: None,
        variant: None,
        origin,
        transform,
        params: BTreeMap::new(),
        pin_nets: BTreeMap::new(),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}

fn valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_component(toks: &[Tok], line: usize, limits: &ResourceLimits) -> SchemResult<Comp> {
    if toks.len() < 9 {
        return Err(syntax(line, "component entry needs at least 9 fields"));
    }
    let x = coord(toks.get(3), line, limits)?;
    let y = coord(toks.get(4), line, limits)?;
    Ok(Comp {
        ty: toks[0].text().to_owned(),
        name: toks[1].text().to_owned(),
        active: int(toks.get(2)),
        origin: PointI64::new(
            x,
            y.checked_neg().ok_or(SchemError::CoordOverflow {
                context: "qucs_import_coordinate",
            })?,
        ),
        mirror: int(toks.get(7)) != 0,
        rotate: int(toks.get(8)),
        props: toks[9..]
            .iter()
            .filter_map(|t| match t {
                Tok::Quoted(s) => Some(s.clone()),
                Tok::Bare(_) => None,
            })
            .collect(),
        line,
    })
}

const SECTIONS: [&str; 6] = [
    "Properties",
    "Symbol",
    "Components",
    "Wires",
    "Diagrams",
    "Paintings",
];

/// Import a `Qucs-S` `.sch` document into a canonical `SchematicDb` (including components,
/// wires, equations, and simulation analysis blocks).
pub fn import_qucs_str(
    input: &str,
    name: &str,
    limits: &ResourceLimits,
) -> SchemResult<ImportResult> {
    limits.check_usize("file_bytes", input.len(), limits.max_file_bytes)?;
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut lines = input.lines().enumerate().map(|(i, l)| (i + 1, l.trim()));
    let header = lines.by_ref().find(|(_, l)| !l.is_empty());
    let version = header
        .and_then(|(_, l)| entry_body(l))
        .and_then(|b| b.strip_prefix("Qucs Schematic"))
        .map(str::trim)
        .ok_or_else(|| {
            SchemError::InvalidOp(format!(
                "{name}: not a Qucs schematic (missing `<Qucs Schematic VERSION>` header)"
            ))
        })?;
    let mut b = Builder {
        name: name.to_owned(),
        limits,
        diags: Diags::new(limits, name),
        wires: Vec::new(),
        instances: Vec::new(),
        labels: Vec::new(),
        ports: Vec::new(),
        params: BTreeMap::new(),
        analyses: Vec::new(),
        analysis_ids: BTreeSet::new(),
        refdes: BTreeSet::new(),
        auto: BTreeMap::new(),
        adapted: 0,
        ignored_props: Vec::new(),
    };
    if version.is_empty() {
        b.diags
            .warn("RSCHEM_QUCS_VERSION", "Qucs header carries no version");
    }
    let mut section: Option<String> = None;
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut properties = 0usize;
    for (ln, line) in lines {
        if line.is_empty() {
            continue;
        }
        let Some(cur) = section.clone() else {
            match entry_body(line) {
                Some(body) if !body.starts_with('/') && !body.contains(char::is_whitespace) => {
                    if !SECTIONS.contains(&body) {
                        b.diags.warn(
                            "RSCHEM_QUCS_UNKNOWN_SECTION",
                            format!("line {ln}: unknown section `<{body}>` skipped"),
                        );
                    }
                    section = Some(body.to_owned());
                }
                _ => b.diags.warn(
                    "RSCHEM_QUCS_UNKNOWN_RECORD",
                    format!("line {ln}: text outside any section ignored"),
                ),
            }
            continue;
        };
        if line == format!("</{cur}>") {
            section = None;
            continue;
        }
        match cur.as_str() {
            "Components" => {
                let body = entry_body(line)
                    .ok_or_else(|| syntax(ln, "component entry must be `<...>`"))?;
                let toks = tokenize(body, ln)?;
                let comp = parse_component(&toks, ln, limits)?;
                b.component(comp)?;
            }
            "Wires" => {
                let body =
                    entry_body(line).ok_or_else(|| syntax(ln, "wire entry must be `<...>`"))?;
                let toks = tokenize(body, ln)?;
                let x1 = coord(toks.first(), ln, limits)?;
                let y1 = coord(toks.get(1), ln, limits)?;
                let x2 = coord(toks.get(2), ln, limits)?;
                let y2 = coord(toks.get(3), ln, limits)?;
                let lab = match toks.get(4) {
                    Some(Tok::Quoted(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                    _ => None,
                };
                b.wires
                    .push((PointI64::new(x1, -y1), PointI64::new(x2, -y2), lab));
                limits.check_usize("wires", b.wires.len(), limits.max_wires)?;
            }
            "Properties" => properties += 1,
            other => *skipped.entry(other.to_owned()).or_default() += 1,
        }
    }
    if let Some(cur) = section {
        return Err(SchemError::InvalidOp(format!(
            "{name}: section `<{cur}>` is not closed"
        )));
    }
    if properties > 0 {
        b.diags.info(
            "RSCHEM_QUCS_SECTION_SKIPPED",
            format!("{properties} `<Properties>` view/dataset settings not imported"),
        );
    }
    for (sec, n) in skipped {
        b.diags.info(
            "RSCHEM_QUCS_SECTION_SKIPPED",
            format!("`<{sec}>` section ({n} line(s)) has no electrical meaning; not imported"),
        );
    }
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_normalize_units_and_prefixes() {
        assert_eq!(qucs_value("1 kOhm"), "1k");
        assert_eq!(qucs_value("100 kHz"), "100k");
        assert_eq!(qucs_value("2.2 MHz"), "2.2meg");
        assert_eq!(qucs_value("1 uF"), "1u");
        assert_eq!(qucs_value("5 ms"), "5m");
        assert_eq!(qucs_value("50 Ohm"), "50");
        assert_eq!(qucs_value("1e-3"), "1e-3");
        assert_eq!(qucs_value("1 V"), "1");
        assert_eq!(qucs_value("3 fF"), "3f");
        assert_eq!(qucs_value("Rval"), "Rval");
        assert_eq!(qucs_value("2*R"), "2*R");
    }

    #[test]
    fn two_terminal_orientation_puts_plus_left_then_on_top() {
        let t0 = transform(0, false, Shape::TwoTerminal);
        assert_eq!(
            t0.apply_point(PointI64::new(0, 20_000)).unwrap(),
            PointI64::new(-20_000, 0)
        );
        let t1 = transform(1, false, Shape::TwoTerminal);
        assert_eq!(
            t1.apply_point(PointI64::new(0, 20_000)).unwrap(),
            PointI64::new(0, 20_000)
        );
    }

    #[test]
    fn hostile_qucs_inputs_fail_with_coded_errors() {
        let lim = ResourceLimits::default();
        let head = "<Qucs Schematic 26.1.1>\n<Components>\n";
        for body in [
            "  <R R1 1 0 0>\n</Components>\n",
            "  <R R1 1 0 0 0 0 0 0 \"1 kOhm>\n</Components>\n",
            "  <R R1 1 99999999999999999 0 0 0 0 0 \"1\" 1>\n</Components>\n",
            "  <R R1 1 0 0 0 0 0 0 \"1\" 1>\n",
        ] {
            let src = format!("{head}{body}");
            assert!(import_qucs_str(&src, "h", &lim).is_err(), "{src}");
        }
        let tight = ResourceLimits {
            max_file_bytes: 4,
            ..ResourceLimits::default()
        };
        let err = import_qucs_str(head, "h", &tight).unwrap_err();
        assert_eq!(err.code(), "RSCHEM_RESOURCE_LIMIT");
    }

    #[test]
    fn rejects_non_qucs_input() {
        let err = import_qucs_str("v {xschem}", "x", &ResourceLimits::default()).unwrap_err();
        assert_eq!(err.code(), "RSCHEM_INVALID_OP");
    }
}
