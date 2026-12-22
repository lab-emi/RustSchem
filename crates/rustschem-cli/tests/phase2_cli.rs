// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 2 independent cross-verification suite for the Agent CLI (`auto-layout`, `edit`, `erc`,
//! `diff`).
//!
//! Every gate here is checked against the real `rustschem` binary and re-verified with oracles
//! that are independent of `rustschem-layout`/`rustschem-core` connectivity code:
//! - a pure-geometry union-find extractor (wire T-junction rule, coincident points, explicit
//!   junctions, same-name labels/ports, `#`-prefixed supply symbols; device `pin_nets` ignored);
//! - an exact open-interior device-body crossing check;
//! - world-pin mirror symmetry for diff pairs and current mirrors.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rustschem_core::{
    AnnotationRec, EmBlockSpec, InstanceRec, LabelKind, NetLabelRec, PointI64, RectI64,
    ResourceLimits, SchematicDb, TransformD4, WireRec,
};
use rustschem_formats::{read_rschem_file, write_rschem_file};
use rustschem_layout::{AnalogPrimitive, count_wire_body_crossings};
use rustschem_symbols::SymbolLibrary;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------
// CLI plumbing
// ---------------------------------------------------------------------------------------------

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn golden(name: &str) -> PathBuf {
    workspace_root().join("fixtures/canonical").join(name)
}

fn s(p: &Path) -> &str {
    p.to_str().expect("utf8 path")
}

/// Run `rustschem <args> --format json`, returning `(exit_code, envelope)`.
fn rustschem(args: &[&str]) -> (i32, Value) {
    let out = Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .args(args)
        .args(["--format", "json"])
        .output()
        .expect("spawn rustschem");
    let code = out.status.code().expect("exit code");
    let env: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "rustschem {args:?} emitted non-JSON stdout ({e}):\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(env["schema"], "rusteda.v1", "{args:?}: {env:#}");
    (code, env)
}

fn diag_code(env: &Value) -> &str {
    env["diagnostic"]["code"].as_str().unwrap_or("")
}

fn limits() -> ResourceLimits {
    ResourceLimits::default()
}

fn read_db(path: &Path) -> SchematicDb {
    read_rschem_file(path, &limits()).expect("read sheet")
}

fn file_rev(path: &Path) -> String {
    read_db(path).revision_sha256().expect("rev")
}

// ---------------------------------------------------------------------------------------------
// Independent oracles
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn add(&mut self) -> usize {
        self.parent.push(self.parent.len());
        self.parent.len() - 1
    }

    fn find(&mut self, mut x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        while self.parent[x] != root {
            let next = self.parent[x];
            self.parent[x] = root;
            x = next;
        }
        root
    }

    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.parent[ra.max(rb)] = ra.min(rb);
        }
    }
}

#[derive(Debug, Default)]
struct Geo {
    uf: UnionFind,
    points: BTreeMap<PointI64, usize>,
    names: BTreeMap<String, usize>,
}

impl Geo {
    fn point(&mut self, p: PointI64) -> usize {
        if let Some(&id) = self.points.get(&p) {
            return id;
        }
        let id = self.uf.add();
        self.points.insert(p, id);
        id
    }

    fn named(&mut self, p: PointI64, name: &str) {
        let at = self.point(p);
        let id = match self.names.get(name) {
            Some(&id) => id,
            None => {
                let id = self.uf.add();
                self.names.insert(name.to_owned(), id);
                id
            }
        };
        self.uf.union(at, id);
    }
}

/// Supply/port/label symbols (`#PWR`, `#PORT`, `#LBL`) are connectors, not devices.
fn is_connector(lib: &SymbolLibrary, inst: &InstanceRec) -> bool {
    inst.refdes.starts_with('#')
        || lib
            .get(&inst.symbol)
            .is_some_and(|sym| sym.refdes_prefix.starts_with('#'))
}

fn on_segment(p: PointI64, a: PointI64, b: PointI64) -> bool {
    let (ax, ay, bx, by) = (
        i128::from(a.x),
        i128::from(a.y),
        i128::from(b.x),
        i128::from(b.y),
    );
    let (px, py) = (i128::from(p.x), i128::from(p.y));
    (bx - ax) * (py - ay) == (by - ay) * (px - ax)
        && px >= ax.min(bx)
        && px <= ax.max(bx)
        && py >= ay.min(by)
        && py <= ay.max(by)
}

/// Pure-geometry connectivity: `(refdes, pin) -> island id`. Device `pin_nets` are ignored, so a
/// pin only counts as connected if the drawing itself connects it.
fn geometric_islands(db: &SchematicDb, lib: &SymbolLibrary) -> BTreeMap<(String, String), usize> {
    let mut g = Geo::default();
    let mut pin_nodes = Vec::new();
    for (_, inst) in db.instances.iter() {
        let connector = is_connector(lib, inst);
        for (pin, pos, _) in lib.instance_pins_world(db, inst).expect("world pins") {
            let node = g.point(pos);
            if connector {
                for net in inst.pin_nets.values() {
                    g.named(pos, net);
                }
            }
            pin_nodes.push(((inst.refdes.clone(), pin), node));
        }
    }
    for (_, j) in db.junctions.iter() {
        g.point(j.pos);
    }
    for (_, l) in db.labels.iter() {
        g.named(l.pos, &l.name);
    }
    for (_, p) in db.ports.iter() {
        g.named(p.pos, &p.name);
    }
    let wires: Vec<(PointI64, PointI64)> = db.wires.iter().map(|(_, w)| (w.p0, w.p1)).collect();
    for &(a, b) in &wires {
        g.point(a);
        g.point(b);
    }
    // T-junction rule: every connection point lying on a segment (ends or interior) joins it;
    // interior-only crossings of two wires do not connect.
    let points: Vec<(PointI64, usize)> = g.points.iter().map(|(p, id)| (*p, *id)).collect();
    for &(a, b) in &wires {
        let w = g.uf.add();
        for &(p, id) in &points {
            if on_segment(p, a, b) {
                g.uf.union(w, id);
            }
        }
    }
    pin_nodes
        .into_iter()
        .map(|(key, node)| (key, g.uf.find(node)))
        .collect()
}

type PinNetMap = BTreeMap<(String, String), String>;

fn semantic_pin_nets(db: &SchematicDb) -> PinNetMap {
    db.instances
        .iter()
        .flat_map(|(_, inst)| {
            inst.pin_nets
                .iter()
                .map(|(pin, net)| ((inst.refdes.clone(), pin.clone()), net.clone()))
        })
        .collect()
}

/// Opens / shorts of the drawn connectivity of `out` versus the expected semantic pin nets.
/// Pins of expected devices that carry no net must stay unconnected to any other device pin.
fn connectivity_problems(
    expected: &PinNetMap,
    out: &SchematicDb,
    lib: &SymbolLibrary,
) -> Vec<String> {
    let islands = geometric_islands(out, lib);
    let devices: BTreeSet<&str> = expected.keys().map(|(r, _)| r.as_str()).collect();
    let mut problems = Vec::new();
    for key in expected.keys() {
        if !islands.contains_key(key) {
            problems.push(format!("MISSING pin {}.{}", key.0, key.1));
        }
    }
    let mut net_islands: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    let mut island_pins: BTreeMap<usize, Vec<(String, Option<&str>)>> = BTreeMap::new();
    for ((refdes, pin), island) in &islands {
        if !devices.contains(refdes.as_str()) {
            continue;
        }
        let want = expected
            .get(&(refdes.clone(), pin.clone()))
            .map(String::as_str);
        if let Some(net) = want {
            net_islands.entry(net).or_default().insert(*island);
        }
        island_pins
            .entry(*island)
            .or_default()
            .push((format!("{refdes}.{pin}"), want));
    }
    for (net, isl) in &net_islands {
        if isl.len() > 1 {
            problems.push(format!("OPEN: net `{net}` drawn as {} islands", isl.len()));
        }
    }
    for pins in island_pins.values() {
        let nets: BTreeSet<Option<&str>> = pins.iter().map(|(_, n)| *n).collect();
        if pins.len() > 1 && (nets.len() > 1 || nets.contains(&None)) {
            let list: Vec<String> = pins
                .iter()
                .map(|(p, n)| format!("{p}={}", n.unwrap_or("<none>")))
                .collect();
            problems.push(format!("SHORT: {}", list.join(", ")));
        }
    }
    problems
}

fn device_bodies(db: &SchematicDb, lib: &SymbolLibrary) -> Vec<(String, RectI64)> {
    db.instances
        .iter()
        .filter(|(_, inst)| !is_connector(lib, inst))
        .filter_map(|(_, inst)| {
            let body = lib.instance_body_bbox_world(db, inst).expect("bbox")?;
            Some((inst.refdes.clone(), body))
        })
        .collect()
}

/// Axis-aligned segment `a-b` enters the open interior of `r`.
fn enters_interior(a: PointI64, b: PointI64, r: RectI64) -> bool {
    let (x0, x1) = (a.x.min(b.x), a.x.max(b.x));
    let (y0, y1) = (a.y.min(b.y), a.y.max(b.y));
    if a.y == b.y {
        r.min_y < a.y && a.y < r.max_y && x0.max(r.min_x) < x1.min(r.max_x)
    } else if a.x == b.x {
        r.min_x < a.x && a.x < r.max_x && y0.max(r.min_y) < y1.min(r.max_y)
    } else {
        false
    }
}

/// Independent wire-geometry gate: Manhattan, non-degenerate, never through a device body.
fn wire_geometry_problems(db: &SchematicDb, lib: &SymbolLibrary) -> Vec<String> {
    let bodies = device_bodies(db, lib);
    let mut problems = Vec::new();
    for (_, w) in db.wires.iter() {
        let seg = format!("({},{})->({},{})", w.p0.x, w.p0.y, w.p1.x, w.p1.y);
        if w.p0 == w.p1 {
            problems.push(format!("degenerate wire {seg}"));
        } else if w.p0.x != w.p1.x && w.p0.y != w.p1.y {
            problems.push(format!("non-Manhattan wire {seg}"));
        }
        for (refdes, r) in &bodies {
            if enters_interior(w.p0, w.p1, *r) {
                problems.push(format!("wire {seg} crosses body of {refdes}"));
            }
        }
    }
    problems
}

/// Placement legality: device bodies never overlap and every origin sits on the sheet grid.
fn placement_problems(db: &SchematicDb, lib: &SymbolLibrary) -> Vec<String> {
    let bodies = device_bodies(db, lib);
    let mut problems = Vec::new();
    for (i, (ra, a)) in bodies.iter().enumerate() {
        for (rb, b) in &bodies[i + 1..] {
            let overlap = a.min_x.max(b.min_x) < a.max_x.min(b.max_x)
                && a.min_y.max(b.min_y) < a.max_y.min(b.max_y);
            if overlap {
                problems.push(format!("device bodies {ra} and {rb} overlap"));
            }
        }
    }
    for (_, inst) in db.instances.iter() {
        if inst.origin.x % db.grid_mgu != 0 || inst.origin.y % db.grid_mgu != 0 {
            problems.push(format!(
                "{} origin ({}, {}) is off the {} mgu grid",
                inst.refdes, inst.origin.x, inst.origin.y, db.grid_mgu
            ));
        }
    }
    problems
}

fn instance<'a>(db: &'a SchematicDb, refdes: &str) -> Option<&'a InstanceRec> {
    db.find_instance(refdes).and_then(|id| db.instances.get(id))
}

/// Exact mirror symmetry of a device pair about the vertical axis between them: equal `y`,
/// distinct `x`, and every world pin of one device mirrored onto the same-named pin of the other.
/// `diff_pair` additionally requires the Razavi orientation `left = R0`, `right = MY`.
fn mirror_problem(
    db: &SchematicDb,
    lib: &SymbolLibrary,
    a: &str,
    b: &str,
    diff_pair: bool,
) -> Option<String> {
    let (Some(ia), Some(ib)) = (instance(db, a), instance(db, b)) else {
        return Some(format!("pair {a}/{b}: instance missing"));
    };
    let (l, r) = if ia.origin.x <= ib.origin.x {
        (ia, ib)
    } else {
        (ib, ia)
    };
    let tag = format!("pair {}/{}", l.refdes, r.refdes);
    if l.origin.x == r.origin.x {
        return Some(format!("{tag}: coincident x = {}", l.origin.x));
    }
    if l.origin.y != r.origin.y {
        return Some(format!(
            "{tag}: unequal y ({} vs {})",
            l.origin.y, r.origin.y
        ));
    }
    if diff_pair && (l.transform != TransformD4::R0 || r.transform != TransformD4::My) {
        return Some(format!(
            "{tag}: expected left R0 / right MY, got {:?} / {:?}",
            l.transform, r.transform
        ));
    }
    let pins = |inst: &InstanceRec| -> BTreeMap<String, PointI64> {
        lib.instance_pins_world(db, inst)
            .expect("pins")
            .into_iter()
            .map(|(n, p, _)| (n, p))
            .collect()
    };
    let (lp, rp) = (pins(l), pins(r));
    let axis2 = l.origin.x + r.origin.x;
    for (name, p) in &lp {
        match rp.get(name) {
            Some(q) if q.y == p.y && p.x + q.x == axis2 => {}
            _ => return Some(format!("{tag}: pin {name} not mirrored")),
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// 12 coordinate-free analog / RF topologies
// ---------------------------------------------------------------------------------------------

const IHP: &str = "ihp-sg13g2";
const NMOS: &str = "ihp:sg13_lv_nmos";
const PMOS: &str = "ihp:sg13_lv_pmos";

fn dev(refdes: &str, symbol: &str, pins: &[(&str, &str)], params: &[(&str, &str)]) -> InstanceRec {
    let map = |kv: &[(&str, &str)]| -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };
    InstanceRec {
        refdes: refdes.to_owned(),
        symbol: symbol.to_owned(),
        subsheet: None,
        variant: None,
        origin: PointI64::default(),
        transform: TransformD4::R0,
        params: map(params),
        pin_nets: map(pins),
        label_offset: None,
        em_block: None,
        spice_ignore: false,
        lvs_ignore: false,
        locked: false,
    }
}

fn nmos(r: &str, d: &str, g: &str, s: &str) -> InstanceRec {
    let pins = [("D", d), ("G", g), ("S", s), ("B", "vss")];
    dev(r, NMOS, &pins, &[("w", "10u"), ("l", "0.5u"), ("ng", "2")])
}

fn pmos(r: &str, d: &str, g: &str, s: &str) -> InstanceRec {
    let pins = [("D", d), ("G", g), ("S", s), ("B", "vdd")];
    dev(r, PMOS, &pins, &[("w", "20u"), ("l", "0.5u"), ("ng", "4")])
}

fn two(r: &str, symbol: &str, p: &str, n: &str, key: &str, val: &str) -> InstanceRec {
    dev(r, symbol, &[("P", p), ("N", n)], &[(key, val)])
}

fn res(r: &str, p: &str, n: &str, v: &str) -> InstanceRec {
    two(r, "analog_basic:res", p, n, "r", v)
}

fn cap(r: &str, p: &str, n: &str, v: &str) -> InstanceRec {
    two(r, "analog_basic:cap", p, n, "c", v)
}

fn ind(r: &str, p: &str, n: &str, v: &str) -> InstanceRec {
    two(r, "analog_basic:ind", p, n, "l", v)
}

fn idc(r: &str, p: &str, n: &str, v: &str) -> InstanceRec {
    two(r, "analog_basic:idc", p, n, "dc", v)
}

fn vdc(r: &str, p: &str, n: &str, v: &str) -> InstanceRec {
    two(r, "analog_basic:vdc", p, n, "dc", v)
}

fn npn(r: &str, c: &str, b: &str, e: &str, nx: &str) -> InstanceRec {
    dev(
        r,
        "ihp:npn13G2",
        &[("C", c), ("B", b), ("E", e)],
        &[("Nx", nx)],
    )
}

fn rf_port(r: &str, p: &str, n: &str, num: &str) -> InstanceRec {
    two(r, "rf_ems:rf_port", p, n, "num", num)
}

fn spiral(r: &str, p1: &str, p2: &str, l_nom: &str) -> InstanceRec {
    let mut inst = dev(
        r,
        "rf_ems:em_spiral_ind",
        &[("P1", p1), ("P2", p2)],
        &[("l_nom", l_nom)],
    );
    inst.em_block = Some(EmBlockSpec {
        source: format!("layouts/{}.gds", r.to_ascii_lowercase()),
        stackup: IHP.to_owned(),
        ports: None,
        tier: Some("auto".to_owned()),
        params: BTreeMap::from([("turns".to_owned(), 2.0), ("width_um".to_owned(), 8.0)]),
        port_map: BTreeMap::new(),
        f_start_ghz: Some(1.0),
        f_stop_ghz: Some(60.0),
        points: Some(119),
        cdl_master: None,
    });
    inst
}

#[derive(Debug)]
struct Topology {
    name: &'static str,
    devices: Vec<InstanceRec>,
    diff_pairs: Vec<(&'static str, &'static str)>,
    mirror_pairs: Vec<(&'static str, &'static str)>,
}

fn topo(
    name: &'static str,
    devices: Vec<InstanceRec>,
    diff_pairs: &[(&'static str, &'static str)],
    mirror_pairs: &[(&'static str, &'static str)],
) -> Topology {
    Topology {
        name,
        devices,
        diff_pairs: diff_pairs.to_vec(),
        mirror_pairs: mirror_pairs.to_vec(),
    }
}

fn twelve_topologies() -> Vec<Topology> {
    let ring: Vec<InstanceRec> = (1..=5)
        .flat_map(|k| {
            let (inp, out) = (format!("n{k}"), format!("n{}", k % 5 + 1));
            [
                pmos(&format!("MP{k}"), &out, &inp, "vdd"),
                nmos(&format!("MN{k}"), &out, &inp, "vss"),
            ]
        })
        .collect();
    vec![
        topo(
            "t01_nmos_diff_amp_res_load",
            vec![
                nmos("M1", "voutn", "vinp", "tail"),
                nmos("M2", "voutp", "vinn", "tail"),
                res("R1", "vdd", "voutn", "10k"),
                res("R2", "vdd", "voutp", "10k"),
                idc("I_TAIL", "tail", "vss", "100u"),
            ],
            &[("M1", "M2")],
            &[],
        ),
        topo(
            "t02_active_load_cmos_diff_amp",
            vec![
                nmos("M1", "n1", "vinp", "tail"),
                nmos("M2", "vout", "vinn", "tail"),
                pmos("M3", "n1", "n1", "vdd"),
                pmos("M4", "vout", "n1", "vdd"),
                nmos("M5", "tail", "nbias", "vss"),
                nmos("M6", "nbias", "nbias", "vss"),
                idc("I_BIAS", "vdd", "nbias", "20u"),
                cap("C_L", "vout", "vss", "500f"),
            ],
            &[("M1", "M2")],
            &[("M3", "M4"), ("M6", "M5")],
        ),
        topo(
            "t03_folded_cascode_ota",
            vec![
                nmos("M1", "f1", "vinp", "tail"),
                nmos("M2", "f2", "vinn", "tail"),
                nmos("M0", "tail", "vbn", "vss"),
                pmos("M3", "f1", "vbp1", "vdd"),
                pmos("M4", "f2", "vbp1", "vdd"),
                pmos("M5", "c1", "vbp2", "f1"),
                pmos("M6", "vout", "vbp2", "f2"),
                nmos("M7", "c1", "vbn2", "m1"),
                nmos("M8", "vout", "vbn2", "m2"),
                nmos("M9", "m1", "c1", "vss"),
                nmos("M10", "m2", "c1", "vss"),
                vdc("V_BP1", "vdd", "vbp1", "0.5"),
                vdc("V_BP2", "vdd", "vbp2", "0.8"),
                vdc("V_BN", "vbn", "vss", "0.5"),
                vdc("V_BN2", "vbn2", "vss", "0.8"),
                cap("C_L", "vout", "vss", "1p"),
            ],
            &[("M1", "M2")],
            &[],
        ),
        topo(
            "t04_two_stage_miller_ota",
            vec![
                nmos("M1", "n1", "vinp", "tail"),
                nmos("M2", "n2", "vinn", "tail"),
                pmos("M3", "n1", "n1", "vdd"),
                pmos("M4", "n2", "n1", "vdd"),
                nmos("M5", "tail", "nbias", "vss"),
                nmos("M6", "nbias", "nbias", "vss"),
                pmos("M7", "vout", "n2", "vdd"),
                nmos("M8", "vout", "nbias", "vss"),
                idc("I_BIAS", "vdd", "nbias", "20u"),
                cap("C_C", "n2", "nz", "1p"),
                res("R_Z", "nz", "vout", "2k"),
                cap("C_L", "vout", "vss", "2p"),
            ],
            &[("M1", "M2")],
            &[("M3", "M4")],
        ),
        topo(
            "t05_telescopic_cascode_amp",
            vec![
                nmos("M1", "c1", "vinp", "tail"),
                nmos("M2", "c2", "vinn", "tail"),
                nmos("M3", "voutn", "vbn", "c1"),
                nmos("M4", "voutp", "vbn", "c2"),
                pmos("M5", "voutn", "vbp", "p1"),
                pmos("M6", "voutp", "vbp", "p2"),
                pmos("M7", "p1", "vbp2", "vdd"),
                pmos("M8", "p2", "vbp2", "vdd"),
                nmos("M9", "tail", "vbt", "vss"),
                vdc("V_BN", "vbn", "vss", "0.9"),
                vdc("V_BP", "vdd", "vbp", "0.9"),
                vdc("V_BP2", "vdd", "vbp2", "0.5"),
                vdc("V_BT", "vbt", "vss", "0.5"),
            ],
            &[("M1", "M2")],
            &[],
        ),
        topo(
            "t06_nmos_current_mirror",
            vec![
                idc("I_REF", "vdd", "nref", "50u"),
                nmos("M1", "nref", "nref", "vss"),
                nmos("M2", "iout", "nref", "vss"),
                res("R_L", "vdd", "iout", "5k"),
            ],
            &[],
            &[("M1", "M2")],
        ),
        topo(
            "t07_cascode_current_mirror",
            vec![
                idc("I_REF", "vdd", "n3", "50u"),
                nmos("M3", "n3", "n3", "n1"),
                nmos("M1", "n1", "n1", "vss"),
                nmos("M2", "n2", "n1", "vss"),
                nmos("M4", "iout", "n3", "n2"),
                res("R_L", "vdd", "iout", "5k"),
            ],
            &[],
            &[("M1", "M2"), ("M3", "M4")],
        ),
        topo(
            "t08_bandgap_reference",
            vec![
                pmos("M1", "pg", "pg", "vdd"),
                pmos("M2", "nx", "pg", "vdd"),
                pmos("M3", "vref", "pg", "vdd"),
                nmos("M4", "nx", "nx", "e1"),
                nmos("M5", "pg", "nx", "e2r"),
                npn("Q1", "e1", "e1", "vss", "1"),
                res("R1", "e2r", "e2", "2k"),
                npn("Q2", "e2", "e2", "vss", "8"),
                res("R2", "vref", "q3", "20k"),
                npn("Q3", "q3", "q3", "vss", "1"),
            ],
            &[],
            &[("M4", "M5")],
        ),
        topo("t09_ring_oscillator_5_stage", ring, &[], &[]),
        topo(
            "t10_lna_28ghz_cascode_em",
            vec![
                rf_port("P_IN", "rfin", "vss", "1"),
                spiral("L_G", "rfin", "g1", "350p"),
                res("R_B", "vbias", "g1", "5k"),
                vdc("V_B", "vbias", "vss", "0.45"),
                nmos("M1", "x", "g1", "s1"),
                spiral("L_S", "s1", "vss", "60p"),
                nmos("M2", "dout", "vcas", "x"),
                vdc("V_CAS", "vcas", "vss", "1.0"),
                spiral("L_D", "vdd", "dout", "250p"),
                cap("C_OUT", "dout", "rfout", "150f"),
                rf_port("P_OUT", "rfout", "vss", "2"),
            ],
            &[],
            &[],
        ),
        topo(
            "t11_cross_coupled_lc_vco",
            vec![
                nmos("M1", "outp", "outn", "tail"),
                nmos("M2", "outn", "outp", "tail"),
                ind("L1", "vdd", "outp", "1n"),
                ind("L2", "vdd", "outn", "1n"),
                cap("C_T", "outp", "outn", "200f"),
                nmos("M3", "tail", "nbias", "vss"),
                nmos("M4", "nbias", "nbias", "vss"),
                idc("I_BIAS", "vdd", "nbias", "100u"),
            ],
            &[("M1", "M2")],
            &[("M4", "M3")],
        ),
        topo(
            "t12_source_follower_rc_filter",
            vec![
                nmos("M1", "vdd", "vin", "vs"),
                nmos("M2", "vs", "nbias", "vss"),
                nmos("M3", "nbias", "nbias", "vss"),
                idc("I_REF", "vdd", "nbias", "50u"),
                res("R_F", "vs", "vout", "1k"),
                cap("C_F", "vout", "vss", "1p"),
            ],
            &[],
            &[("M3", "M2")],
        ),
    ]
}

fn write_topology(t: &Topology, path: &Path) -> SchematicDb {
    let mut db = SchematicDb::new(t.name, Some(IHP.to_owned()));
    for d in &t.devices {
        db.add_instance(d.clone()).expect("unique refdes");
    }
    write_rschem_file(path, &db).expect("write topology");
    db
}

#[derive(Debug)]
struct LayoutReceipt {
    devices: usize,
    wires: usize,
    primitives: usize,
    wall_ms: f64,
}

/// Run `auto-layout` on one topology and collect every independently detected violation.
fn verify_topology(
    t: &Topology,
    dir: &Path,
    lib: &SymbolLibrary,
) -> Result<LayoutReceipt, Vec<String>> {
    let input = dir.join(format!("{}.rschem", t.name));
    let output = dir.join(format!("{}_placed.rschem", t.name));
    let rerun = dir.join(format!("{}_placed_again.rschem", t.name));
    let input_db = write_topology(t, &input);
    let layout = |out: &Path, style: &str| {
        rustschem(&[
            "auto-layout",
            s(&input),
            "--style",
            style,
            "--symmetry",
            "auto",
            "--route",
            "astar",
            "--out",
            s(out),
            "--timing",
        ])
    };
    let (code, env) = layout(&output, "razavi");
    if code != 0 || env["ok"] != true || env["command"] != "auto-layout" {
        return Err(vec![format!("auto-layout exit {code}: {env:#}")]);
    }
    let mut problems = Vec::new();

    // 1. Valid, canonical, deterministic `.rschem` output whose rev matches the receipt.
    let text = fs::read_to_string(&output).expect("read output");
    let out_db = match SchematicDb::from_json_str(&text, &limits()) {
        Ok(db) => db,
        Err(e) => return Err(vec![format!("output is not a valid sheet: {e}")]),
    };
    if out_db.to_canonical_json().expect("canonical") != text {
        problems.push("output is not canonical JSON".to_owned());
    }
    let rev = out_db.revision_sha256().expect("rev");
    if env["payload"]["new_rev"] != rev.as_str() {
        problems.push("payload.new_rev does not match the written sheet".to_owned());
    }
    if env["payload"]["prev_rev"] != input_db.revision_sha256().expect("rev").as_str() {
        problems.push("payload.prev_rev does not match the input sheet".to_owned());
    }
    let (code2, _) = layout(&rerun, "razavi");
    if code2 != 0 || fs::read(&rerun).expect("rerun") != text.as_bytes() {
        problems.push("auto-layout is not byte-deterministic across runs".to_owned());
    }
    let alias = dir.join(format!("{}_textbook.rschem", t.name));
    let (code3, receipt) = layout(&alias, "textbook");
    if code3 != 0
        || receipt["payload"]["new_rev"] != env["payload"]["new_rev"]
        || fs::read(&alias).expect("textbook output") != text.as_bytes()
    {
        problems.push("textbook alias changed layout or revision".to_owned());
    }

    // 2. Electrical content preserved: same devices, symbols, params, EM bindings.
    for (_, want) in input_db.instances.iter() {
        match instance(&out_db, &want.refdes) {
            None => problems.push(format!("device {} dropped", want.refdes)),
            Some(got) => {
                if got.symbol != want.symbol
                    || got.params != want.params
                    || got.em_block != want.em_block
                {
                    problems.push(format!("device {} electrically altered", want.refdes));
                }
            }
        }
    }
    for (_, got) in out_db.instances.iter() {
        if input_db.find_instance(&got.refdes).is_none() && !is_connector(lib, got) {
            problems.push(format!(
                "unexpected non-connector device {} added",
                got.refdes
            ));
        }
    }

    // 3. Drawn connectivity == input pin_nets (0 opens, 0 shorts), via the independent extractor.
    problems.extend(connectivity_problems(
        &semantic_pin_nets(&input_db),
        &out_db,
        lib,
    ));
    if out_db.wires.is_empty() {
        problems.push("no wires routed".to_owned());
    }
    let (dcode, denv) = rustschem(&["diff", s(&input), s(&output)]);
    if dcode != 0 {
        problems.push(format!(
            "`rustschem diff input output` reports electrical differences: {:#}",
            denv["payload"]
        ));
    }

    // 4. Zero wire/body crossings (library + receipt + independent oracle) and legal placement.
    let lib_crossings = count_wire_body_crossings(&out_db, lib).expect("crossings");
    if lib_crossings != 0 || env["payload"]["report"]["body_crossings"] != 0 {
        problems.push(format!(
            "body crossings: library={lib_crossings} receipt={}",
            env["payload"]["report"]["body_crossings"]
        ));
    }
    problems.extend(wire_geometry_problems(&out_db, lib));
    problems.extend(placement_problems(&out_db, lib));

    // 5. Recognized diff pairs / current mirrors are exactly mirror-symmetric.
    let prims: Vec<AnalogPrimitive> =
        serde_json::from_value(env["payload"]["report"]["primitives"].clone())
            .expect("primitives schema");
    let pair = |x: &str, y: &str| BTreeSet::from([x.to_owned(), y.to_owned()]);
    for &(a, b) in &t.diff_pairs {
        let found = prims.iter().any(|p| {
            matches!(p, AnalogPrimitive::DiffPair { left, right, .. }
                if pair(left, right) == pair(a, b))
        });
        if !found {
            problems.push(format!("diff pair {a}/{b} not recognized"));
        }
        problems.extend(mirror_problem(&out_db, lib, a, b, true));
    }
    for &(a, b) in &t.mirror_pairs {
        let found = prims.iter().any(|p| {
            matches!(p, AnalogPrimitive::CurrentMirror { reference, mirrors, .. }
                if [a, b].iter().all(|d| reference.as_str() == *d || mirrors.iter().any(|m| m.as_str() == *d)))
        });
        if !found {
            problems.push(format!("current mirror {a}/{b} not recognized"));
        }
        problems.extend(mirror_problem(&out_db, lib, a, b, false));
    }
    for p in &prims {
        match p {
            AnalogPrimitive::DiffPair { left, right, .. } => {
                problems.extend(mirror_problem(&out_db, lib, left, right, true));
            }
            AnalogPrimitive::CurrentMirror {
                reference, mirrors, ..
            } if mirrors.len() == 1 => {
                problems.extend(mirror_problem(&out_db, lib, reference, &mirrors[0], false));
            }
            _ => {}
        }
    }

    // 6. Release-build latency gate: end-to-end place + route + label < 30 ms.
    let wall_ms = env["wall_ms"].as_f64().unwrap_or(f64::INFINITY);
    if !cfg!(debug_assertions) && wall_ms >= 30.0 {
        problems.push(format!("wall time {wall_ms:.2} ms >= 30 ms"));
    }

    let unique: BTreeSet<String> = problems.into_iter().collect();
    if unique.is_empty() {
        Ok(LayoutReceipt {
            devices: input_db.instances.len(),
            wires: out_db.wires.len(),
            primitives: prims.len(),
            wall_ms,
        })
    } else {
        Err(unique.into_iter().collect())
    }
}

#[test]
fn auto_layout_cross_verifies_twelve_analog_rf_topologies() {
    let lib = SymbolLibrary::builtin();
    let dir = tempfile::tempdir().expect("tempdir");
    let topologies = twelve_topologies();
    assert_eq!(topologies.len(), 12);

    let mut failures = Vec::new();
    for t in &topologies {
        match verify_topology(t, dir.path(), &lib) {
            Ok(r) => eprintln!(
                "{:<34} devices={:>2} wires={:>3} primitives={:>2} wall_ms={:.2}",
                t.name, r.devices, r.wires, r.primitives, r.wall_ms
            ),
            Err(problems) => failures.push(format!("{}:\n  - {}", t.name, problems.join("\n  - "))),
        }
    }
    assert!(
        failures.is_empty(),
        "{} / 12 topologies failed Phase 2 auto-layout gates:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn auto_layout_rejects_invalid_input_and_supports_place_only() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("out.rschem");
    let malformed = workspace_root().join("fixtures/hostile/malformed.rschem");
    let (code, env) = rustschem(&["auto-layout", s(&malformed), "--out", s(&out)]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(env["ok"], false);
    assert!(!out.exists(), "no output may be written on invalid input");

    let input = dir.path().join("mirror.rschem");
    let topologies = twelve_topologies();
    let topo = &topologies[5];
    write_topology(topo, &input);
    let (code, env) = rustschem(&[
        "auto-layout",
        s(&input),
        "--route",
        "none",
        "--out",
        s(&out),
    ]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["payload"]["route"], false);
    assert_eq!(env["payload"]["report"]["routed_nets"], 0);
    assert!(
        read_db(&out).wires.is_empty(),
        "--route none must not draw wires"
    );
}

/// The oracles must not be vacuous: injected opens, shorts, body crossings, and symmetry breaks
/// on a real auto-layout output are all detected.
#[test]
fn independent_oracles_detect_injected_layout_defects() {
    let lib = SymbolLibrary::builtin();
    let dir = tempfile::tempdir().expect("tempdir");
    let topologies = twelve_topologies();
    let mirror = &topologies[5];
    let input = dir.path().join("mirror.rschem");
    let output = dir.path().join("mirror_placed.rschem");
    let expected = semantic_pin_nets(&write_topology(mirror, &input));
    let (code, env) = rustschem(&["auto-layout", s(&input), "--out", s(&output)]);
    assert_eq!(code, 0, "{env:#}");
    let placed = read_db(&output);
    assert!(connectivity_problems(&expected, &placed, &lib).is_empty());
    assert!(wire_geometry_problems(&placed, &lib).is_empty());
    assert_eq!(mirror_problem(&placed, &lib, "M1", "M2", false), None);

    let mut open = placed.clone();
    let wire_ids: Vec<_> = open.wires.iter().map(|(id, _)| id).collect();
    for id in wire_ids {
        open.wires.remove(id);
    }
    let problems = connectivity_problems(&expected, &open, &lib);
    assert!(
        problems.iter().any(|p| p.starts_with("OPEN")),
        "{problems:?}"
    );

    // A straight D-S strap on M2 shorts `iout` to `vss` and cuts through the device body.
    let m2 = instance(&placed, "M2").expect("M2");
    let pins: BTreeMap<String, PointI64> = lib
        .instance_pins_world(&placed, m2)
        .expect("pins")
        .into_iter()
        .map(|(n, p, _)| (n, p))
        .collect();
    let mut short = placed.clone();
    short.add_wire(WireRec {
        p0: pins["D"],
        p1: pins["S"],
        net_hint: None,
        bus_width: 1,
        locked: false,
    });
    let problems = connectivity_problems(&expected, &short, &lib);
    assert!(
        problems.iter().any(|p| p.starts_with("SHORT")),
        "{problems:?}"
    );
    let problems = wire_geometry_problems(&short, &lib);
    assert!(
        problems.iter().any(|p| p.contains("crosses body of M2")),
        "{problems:?}"
    );

    let mut skewed = placed.clone();
    let id = skewed.find_instance("M2").expect("M2");
    if let Some(inst) = skewed.instances.get_mut(id) {
        inst.origin.y += skewed.grid_mgu;
    }
    assert!(mirror_problem(&skewed, &lib, "M1", "M2", false).is_some());
}

// ---------------------------------------------------------------------------------------------
// Agent `edit --ops`: optimistic concurrency, atomic rollback, dry-run, auto-route
// ---------------------------------------------------------------------------------------------

fn write_ops(dir: &Path, name: &str, batch: &Value) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, serde_json::to_vec_pretty(batch).expect("ops json")).expect("write ops");
    path
}

fn place_op(refdes: &str, symbol: &str, params: Value) -> Value {
    json!({ "op": "place", "refdes": refdes, "symbol": symbol, "params": params })
}

fn connect_op(net: &str, pins: &[&str]) -> Value {
    json!({ "op": "connect", "net": net, "pins": pins })
}

fn new_sheet(path: &Path) -> String {
    let (code, env) = rustschem(&["new", s(path), "--pdk", IHP]);
    assert_eq!(code, 0, "{env:#}");
    env["payload"]["rev"].as_str().expect("rev").to_owned()
}

#[test]
fn edit_enforces_base_rev_atomic_rollback_and_dry_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sheet = dir.path().join("amp.rschem");
    let rev0 = new_sheet(&sheet);

    // Valid --base-rev commits and advances the revision.
    let build = write_ops(
        dir.path(),
        "build.json",
        &json!({
            "schema": "rustschem.edit.v1",
            "ops": [
                place_op("M1", NMOS, json!({ "w": "10u", "l": "0.13u", "ng": "4" })),
                place_op("M2", NMOS, json!({ "w": "10u", "l": "0.13u", "ng": "4" })),
                place_op("R1", "analog_basic:res", json!({ "r": "10k" })),
                connect_op("vtail", &["M1.S", "M2.S"]),
                connect_op("vout", &["M1.D", "R1.N"]),
                { "op": "set_param", "refdes": "M1", "key": "w", "value": "16u" },
            ],
        }),
    );
    let (code, env) = rustschem(&[
        "edit",
        s(&sheet),
        "--ops",
        s(&build),
        "--base-rev",
        rev0.as_str(),
    ]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["command"], "edit");
    assert_eq!(env["payload"]["prev_rev"], rev0.as_str());
    assert_eq!(env["payload"]["ops_applied"], 6);
    assert_eq!(env["payload"]["written"], true);
    let rev1 = file_rev(&sheet);
    assert_ne!(rev1, rev0);
    assert_eq!(env["payload"]["new_rev"], rev1.as_str());
    let db1 = read_db(&sheet);
    let m1 = instance(&db1, "M1").expect("M1");
    assert_eq!(m1.params["w"], "16u");
    assert_eq!(m1.pin_nets["S"], "vtail");
    let committed = fs::read(&sheet).expect("bytes");

    let assert_untouched = |what: &str| {
        assert_eq!(
            fs::read(&sheet).expect("bytes"),
            committed,
            "{what}: sheet bytes must be untouched"
        );
    };
    let tweak = json!({
        "schema": "rustschem.edit.v1",
        "ops": [{ "op": "set_param", "refdes": "M2", "key": "w", "value": "20u" }],
    });
    let tweak_path = write_ops(dir.path(), "tweak.json", &tweak);

    // Stale --base-rev (CLI flag) and stale batch base_rev are both rejected with exit 2.
    let (code, env) = rustschem(&[
        "edit",
        s(&sheet),
        "--ops",
        s(&tweak_path),
        "--base-rev",
        rev0.as_str(),
    ]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(diag_code(&env), "RSCHEM_REVISION_CONFLICT");
    assert_untouched("stale --base-rev");
    let mut stale = tweak.clone();
    stale["base_rev"] = json!(rev0);
    let stale_path = write_ops(dir.path(), "stale.json", &stale);
    let (code, env) = rustschem(&["edit", s(&sheet), "--ops", s(&stale_path)]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(diag_code(&env), "RSCHEM_REVISION_CONFLICT");
    assert_untouched("stale batch base_rev");

    // CLI --base-rev disagreeing with the batch base_rev is an invalid request.
    let mut fresh = tweak.clone();
    fresh["base_rev"] = json!(rev1);
    let fresh_path = write_ops(dir.path(), "fresh.json", &fresh);
    let (code, env) = rustschem(&[
        "edit",
        s(&sheet),
        "--ops",
        s(&fresh_path),
        "--base-rev",
        "sha256:0000",
    ]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(diag_code(&env), "RSCHEM_INVALID_OP");
    assert_untouched("conflicting base_rev sources");

    // A batch failing at op 3 rolls back ops 1-2 completely.
    let failing = write_ops(
        dir.path(),
        "failing.json",
        &json!({
            "schema": "rustschem.edit.v1",
            "ops": [
                { "op": "set_param", "refdes": "M1", "key": "w", "value": "99u" },
                place_op("M3", PMOS, json!({})),
                { "op": "set_param", "refdes": "M_MISSING", "key": "w", "value": "1u" },
                place_op("M4", PMOS, json!({})),
            ],
        }),
    );
    let (code, env) = rustschem(&[
        "edit",
        s(&sheet),
        "--ops",
        s(&failing),
        "--base-rev",
        rev1.as_str(),
    ]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(diag_code(&env), "RSCHEM_NOT_FOUND");
    assert_untouched("failing op 3");

    // Schema / JSON / auto_layout-mode validation all exit 2 without touching the sheet.
    let mut wrong_schema = tweak.clone();
    wrong_schema["schema"] = json!("rustschem.edit.v0");
    let p = write_ops(dir.path(), "schema.json", &wrong_schema);
    let (code, env) = rustschem(&["edit", s(&sheet), "--ops", s(&p)]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_UNSUPPORTED_SCHEMA"));
    let p = dir.path().join("garbage.json");
    fs::write(&p, "{ not json").expect("write");
    let (code, env) = rustschem(&["edit", s(&sheet), "--ops", s(&p)]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_INVALID_JSON"));
    let mut bad_mode = tweak.clone();
    bad_mode["auto_layout"] = json!("route-only");
    let p = write_ops(dir.path(), "mode.json", &bad_mode);
    let (code, env) = rustschem(&["edit", s(&sheet), "--ops", s(&p)]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_INVALID_OP"));
    assert_untouched("invalid batch payloads");

    // --dry-run predicts the exact new revision without writing.
    let (code, env) = rustschem(&[
        "edit",
        s(&sheet),
        "--ops",
        s(&tweak_path),
        "--base-rev",
        rev1.as_str(),
        "--dry-run",
    ]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["payload"]["dry_run"], true);
    assert_eq!(env["payload"]["written"], false);
    assert_eq!(env["payload"]["prev_rev"], rev1.as_str());
    let predicted = env["payload"]["new_rev"]
        .as_str()
        .expect("new_rev")
        .to_owned();
    assert_ne!(predicted, rev1);
    assert_untouched("--dry-run");

    let (code, env) = rustschem(&[
        "edit",
        s(&sheet),
        "--ops",
        s(&tweak_path),
        "--base-rev",
        rev1.as_str(),
    ]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["payload"]["new_rev"], predicted.as_str());
    assert_eq!(file_rev(&sheet), predicted);
}

/// 5T OTA built purely from semantic `place` + `connect` ops (no coordinates).
fn ota_ops() -> (Vec<Value>, Vec<(&'static str, Vec<&'static str>)>) {
    let nets: Vec<(&str, Vec<&str>)> = vec![
        ("vinp", vec!["M1.G"]),
        ("vinn", vec!["M2.G"]),
        ("tail", vec!["M1.S", "M2.S", "M5.D"]),
        ("n1", vec!["M1.D", "M3.D", "M3.G", "M4.G"]),
        ("vout", vec!["M2.D", "M4.D", "C_L.P"]),
        ("nbias", vec!["M5.G", "M6.G", "M6.D", "I_BIAS.N"]),
        ("vdd", vec!["M3.S", "M4.S", "M3.B", "M4.B", "I_BIAS.P"]),
        (
            "vss",
            vec!["M1.B", "M2.B", "M5.S", "M5.B", "M6.S", "M6.B", "C_L.N"],
        ),
    ];
    let mos = json!({ "w": "10u", "l": "0.5u" });
    let mut ops = vec![
        place_op("M1", NMOS, mos.clone()),
        place_op("M2", NMOS, mos.clone()),
        place_op("M3", PMOS, mos.clone()),
        place_op("M4", PMOS, mos.clone()),
        place_op("M5", NMOS, mos.clone()),
        place_op("M6", NMOS, mos),
        place_op("I_BIAS", "analog_basic:idc", json!({ "dc": "20u" })),
        place_op("C_L", "analog_basic:cap", json!({ "c": "500f" })),
    ];
    ops.extend(nets.iter().map(|(n, pins)| connect_op(n, pins)));
    (ops, nets)
}

#[test]
fn edit_auto_route_turns_semantic_connects_into_routed_geometry() {
    let lib = SymbolLibrary::builtin();
    let dir = tempfile::tempdir().expect("tempdir");
    let sheet = dir.path().join("ota.rschem");
    let rev0 = new_sheet(&sheet);
    let (ops, nets) = ota_ops();
    let ops_path = write_ops(
        dir.path(),
        "ota.json",
        &json!({ "schema": "rustschem.edit.v1", "base_rev": rev0, "ops": ops }),
    );
    let (code, env) = rustschem(&["edit", s(&sheet), "--ops", s(&ops_path), "--auto-route"]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["payload"]["layout_mode"], "full");
    assert_eq!(env["payload"]["auto_layout"]["placed_instances"], 8);
    let db = read_db(&sheet);
    assert_eq!(
        env["payload"]["new_rev"],
        db.revision_sha256().expect("rev").as_str()
    );

    let expected: PinNetMap = nets
        .iter()
        .flat_map(|(net, pins)| {
            pins.iter().map(move |p| {
                let (r, pin) = p.split_once('.').expect("REFDES.PIN");
                ((r.to_owned(), pin.to_owned()), (*net).to_owned())
            })
        })
        .collect();
    let mut problems = connectivity_problems(&expected, &db, &lib);
    problems.extend(wire_geometry_problems(&db, &lib));
    problems.extend(placement_problems(&db, &lib));
    assert!(!db.wires.is_empty(), "--auto-route must draw wires");
    assert_eq!(count_wire_body_crossings(&db, &lib).expect("crossings"), 0);
    assert!(
        problems.is_empty(),
        "auto-routed OTA:\n{}",
        problems.join("\n")
    );

    // `route_only` keeps placement fixed and keeps connectivity exact.
    let origins: BTreeMap<String, (PointI64, TransformD4)> = db
        .instances
        .iter()
        .map(|(_, i)| (i.refdes.clone(), (i.origin, i.transform)))
        .collect();
    let reroute = write_ops(
        dir.path(),
        "reroute.json",
        &json!({
            "schema": "rustschem.edit.v1",
            "auto_layout": "route_only",
            "ops": [{ "op": "set_param", "refdes": "C_L", "key": "c", "value": "1p" }],
        }),
    );
    let (code, env) = rustschem(&["edit", s(&sheet), "--ops", s(&reroute)]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["payload"]["layout_mode"], "route_only");
    assert!(env["payload"]["route"].is_object(), "{env:#}");
    let rerouted = read_db(&sheet);
    for (_, i) in rerouted.instances.iter() {
        assert_eq!(
            origins.get(&i.refdes),
            Some(&(i.origin, i.transform)),
            "{} moved",
            i.refdes
        );
    }
    let problems = connectivity_problems(&expected, &rerouted, &lib);
    assert!(
        problems.is_empty(),
        "route_only OTA:\n{}",
        problems.join("\n")
    );
}

// ---------------------------------------------------------------------------------------------
// `erc`: clean golden circuits pass, injected faults fail with the right code
// ---------------------------------------------------------------------------------------------

const GOLDEN: [&str; 5] = [
    "diff_amp.rschem",
    "folded_cascode_ota.rschem",
    "bandgap.rschem",
    "ring_osc.rschem",
    "lna_28ghz_em.rschem",
];

fn erc_codes(env: &Value) -> BTreeSet<String> {
    env["payload"]["diagnostics"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d["code"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn label(name: &str, pos: PointI64, kind: LabelKind) -> NetLabelRec {
    NetLabelRec {
        name: name.to_owned(),
        pos,
        kind,
        bus_width: 1,
        orientation: None,
    }
}

#[test]
fn erc_passes_golden_circuits_and_fails_injected_faults() {
    for name in GOLDEN {
        let (code, env) = rustschem(&["erc", s(&golden(name))]);
        assert_eq!(code, 0, "{name} must be ERC-clean: {:#}", env["payload"]);
        assert_eq!(env["ok"], true);
        assert_eq!(env["status"], "ok");
        assert_eq!(env["command"], "erc");
        assert_eq!(env["payload"]["error_count"], 0);
    }

    let lib = SymbolLibrary::builtin();
    let dir = tempfile::tempdir().expect("tempdir");
    let base = read_db(&golden("diff_amp.rschem"));
    let vss_label = base
        .labels
        .iter()
        .map(|(_, l)| l.clone())
        .find(|l| l.name == "vss")
        .expect("diff_amp has a vss label");

    let mut floating_gate = base.clone();
    let mut probe = dev("M_FLOAT", NMOS, &[], &[("w", "1u"), ("l", "0.13u")]);
    probe.origin = PointI64::new(600_000, 600_000);
    for (pin, pos, _) in lib
        .instance_pins_world(&floating_gate, &probe)
        .expect("pins")
    {
        match pin.as_str() {
            "D" => floating_gate.add_label(label("vdd", pos, LabelKind::Supply)),
            "S" | "B" => floating_gate.add_label(label("vss", pos, LabelKind::Ground)),
            _ => continue, // G intentionally left floating.
        };
    }
    floating_gate.add_instance(probe).expect("add probe");

    let mut supply_short = base.clone();
    supply_short.add_label(label("vdd", vss_label.pos, LabelKind::Supply));

    let mut unknown_model = base.clone();
    let id = unknown_model.find_instance("M1").expect("M1");
    if let Some(m1) = unknown_model.instances.get_mut(id) {
        m1.symbol = "ihp:sg13_does_not_exist".to_owned();
    }

    let mut dangling = base.clone();
    dangling.add_wire(WireRec {
        p0: PointI64::new(700_000, 700_000),
        p1: PointI64::new(740_000, 700_000),
        net_hint: None,
        bus_width: 1,
        locked: false,
    });

    let faults: [(&str, SchematicDb, &str, bool); 4] = [
        ("floating_gate", floating_gate, "ERC_FLOATING_INPUT", false),
        ("supply_short", supply_short, "ERC_SUPPLY_SHORT", false),
        ("unknown_model", unknown_model, "ERC_UNKNOWN_MODEL", false),
        // Dangling wires may be warnings: `--strict` must still fail them.
        ("dangling_wire", dangling, "ERC_DANGLING_WIRE", true),
    ];
    for (name, db, expected_code, strict) in faults {
        let path = dir.path().join(format!("{name}.rschem"));
        write_rschem_file(&path, &db).expect("write fault");
        let mut args = vec!["erc", s(&path)];
        if strict {
            args.push("--strict");
        }
        let (code, env) = rustschem(&args);
        assert_eq!(code, 1, "{name} must fail ERC: {:#}", env["payload"]);
        assert_eq!(env["ok"], false);
        assert_eq!(env["status"], "erc_failed");
        assert_eq!(env["payload"]["ok"], false);
        assert!(
            erc_codes(&env).contains(expected_code),
            "{name}: expected {expected_code}, got {:?}",
            erc_codes(&env)
        );
    }

    let (code, env) = rustschem(&[
        "erc",
        s(&workspace_root().join("fixtures/hostile/malformed.rschem")),
    ]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_INVALID_JSON"));
    let (code, env) = rustschem(&["erc", s(&dir.path().join("missing.rschem"))]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_IO"));
}

// ---------------------------------------------------------------------------------------------
// `diff`: structural electrical diff + visual SVG / PNG overlay
// ---------------------------------------------------------------------------------------------

#[test]
fn diff_detects_identity_and_routed_modifications_with_visual_overlay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = golden("diff_amp.rschem");

    let (code, env) = rustschem(&["diff", s(&a), s(&a)]);
    assert_eq!(code, 0, "{env:#}");
    assert_eq!(env["ok"], true);
    assert_eq!(env["status"], "identical");
    assert_eq!(env["payload"]["identical"], true);
    assert_eq!(env["payload"]["rev_a"], env["payload"]["rev_b"]);

    // Cosmetic-only edits change the revision but not the electrical content.
    let mut cosmetic = read_db(&a);
    cosmetic.description = Some("re-annotated copy".to_owned());
    cosmetic.add_annotation(AnnotationRec {
        id: "note1".to_owned(),
        pos: PointI64::new(0, 200_000),
        text: "Phase 2 visual diff".to_owned(),
        style: String::new(),
    });
    let cosmetic_path = dir.path().join("cosmetic.rschem");
    write_rschem_file(&cosmetic_path, &cosmetic).expect("write");
    let (code, env) = rustschem(&["diff", s(&a), s(&cosmetic_path)]);
    assert_eq!(code, 0, "{env:#}");
    assert_ne!(env["payload"]["rev_a"], env["payload"]["rev_b"]);

    // Electrical modifications applied through the real `edit` pipeline.
    let b = dir.path().join("diff_amp_v2.rschem");
    fs::copy(&a, &b).expect("copy");
    let ops = write_ops(
        dir.path(),
        "v2.json",
        &json!({
            "schema": "rustschem.edit.v1",
            "ops": [
                { "op": "set_param", "refdes": "M1", "key": "w", "value": "20u" },
                { "op": "remove_instance", "refdes": "C_L" },
                {
                    "op": "place", "refdes": "R_NEW", "symbol": "analog_basic:res",
                    "origin": { "x": 600000, "y": 0 }, "params": { "r": "1k" }
                },
                { "op": "set_sheet_param", "key": "Ibias", "value": "40u" },
            ],
        }),
    );
    let (code, env) = rustschem(&["edit", s(&b), "--ops", s(&ops)]);
    assert_eq!(code, 0, "{env:#}");

    for ext in ["svg", "png"] {
        let out = dir.path().join(format!("diff.{ext}"));
        let (code, env) = rustschem(&["diff", s(&a), s(&b), "--out", s(&out)]);
        assert_eq!(code, 1, "{env:#}");
        assert_eq!(env["ok"], false);
        assert_eq!(env["status"], "diff_found");
        let p = &env["payload"];
        assert_eq!(p["identical"], false);
        assert_eq!(p["added_instances"], json!(["R_NEW"]));
        assert_eq!(p["removed_instances"], json!(["C_L"]));
        assert_eq!(p["added_nets"], json!([]));
        assert_eq!(p["removed_nets"], json!([]));
        let modified = p["modified_instances"].as_array().expect("modified");
        assert_eq!(modified.len(), 1, "{p:#}");
        assert_eq!(modified[0]["refdes"], "M1");
        assert_eq!(
            modified[0]["param_changes"],
            json!([{ "key": "w", "before": "Win", "after": "20u" }])
        );
        assert_eq!(
            p["sheet_param_changes"],
            json!([{ "key": "Ibias", "before": "20u", "after": "40u" }])
        );
        assert_eq!(p["visual"]["format"], ext);
        let bytes = fs::read(&out).expect("visual diff");
        if ext == "svg" {
            let svg = String::from_utf8(bytes).expect("utf8 svg");
            assert!(svg.contains("<svg") && svg.trim_end().ends_with("</svg>"));
        } else {
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() > 1_000);
        }
    }

    let (code, env) = rustschem(&["diff", s(&a), s(&b), "--out", s(&dir.path().join("d.gif"))]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_INVALID_OP"));
    let (code, env) = rustschem(&["diff", s(&a), s(&dir.path().join("missing.rschem"))]);
    assert_eq!((code, diag_code(&env)), (2, "RSCHEM_IO"));
}

#[test]
fn diff_tracks_semantic_pin_net_changes_on_coordinate_free_sheets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let a = dir.path().join("ota.rschem");
    write_topology(&twelve_topologies()[1], &a);
    let b = dir.path().join("ota_rewired.rschem");
    fs::copy(&a, &b).expect("copy");
    let ops = write_ops(
        dir.path(),
        "rewire.json",
        &json!({
            "schema": "rustschem.edit.v1",
            "ops": [connect_op("vbias", &["M2.G"])],
        }),
    );
    let (code, env) = rustschem(&["edit", s(&b), "--ops", s(&ops)]);
    assert_eq!(code, 0, "{env:#}");

    let (code, env) = rustschem(&["diff", s(&a), s(&b)]);
    assert_eq!(code, 1, "{env:#}");
    let p = &env["payload"];
    assert_eq!(p["added_nets"], json!(["vbias"]));
    assert_eq!(p["removed_nets"], json!(["vinn"]));
    assert_eq!(
        p["modified_instances"],
        json!([{
            "refdes": "M2",
            "symbol_before": NMOS,
            "symbol_after": NMOS,
            "param_changes": [],
            "pin_net_changes": { "G": ["vinn", "vbias"] },
        }])
    );
}
