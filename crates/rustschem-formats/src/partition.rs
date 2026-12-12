// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Deterministic rusteda.ams-design.v1 producer. Paths in the design are sheet-relative.
use crate::netlist::verilog_id as sv;
use rustschem_core::{SchemError, SchemResult, v2::*};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    fs,
    path::Path,
};

#[derive(Debug)]
pub struct Bundle {
    pub bindings: String,
    pub design: String,
    pub digital: String,
    pub stubs: String,
    pub analog: String,
    pub power: String,
    pub sdc: String,
}
pub fn implementation(sheet: &SheetDoc) -> SchemResult<SheetDoc> {
    if sheet.testbench_only {
        return Err(invalid("testbench-only sheet has no implementation"));
    }
    let mut d = sheet.clone();
    d.instances.retain(|i| !i.testbench_only);
    let used: BTreeSet<_> = d.instances.iter().map(InstanceRec::cell).collect();
    d.cells.retain(|id, _| used.contains(id.as_str()));
    d.bus_taps.retain(|t| {
        t.ripper_uid
            .as_ref()
            .is_none_or(|uid| d.instances.iter().any(|i| &i.uid == uid))
    });
    Ok(d)
}

fn declaration(p: &PortRec) -> String {
    let direction = match p.direction {
        PortDirection::Input => "input",
        PortDirection::Output => "output",
        PortDirection::Inout => "inout",
    };
    format!(
        "{direction} wire {}{} {}",
        if p.signed { "signed " } else { "" },
        p.shape.range(),
        sv(&p.name)
    )
}
fn header(name: &str, ports: &[PortRec]) -> String {
    format!(
        "module {}({});\n",
        sv(name),
        ports.iter().map(declaration).collect::<Vec<_>>().join(", ")
    )
}
pub(crate) fn read(path: &Path) -> SchemResult<Vec<u8>> {
    let io = |e: std::io::Error| SchemError::Io(format!("{}: {e}", path.display()));
    if path.metadata().map_err(io)?.len() > 256 * 1024 * 1024 {
        return Err(invalid("view artifact too large"));
    }
    fs::read(path).map_err(io)
}
fn subckt(bytes: &[u8], pins: &[PortRec]) -> SchemResult<String> {
    let s = std::str::from_utf8(bytes).map_err(|e| invalid(e.to_string()))?;
    let mut matches = s.lines().filter_map(|line| {
        let mut words = line.split_whitespace();
        if !words.next()?.eq_ignore_ascii_case(".subckt") {
            return None;
        }
        let name = words.next()?;
        let ports = words.take_while(|s| !s.eq_ignore_ascii_case("params:") && !s.contains('='));
        ports
            .map(str::to_ascii_lowercase)
            .eq(pins.iter().map(|p| p.name.to_ascii_lowercase()))
            .then_some(name)
    });
    let name = matches
        .next()
        .ok_or_else(|| invalid("no SPICE subcircuit matches the ordered symbol terminals"))?;
    if matches.next().is_some() {
        return Err(invalid("ambiguous subcircuit interface"));
    }
    Ok(name.into())
}
fn sp(name: &str) -> String {
    if name == "0" {
        "0".into()
    } else {
        escape_spice(name)
    }
}

/// Build everything before publishing any file. Refuse stale or unresolved bindings.
pub fn partition(
    sheet: &SheetDoc,
    graph: &BitGraph,
    dir: &Path,
    config: &str,
) -> SchemResult<Bundle> {
    if sheet.testbench_only || sheet.instances.iter().any(|i| i.testbench_only) {
        return Err(invalid(
            "resolve implementation connectivity without testbench devices first",
        ));
    }
    build(sheet, graph, dir, config, false)
}

/// Simulation includes testbench-only devices and omits analog black boxes from RTL.
pub fn partition_for_sim(
    sheet: &SheetDoc,
    graph: &BitGraph,
    dir: &Path,
    config: &str,
) -> SchemResult<Bundle> {
    build(sheet, graph, dir, config, true)
}

fn build(
    sheet: &SheetDoc,
    graph: &BitGraph,
    dir: &Path,
    config: &str,
    sim: bool,
) -> SchemResult<Bundle> {
    let cfg = match sheet.view_configs.get(config) {
        Some(c) => c.clone(),
        None => ViewConfig::preset(config)?,
    };
    check_schema(&cfg.schema, VIEW_CONFIG_SCHEMA_V1)?;
    let mut instances = Vec::new();
    let mut cells = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    let ports: Vec<_> = sheet
        .ports
        .iter()
        .filter(|p| !sim || p.discipline == Discipline::Logic)
        .cloned()
        .collect();
    let mut digital = header(&sheet.name, &ports);
    let mut stubs = String::new();
    let mut analog = String::from("* RustSchem analog partition\n");
    let mut sdc = String::from("# No period is inferred from port names.\n");
    let mut emitted = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut rtl = BTreeMap::new();
    let mut nodes = BTreeMap::new();
    let mut nets = Vec::new();
    let by_path: BTreeMap<_, _> = sheet
        .instances
        .iter()
        .filter(|i| i.symbol != RIPPER)
        .map(|i| (i.hier_path(&sheet.name), i))
        .collect();
    // Resolve signoff evidence before visiting any digital instances. A missing
    // mapped netlist must not mask a locked analog block.
    let mut verified = BTreeMap::new();
    if config == "extracted" {
        for (path, i) in &by_path {
            let c = &sheet.cells[i.cell()];
            if c.kind != CellKind::DigitalRtl && !i.testbench_only {
                let view = cfg.resolve(path, i, c);
                if view != "pex" {
                    return Err(SchemError::ExtractedLocked(format!(
                        "{path} overrides extracted view with {view}"
                    )));
                }
                let manifest = c
                    .views
                    .get("abstract")
                    .or_else(|| c.views.get("abstract_manifest"))
                    .or_else(|| c.views.get("pex").filter(|p| p.ends_with("abstract.json")))
                    .ok_or_else(|| {
                        SchemError::ExtractedLocked(format!(
                            "{path} requires an abstract.json manifest"
                        ))
                    })?;
                let manifest = dir.join(manifest);
                let doc = crate::abstract_view::MacroAbstract::load(&manifest)?;
                if !verified.contains_key(&c.id) {
                    let (pex, bytes) = doc.extracted(&manifest)?;
                    let artifact = pex
                        .strip_prefix(dir)
                        .unwrap_or(&pex)
                        .to_str()
                        .ok_or_else(|| invalid("non-UTF8 PEX path"))?
                        .to_owned();
                    verified.insert(&c.id, (artifact, bytes));
                }
            }
        }
    }
    for net in &graph.nets {
        let mut endpoints = Vec::new();
        let wire = escape_spice(&net.name);
        writeln!(digital, "  wire {wire};").unwrap();
        for e in &net.endpoints {
            let uid = match &e.instance_path {
                Some(path) => Some(
                    &by_path
                        .get(path)
                        .ok_or_else(|| invalid("foreign endpoint"))?
                        .uid,
                ),
                None => None,
            };
            nodes.insert(e.clone(), &net.name);
            endpoints.push(json!({"uid":uid,"port_id":e.port_id,"bit_index":e.declared_index}));
        }
        nets.push(json!({"name":net.name,"bus_name":net.bus_name,"bit_index":net.bit_index,"discipline":net.discipline,"domain_id":net.domain_id,"endpoints":endpoints}));
    }
    let connect = |path: Option<&String>, p: &PortRec| -> SchemResult<Vec<&String>> {
        p.shape
            .indices()?
            .into_iter()
            .map(|index| {
                nodes
                    .get(&BitEndpoint {
                        instance_path: path.cloned(),
                        port_id: p.port_id.clone(),
                        declared_index: index,
                    })
                    .copied()
                    .ok_or_else(|| invalid(format!("unresolved endpoint {}", p.name)))
            })
            .collect()
    };
    for p in &ports {
        for (index, n) in p.shape.indices()?.into_iter().zip(connect(None, p)?) {
            let formal = sv(&p.name) + &index.map_or_else(String::new, |i| format!("[{i}]"));
            let wire = escape_spice(n);
            match p.direction {
                PortDirection::Input => writeln!(digital, "  assign {wire} = {formal};"),
                PortDirection::Output => writeln!(digital, "  assign {formal} = {wire};"),
                PortDirection::Inout => writeln!(digital, "  tran ({formal}, {wire});"),
            }
            .unwrap();
        }
        if p.direction == PortDirection::Input
            && p.discipline == Discipline::Logic
            && p.name.eq_ignore_ascii_case("clk")
        {
            sdc.push_str("if {[info exists clock_period_ns]} {\n");
            writeln!(
                sdc,
                "  create_clock -period $clock_period_ns [get_ports {{{}}}]\n}}",
                p.name
            )
            .unwrap();
        }
    }
    for (path, i) in by_path {
        let c = &sheet.cells[i.cell()];
        let view = cfg.resolve(&path, i, c);
        let source;
        let (artifact, bytes) =
            if let Some(binding) = verified.get(&c.id).filter(|_| !i.testbench_only) {
                (&binding.0, &binding.1)
            } else {
                let artifact = c
                    .views
                    .get(view)
                    .ok_or_else(|| invalid(format!("{path}: missing {view} view")))?;
                source = read(&dir.join(artifact))?;
                (artifact, &source)
            };
        let mut hashes = BTreeMap::from([(artifact.clone(), digest(bytes))]);
        let is_rtl = c.kind == CellKind::DigitalRtl;
        if let Some(src) = &c.rtl {
            rtl.insert(&c.id, &src.rtl_sources_sha256);
            if view == "rtl" {
                for file in &src.files {
                    hashes.insert(file.clone(), digest(read(&dir.join(file))?));
                }
            }
        }
        if view == "mapped" && matches!(config, "timed" | "extracted") {
            let sdf = c
                .views
                .get("sdf")
                .ok_or_else(|| invalid(format!("{path}: missing SDF")))?;
            hashes.insert(sdf.clone(), digest(read(&dir.join(sdf))?));
        }
        if view == "verilog_a" {
            if let Some(src) = &c.va
                && src.osdi_sha256 != hashes[artifact]
            {
                return Err(invalid("compiled library digest mismatch"));
            }
            let va = c
                .views
                .get("va_source")
                .ok_or_else(|| invalid("missing model source"))?;
            hashes.insert(va.clone(), digest(read(&dir.join(va))?));
        }
        bindings.insert(path.clone(),json!({"uid":i.uid,"cell_id":c.id,"view":view,"artifact":artifact,"artifacts_sha256":hashes,"requires_transient_qualification":view=="verilog_a"&&c.requires_transient_qualification}));
        let params: BTreeMap<_, _> = i.params.iter().map(|(k, v)| (k, v.to_string())).collect();
        instances.push(json!({"uid":i.uid,"refdes":i.refdes,"hier_path":path,"cell_id":c.id,"view_selected":view,"domain_id":i.domain_id,"params":params,"testbench_only":i.testbench_only}));
        let pins = &c.symbol.pins;
        if emitted.insert(&c.id) {
            cells.insert(&c.id,json!({"id":c.id,"name":c.name,"kind":c.kind,"ports":pins.iter().map(PortRec::electrical).collect::<Vec<_>>(),"views":c.views}));
            if !is_rtl {
                writeln!(stubs, "(* blackbox *) {}endmodule", header(&c.name, pins)).unwrap();
            }
        }
        let mut connections = Vec::new();
        let mut analog_nodes = Vec::new();
        for p in pins {
            let signals = connect(Some(&path), p)?;
            let mut expr = signals
                .iter()
                .map(|s| escape_spice(s))
                .collect::<Vec<_>>()
                .join(", ");
            if signals.len() > 1 {
                expr = format!("{{{expr}}}")
            }
            connections.push(format!(".{}({expr})", sv(&p.name)));
            analog_nodes.extend(signals.iter().map(|s| sp(s)));
        }
        let mut overrides = String::new();
        if is_rtl && !params.is_empty() {
            let list = params
                .iter()
                .map(|(k, v)| format!(".{}({v})", sv(k)))
                .collect::<Vec<_>>()
                .join(", ");
            overrides = format!(" #({list})");
        }
        if !sim || is_rtl {
            writeln!(
                digital,
                "  {}{overrides} {} ({});",
                sv(&c.name),
                sv(&i.refdes),
                connections.join(", ")
            )
            .unwrap();
        }
        if !is_rtl {
            let (prefix, model) = if view == "verilog_a" {
                let model = format!("m_{}", escape_spice(&c.name));
                if models.insert(artifact.clone()) {
                    writeln!(analog, ".model {model} {}", c.name).unwrap();
                }
                ("N", model)
            } else {
                let model = subckt(bytes, pins)?;
                if models.insert(artifact.clone()) {
                    analog
                        .push_str(std::str::from_utf8(bytes).map_err(|e| invalid(e.to_string()))?);
                    analog.push('\n')
                }
                ("X", model)
            };
            write!(
                analog,
                "{prefix}{} {} {model}",
                escape_spice(&i.refdes),
                analog_nodes.join(" ")
            )
            .unwrap();
            for (key, value) in &params {
                write!(analog, " {key}={value}").unwrap();
            }
            analog.push('\n');
        }
    }
    digital.push_str("endmodule\n");
    let bindings =
        canonical(&json!({"schema":"rustschem.bindings.v1","config":config,"instances":bindings}))?;
    let rtl_hash = match rtl.len() {
        0 => None,
        1 => rtl.values().next().cloned().cloned(),
        _ => Some(digest(canonical(&rtl)?)),
    };
    let design = canonical(
        &json!({"schema":"rusteda.ams-design.v1","top":sheet.name,"pdk":sheet.pdk,"corner":sheet.corner,"elec_rev":sheet.electrical_revision_sha256_with(graph)?,"rtl_sources_sha256":rtl_hash,"bindings_sha256":digest(&bindings),"cells":cells,"instances":instances,"nets":nets,"power_domains":sheet.power_domains,"bridges":sheet.bridge_policies}),
    )?;
    let power =
        canonical(&json!({"power_domains":sheet.power_domains,"bridges":sheet.bridge_policies}))?;
    Ok(Bundle {
        bindings,
        design,
        digital,
        stubs,
        analog,
        power,
        sdc,
    })
}
