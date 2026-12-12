// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Two-pass SPICE and CDL import. Resolve calls only after every formal port list is known.

#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use rustschem_core::{
    AnalysisKind, AnalysisRec, Diagnostic, InstanceRec, PinDirection, PointI64, PortRec,
    ResourceLimits, SchemError, SchemResult, SchematicDb, erc::rail_kind,
};

use crate::netlist::sheet_order;
use crate::xschem::ImportResult;

type Params = BTreeMap<String, String>;

/// Parse a SPICE or CDL netlist string into a canonical `SchematicDb` with `pin_nets`,
/// subsheets, parameters, and analyses populated.
pub fn import_spice_str(
    input: &str,
    name: &str,
    limits: &ResourceLimits,
) -> SchemResult<ImportResult> {
    limits.check_usize("file_bytes", input.len(), limits.max_file_bytes)?;
    let mut deck = Deck {
        sheets: vec![SchematicDb::new(name, None)],
        stack: vec![0],
        queued: vec![0],
        definitions: BTreeMap::new(),
        calls: Vec::new(),
        diagnostics: Vec::new(),
        limits,
    };
    let mut pending = String::new();
    let mut line_no = 0;
    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['*', ';', '$']) {
            continue;
        }
        let line = uncomment(line);
        if let Some(rest) = line.strip_prefix('+') {
            if pending.is_empty() {
                deck.unsupported(index + 1, "+")?;
            } else {
                pending.push(' ');
                pending.push_str(rest.trim());
            }
        } else {
            if !pending.is_empty() {
                deck.card(line_no, &pending)?;
                pending.clear();
            }
            line_no = index + 1;
            pending.push_str(line);
        }
    }
    if !pending.is_empty() {
        deck.card(line_no, &pending)?;
    }
    deck.finish()
}

fn uncomment(line: &str) -> &str {
    let mut quote = None;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if matches!(c, '\'' | '"') => quote = Some(c),
            None if matches!(c, ';' | '$') => return &line[..i],
            _ => {}
        }
    }
    line
}

// Keep quoted values, brace expressions and source waveforms intact. Separating '='
// explicitly accepts both W=1u and W = {two * unit} without rewriting the expression.
fn tokens(line: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote = None;
    for (i, c) in line.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '{' | '(' => depth += 1,
            '}' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 && (c.is_whitespace() || c == '=' || c == ',') => {
                if start < i {
                    words.push(&line[start..i]);
                }
                if c == '=' {
                    words.push("=");
                }
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    if start < line.len() {
        words.push(&line[start..]);
    }
    words
}

fn fields<'a>(words: &[&'a str]) -> Option<(Vec<&'a str>, Params)> {
    let mut values = Vec::new();
    let mut params = Params::new();
    let mut iter = words.iter().copied().peekable();
    while let Some(key) = iter.next() {
        if key == "=" {
            return None;
        }
        if iter.next_if_eq(&"=").is_some() {
            params.insert(key.to_owned(), iter.next()?.to_owned());
        } else if !key.eq_ignore_ascii_case("params:") && key != "/" {
            values.push(key);
        }
    }
    Some((values, params))
}

struct Definition {
    name: String,
    pins: Vec<String>,
}

struct Call {
    line: usize,
    sheet: usize,
    refdes: String,
    master: String,
    nets: Vec<String>,
    params: Params,
}

struct Deck<'a> {
    sheets: Vec<SchematicDb>,
    stack: Vec<usize>,
    queued: Vec<usize>,
    definitions: BTreeMap<String, Definition>,
    calls: Vec<Call>,
    diagnostics: Vec<Diagnostic>,
    limits: &'a ResourceLimits,
}

impl Deck<'_> {
    fn unsupported(&mut self, line: usize, head: &str) -> SchemResult<()> {
        self.limits.check_usize(
            "diagnostics",
            self.diagnostics.len() + 1,
            self.limits.max_diagnostics,
        )?;
        self.diagnostics.push(Diagnostic::warning(
            "RSCHEM_SPICE_UNSUPPORTED_CARD",
            format!("Line {line}: unsupported or malformed card `{head}`"),
        ));
        Ok(())
    }

    fn card(&mut self, line: usize, text: &str) -> SchemResult<()> {
        let words = tokens(text);
        let Some((&head, tail)) = words.split_first() else {
            return Ok(());
        };
        let Some((mut args, params)) = fields(tail) else {
            return self.unsupported(line, head);
        };
        let index = self.stack[self.stack.len() - 1];
        let sheet = &mut self.sheets[index];
        let key = head.to_ascii_lowercase();
        match key.as_str() {
            ".subckt" if !args.is_empty() => {
                self.limits
                    .check_usize("sheets", self.sheets.len(), self.limits.max_sheets)?;
                self.limits.check_usize(
                    "hierarchy_depth",
                    self.stack.len() - 1,
                    self.limits.max_hierarchy_depth,
                )?;
                let name = args[0];
                let pins = &args[1..];
                self.limits
                    .check_usize("ports", pins.len(), self.limits.max_ports)?;
                let mut sub = SchematicDb::new(name, None);
                sub.params = params;
                let mut seen = BTreeSet::new();
                for (i, &pin) in pins.iter().enumerate() {
                    if !seen.insert(pin.to_ascii_lowercase()) {
                        return Err(SchemError::InvalidOp(format!(
                            "duplicate port {name}.{pin}"
                        )));
                    }
                    // Distinct provisional port positions avoid shorting formal nets before placement.
                    let pos = PointI64::from_grid(-8, i as i64 * 2)?;
                    self.limits.check_coord(pos.x)?;
                    self.limits.check_coord(pos.y)?;
                    sub.add_port(PortRec {
                        name: pin.into(),
                        direction: if rail_kind(pin).is_some() {
                            PinDirection::Power
                        } else {
                            PinDirection::InOut
                        },
                        pos,
                        bus_width: 1,
                        orientation: None,
                    });
                }
                let definition = Definition {
                    name: name.into(),
                    pins: pins.iter().map(|p| (*p).into()).collect(),
                };
                if self
                    .definitions
                    .insert(name.to_ascii_lowercase(), definition)
                    .is_some()
                {
                    return Err(SchemError::InvalidOp(format!("duplicate .subckt {name}")));
                }
                self.queued.push(0);
                self.stack.push(self.sheets.len());
                self.sheets.push(sub);
            }
            ".ends" if self.stack.len() > 1 => {
                if args
                    .first()
                    .is_some_and(|s| !s.eq_ignore_ascii_case(&sheet.name))
                {
                    return Err(SchemError::InvalidOp(format!(
                        "line {line}: mismatched .ends"
                    )));
                }
                self.stack.pop();
            }
            ".end" => {}
            ".param" if args.is_empty() && !params.is_empty() => sheet.params.extend(params),
            ".op" | ".dc" | ".ac" | ".tran" | ".noise" | ".sp" => {
                let Some(rec) = analysis(&key[1..], &args, line) else {
                    return self.unsupported(line, head);
                };
                self.limits.check_usize(
                    "analyses",
                    sheet.analyses.len() + 1,
                    self.limits.max_analyses,
                )?;
                sheet.analyses.insert(rec);
            }
            _ if key.starts_with('x') && !args.is_empty() => {
                // Enforce the budget before retaining forward references, including
                // calls that might ultimately resolve to an unknown master.
                self.queued[index] += 1;
                self.limits.check_usize(
                    "instances",
                    sheet.instances.len() + self.queued[index],
                    self.limits.max_instances,
                )?;
                let master = args.pop().unwrap_or_default();
                self.calls.push(Call {
                    line,
                    sheet: index,
                    refdes: head.into(),
                    master: master.into(),
                    nets: args.into_iter().map(String::from).collect(),
                    params,
                });
            }
            _ => {
                let Some(inst) = device(head, &args, params) else {
                    return self.unsupported(line, head);
                };
                self.limits.check_usize(
                    "instances",
                    sheet.instances.len() + self.queued[index] + 1,
                    self.limits.max_instances,
                )?;
                sheet.add_instance(inst)?;
            }
        }
        Ok(())
    }

    fn finish(mut self) -> SchemResult<ImportResult> {
        if self.stack.len() != 1 {
            return Err(SchemError::InvalidOp("unterminated .subckt".into()));
        }
        for call in std::mem::take(&mut self.calls) {
            let master = call.master.to_ascii_lowercase();
            let nets: Vec<_> = call.nets.iter().map(String::as_str).collect();
            let inst = if let Some(def) = self.definitions.get(&master) {
                if def.pins.len() != nets.len() {
                    return Err(SchemError::InvalidOp(format!(
                        "line {}: {} expects {} pins, got {}",
                        call.line,
                        def.name,
                        def.pins.len(),
                        nets.len()
                    )));
                }
                let mut inst = instance(
                    &call.refdes,
                    &format!("sheet:{}", def.name),
                    def.pins.iter().map(String::as_str),
                    &nets,
                    call.params,
                );
                inst.subsheet = Some(def.name.clone());
                inst
            } else if let Some((id, pins)) = pdk_device(&master)
                && fits(pins, nets.len())
            {
                primitive(&call.refdes, id, pins, &nets, call.params)
            } else {
                self.unsupported(call.line, &format!("{} {}", call.refdes, call.master))?;
                continue;
            };
            self.sheets[call.sheet].add_instance(inst)?;
        }
        let mut db = self.sheets.remove(0);
        if db.instances.is_empty()
            && let Some(mut top) = self.sheets.pop()
        {
            db.params.append(&mut top.params);
            top.params = db.params;
            for (_, analysis) in db.analyses.iter() {
                top.analyses.insert(analysis.clone());
            }
            self.limits
                .check_usize("analyses", top.analyses.len(), self.limits.max_analyses)?;
            db = top;
        }
        self.limits
            .check_usize("sheets", self.sheets.len() + 1, self.limits.max_sheets)?;
        for mut sub in self.sheets {
            sub.pdk = infer_pdk([&sub]);
            db.subsheets.insert(sub.name.clone(), sub);
        }
        db.pdk = infer_pdk(std::iter::once(&db).chain(db.subsheets.values()));
        let (_, depth) = sheet_order(&db)?;
        self.limits
            .check_usize("hierarchy_depth", depth, self.limits.max_hierarchy_depth)?;
        Ok(ImportResult {
            db,
            diagnostics: self.diagnostics,
        })
    }
}

fn infer_pdk<'a>(sheets: impl IntoIterator<Item = &'a SchematicDb>) -> Option<String> {
    let mut found = None;
    for (_, inst) in sheets.into_iter().flat_map(|db| db.instances.iter()) {
        let pdk = match inst.symbol.split_once(':')?.0 {
            "ihp" => "ihp-sg13g2",
            "sky130" => "sky130A",
            "gf180" => "gf180mcuD",
            _ => continue,
        };
        if found.is_some_and(|prev| prev != pdk) {
            return None;
        }
        found = Some(pdk);
    }
    found.map(String::from)
}

const MOS: &[&str] = &["D", "G", "S", "B"];
const BJT: &[&str] = &["C", "B", "E"];
const PN: &[&str] = &["P", "N"];
/// IHP foundry models with a trailing substrate terminal `bn` (`npn13G2 c b e bn`,
/// `rhigh 1 2 bn`, `cap_rfcmim PLUS MINUS bn`). LVS/CDL cards usually omit it.
const HBT_BN: &[&str] = &["C", "B", "E", "BN"];
const PN_BN: &[&str] = &["P", "N", "BN"];

/// Whether a card with `count` nodes fits `pins`, allowing an omitted trailing substrate `BN`.
fn fits(pins: &[&str], count: usize) -> bool {
    count == pins.len() || (pins.last() == Some(&"BN") && count + 1 == pins.len())
}

fn pdk_device(model: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match model {
        "sg13_lv_nmos" => ("ihp:sg13_lv_nmos", MOS),
        "sg13_lv_pmos" => ("ihp:sg13_lv_pmos", MOS),
        "sg13_hv_nmos" => ("ihp:sg13_hv_nmos", MOS),
        "sg13_hv_pmos" => ("ihp:sg13_hv_pmos", MOS),
        "npn13g2" => ("ihp:npn13G2", HBT_BN),
        "rhigh" => ("ihp:rhigh", PN_BN),
        "rppd" => ("ihp:rppd", PN_BN),
        "cap_cmim" | "cmim" => ("ihp:cmim", PN),
        "cap_rfcmim" | "rfcmim" => ("ihp:rfcmim", PN_BN),
        "inductor2" => ("ihp:inductor2", PN),
        "inductor3" => ("ihp:inductor3", &["P", "N", "CT"]),
        "sky130_fd_pr__nfet_01v8" | "nfet_01v8" => ("sky130:nfet_01v8", MOS),
        "sky130_fd_pr__pfet_01v8" | "pfet_01v8" => ("sky130:pfet_01v8", MOS),
        "sky130_fd_pr__res_high_po" => ("sky130:res_high_po", &["P", "N", "B"]),
        "sky130_fd_pr__cap_mim_m3_1" => ("sky130:cap_mim_m3", PN),
        "nfet_03v3" => ("gf180:nfet_03v3", MOS),
        "pfet_03v3" => ("gf180:pfet_03v3", MOS),
        _ => return None,
    })
}

fn instance<'a>(
    refdes: &str,
    id: &str,
    pins: impl Iterator<Item = &'a str>,
    nets: &[&str],
    params: Params,
) -> InstanceRec {
    InstanceRec {
        refdes: refdes.into(),
        symbol: id.into(),
        params,
        pin_nets: pins
            .zip(nets)
            .map(|(pin, net)| (pin.into(), (*net).into()))
            .collect(),
        subsheet: None,
        variant: None,
        origin: Default::default(),
        transform: Default::default(),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}

fn primitive(head: &str, id: &str, pins: &[&str], nets: &[&str], params: Params) -> InstanceRec {
    let params = params
        .into_iter()
        .map(|(key, value)| {
            let key = match key.to_ascii_lowercase().as_str() {
                "nx" => "Nx".into(),
                "m" if id.starts_with("sky130:") => "mult".into(),
                other => other.into(),
            };
            (key, value)
        })
        .collect();
    instance(head, id, pins.iter().copied(), nets, params)
}

fn device(head: &str, args: &[&str], mut params: Params) -> Option<InstanceRec> {
    let kind = head.as_bytes().first()?.to_ascii_uppercase();
    let (id, pins) = match kind {
        b'M' | b'Q' | b'D' | b'R' | b'C' | b'L' => {
            let count = match kind {
                b'M' => 4,
                b'Q' => 3,
                _ => 2,
            };
            let rest = args.get(count..)?;
            let value = rest.first().copied().unwrap_or_default();
            let model = value.to_ascii_lowercase();
            if let Some((id, pins)) = pdk_device(&model) {
                if !fits(pins, count) {
                    return None;
                }
                if let [_, area] = rest
                    && kind == b'Q'
                {
                    params.insert("area".into(), (*area).into());
                } else if rest.len() != 1 {
                    return None;
                }
                (id, pins)
            } else if matches!(kind, b'R' | b'C' | b'L') {
                let (id, key) = match kind {
                    b'R' => ("analog_basic:res", "r"),
                    b'C' => ("analog_basic:cap", "c"),
                    _ => ("analog_basic:ind", "l"),
                };
                if rest.len() == 1 {
                    params.insert(key.into(), value.into());
                } else if !rest.is_empty() || !params.keys().any(|k| k.eq_ignore_ascii_case(key)) {
                    return None;
                }
                (id, PN)
            } else {
                if rest.is_empty() || rest.len() > if kind == b'M' { 1 } else { 2 } {
                    return None;
                }
                params.insert("model".into(), value.into());
                if let Some(area) = rest.get(1) {
                    params.insert("area".into(), (*area).into());
                }
                match kind {
                    b'M' if model.starts_with('p') || model.contains("pmos") => {
                        ("analog_basic:pmos_4t", MOS)
                    }
                    b'M' => ("analog_basic:nmos_4t", MOS),
                    b'Q' if model.starts_with('p') => ("analog_basic:pnp", BJT),
                    b'Q' => ("analog_basic:npn", BJT),
                    _ => ("analog_basic:diode", &["A", "K"][..]),
                }
            }
        }
        b'V' | b'I' if args.len() >= 2 => {
            let source = &args[2..];
            let mut id = if kind == b'V' {
                "analog_basic:vdc"
            } else {
                "analog_basic:idc"
            };
            let mut words = source.iter().copied().peekable();
            if words.peek().is_some_and(|s| s.eq_ignore_ascii_case("dc")) {
                words.next();
            }
            if let Some(dc) = words.next_if(|s| !s.eq_ignore_ascii_case("ac") && !s.contains('(')) {
                params.insert("dc".into(), dc.into());
            } else {
                params.entry("dc".into()).or_insert_with(|| "0".into());
            }
            if words.next_if(|s| s.eq_ignore_ascii_case("ac")).is_some() {
                if kind == b'V' {
                    id = "analog_basic:vac";
                }
                params.insert("ac_mag".into(), words.next()?.into());
                let phase = words.next_if(|s| !s.contains('(')).unwrap_or("0");
                params.insert("ac_phase".into(), phase.into());
            }
            if let Some(waveform) = words.next() {
                if kind != b'V' || words.next().is_some() {
                    return None;
                }
                let (wave, body) = waveform.strip_suffix(')')?.split_once('(')?;
                let values = tokens(body);
                match wave.to_ascii_lowercase().as_str() {
                    "sin"
                        if (3..=6).contains(&values.len())
                            && values[3..].iter().take(2).all(|s| *s == "0") =>
                    {
                        id = "analog_basic:vsin";
                        for (key, value) in ["vo", "va", "freq"].into_iter().zip(&values) {
                            params.insert(key.into(), (*value).into());
                        }
                        if let Some(phase) = values.get(5) {
                            params.insert("phase".into(), (*phase).into());
                        }
                    }
                    "pulse" if values.len() == 7 && source.len() == 1 => {
                        id = "analog_basic:vpulse";
                        params.remove("dc");
                        for (key, value) in ["v1", "v2", "td", "tr", "tf", "pw", "per"]
                            .into_iter()
                            .zip(values)
                        {
                            params.insert(key.into(), value.into());
                        }
                    }
                    "pwl" if source.len() == 1 => {
                        id = "analog_basic:vpwl";
                        params.remove("dc");
                        params.insert("points".into(), values.join(" "));
                    }
                    _ => return None,
                }
            }
            (id, PN)
        }
        b'E' | b'G' if args.len() == 5 => {
            let (id, key) = if kind == b'E' {
                ("analog_basic:vcvs", "gain")
            } else {
                ("analog_basic:vccs", "gm")
            };
            params.insert(key.into(), args[4].into());
            (id, &["P", "N", "CP", "CN"][..])
        }
        b'F' | b'H' if args.len() == 4 => {
            let (id, key) = if kind == b'F' {
                ("analog_basic:cccs", "gain")
            } else {
                ("analog_basic:ccvs", "rm")
            };
            params.insert("probe".into(), args[2].into());
            params.insert(key.into(), args[3].into());
            (id, PN)
        }
        _ => return None,
    };
    Some(primitive(head, id, pins, args, params))
}

fn analysis(kind: &str, args: &[&str], index: usize) -> Option<AnalysisRec> {
    let sweep = &["sweep", "points", "f_start", "f_stop"];
    let (analysis, keys): (_, &[&str]) = match kind {
        "op" if args.is_empty() => (AnalysisKind::Op, &[]),
        "dc" if args.len() == 4 => (AnalysisKind::Dc, &["sweep", "start", "stop", "step"]),
        "ac" if args.len() == 4 => (AnalysisKind::Ac, sweep),
        "sp" if (4..=5).contains(&args.len()) => (AnalysisKind::Sp, sweep),
        "noise" if (6..=7).contains(&args.len()) => (
            AnalysisKind::Noise,
            &[
                "output",
                "input_source",
                "sweep",
                "points",
                "f_start",
                "f_stop",
                "interval",
            ],
        ),
        "tran"
            if (2..=4).contains(&args.len())
                || (args.len() == 5 && args[4].eq_ignore_ascii_case("uic")) =>
        {
            (
                AnalysisKind::Tran,
                &["t_step", "t_stop", "t_start", "t_max"],
            )
        }
        _ => return None,
    };
    let mut config = BTreeMap::new();
    for (&k, &v) in keys.iter().zip(args) {
        if kind == "tran" && v.eq_ignore_ascii_case("uic") {
            break;
        }
        config.insert(k.into(), v.into());
    }
    if kind == "sp" && args.len() == 5 {
        config.insert("noise".into(), (args[4] != "0").into());
    }
    if kind == "tran" && args.last()?.eq_ignore_ascii_case("uic") {
        config.insert("uic".into(), true.into());
    }
    Some(AnalysisRec {
        id: format!("{kind}_{index}"),
        kind: analysis,
        enabled: true,
        config,
    })
}
