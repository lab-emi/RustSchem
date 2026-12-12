// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Geometric components are bundles, never unions of all their individual lanes.
use crate::v2::{
    BridgeKind, Discipline, PortDirection, PortRec, PortShape, RIPPER, SheetDoc, invalid,
};
use crate::{
    ConnectivityGraph, Diagnostic, ERC_BUS_WIDTH_MISMATCH, ErcReport, ResourceLimits, SchemError,
    SchemResult,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

const MAX_LANES: usize = 1_048_576;
type Shapes = BTreeMap<String, PortShape>;
type Lane = (String, Option<i64>);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SignalRef {
    Whole(String),
    Bit { name: String, index: i64 },
    Slice { name: String, left: i64, right: i64 },
    Concat(Vec<Self>),
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusTap {
    pub ripper_uid: Option<String>,
    pub from: SignalRef,
    pub to: SignalRef,
}
impl FromStr for SignalRef {
    type Err = SchemError;
    fn from_str(text: &str) -> SchemResult<Self> {
        fn parse(text: &str, depth: usize) -> SchemResult<SignalRef> {
            let text = text.trim();
            if depth > 32 || text.is_empty() {
                return Err(invalid("empty or deeply nested signal"));
            }
            if let Some(inner) = text.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let mut parts = Vec::new();
                let mut level = 0usize;
                let mut start = 0;
                for (i, c) in inner.char_indices() {
                    match c {
                        '{' => level += 1,
                        '}' => level = level.checked_sub(1).ok_or_else(|| invalid("bad concat"))?,
                        ',' if level == 0 => {
                            parts.push(parse(&inner[start..i], depth + 1)?);
                            start = i + 1;
                        }
                        _ => {}
                    }
                }
                parts.push(parse(&inner[start..], depth + 1)?);
                return Ok(SignalRef::Concat(parts));
            }
            if text.starts_with('\\') {
                return Ok(SignalRef::Whole(text.into()));
            }
            if let Some((name, sel)) = text.strip_suffix(']').and_then(|s| s.rsplit_once('[')) {
                let index = |s: &str| {
                    s.trim()
                        .parse::<i64>()
                        .map_err(|_| invalid("expected signed bit index"))
                };
                let name = name.trim().to_owned();
                if name.is_empty() || name.contains(['[', ']', '{', '}', ',']) {
                    return Err(invalid("bad signal name"));
                }
                return Ok(if let Some((l, r)) = sel.split_once(':') {
                    SignalRef::Slice {
                        name,
                        left: index(l)?,
                        right: index(r)?,
                    }
                } else {
                    SignalRef::Bit {
                        name,
                        index: index(sel)?,
                    }
                });
            }
            if text.contains(['[', ']', '{', '}', ',']) {
                return Err(invalid("bad signal selection"));
            }
            Ok(SignalRef::Whole(text.into()))
        }
        parse(text, 0)
    }
}
impl SignalRef {
    pub fn expand(&self, shapes: &Shapes) -> SchemResult<Vec<Lane>> {
        let mut out = Vec::new();
        self.append(shapes, &mut out, 0)?;
        Ok(out)
    }
    fn append(&self, shapes: &Shapes, out: &mut Vec<Lane>, depth: usize) -> SchemResult<()> {
        if depth > 32 {
            return Err(invalid("nested concat limit"));
        }
        let (name, shape) = match self {
            Self::Concat(parts) => {
                if parts.is_empty() {
                    return Err(invalid("empty concatenation"));
                }
                for p in parts {
                    p.append(shapes, out, depth + 1)?
                }
                return Ok(());
            }
            Self::Whole(name) => (
                name,
                *shapes
                    .get(name)
                    .ok_or_else(|| invalid(format!("undeclared signal {name}")))?,
            ),
            Self::Bit { name, index } => (
                name,
                PortShape::Packed {
                    left: *index,
                    right: *index,
                },
            ),
            Self::Slice { name, left, right } => (
                name,
                PortShape::Packed {
                    left: *left,
                    right: *right,
                },
            ),
        };
        if name.len() > 1024 || out.len() + usize::from(shape.width()?) > u16::MAX as usize {
            return Err(invalid("concat width limit"));
        }
        let declared = shapes
            .get(name)
            .ok_or_else(|| invalid(format!("undeclared signal {name}")))?;
        for index in shape.indices()? {
            if let Some(i) = index
                && !matches!(*declared,PortShape::Packed{left,right} if (left.min(right)..=left.max(right)).contains(&i))
            {
                return Err(invalid(format!("{name}[{i}] outside {}", declared.range())));
            }
            out.push((name.clone(), index))
        }
        Ok(())
    }
}
/// Hex encodes the original bytes before any node-name case folding occurs.
pub fn escape_spice(name: &str) -> String {
    use std::fmt::Write;
    let mut s = String::from("rs_");
    for b in name.bytes() {
        let _ = write!(s, "{b:02x}");
    }
    s
}
pub fn unescape_spice(s: &str) -> Option<String> {
    let s = s.to_ascii_lowercase();
    let s = s.strip_prefix("rs_")?;
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    String::from_utf8(
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
            .collect::<Option<_>>()?,
    )
    .ok()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BitEndpoint {
    pub instance_path: Option<String>,
    pub port_id: String,
    pub declared_index: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BitNet {
    pub name: String,
    pub bus_name: Option<String>,
    pub bit_index: Option<i64>,
    pub discipline: Discipline,
    pub domain_id: Option<String>,
    pub endpoints: Vec<BitEndpoint>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BitGraph {
    pub bundle_widths: BTreeSet<(String, u16)>,
    /// Contacts that actually carry a wire, label, top port, or semantic link.
    #[serde(skip)]
    pub connected: BTreeSet<BitEndpoint>,
    pub nets: Vec<BitNet>,
    pub report: ErcReport,
}

#[derive(Default)]
struct Lanes {
    ids: BTreeMap<Lane, usize>,
    parent: Vec<usize>,
    size: Vec<usize>,
    work: usize,
}
impl Lanes {
    fn root(&mut self, mut a: usize) -> usize {
        while a != self.parent[a] {
            self.parent[a] = self.parent[self.parent[a]];
            a = self.parent[a]
        }
        a
    }
    fn add(&mut self, key: Lane) -> SchemResult<usize> {
        self.work += 1;
        if self.work > MAX_LANES {
            return Err(invalid("bit connectivity work budget exceeded"));
        }
        Ok(*self.ids.entry(key).or_insert_with(|| {
            let i = self.parent.len();
            self.parent.push(i);
            self.size.push(1);
            i
        }))
    }
    fn link(&mut self, a: Lane, b: Lane) -> SchemResult<()> {
        let a = self.add(a)?;
        let b = self.add(b)?;
        let (mut a, mut b) = (self.root(a), self.root(b));
        if a != b {
            if self.size[a] < self.size[b] {
                std::mem::swap(&mut a, &mut b)
            }
            self.parent[b] = a;
            self.size[a] += self.size[b];
        }
        Ok(())
    }
}
struct Issues {
    list: Vec<Diagnostic>,
    cap: usize,
}
impl Issues {
    fn add(&mut self, code: &str, what: &str) {
        if self.list.len() <= self.cap {
            self.list.push(Diagnostic::error(code, what))
        }
    }
    fn expand(&mut self, s: &SignalRef, shapes: &Shapes) -> Vec<Lane> {
        s.expand(shapes).unwrap_or_else(|e| {
            self.add("ERC_SLICE_OUT_OF_RANGE", &e.to_string());
            vec![]
        })
    }
}
struct Terminal<'a> {
    endpoint: BitEndpoint,
    pin: &'a PortRec,
    domain: Option<&'a str>,
}
fn label((name, index): &Lane) -> String {
    index.map_or_else(|| name.clone(), |i| format!("{name}[{i}]"))
}

/// Allocate lanes by declared index and use positional correspondence only across a bundle.
/// Explicit taps allow intentional permutations, unlike an accidental swapped wire.
pub fn bit_connectivity<'a>(
    doc: &'a SheetDoc,
    geo: &ConnectivityGraph,
    limits: &ResourceLimits,
) -> SchemResult<BitGraph> {
    let mut issues = Issues {
        list: vec![],
        cap: limits.max_diagnostics,
    };
    for (n, _) in &geo.bus_width_mismatches {
        issues.add(ERC_BUS_WIDTH_MISMATCH, n)
    }
    for (n, _) in &geo.conflicting_name_nets {
        issues.add("ERC_BUS_SHORT", n)
    }
    if !geo.dangling_wire_endpoints.is_empty() {
        issues.add("ERC_BUS_OPEN", "dangling wire endpoint")
    }
    let instances: BTreeMap<_, _> = doc
        .instances
        .iter()
        .map(|i| (i.refdes.as_str(), i))
        .collect();
    let ports: BTreeMap<_, _> = doc.ports.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut pins = BTreeMap::new();
    let mut shapes: Shapes = doc
        .ports
        .iter()
        .map(|p| (p.name.clone(), p.shape))
        .collect();
    let mut paths = BTreeMap::new();
    let mut taps = doc.bus_taps.clone();
    for c in doc.cells.values() {
        for d in &c.dangling {
            issues.add(&d.code, &d.message)
        }
    }
    for i in &doc.instances {
        if i.symbol == RIPPER {
            if let (Some(a), Some(b)) = (i.params.get("from"), i.params.get("to")) {
                taps.push(BusTap {
                    ripper_uid: Some(i.uid.clone()),
                    from: a.to_string().parse()?,
                    to: b.to_string().parse()?,
                })
            }
            continue;
        }
        for p in &doc.cells[i.cell()].symbol.pins {
            pins.insert((i.refdes.as_str(), p.port_id.as_str()), p);
            if let Some(net) = i
                .pin_nets
                .get(&p.port_id)
                .or_else(|| i.pin_nets.get(&p.name))
                && let SignalRef::Whole(n) = net.parse()?
            {
                shapes.entry(n).or_insert(p.shape);
            }
        }
    }
    for n in geo.nets.values() {
        let mut reference = n.name.parse::<SignalRef>()?;
        let ordinary = n
            .pins
            .iter()
            .filter_map(|x| pins.get(&(x.refdes.as_str(), x.pin.as_str())))
            .next();
        let fallback = ordinary.map_or(
            if n.bus_width > 1 {
                PortShape::Packed {
                    left: i64::from(n.bus_width) - 1,
                    right: 0,
                }
            } else {
                PortShape::Scalar
            },
            |p| p.shape,
        );
        if n.explicit_names.is_empty()
            && let Some(x) = n.pins.first()
        {
            let inst = instances[x.refdes.as_str()];
            let implicit = format!("@{}.{}", inst.uid, x.pin);
            reference = if n.pins.len() == 1
                && n.wire_indices.is_empty()
                && let Some(hint) = inst.pin_nets.get(&x.pin)
            {
                hint.parse()?
            } else {
                SignalRef::Whole(implicit)
            };
        }
        match &reference {
            SignalRef::Whole(name) => {
                shapes.entry(name.clone()).or_insert(fallback);
            }
            SignalRef::Slice { name, left, right } => {
                shapes.entry(name.clone()).or_insert(PortShape::Packed {
                    left: *left,
                    right: *right,
                });
            }
            _ => {}
        }
        paths.insert(&n.name, reference);
    }
    let mut lanes = Lanes::default();
    let mut ends = Vec::new();
    let mut connected = BTreeSet::new();
    let mut contacts = BTreeMap::new();
    let mut bundle_widths = BTreeSet::new();
    let mut expanded = 0;
    for net in geo.nets.values() {
        let signal = &paths[&net.name];
        let bundle = issues.expand(signal, &shapes);
        expanded += bundle.len();
        if expanded > MAX_LANES {
            return Err(invalid("bundle expansion budget exceeded"));
        }
        for &idx in &net.wire_indices {
            let width = doc.wires[idx].bus_width;
            if usize::from(width) != bundle.len() {
                bundle_widths.insert((
                    bundle.first().map_or_else(|| net.name.clone(), label),
                    width,
                ));
            }
        }
        if (!net.wire_indices.is_empty() || !net.label_kinds.is_empty())
            && usize::from(net.bus_width) != bundle.len()
        {
            issues.add(ERC_BUS_WIDTH_MISMATCH, &net.name)
        }
        let mut attach = |p: &'a PortRec,
                          instance: Option<&'a crate::v2::InstanceRec>|
         -> SchemResult<()> {
            let indices = p.shape.indices()?;
            if indices.len() != bundle.len() {
                issues.add(
                    ERC_BUS_WIDTH_MISMATCH,
                    &format!("{} on {}", p.name, net.name),
                )
            }
            if let Some(inst) = instance
                && let Some(hint) = inst
                    .pin_nets
                    .get(&p.port_id)
                    .or_else(|| inst.pin_nets.get(&p.name))
                && (!net.wire_indices.is_empty()
                    || net.pins.len() > 1
                    || !net.explicit_names.is_empty())
            {
                let wanted = issues.expand(&hint.parse()?, &shapes);
                if wanted != bundle {
                    issues.add(
                        if wanted.iter().rev().eq(&bundle) {
                            "ERC_BUS_REVERSED"
                        } else {
                            "ERC_BUS_SHORT"
                        },
                        hint,
                    )
                }
            }
            if let SignalRef::Whole(name) = signal
                && let (
                    PortShape::Packed { left: a, right: b },
                    PortShape::Packed { left: c, right: d },
                ) = (p.shape, shapes[name])
                && a == d
                && b == c
                && a != b
            {
                issues.add("ERC_BUS_REVERSED", name)
            }
            // A width edit must never shift the attachment of surviving indices.
            // Concatenations deliberately connect by position instead.
            let by_index = (indices.len() != bundle.len()
                && !matches!(signal, SignalRef::Concat(_)))
            .then(|| {
                bundle
                    .iter()
                    .map(|lane| (lane.1, lane))
                    .collect::<BTreeMap<_, _>>()
            });
            for (k, index) in indices.into_iter().enumerate() {
                let path = instance.map(|i| i.hier_path(&doc.name));
                let attached = match &by_index {
                    Some(indexed) => indexed.get(&index).copied(),
                    None => bundle.get(k),
                };
                let endpoint = BitEndpoint {
                    instance_path: path,
                    port_id: p.port_id.clone(),
                    declared_index: index,
                };
                if attached.is_some()
                    && (!net.wire_indices.is_empty()
                        || !net.explicit_names.is_empty()
                        || net.pins.len() > 1
                        || instance.is_some_and(|i| {
                            i.pin_nets.contains_key(&p.port_id) || i.pin_nets.contains_key(&p.name)
                        }))
                {
                    connected.insert(endpoint.clone());
                }
                let lane = attached.cloned().unwrap_or_else(|| {
                    (
                        format!("@open.{}.{}", instance.map_or("", |i| &i.uid), p.port_id),
                        index,
                    )
                });
                ends.push((
                    lanes.add(lane)?,
                    Terminal {
                        endpoint,
                        pin: p,
                        domain: p
                            .domain_id
                            .as_deref()
                            .or_else(|| instance.and_then(|i| i.domain_id.as_deref())),
                    },
                ))
            }
            Ok(())
        };
        for name in &net.port_names {
            attach(ports[name.as_str()], None)?
        }
        for x in &net.pins {
            let i = instances[x.refdes.as_str()];
            if i.symbol == RIPPER {
                contacts.insert((i.uid.as_str(), x.pin.as_str()), bundle.clone());
            } else {
                attach(pins[&(x.refdes.as_str(), x.pin.as_str())], Some(i))?
            }
        }
    }
    let mut mapped = BTreeSet::new();
    let mut ripper_lanes = BTreeMap::new();
    for (&(uid, pin), values) in &contacts {
        if pin == "BUS" {
            ripper_lanes.insert(uid, values.iter().collect::<BTreeSet<_>>());
        }
    }
    for tap in &taps {
        let from = issues.expand(&tap.from, &shapes);
        let to = issues.expand(&tap.to, &shapes);
        if from.len() != to.len() {
            issues.add(ERC_BUS_WIDTH_MISMATCH, "ripper width mismatch");
            continue;
        }
        if let Some(uid) = &tap.ripper_uid {
            mapped.insert(uid);
            let bus = contacts.get(&(uid.as_str(), "BUS"));
            let bit = contacts.get(&(uid.as_str(), "BIT"));
            if ripper_lanes
                .get(uid.as_str())
                .is_none_or(|lanes| from.iter().any(|lane| !lanes.contains(lane)))
                || bit != Some(&to)
                || bus == bit
            {
                issues.add(
                    "ERC_BUS_OPEN",
                    &format!("ripper {uid}: tap does not match BUS/BIT contacts"),
                );
                continue;
            }
        }
        for (a, b) in from.into_iter().zip(to) {
            lanes.link(a, b)?
        }
    }
    for i in &doc.instances {
        if i.symbol == RIPPER && !mapped.contains(&i.uid) {
            issues.add("ERC_BUS_OPEN", &format!("{} missing tap", i.refdes))
        }
    }
    let mut groups = BTreeMap::<usize, Vec<Terminal>>::new();
    for (n, t) in ends {
        groups.entry(lanes.root(n)).or_default().push(t)
    }
    let mut names = BTreeMap::<usize, Vec<Lane>>::new();
    for (lane, id) in std::mem::take(&mut lanes.ids) {
        names.entry(lanes.root(id)).or_default().push(lane)
    }
    let mut nets = Vec::new();
    for (id, members) in groups {
        let aliases = &names[&id];
        let canonical = aliases
            .iter()
            .min_by_key(|(name, index)| (name.starts_with('@'), index.is_none()))
            .expect("lane");
        let name = label(canonical);
        let logic = members
            .iter()
            .any(|t| t.pin.discipline == Discipline::Logic);
        let analog = members
            .iter()
            .any(|t| t.pin.discipline == Discipline::Electrical);
        let domains: BTreeSet<_> = members.iter().filter_map(|t| t.domain).collect();
        let mut drivers = 0;
        let mut receivers = 0;
        let mut passive = false;
        let mut seen = BTreeSet::new();
        for t in &members {
            if !seen.insert((&t.endpoint.instance_path, &t.pin.port_id)) {
                issues.add("ERC_BUS_SHORT", &name)
            }
            let top = t.endpoint.instance_path.is_none();
            match t.pin.direction {
                PortDirection::Inout => passive = true,
                PortDirection::Input if top => drivers += 1,
                PortDirection::Output if !top => drivers += 1,
                _ => receivers += 1,
            }
        }
        if logic && drivers > 1 {
            issues.add("ERC_MULTI_DRIVER", &name)
        }
        if receivers > 0 && drivers == 0 && !passive {
            issues.add("ERC_FLOATING_INPUT_BIT", &name)
        }
        let bridge = doc.bridge_policies.iter().find(|b| {
            aliases.iter().any(|a| {
                let s = label(a);
                b.analog_net == s || b.digital_signal == s
            }) && (b.kind == BridgeKind::Bidir
                || members.iter().any(|t| {
                    t.pin.discipline == Discipline::Logic
                        && (t.pin.direction == PortDirection::Input) == (b.kind == BridgeKind::A2d)
                }))
        });
        if domains.len() > 1 && bridge.is_none() {
            issues.add("ERC_CROSS_DOMAIN", &name)
        }
        if analog && logic && bridge.is_none() {
            issues.add("ERC_UNRESOLVED_BRIDGE", &name)
        }
        if let Some(b) = bridge
            && doc.power_domains.get(&b.domain_id).is_none_or(|d| {
                [&d.supply_net, &d.ground_net]
                    .iter()
                    .any(|rail| !shapes.contains_key(*rail))
            })
        {
            issues.add("ERC_MISSING_RECEIVER_RAIL", &name)
        }
        let discipline = if analog {
            Discipline::Electrical
        } else {
            members[0].pin.discipline
        };
        let mut endpoints = members.into_iter().map(|t| t.endpoint).collect::<Vec<_>>();
        endpoints.sort();
        nets.push(BitNet {
            name,
            bus_name: canonical.1.map(|_| canonical.0.clone()),
            bit_index: canonical.1,
            discipline,
            domain_id: domains.first().map(|s| s.to_string()),
            endpoints,
        });
    }
    nets.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(BitGraph {
        bundle_widths,
        connected,
        nets,
        report: ErcReport::from_diagnostics(issues.list, limits.max_diagnostics, false),
    })
}
