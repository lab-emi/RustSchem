// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Netlist reproducibility, independent layout oracles and routed SPICE/CDL round trips.

#![deny(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use rayon::ThreadPoolBuilder;
use rustschem_core::{InstanceRec, ResourceLimits, SchemError, SchematicDb, Severity};
use rustschem_formats::{
    NetlistDialect::{self, Cdl, Ngspice, RustSpice, Spectre, Verilog, Xyce},
    NetlistOptions, NetlistOutput, PdkKind, ProcessCorner, generate_netlist, import_spice_str,
    read_rschem_file, resolve_pdk_context,
};
use rustschem_layout::{AutoLayoutConfig, auto_layout_schematic};
use rustschem_symbols::SymbolLibrary;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MANIFEST: &str = env!("CARGO_MANIFEST_DIR");

fn fixture(name: &str) -> SchematicDb {
    read_rschem_file(
        &Path::new(MANIFEST).join(format!("../../fixtures/canonical/{name}.rschem")),
        &ResourceLimits::default(),
    )
    .unwrap()
}

fn imported(input: &str) -> SchematicDb {
    let result = import_spice_str(input, "bench", &ResourceLimits::default()).unwrap();
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    result.db
}

fn netlist(db: &SchematicDb, lib: &SymbolLibrary, dialect: NetlistDialect) -> NetlistOutput {
    generate_netlist(
        db,
        lib,
        &NetlistOptions {
            dialect,
            ..Default::default()
        },
    )
    .unwrap()
}

fn compare(layout: &str, schematic: &str, pdk: &str, top: &str, mutated: bool) {
    let binary = Path::new(MANIFEST).join("../../../../.work/target/RustLVS/release/rustlvs");
    let dir = tempfile::tempdir().unwrap();
    let layout_path = dir.path().join("layout.spice");
    let schematic_path = dir.path().join("schematic.cdl");
    fs::write(&layout_path, layout).unwrap();
    fs::write(&schematic_path, schematic).unwrap();
    let output = Command::new(&binary)
        .args(["compare", "--layout"])
        .arg(layout_path)
        .arg("--schematic")
        .arg(schematic_path)
        .args(["--pdk", pdk, "--top", top, "--format", "json"])
        .output()
        .unwrap_or_else(|e| panic!("RustLVS binary required at {}: {e}", binary.display()));
    let data: Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{top}: {e}: {output:?}"));
    assert_eq!(
        output.status.code(),
        Some(i32::from(mutated)),
        "{top}: {data}\n{schematic}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if mutated {
        assert_eq!(data["verdict"], "fail");
        assert!(
            data["mismatches"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["kind"] == "PropertyMismatch"
                    && m["properties"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|p| p["name"] == "w")),
            "{data}"
        );
    } else {
        assert_eq!(data["verdict"], "pass", "{top}: {data}");
        assert_eq!(data["mismatches"], json!([]), "{top}: {data}");
        assert!(data["subcircuits_matched"].as_u64().unwrap() >= 1);
    }
}

const DIFF: &str = ".subckt diff_pair inp inn outp outn tail VSS
M1 outp inp tail VSS sg13_lv_nmos W=10u L=0.5u
M2 outn inn tail VSS sg13_lv_nmos W=10u L=0.5u
.ends diff_pair";

const OTA: &str = ".subckt ota5 inp inn bias out VDD VSS
M1 n1 inp tail VSS sg13_lv_nmos W=10u L=0.5u
M2 out inn tail VSS sg13_lv_nmos W=10u L=0.5u
M3 n1 n1 VDD VDD sg13_lv_pmos W=6u L=0.5u
M4 out n1 VDD VDD sg13_lv_pmos W=6u L=0.5u
M5 tail bias VSS VSS sg13_lv_nmos W=4u L=1u
.ends ota5";

const CASCODE: &str = ".subckt mirror ref out VSS
M1 bias bias VSS VSS sg13_lv_nmos W=4u L=1u
M2 ref ref bias VSS sg13_lv_nmos W=4u L=1u
M3 mid bias VSS VSS sg13_lv_nmos W=8u L=1u
M4 out ref mid VSS sg13_lv_nmos W=8u L=1u
.ends mirror";

const FOLDED: &str = ".subckt folded inp inn bp bc bn bias out VDD VSS
M1 fp inp tail VSS sg13_lv_nmos w=8u l=0.5u
M2 fn inn tail VSS sg13_lv_nmos w=8u l=0.5u
M3 fp bp VDD VDD sg13_lv_pmos w=12u l=1u
M4 fn bp VDD VDD sg13_lv_pmos w=12u l=1u
M5 mirror bc fp VDD sg13_lv_pmos w=8u l=0.5u
M6 out bc fn VDD sg13_lv_pmos w=8u l=0.5u
M7 mirror bn n7 VSS sg13_lv_nmos w=4u l=0.5u
M8 out bn n8 VSS sg13_lv_nmos w=4u l=0.5u
M9 n7 mirror VSS VSS sg13_lv_nmos w=4u l=1u
M10 n8 mirror VSS VSS sg13_lv_nmos w=4u l=1u
M11 tail bias VSS VSS sg13_lv_nmos w=4u l=1u
.ends folded";

const BANBA: &str = ".subckt banba va vb vg vref VDD VSS
M1 va vg VDD VDD sg13_lv_pmos w=4u l=2u
M2 vb vg VDD VDD sg13_lv_pmos w=4u l=2u
M3 vref vg VDD VDD sg13_lv_pmos w=4u l=2u
Q1 va va VSS npn13G2 Nx=1
Q2 vx vx VSS npn13G2 Nx=8
R1 vb vx 2k
R2a va VSS 20k
R2b vb VSS 20k
R3 vref VSS 9k
.ends banba";

const SRAM: &str = ".subckt sram6t WL BL BLB VDD VSS
M1 q qb VSS VSS sg13_lv_nmos W=1u L=0.13u
M2 qb q VSS VSS sg13_lv_nmos W=1u L=0.13u
M3 q qb VDD VDD sg13_lv_pmos W=0.5u L=0.13u
M4 qb q VDD VDD sg13_lv_pmos W=0.5u L=0.13u
M5 q WL BL VSS sg13_lv_nmos W=0.7u L=0.13u
M6 qb WL BLB VSS sg13_lv_nmos W=0.7u L=0.13u
.ends sram6t";

const RING: &str = ".subckt inv A Y VDD VSS
Mn Y A VSS VSS sg13_lv_nmos W=1u L=0.13u
Mp Y A VDD VDD sg13_lv_pmos W=2u L=0.13u
.ends inv
.subckt ring_osc out VDD VSS
X1 out a VDD VSS inv
X2 a b VDD VSS inv
X3 b out VDD VSS inv
.ends ring_osc";

const GILBERT: &str = ".subckt gilbert rfp rfn lop lon ifp ifn bias VDD VSS
M1 a rfp tail VSS sg13_lv_nmos w=12u l=0.18u
M2 b rfn tail VSS sg13_lv_nmos w=12u l=0.18u
M3 ifp lop a VSS sg13_lv_nmos w=6u l=0.13u
M4 ifn lon a VSS sg13_lv_nmos w=6u l=0.13u
M5 ifp lon b VSS sg13_lv_nmos w=6u l=0.13u
M6 ifn lop b VSS sg13_lv_nmos w=6u l=0.13u
M7 tail bias VSS VSS sg13_lv_nmos w=8u l=0.5u
R1 VDD ifp 500
R2 VDD ifn 500
.ends gilbert";

// RustLVS compares the two-terminal spiral cell interface. Its SPICE reader
// does not support ideal L cards, so inductance is outside this LVS check.
const VCO: &str = ".subckt inductor2 P N params: w=2u s=2.1u d=25u nr_r=1
.ends inductor2
.subckt lc_vco op on bias VDD VSS
M1 op on tail VSS sg13_lv_nmos w=20u l=0.13u
M2 on op tail VSS sg13_lv_nmos w=20u l=0.13u
M3 tail bias VSS VSS sg13_lv_nmos w=8u l=0.5u
XL1 VDD op inductor2 w=3u s=2.1u d=46u nr_r=2
XL2 VDD on inductor2 w=3u s=2.1u d=46u nr_r=2
C1 op on 280f
.ends lc_vco";

const MILLER: &str = ".subckt miller inp inn bias out VDD VSS
M1 a inp tail VSS sg13_lv_nmos w=10u l=0.5u
M2 b inn tail VSS sg13_lv_nmos w=10u l=0.5u
M3 a a VDD VDD sg13_lv_pmos w=5u l=0.5u
M4 b a VDD VDD sg13_lv_pmos w=5u l=0.5u
M5 tail bias VSS VSS sg13_lv_nmos w=4u l=1u
M6 out b VDD VDD sg13_lv_pmos w=32u l=0.5u
M7 out bias VSS VSS sg13_lv_nmos w=16u l=1u
Rz b c 250
Cc c out 2p
.ends miller";

#[test]
fn spice_import_auto_layout_cdl_roundtrip_10_circuits() {
    let lib = SymbolLibrary::builtin();
    for deck in [
        DIFF, OTA, CASCODE, FOLDED, BANBA, SRAM, RING, GILBERT, VCO, MILLER,
    ] {
        let mut db = imported(deck);
        assert_eq!(db.pdk.as_deref(), Some("ihp-sg13g2"));
        let cfg = AutoLayoutConfig::default();
        for sheet in db.subsheets.values_mut() {
            auto_layout_schematic(sheet, &lib, &cfg).unwrap();
        }
        let report = auto_layout_schematic(&mut db, &lib, &cfg).unwrap();
        assert_eq!(report.placed_instances, db.instances.len());
        assert!(report.routed_nets > 0);
        let cdl = netlist(&db, &lib, Cdl);
        assert!(cdl.diagnostics.is_empty(), "{:?}", cdl.diagnostics);
        // The layout itself must carry the full connectivity after routing.
        for (_, inst) in db.instances.iter_mut() {
            inst.pin_nets.clear();
        }
        for sub in db.subsheets.values_mut() {
            for (_, inst) in sub.instances.iter_mut() {
                inst.pin_nets.clear();
            }
        }
        let geometric = netlist(&db, &lib, Cdl);
        assert_eq!(cdl.text, geometric.text, "lost a connection in {}", db.name);
        compare(deck, &geometric.text, "ihp-sg13g2", &db.name, false);
    }
}

const SKY: &str = ".subckt sky_inv A Y VDD VSS
M1 Y A VSS VSS sky130_fd_pr__nfet_01v8 W=1 L=0.15
M2 Y A VDD VDD sky130_fd_pr__pfet_01v8 W=2 L=0.15
.ends sky_inv";
const GF: &str = ".subckt gf_inv A Y VDD VSS
M1 Y A VSS VSS nfet_03v3 W=1u L=0.28u
M2 Y A VDD VDD pfet_03v3 W=2u L=0.28u
.ends gf_inv";

fn sheet(name: &str, pdk: &str, ports: &str) -> SchematicDb {
    let mut db = SchematicDb::new(name, Some(pdk.into()));
    for (i, pin) in ports.split_whitespace().enumerate() {
        db.add_port(
            serde_json::from_value(json!({"name":pin,"pos":{"x":-100000,"y":i*20000}})).unwrap(),
        );
    }
    db
}

fn insert(db: &mut SchematicDb, value: Value) {
    db.add_instance(serde_json::from_value::<InstanceRec>(value).unwrap())
        .unwrap();
}

fn mos(
    db: &mut SchematicDb,
    refdes: &str,
    symbol: &str,
    pins: [&str; 4],
    width: &str,
    length: &str,
) {
    let [d, g, s, b] = pins;
    insert(
        db,
        json!({"refdes":refdes,"symbol":symbol, "pin_nets":{"D":d,"G":g,"S":s,"B":b},"params":{"w":width,"l":length}}),
    );
}

// Build these schematic databases directly, independently of the layout decks and importer.
fn lvs_schematics() -> [(SchematicDb, &'static str); 5] {
    let n = "ihp:sg13_lv_nmos";
    let p = "ihp:sg13_lv_pmos";
    let mut ota = sheet("ota5", "ihp-sg13g2", "inp inn bias out VDD VSS");
    mos(
        &mut ota,
        "M5",
        n,
        ["common", "bias", "VSS", "VSS"],
        "4u",
        "1u",
    );
    mos(
        &mut ota,
        "M1",
        n,
        ["ref", "inp", "common", "VSS"],
        "10u",
        "0.5u",
    );
    mos(
        &mut ota,
        "M2",
        n,
        ["out", "inn", "common", "VSS"],
        "10u",
        "0.5u",
    );
    mos(
        &mut ota,
        "M3",
        p,
        ["ref", "ref", "VDD", "VDD"],
        "6u",
        "0.5u",
    );
    mos(
        &mut ota,
        "M4",
        p,
        ["out", "ref", "VDD", "VDD"],
        "6u",
        "0.5u",
    );
    let mut sram = sheet("sram6t", "ihp-sg13g2", "WL BL BLB VDD VSS");
    for (side, d, g, bl) in [("l", "left", "right", "BL"), ("r", "right", "left", "BLB")] {
        mos(
            &mut sram,
            &format!("Mn{side}"),
            n,
            [d, g, "VSS", "VSS"],
            "1u",
            "0.13u",
        );
        mos(
            &mut sram,
            &format!("Mp{side}"),
            p,
            [d, g, "VDD", "VDD"],
            "0.5u",
            "0.13u",
        );
        mos(
            &mut sram,
            &format!("Ma{side}"),
            n,
            [d, "WL", bl, "VSS"],
            "0.7u",
            "0.13u",
        );
    }
    let inverter = |name, pdk, nmos, pmos, wn, wp, l| {
        let mut inv = sheet(name, pdk, "A Y VDD VSS");
        mos(&mut inv, "Mn", nmos, ["Y", "A", "VSS", "VSS"], wn, l);
        mos(&mut inv, "Mp", pmos, ["Y", "A", "VDD", "VDD"], wp, l);
        inv
    };
    let mut ring = sheet("ring_osc", "ihp-sg13g2", "out VDD VSS");
    ring.subsheets.insert(
        "inv".into(),
        inverter("inv", "ihp-sg13g2", n, p, "1u", "2u", "0.13u"),
    );
    for (name, input, output) in [
        ("Xbuffer", "out", "n1"),
        ("Xdelay", "n1", "n2"),
        ("Xfeedback", "n2", "out"),
    ] {
        insert(
            &mut ring,
            json!({"refdes":name,"symbol":"sheet:inv","subsheet":"inv",
            "pin_nets":{"A":input,"Y":output,"VDD":"VDD","VSS":"VSS"}}),
        );
    }
    let sky = inverter(
        "sky_inv",
        "sky130A",
        "sky130:nfet_01v8",
        "sky130:pfet_01v8",
        "1",
        "2",
        "0.15",
    );
    let gf = inverter(
        "gf_inv",
        "gf180mcuD",
        "gf180:nfet_03v3",
        "gf180:pfet_03v3",
        "1u",
        "2u",
        "0.28u",
    );
    [(ota, OTA), (ring, RING), (sram, SRAM), (sky, SKY), (gf, GF)]
}

#[test]
fn rustlvs_real_binary_cdl_verification() {
    let lib = SymbolLibrary::builtin();
    for (db, layout) in lvs_schematics() {
        let cdl = netlist(&db, &lib, Cdl);
        assert!(cdl.text.contains(&format!(".SUBCKT {} ", db.name)));
        assert!(cdl.text.contains(&format!(".ENDS {}\n", db.name)));
        assert!(!cdl.text.contains("\nMM") && !cdl.text.contains("\nXM"));
        let pdk = db.pdk.as_deref().unwrap();
        compare(layout, &cdl.text, pdk, &db.name, false);
        if db.name == "ota5" {
            assert!(
                cdl.text
                    .contains("M1 ref inp common VSS sg13_lv_nmos W=10u L=0.5u")
            );
            compare(
                &layout.replacen("W=10u", "W=22u", 1),
                &cdl.text,
                pdk,
                &db.name,
                true,
            );
        }
    }
}

const PARAMETRIC: &str = ".param load=12k
X1 vin vx gain r=1k
X2 vx vout gain r={load}
.subckt gain A Y params: r=1k
Xinv A Y stage
R1 Y VSS {r}
.ends
.subckt stage a b
M1 b a VSS VSS nmos W=2u L=0.5u
.ends
.ac dec 40 1 1G
.end";

#[test]
fn determinism_1t_4t_12t_across_15_circuits() {
    let lib = SymbolLibrary::builtin();
    let mut circuits: Vec<_> = [
        "diff_amp",
        "folded_cascode_ota",
        "bandgap",
        "ring_osc",
        "lna_28ghz_em",
    ]
    .map(fixture)
    .into();
    circuits.extend(lvs_schematics().map(|(db, _)| db));
    circuits.extend([PARAMETRIC, BANBA, GILBERT, VCO, MILLER].map(imported));
    assert_eq!(circuits.len(), 15);
    let pools = [1, 4, 12].map(|n| ThreadPoolBuilder::new().num_threads(n).build().unwrap());
    for db in circuits {
        for dialect in [RustSpice, Ngspice, Xyce, Spectre, Cdl, Verilog] {
            let render = || netlist(&db, &lib, dialect);
            let one = pools[0].install(render);
            assert!(one.device_count > 0);
            assert_eq!(
                one.sha256,
                format!("{:x}", Sha256::digest(one.text.as_bytes()))
            );
            for pool in &pools[1..] {
                let parallel = pool.install(render);
                assert_eq!(
                    parallel.text.as_bytes(),
                    one.text.as_bytes(),
                    "{} {dialect:?}",
                    db.name
                );
                assert_eq!(parallel.sha256, one.sha256);
                assert_eq!(parallel, one);
            }
        }
    }
}

const CORNERS: [ProcessCorner; 5] = [
    ProcessCorner::Tt,
    ProcessCorner::Ss,
    ProcessCorner::Ff,
    ProcessCorner::Sf,
    ProcessCorner::Fs,
];
const PDKS: [PdkKind; 3] = [PdkKind::IhpSg13g2, PdkKind::Sky130A, PdkKind::Gf180mcuD];

#[test]
fn em_netlist_touchstone_and_vector_fit_and_pdk_context() {
    let lib = SymbolLibrary::builtin();
    let mut db = fixture("lna_28ghz_em");
    let nominal = netlist(&db, &lib, RustSpice);
    assert_eq!(
        nominal
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Info)
            .count(),
        3
    );
    assert!(nominal.text.contains("L_d vdd nd 1n"), "{}", nominal.text);
    let mut opts = NetlistOptions::default();
    for name in ["L_d", "L_s", "L_g"] {
        opts.em_resolved_files
            .insert(name.into(), format!("em/{name}.s2p"));
    }
    opts.param_overrides.insert("M1.w".into(), "64u".into());
    opts.param_overrides.insert("VDD".into(), "1.3".into());
    let rf = generate_netlist(&db, &lib, &opts).unwrap();
    for line in [
        "YL_d vdd nd 0 file=\"em/L_d.s2p\"",
        "YL_g ngi g1 0 file=\"em/L_g.s2p\"",
        "YL_s ns vss 0 file=\"em/L_s.s2p\"",
        "P1 rfin vss portnum=1 z0=50",
        "P2 rfout vss portnum=2 z0=50",
        ".sp lin 99 1G 50G 1",
        ".param VDD=1.3",
        "XM1 nc g1 ns vss sg13_lv_nmos w=64u",
    ] {
        assert!(rf.text.contains(line), "missing {line} in {}", rf.text);
    }
    for dialect in [Ngspice, Xyce] {
        let other = generate_netlist(
            &db,
            &lib,
            &NetlistOptions {
                dialect,
                ..opts.clone()
            },
        )
        .unwrap();
        assert_eq!(
            other
                .diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Warning)
                .count(),
            3
        );
        assert!(other.text.contains("L_s ns vss 1n"));
    }
    let spectre = generate_netlist(
        &db,
        &lib,
        &NetlistOptions {
            dialect: Spectre,
            ..opts.clone()
        },
    )
    .unwrap();
    assert!(
        spectre
            .text
            .contains("L_d (vdd nd 0) nport file=\"em/L_d.s2p\"")
    );
    db.remove_analysis_by_id("sp").unwrap();
    for name in ["L_d", "L_s", "L_g"] {
        opts.em_subckt_names
            .insert(name.into(), format!("fit_{name}"));
    }
    opts.extra_includes.push("models/fits.sp".into());
    let id = db.find_instance("M1").unwrap();
    db.instances.get_mut(id).unwrap().spice_ignore = true;
    let id = db.find_instance("M2").unwrap();
    db.instances.get_mut(id).unwrap().lvs_ignore = true;
    let tran = generate_netlist(&db, &lib, &opts).unwrap().text;
    // Phase 0 B6: the vector-fit wrapper's reference pin is bound explicitly to the sheet
    // ground (`0` here) instead of being hardcoded inside the wrapper.
    assert!(
        tran.contains("XL_d vdd nd 0 fit_L_d")
            && tran.contains("XL_s ns vss 0 fit_L_s")
            && tran.contains("XL_g ngi g1 0 fit_L_g"),
        "{tran}"
    );
    assert!(tran.contains(".include \"models/fits.sp\"") && tran.contains(".tran 0.2p 500p"));
    // Phase 0 B4: in a transient deck an rf_port is a Thevenin source, not the former
    // `VP1 rfin vss DC 0 AC 1` dead short. P1 is driven (-30 dBm at 28 GHz into 50 ohm).
    for line in [
        "VP1_src P1_int vss DC 0 SIN(0 0.02 28G 0 0 0)",
        "RP1_z0 P1_int rfin 50",
        "RP2_z0 rfout vss 50",
    ] {
        assert!(tran.contains(line), "missing {line} in {tran}");
    }
    assert!(!tran.contains("VP1 rfin") && !tran.contains("portnum"));
    assert!(!tran.contains("XM1 ") && tran.contains("XM2 ") && !tran.contains("file="));
    opts.dialect = Cdl;
    let cdl = generate_netlist(&db, &lib, &opts).unwrap().text;
    assert!(cdl.contains("M1 nc g1 ns vss sg13_lv_nmos W=64u") && !cdl.contains("M2 "));
    assert!(cdl.contains(".SUBCKT lna_28ghz_em vdd vss"));
    assert!(!cdl.contains(".tran") && !cdl.contains(".include") && !cdl.contains("portnum"));
    for kind in PDKS {
        for corner in CORNERS {
            let context = resolve_pdk_context(Some(kind), corner);
            assert_eq!(context.pdk, Some(kind));
            assert_eq!(context.corner, corner);
            assert!(context.osdi_paths.iter().all(|p| p.is_file()));
            if context.root_via.is_none() {
                assert!(context.include_lines.is_empty());
                continue;
            }
            let code = corner.as_str();
            let lines = context.include_lines;
            match kind {
                PdkKind::IhpSg13g2 => {
                    assert!(lines[0].ends_with(&format!("cornerMOSlv.lib' mos_{code}")))
                }
                PdkKind::Sky130A => {
                    assert!(lines[0].ends_with(&format!("sky130.lib.spice' {code}")));
                    assert_eq!(lines[1], ".options scale=1u");
                }
                PdkKind::Gf180mcuD => {
                    let section = if code == "tt" { "typical" } else { code };
                    assert!(lines.last().unwrap().ends_with(&format!("' {section}")));
                }
            }
        }
    }
}

const STAGED_OSDI: [&str; 4] = ["psp103", "psp103_nqs", "vbic_1p3", "bsim4"];

#[test]
fn discovery_prefers_configured_roots_and_sorted_versions() {
    // Configure only the child process. Mutating the test runner's environment
    // would race with the other Rayon pools.
    const CHILD: &str = "RSCHEM_TEST_PDK_CHILD";
    if std::env::var(CHILD).as_deref() == Ok("missing") {
        for kind in PDKS {
            let context = resolve_pdk_context(Some(kind), ProcessCorner::Tt);
            assert!(context.root_via.is_none() && context.include_lines.is_empty());
        }
        return;
    }
    if std::env::var(CHILD).as_deref() == Ok("home") {
        for kind in PDKS {
            for corner in CORNERS {
                let context = resolve_pdk_context(Some(kind), corner);
                assert_eq!(context.root_via.as_deref(), Some("$HOME/pdks"));
                assert!(!context.include_lines.is_empty());
                // The four models staged under the working tree win. Models not
                // staged there may still resolve next to the test executable's
                // own workspace (`current_exe()` ancestors), never in their place.
                let staged = std::env::current_dir()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join(".work/osdi");
                let (local, other): (Vec<_>, Vec<_>) = context
                    .osdi_paths
                    .iter()
                    .partition(|p| p.starts_with(&staged));
                assert_eq!(local.len(), 4);
                assert!(
                    other
                        .iter()
                        .all(|p| !STAGED_OSDI.iter().any(|f| p.ends_with(format!("{f}.osdi"))))
                );
            }
        }
        return;
    }
    if std::env::var_os(CHILD).is_some() {
        for corner in CORNERS {
            let [ihp, sky, gf] = PDKS.map(|k| resolve_pdk_context(Some(k), corner));
            assert_eq!(ihp.root_via.as_deref(), Some("RUSTEDA_IHP_PDK_ROOT"));
            assert!(ihp.include_lines[0].contains("/aaa/root/ihp-sg13g2/"));
            assert_eq!(ihp.include_lines.len(), 5);
            let section = match corner {
                ProcessCorner::Ss => "wcs",
                ProcessCorner::Ff => "bcs",
                _ => "typ",
            };
            assert!(ihp.include_lines[1].ends_with(&format!("mos_{}", corner.as_str())));
            for (line, key) in ihp.include_lines[2..].iter().zip(["hbt", "res", "cap"]) {
                assert!(line.ends_with(&format!("{key}_{section}")));
            }
            assert_eq!(sky.root_via.as_deref(), Some("PDK_ROOT"));
            assert!(
                sky.include_lines[0].ends_with(&format!("sky130.lib.spice' {}", corner.as_str()))
            );
            assert_eq!(gf.root_via.as_deref(), Some("PDK_ROOT"));
            assert!(gf.include_lines[0].ends_with("design.ngspice'"));
            assert!(gf.include_lines[1].contains("sm141064.ngspice"));
            let (configured, other): (Vec<_>, Vec<_>) = ihp
                .osdi_paths
                .iter()
                .partition(|p| p.parent().unwrap().ends_with("configured"));
            assert_eq!(configured.len(), 4);
            assert!(
                other
                    .iter()
                    .all(|p| !STAGED_OSDI.iter().any(|f| p.ends_with(format!("{f}.osdi"))))
            );
        }
        let empty = resolve_pdk_context(None, ProcessCorner::Tt);
        assert!(empty.root_via.is_none() && empty.include_lines.is_empty());
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let touch = |name: &str| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, []).unwrap();
    };
    for version in ["zzz", "aaa"] {
        for lib in ["MOSlv", "MOShv", "HBT", "RES", "CAP"] {
            touch(&format!(
                "ihp-open-pdk/{version}/root/ihp-sg13g2/libs.tech/ngspice/models/corner{lib}.lib"
            ));
        }
    }
    touch("other/ihp-sg13g2/libs.tech/ngspice/models/cornerMOSlv.lib");
    touch("other/sky130-custom/sky130A/libs.tech/ngspice/sky130.lib.spice");
    touch("other/gf180mcuD/libs.tech/ngspice/design.ngspice");
    touch("other/gf180mcuD/libs.tech/ngspice/sm141064.ngspice");
    for file in STAGED_OSDI {
        touch(&format!("configured/{file}.osdi"));
    }
    let mut runner = Command::new(std::env::current_exe().unwrap());
    runner
        .args([
            "--exact",
            "discovery_prefers_configured_roots_and_sorted_versions",
        ])
        .current_dir(root)
        .env("HOME", root)
        .env_remove("RUSTEDA_IHP_PDK_ROOT")
        .env_remove("IHP_PDK_ROOT")
        .env_remove("RUSTEDA_SKY130_ROOT")
        .env_remove("RUSTEDA_GF180_ROOT")
        .env_remove("PDK_ROOT");
    let missing = runner.env(CHILD, "missing").output().unwrap();
    assert!(missing.status.success(), "{missing:?}");
    touch("pdks/ihp-open-pdk/abc/root/ihp-sg13g2/libs.tech/ngspice/models/cornerMOSlv.lib");
    touch(
        "pdks/sky130/abc/root/ciel/sky130/versions/current/sky130A/libs.tech/ngspice/sky130.lib.spice",
    );
    touch("pdks/gf180mcu/abc/root/share/pdk/gf180mcuD/libs.tech/ngspice/sm141064.spice");
    for file in STAGED_OSDI {
        touch(&format!(".work/osdi/{file}.osdi"));
    }
    let home = runner
        .current_dir(root.join("other"))
        .env_remove("RUSTEDA_OSDI_DIR")
        .env(CHILD, "home")
        .output()
        .unwrap();
    assert!(home.status.success(), "{home:?}");
    let output = runner
        .env(CHILD, "configured")
        .env("RUSTEDA_IHP_PDK_ROOT", root.join("ihp-open-pdk"))
        .env("PDK_ROOT", root.join("other"))
        .env("RUSTEDA_OSDI_DIR", root.join("configured"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn import_analysis_cards_parameters_diagnostics_and_limits() {
    let lib = SymbolLibrary::builtin();
    let deck = "* Testbench
.param width = 2u length=0.15u
M1 d G VSS VSS nch W = {width * 2}
+ L=length ; a continuation
M2 d G VDD VDD pch w=4u l=length $ inline
V1 G GND DC 1 AC 1
I1 d 0 1m
R1 d vss 1k
L1 d l 10n
C1 l gnd 1p
Q1 d G VSS npn
D1 G VSS dmod
E1 a 0 d G 10
G1 b 0 d G 1m
F1 c 0 V1 3
H1 e 0 V1 10
.op
.dc V1 0 2 0.1
.tran 1n 1u uic
.ac dec 10 1 1G
.noise v(d) V1 dec 20 1 50G
.sp lin 5 1G 5G 1
.end";
    let db = imported(deck);
    assert_eq!(db.instances.len(), 13);
    assert_eq!(db.analyses.len(), 6);
    let text = netlist(&db, &lib, RustSpice).text;
    for line in [
        ".param length=0.15u",
        "M1 d G VSS VSS nch w={width * 2} l=length",
        "R1 d vss 1k",
        "V1 G 0 DC 1 AC 1 0",
        "C1 l 0 1p",
        "F1 c 0 V1 3",
        "H1 e 0 V1 10",
        ".op",
        ".dc V1 0 2 0.1",
        ".tran 1n 1u uic",
        ".ac dec 10 1 1G",
        ".noise v(d) V1 dec 20 1 50G",
        ".sp lin 5 1G 5G 1",
    ] {
        assert!(text.contains(line), "missing {line} in {text}");
    }
    let cdl = netlist(&db, &lib, Cdl).text;
    assert!(!cdl.contains("\nV1 ") && !cdl.contains("\nI1 "));
    assert!(cdl.contains("C1 l gnd 1p"));
    let sources = imported("V2 a 0 PULSE(0 1 1n 2n 3n 4n 10n)\nI3 b 0 AC 1\nV4 c 0 SIN(0 2 1k)");
    let spice = netlist(&sources, &lib, RustSpice).text;
    assert!(spice.contains("V2 a 0 PULSE(0 1 1n 2n 3n 4n 10n)"));
    assert!(spice.contains("I3 b 0 DC 0 AC 1 0"));
    assert!(spice.contains("V4 c 0 DC 0 AC 0 0 SIN(0 2 1k 0 0 0)"));
    let bad = import_spice_str(
        "Z1 x y z\n.unknown 2\nXcall a missing",
        "x",
        &ResourceLimits::default(),
    )
    .unwrap();
    assert_eq!(bad.diagnostics.len(), 3);
    assert!(
        bad.diagnostics
            .iter()
            .all(|d| d.code == "RSCHEM_SPICE_UNSUPPORTED_CARD" && d.severity == Severity::Warning)
    );
    for limits in [
        ResourceLimits {
            max_file_bytes: 10,
            ..Default::default()
        },
        ResourceLimits {
            max_instances: 0,
            ..Default::default()
        },
        ResourceLimits {
            max_hierarchy_depth: 1,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            import_spice_str(PARAMETRIC, "bench", &limits),
            Err(SchemError::ResourceLimit { .. })
        ));
    }
    let cycle = ".subckt a v\nX1 v b\n.ends\n.subckt b v\nX2 v a\n.ends";
    assert!(matches!(
        import_spice_str(cycle, "x", &ResourceLimits::default()),
        Err(SchemError::CyclicHierarchy(_))
    ));
}

#[test]
fn explicit_geometry_and_ground_symbols_override_only_connected_pins() {
    let lib = SymbolLibrary::builtin();
    let mut db = imported("R1 stale VSS 1k\nR2 signal GND 2k");
    let id = db.find_instance("R2").unwrap();
    db.instances.get_mut(id).unwrap().origin.x = 100000;
    db.add_label(serde_json::from_value(json!({"name":"actual","pos":{"x":0,"y":20000}})).unwrap());
    db.add_label(
        serde_json::from_value(json!({"name":"VSS","kind":"ground","pos":{"x":0,"y":-20000}}))
            .unwrap(),
    );
    let before = netlist(&db, &lib, RustSpice);
    assert!(before.text.contains("R1 actual VSS 1k"));
    assert!(before.text.contains("R2 signal 0 2k"));
    insert(
        &mut db,
        json!({"refdes":"#GND","symbol":"analog_basic:gnd","origin":{"x":0,"y":-20000}}),
    );
    for dialect in [RustSpice, Ngspice, Xyce] {
        let out = netlist(&db, &lib, dialect);
        assert!(out.text.contains("R1 actual 0 1k"));
        assert_eq!(out.device_count, 2);
    }
    assert!(
        netlist(&db, &lib, Spectre)
            .text
            .contains("R1 (actual 0) resistor r=1k")
    );
    let cdl = netlist(&db, &lib, Cdl);
    assert!(cdl.text.contains("R1 actual VSS 1k") && cdl.text.contains("R2 signal GND 2k"));
}

#[test]
fn forward_calls_templates_and_port_order() {
    let lib = SymbolLibrary::builtin();
    let db = imported(PARAMETRIC);
    assert_eq!(db.name, "bench");
    let out = netlist(&db, &lib, RustSpice);
    assert_eq!(out.subcircuit_count, 2);
    let text = &out.text;
    assert!(text.find(".SUBCKT stage").unwrap() < text.find(".SUBCKT gain").unwrap());
    assert!(text.contains("Xinv A Y stage") && text.contains("X2 vx vout gain r={load}"));
    let verilog = netlist(&db, &lib, Verilog).text;
    assert!(verilog.contains("module gain(A, Y);"));
    assert!(verilog.contains("gain X1(.A(vin), .Y(vx));"));
    let spectre = netlist(&db, &lib, Spectre).text;
    assert!(spectre.starts_with("simulator lang=spectre"));
    assert!(spectre.contains("subckt gain A Y\nparameters r=1k") && spectre.contains("ends gain"));
    let mut cyclic = db.clone();
    insert(
        cyclic.subsheets.get_mut("stage").unwrap(),
        json!({"refdes":"Xloop","symbol":"sheet:gain"}),
    );
    assert!(matches!(
        generate_netlist(&cyclic, &lib, &NetlistOptions::default()),
        Err(SchemError::CyclicHierarchy(_))
    ));
    let cases = [
        ("sg13_lv_nmos", "ihp:sg13_lv_nmos", "ihp-sg13g2"),
        ("sg13_hv_pmos", "ihp:sg13_hv_pmos", "ihp-sg13g2"),
        ("sky130_fd_pr__pfet_01v8", "sky130:pfet_01v8", "sky130A"),
        ("nfet_03v3", "gf180:nfet_03v3", "gf180mcuD"),
    ];
    for (model, symbol, pdk) in cases {
        let db = imported(&format!("X1 d g s b {model} w=1u l=0.13u"));
        let inst = db.instances.get(db.find_instance("X1").unwrap()).unwrap();
        assert_eq!(inst.symbol, symbol);
        assert_eq!(inst.pin_nets["B"], "b");
        assert_eq!(db.pdk.as_deref(), Some(pdk));
        assert_eq!(inst.params["w"], "1u");
        let dimensions = if pdk == "sky130A" {
            "w=1 l=0.13"
        } else {
            "w=1u l=0.13u"
        };
        assert!(
            netlist(&db, &lib, RustSpice)
                .text
                .contains(&format!("X1 d g s b {model} {dimensions}"))
        );
        assert!(
            netlist(&db, &lib, Cdl)
                .text
                .contains(&format!("MX1 d g s b {model} W=1u"))
        );
    }
    let mixed = imported("X1 a b c d sg13_lv_pmos\nX2 a b c d pfet_03v3");
    assert_eq!(mixed.pdk, None);
}

#[test]
fn dynamic_nport_and_canonical_analysis_configuration() {
    let lib = SymbolLibrary::builtin();
    let mut db = SchematicDb::new("network", None);
    insert(
        &mut db,
        json!({"refdes":"Y1","symbol":"rf_ems:snp_nport",
        "params":{"ports":"3","file":"coupled.s3p"},
        "pin_nets":{"P3":"c","P1":"a","P2":"b"}}),
    );
    let out = netlist(&db, &lib, RustSpice);
    assert!(
        out.text.contains("Y1 a b c 0 file=\"coupled.s3p\""),
        "{}",
        out.text
    );
    let ring = netlist(&fixture("ring_osc"), &lib, RustSpice);
    assert!(ring.text.contains(".ic V(vosc)=0\n.tran 1p 5n uic"));
    let bandgap = netlist(&fixture("bandgap"), &lib, Ngspice);
    assert!(
        bandgap
            .text
            .contains(".nodeset V(va)=0.75 V(vb)=0.75 V(vg)=0.5 V(vref)=0.57 V(vx)=0.7\n.op")
    );
    assert!(bandgap.text.contains(".dc temp -40 125 5"));
    let folded = netlist(&fixture("folded_cascode_ota"), &lib, Xyce);
    assert!(folded.text.contains(".noise v(vout) V_INP dec 10 1 1G"));
    let db = fixture("diff_amp");
    let opts = NetlistOptions {
        include_pdk_libs: true,
        include_analyses: false,
        corner: ProcessCorner::Ss,
        ..Default::default()
    };
    let result = generate_netlist(&db, &lib, &opts).unwrap();
    let context = resolve_pdk_context(Some(PdkKind::IhpSg13g2), ProcessCorner::Ss);
    if context.root_via.is_some() {
        assert!(result.text.contains(&context.include_lines.join("\n")));
    } else {
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.code == "RSCHEM_PDK_NOT_FOUND")
        );
    }
    assert!(
        !result.text.contains(".tran ")
            && !result.text.contains(".ac ")
            && !result.text.contains(".op\n")
    );
}

#[test]
fn sky130_card_dimensions_are_micrometres_only_in_spice_dialects() {
    let lib = SymbolLibrary::builtin();
    let mut db = sheet("sky", "sky130A", "");
    let pins = ["out", "in", "0", "0"];
    db.params.insert("Wn".into(), "1u".into());
    mos(&mut db, "M1", "sky130:nfet_01v8", pins, "500n", "0.15u");
    mos(&mut db, "M2", "sky130:pfet_01v8", pins, "2", "0.15");
    mos(
        &mut db,
        "M3",
        "sky130:nfet_01v8_lvt",
        pins,
        "{Wn}",
        "1.5e-7",
    );
    mos(
        &mut db,
        "M4",
        "sky130:pfet_01v8_hvt",
        pins,
        "Wn+500n",
        "150n",
    );
    let before = db.revision_sha256().unwrap();
    for dialect in [RustSpice, Ngspice, Xyce] {
        let deck = netlist(&db, &lib, dialect).text;
        for card in [
            "nfet_01v8 w=0.5 l=0.15 ",
            "pfet_01v8 w=2 l=0.15 ",
            "nfet_01v8_lvt w={Wn*1e6} l=0.15 ",
            "pfet_01v8_hvt w={(Wn+500n)*1e6} l=0.15 ",
        ] {
            assert!(deck.contains(card), "{deck}");
        }
    }
    assert!(netlist(&db, &lib, Cdl).text.contains("W=500n L=0.15u"));
    assert!(netlist(&db, &lib, Spectre).text.contains("w=500n l=0.15u"));
    assert_eq!(before, db.revision_sha256().unwrap());
    let opts = NetlistOptions {
        pdk_override: Some(PdkKind::Gf180mcuD),
        ..Default::default()
    };
    assert!(
        generate_netlist(&db, &lib, &opts)
            .unwrap()
            .text
            .contains("w=500n l=0.15u")
    );
}
