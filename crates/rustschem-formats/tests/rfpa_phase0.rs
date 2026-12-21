// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF-PA flow Phase 0 (Wave 0) netlister regressions: `rf_ems:rf_port` S-parameter vs Thevenin
//! decks (B4), the vector-fit reference pin (B6), unique deterministic CDL masters per EM block
//! (B11), unbound N-port diagnostics (B12) and the new IHP / RF symbols.

#![deny(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use rustschem_core::{InstanceRec, ResourceLimits, SchemError, SchematicDb, Severity};
use rustschem_formats::{
    NetlistDialect::{self, Cdl, Ngspice, RustSpice, Xyce},
    NetlistOptions, NetlistOutput, PdkKind, ProcessCorner, generate_netlist, read_rschem_file,
    resolve_pdk_context,
};
use rustschem_symbols::SymbolLibrary;
use serde_json::{Value, json};

const MANIFEST: &str = env!("CARGO_MANIFEST_DIR");

fn fixture(name: &str) -> SchematicDb {
    read_rschem_file(
        &Path::new(MANIFEST).join(format!("../../fixtures/canonical/{name}.rschem")),
        &ResourceLimits::default(),
    )
    .unwrap()
}

fn insert(db: &mut SchematicDb, value: Value) {
    db.add_instance(serde_json::from_value::<InstanceRec>(value).unwrap())
        .unwrap();
}

fn analysis(db: &mut SchematicDb, value: Value) {
    db.upsert_analysis(serde_json::from_value(value).unwrap());
}

fn tran(db: &mut SchematicDb) {
    analysis(
        db,
        json!({"id":"tran","kind":"tran","config":{"t_step":"1p","t_stop":"1n"}}),
    );
}

fn render(db: &SchematicDb, dialect: NetlistDialect) -> NetlistOutput {
    generate_netlist(
        db,
        &SymbolLibrary::builtin(),
        &NetlistOptions {
            dialect,
            ..NetlistOptions::default()
        },
    )
    .unwrap()
}

fn has_all(text: &str, lines: &[&str]) {
    for line in lines {
        assert!(
            text.lines().any(|l| l == *line),
            "missing `{line}` in\n{text}"
        );
    }
}

fn port(db: &mut SchematicDb, refdes: &str, p: &str, n: &str, params: Value) {
    insert(
        db,
        json!({"refdes":refdes,"symbol":"rf_ems:rf_port","params":params,
               "pin_nets":{"P":p,"N":n}}),
    );
}

// ---------------------------------------------------------------------------------------------
// B4: rf_port
// ---------------------------------------------------------------------------------------------

#[test]
fn rf_port_sp_deck_keeps_native_port_cards() {
    let mut db = fixture("lna_28ghz_em");
    db.remove_analysis_by_id("tran").unwrap();
    let sp = render(&db, RustSpice).text;
    has_all(
        &sp,
        &[
            "P1 rfin vss portnum=1 z0=50",
            "P2 rfout vss portnum=2 z0=50",
        ],
    );
    assert!(!sp.contains("_src") && !sp.contains("_z0 "), "{sp}");
    // ngspice's `.sp` excitation is a 0 V source carrying portnum / z0.
    let ng = render(&db, Ngspice).text;
    has_all(
        &ng,
        &[
            "VP1 rfin vss DC 0 AC 1 portnum 1 z0 50",
            "VP2 rfout vss DC 0 AC 1 portnum 2 z0 50",
        ],
    );
}

#[test]
fn rf_port_tran_deck_is_a_thevenin_source_not_a_short() {
    let mut db = fixture("lna_28ghz_em");
    db.remove_analysis_by_id("sp").unwrap();
    for dialect in [RustSpice, Ngspice, Xyce] {
        let text = render(&db, dialect).text;
        // -30 dBm available power into 50 ohm: Vamp = sqrt(8 * 50 * 1e-6) = 20 mV.
        has_all(
            &text,
            &[
                "VP1_src P1_int vss DC 0 SIN(0 0.02 28G 0 0 0)",
                "RP1_z0 P1_int rfin 50",
                "RP2_z0 rfout vss 50",
            ],
        );
        assert!(
            !text.contains("portnum") && !text.contains("VP1 rfin"),
            "{text}"
        );
    }
}

#[test]
fn rf_port_complex_z0_bias_phase_and_small_signal_excitation() {
    let mut db = SchematicDb::new("ports", None);
    port(
        &mut db,
        "P1",
        "a",
        "0",
        json!({"num":"1","z0":"50+25j","freq":"1G","pwr_dbm":"0","vdc":"0.9","phase":"90"}),
    );
    port(
        &mut db,
        "P2",
        "b",
        "0",
        json!({"num":"2","z0":"(50,-25)","freq":"2G"}),
    );
    port(
        &mut db,
        "P3",
        "c",
        "0",
        json!({"num":"3","z0":"75","vdc":"1.2"}),
    );
    port(&mut db, "P4", "d", "0", json!({"num":"4","z0":"Rterm"}));
    tran(&mut db);
    let text = render(&db, RustSpice).text;
    has_all(
        &text,
        &[
            // 0 dBm into Re(z0) = 50 ohm: Vamp = sqrt(8 * 50 * 1e-3) V, bias and phase kept.
            "VP1_src P1_int 0 DC 0.9 SIN(0.9 0.632455532034 1G 0 0 90)",
            "RP1_z0 P1_int P1_z0x 50",
            // +25 ohm at 1 GHz: L = 25 / (2 pi 1e9).
            "LP1_z0 P1_z0x a 3.9788735773e-9",
            // Undriven, unbiased: a pure termination; -25 ohm at the port's 2 GHz is a series
            // C = 1 / (2 pi 2e9 25).
            "RP2_z0 b P2_z0x 50",
            "CP2_z0 P2_z0x 0 3.18309886184e-12",
            // Undriven but biased: a DC source behind z0.
            "VP3_src P3_int 0 DC 1.2",
            "RP3_z0 P3_int c 75",
            // Symbolic real z0 passes through verbatim.
            "RP4_z0 d 0 Rterm",
        ],
    );
    // Small-signal decks excite the driven port with `AC 1` only.
    analysis(
        &mut db,
        json!({"id":"ac","kind":"ac","config":{"sweep":"dec","points":10,"f_start":"1G","f_stop":"10G"}}),
    );
    let ac = render(&db, RustSpice).text;
    has_all(
        &ac,
        &[
            "VP1_src P1_int 0 DC 0.9 AC 1 SIN(0.9 0.632455532034 1G 0 0 90)",
            "VP3_src P3_int 0 DC 1.2",
        ],
    );
}

#[test]
fn rf_port_rejects_unrealizable_reference_impedance() {
    let lib = SymbolLibrary::builtin();
    for (z0, extra, needle) in [
        ("-50", json!({}), "positive real part"),
        ("0", json!({}), "positive real part"),
        ("50+10j", json!({"freq":"0"}), "freq"),
        ("Zs+10j", json!({}), "does not evaluate"),
        ("(50,Xs)", json!({}), "does not evaluate"),
    ] {
        let mut db = SchematicDb::new("bad", None);
        let mut params = json!({"num":"1","z0":z0});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        port(&mut db, "P1", "a", "0", params);
        tran(&mut db);
        let err = generate_netlist(&db, &lib, &NetlistOptions::default()).unwrap_err();
        match err {
            SchemError::InvalidOp(msg) => {
                assert!(msg.contains("P1: rf_port") && msg.contains(needle), "{msg}");
            }
            other => panic!("{z0}: unexpected {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// B6: vector-fit / Touchstone reference pin
// ---------------------------------------------------------------------------------------------

fn em_opts(db: &SchematicDb, vf: bool) -> String {
    let mut opts = NetlistOptions::default();
    for name in ["L_d", "L_s", "L_g"] {
        if vf {
            opts.em_subckt_names
                .insert(name.into(), format!("em_{name}"));
        } else {
            opts.em_resolved_files
                .insert(name.into(), format!("em/{name}.s2p"));
        }
    }
    generate_netlist(db, &SymbolLibrary::builtin(), &opts)
        .unwrap()
        .text
}

#[test]
fn vector_fit_reference_binds_to_the_sheet_ground() {
    let mut db = fixture("lna_28ghz_em");
    db.remove_analysis_by_id("sp").unwrap();
    let zero = em_opts(&db, true);
    has_all(
        &zero,
        &[
            "XL_d vdd nd 0 em_L_d",
            "XL_g ngi g1 0 em_L_g",
            "XL_s ns vss 0 em_L_s",
        ],
    );
    // Same circuit with `vss` as the only ground: no `0` node may appear in the EM calls.
    for refdes in ["#GND1", "V_SS"] {
        db.remove_instance_by_refdes(refdes).unwrap();
    }
    let vss = em_opts(&db, true);
    has_all(
        &vss,
        &[
            "XL_d vdd nd vss em_L_d",
            "XL_g ngi g1 vss em_L_g",
            "XL_s ns vss vss em_L_s",
        ],
    );
    let touchstone = em_opts(&db, false);
    has_all(&touchstone, &["YL_d vdd nd vss file=\"em/L_d.s2p\""]);
}

// ---------------------------------------------------------------------------------------------
// B11: unique, deterministic CDL masters per EM block
// ---------------------------------------------------------------------------------------------

fn cdl(db: &SchematicDb) -> String {
    render(db, Cdl).text
}

#[test]
fn cdl_masters_are_unique_per_em_block_and_deterministic() {
    let mut db = fixture("lna_28ghz_em");
    let text = cdl(&db);
    has_all(
        &text,
        &[
            "XL_d vdd nd em_L_c",
            "XL_g ngi g1 em_L_b",
            "XL_s ns vss em_L_e",
        ],
    );
    assert_eq!(text, cdl(&db), "CDL must be deterministic");

    // Two instances of the same physical block share one master.
    let d = db.find_instance("L_d").unwrap();
    let s = db.find_instance("L_s").unwrap();
    let shared = db.instances.get(d).unwrap().em_block.clone();
    db.instances.get_mut(s).unwrap().em_block = shared.clone();
    let text = cdl(&db);
    has_all(&text, &["XL_d vdd nd em_L_c", "XL_s ns vss em_L_c"]);

    // Same file stem, different physical identity: both get a hash-qualified master.
    let mut tweaked = shared.unwrap();
    tweaked.params.insert("turns".into(), 2.0);
    db.instances.get_mut(s).unwrap().em_block = Some(tweaked);
    let text = cdl(&db);
    let master = |refdes: &str| {
        text.lines()
            .find(|l| l.starts_with(&format!("X{refdes} ")))
            .and_then(|l| l.split_whitespace().last())
            .unwrap()
            .to_owned()
    };
    let (md, ms) = (master("L_d"), master("L_s"));
    assert_ne!(md, ms);
    for m in [&md, &ms] {
        let hash = m.strip_prefix("em_L_c_").expect(m);
        assert!(
            hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()),
            "{m}"
        );
    }
    assert_eq!(text, cdl(&db));

    // An explicit master wins; an invalid one fails closed.
    let g = db.find_instance("L_g").unwrap();
    let em = db.instances.get_mut(g).unwrap().em_block.as_mut().unwrap();
    em.cdl_master = Some("ind_rf_gate".into());
    has_all(&cdl(&db), &["XL_g ngi g1 ind_rf_gate"]);
    let em = db.instances.get_mut(g).unwrap().em_block.as_mut().unwrap();
    em.cdl_master = Some("1 bad".into());
    let err = generate_netlist(
        &db,
        &SymbolLibrary::builtin(),
        &NetlistOptions {
            dialect: Cdl,
            ..NetlistOptions::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("1 bad"), "{err}");
}

#[test]
fn cdl_master_round_trips_and_is_omitted_when_unset() {
    let limits = ResourceLimits::default();
    let mut db = fixture("lna_28ghz_em");
    let plain = db.to_canonical_json().unwrap();
    assert!(!plain.contains("cdl_master"));
    let frozen = fs::read_to_string(
        Path::new(MANIFEST).join("../../fixtures/canonical/lna_28ghz_em.rschem"),
    )
    .unwrap();
    assert_eq!(plain, frozen, "frozen v1 fixture must stay byte-identical");
    let g = db.find_instance("L_g").unwrap();
    db.instances
        .get_mut(g)
        .unwrap()
        .em_block
        .as_mut()
        .unwrap()
        .cdl_master = Some("ind_rf_gate".into());
    let json = db.to_canonical_json().unwrap();
    assert!(json.contains("\"cdl_master\": \"ind_rf_gate\""), "{json}");
    let back = SchematicDb::from_json_str(&json, &limits).unwrap();
    assert_eq!(back.to_canonical_json().unwrap(), json);
}

// ---------------------------------------------------------------------------------------------
// B12: N-port binding
// ---------------------------------------------------------------------------------------------

#[test]
fn snp_nport_emits_y_card_with_file_and_warns_when_unbound() {
    let mut db = SchematicDb::new("nport", None);
    insert(
        &mut db,
        json!({"refdes":"Y1","symbol":"rf_ems:snp_nport",
               "params":{"ports":"2","file":"pa_out.s2p"},
               "pin_nets":{"P1":"a","P2":"b"}}),
    );
    let bound = render(&db, RustSpice);
    has_all(&bound.text, &["Y1 a b 0 file=\"pa_out.s2p\""]);
    assert!(
        !bound
            .diagnostics
            .iter()
            .any(|d| d.code == "RSCHEM_SNP_UNBOUND")
    );

    let mut db = SchematicDb::new("nport", None);
    insert(
        &mut db,
        json!({"refdes":"Y1","symbol":"rf_ems:snp_nport","params":{"ports":"2"},
               "pin_nets":{"P1":"a","P2":"b"}}),
    );
    let unbound = render(&db, RustSpice);
    assert!(
        unbound.text.lines().any(|l| l.starts_with("XY1 a b ")),
        "{}",
        unbound.text
    );
    let warn = unbound
        .diagnostics
        .iter()
        .find(|d| d.code == "RSCHEM_SNP_UNBOUND")
        .expect("unbound warning");
    assert_eq!(warn.severity, Severity::Warning);
}

// ---------------------------------------------------------------------------------------------
// New symbols
// ---------------------------------------------------------------------------------------------

#[test]
fn new_ihp_and_rf_symbols_netlist_in_spice_and_cdl() {
    let mut db = SchematicDb::new("rfpa", Some("ihp-sg13g2".into()));
    let hbt = |db: &mut SchematicDb, refdes: &str, symbol: &str, variant: Option<&str>| {
        let mut pins = json!({"C":"c","B":"b","E":"e","BN":"sub"});
        if variant.is_some() {
            pins["DT"] = json!("dt");
        }
        insert(
            db,
            json!({"refdes":refdes,"symbol":symbol,"variant":variant,"pin_nets":pins}),
        );
    };
    hbt(&mut db, "Q1", "ihp:npn13G2", None);
    hbt(&mut db, "Q2", "ihp:npn13G2l", None);
    hbt(&mut db, "Q3", "ihp:npn13G2v", Some("5t"));
    insert(
        &mut db,
        json!({"refdes":"C1","symbol":"ihp:svaricap",
               "pin_nets":{"G1":"g1","W":"w","G2":"g2","BN":"sub"}}),
    );
    insert(
        &mut db,
        json!({"refdes":"PAD1","symbol":"ihp:bondpad","pin_nets":{"PAD":"rfout","SUB":"sub"}}),
    );
    insert(
        &mut db,
        json!({"refdes":"L1","symbol":"rf_ems:em_ind_ct",
               "pin_nets":{"P1":"x","P2":"y","CT":"vdd"}}),
    );
    insert(
        &mut db,
        json!({"refdes":"T1","symbol":"rf_ems:em_xfmr_ct",
               "pin_nets":{"P1":"i1","P2":"i2","CTP":"vdd","P3":"o1","P4":"o2","CTS":"sub"}}),
    );
    insert(
        &mut db,
        json!({"refdes":"T2","symbol":"rf_ems:em_xfmr_ct","variant":"ct5",
               "pin_nets":{"P1":"i1","P2":"i2","CTP":"vdd","P3":"o1","P4":"o2"}}),
    );
    let spice = render(&db, RustSpice).text;
    has_all(
        &spice,
        &[
            "XQ1 c b e sub npn13G2 Nx=1 m=1",
            "XQ2 c b e sub npn13G2l Nx=1 le=2.5u we=0.12u m=1",
            "XQ3 c b e sub dt npn13G2v_5t Nx=1 le=2.5u we=0.12u m=1",
            "XC1 g1 w g2 sub sg13_hv_svaricap w=3u l=0.6u Nx=1 m=1",
            "XPAD1 rfout bondpad size=80u shape=0 padtype=0",
            "XL1 x y vdd em_ind_ct",
            "XT1 i1 i2 vdd o1 o2 sub em_xfmr_ct",
            "XT2 i1 i2 vdd o1 o2 em_xfmr_ct",
        ],
    );
    let cdl = cdl(&db);
    has_all(
        &cdl,
        &[
            // RustRCX / RustLVS compare IHP HBTs as 3-terminal C B E devices.
            "XQ1 c b e npn13G2 Nx=1 m=1",
            "XQ2 c b e npn13G2l Nx=1 le=2.5u we=0.12u m=1",
            "XQ3 c b e npn13G2v Nx=1 le=2.5u we=0.12u m=1",
            "XC1 g1 w g2 sg13_hv_svaricap w=3u l=0.6u Nx=1 m=1",
        ],
    );
}

// ---------------------------------------------------------------------------------------------
// B12: one PDK snapshot per run
// ---------------------------------------------------------------------------------------------

#[test]
fn pdk_models_and_osdi_are_pinned_to_one_snapshot() {
    // Configure only a child process: mutating this runner's environment would race.
    const CHILD: &str = "RSCHEM_TEST_SNAPSHOT_CHILD";
    if let Ok(store) = std::env::var(CHILD) {
        let store = Path::new(&store);
        let ctx = resolve_pdk_context(Some(PdkKind::IhpSg13g2), ProcessCorner::Tt);
        assert_eq!(ctx.root_via.as_deref(), Some("IHP_PDK_ROOT"));
        // `aaa` sorts first but ships no compiled models: `bbb` supplies cards and OSDI.
        assert_eq!(ctx.pdk_snapshot.as_deref(), Some("bbb"));
        assert!(
            ctx.pdk_root
                .as_deref()
                .unwrap()
                .ends_with("ihp-open-pdk/bbb/root/ihp-sg13g2"),
            "{:?}",
            ctx.pdk_root
        );
        assert!(
            ctx.include_lines
                .iter()
                .all(|l| l.contains("/bbb/root/ihp-sg13g2/")),
            "{:?}",
            ctx.include_lines
        );
        for path in &ctx.osdi_paths {
            if path.starts_with(store.join("home")) {
                // Only reached when no workspace / selected-snapshot copy exists: the mix is
                // reported, never silent.
                let file = path.file_name().unwrap().to_string_lossy();
                assert!(
                    ctx.warnings
                        .iter()
                        .any(|w| w.starts_with("RSCHEM_PDK_MIXED_SNAPSHOT")
                            && w.contains(&*file)
                            && w.contains("`bbb`")
                            && w.contains("`ccc`")),
                    "{path:?} {:?}",
                    ctx.warnings
                );
            } else if path.starts_with(store) {
                assert!(
                    path.starts_with(store.join("primary/ihp-open-pdk/bbb")),
                    "{path:?}"
                );
            }
        }
        // The fixture's r3_cmc only exists in the other snapshot (`ccc`) unless a workspace
        // copy shadows it.
        assert!(ctx.osdi_paths.iter().any(|p| p.ends_with("r3_cmc.osdi")));
        assert_eq!(
            ctx.warnings.len(),
            ctx.osdi_paths
                .iter()
                .filter(|p| p.starts_with(store.join("home")))
                .count()
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let touch = |rel: &str| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, []).unwrap();
    };
    let ngspice = |base: &str, snap: &str| {
        format!("{base}/ihp-open-pdk/{snap}/root/ihp-sg13g2/libs.tech/ngspice")
    };
    for (base, snap) in [("primary", "aaa"), ("primary", "bbb"), ("home/pdks", "ccc")] {
        for lib in ["MOSlv", "MOShv", "HBT", "RES", "CAP"] {
            touch(&format!("{}/models/corner{lib}.lib", ngspice(base, snap)));
        }
    }
    touch(&format!("{}/osdi/psp103.osdi", ngspice("primary", "bbb")));
    touch(&format!("{}/osdi/r3_cmc.osdi", ngspice("home/pdks", "ccc")));
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "pdk_models_and_osdi_are_pinned_to_one_snapshot"])
        .current_dir(&root)
        .env(CHILD, &root)
        .env("HOME", root.join("home"))
        .env("IHP_PDK_ROOT", root.join("primary"))
        .env_remove("RUSTEDA_IHP_PDK_ROOT")
        .env_remove("PDK_ROOT")
        .env_remove("RUSTEDA_OSDI_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn pdk_prefers_ihp_snapshot_without_hbt_m_shadowing_and_discovers_mosvar() {
    const CHILD: &str = "RSCHEM_TEST_HBT_M_CHILD";
    if let Ok(mode) = std::env::var(CHILD) {
        let ctx = resolve_pdk_context(Some(PdkKind::IhpSg13g2), ProcessCorner::Tt);
        if mode == "tiebreak" {
            assert_eq!(ctx.pdk_snapshot.as_deref(), Some("bbb"));
            assert!(
                !ctx.warnings
                    .iter()
                    .any(|w| w.starts_with("RSCHEM_PDK_HBT_SHADOWS_M")),
                "{:?}",
                ctx.warnings
            );
            assert!(
                ctx.osdi_paths.iter().any(|p| p.ends_with("mosvar.osdi")),
                "{:?}",
                ctx.osdi_paths
            );
        } else {
            assert_eq!(ctx.pdk_snapshot.as_deref(), Some("aaa"));
            assert!(
                ctx.warnings
                    .iter()
                    .any(|w| w.starts_with("RSCHEM_PDK_HBT_SHADOWS_M")),
                "{:?}",
                ctx.warnings
            );
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let write = |rel: &str, body: &str| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    let ngspice =
        |snap: &str| format!("store/ihp-open-pdk/{snap}/root/ihp-sg13g2/libs.tech/ngspice");
    for snap in ["aaa", "bbb"] {
        for lib in ["MOSlv", "MOShv", "HBT", "RES", "CAP"] {
            write(&format!("{}/models/corner{lib}.lib", ngspice(snap)), "");
        }
    }
    // `aaa` sorts first and has OSDI, but declares `.param ... +m=1` which shadows SPICE `m=N`
    // (matching the real upstream IHP SG13G2 `sg13g2_hbt_mod.lib` structure). `bbb` has `m=1`
    // only on the inner `Qnpn13G2` device line and must NOT be flagged.
    write(
        &format!("{}/models/sg13g2_hbt_mod.lib", ngspice("aaa")),
        ".subckt npn13G2 c b e bn\n.param Nx=1 dtemp=0\n+mm_ok=0\n+m=1\nQnpn13G2 c b e bn npn m=1\n.ends\n",
    );
    write(&format!("{}/osdi/psp103.osdi", ngspice("aaa")), "");
    write(
        &format!("{}/models/sg13g2_hbt_mod.lib", ngspice("bbb")),
        ".subckt npn13G2 c b e bn\n.param Nx=1 dtemp=0\n+sw_nqs=0\nQnpn13G2 c b e bn npn m=1\n.ends\n",
    );
    write(&format!("{}/osdi/mosvar.osdi", ngspice("bbb")), "");

    for (mode, pdk_root) in [
        ("tiebreak", root.join("store")),
        (
            "warn_only",
            root.join("store/ihp-open-pdk/aaa/root/ihp-sg13g2"),
        ),
    ] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "pdk_prefers_ihp_snapshot_without_hbt_m_shadowing_and_discovers_mosvar",
            ])
            .current_dir(&root)
            .env(CHILD, mode)
            .env("HOME", root.join("empty_home"))
            .env("IHP_PDK_ROOT", &pdk_root)
            .env_remove("RUSTEDA_IHP_PDK_ROOT")
            .env_remove("PDK_ROOT")
            .env_remove("RUSTEDA_OSDI_DIR")
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode}: {out:?}");
    }
}
