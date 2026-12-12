// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Integration gates against real AMS, RustLVS and the installed IHP test cell.
use rustschem_core::{AnalysisKind, AnalysisRec, PointI64, v2::*};
use rustschem_sim::{BusFormat, ExprContext, ExprValue, MixedDataset, evaluate_expr};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

fn cli(dir: &Path, code: i32, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .current_dir(dir)
        .args(args)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{args:?}\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
fn bench(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../benchmarks/mixed_signal")
        .join(path)
        .canonicalize()
        .unwrap()
}
fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn save(path: &Path, value: &impl serde::Serialize) {
    fs::write(path, canonical(value).unwrap()).unwrap()
}
fn live(dir: &Path, source: &str) -> MixedDataset {
    let run = cli(
        dir,
        0,
        &[
            "sim",
            bench(source).to_str().unwrap(),
            "--backend",
            "rusteda-ams",
            "--out",
            "results",
        ],
    );
    let dataset =
        MixedDataset::load_path(&dir.join("results/run.json"), &Default::default()).unwrap();
    assert_eq!(run["payload"]["digest_sha256"], dataset.digest_sha256);
    assert_eq!(
        dataset.analog.first_plot().unwrap().num_points as u64,
        dataset.stats.analog_rows
    );
    dataset
}

#[test]
fn live_rc_schmitt_edges_and_sample() {
    let tmp = tempfile::tempdir().unwrap();
    let ds = live(tmp.path(), "bench_a_rc_schmitt/cosim_config.json");
    let sig = &ds.digital_signals["schmitt_in"];
    let edges = sig.edges(None);
    assert_eq!(edges.len(), 8);
    let tau = 10010.0e-12;
    let max_fs = edges
        .iter()
        .enumerate()
        .map(|(i, &t)| (t - 1e-10 - tau * (3f64.ln() + i as f64 * 2f64.ln())).abs() * 1e15)
        .fold(0., f64::max);
    eprintln!("RC crossing error {max_fs:.3} fs");
    assert!(max_fs <= 10.);
    let ctx = ExprContext::from_dataset(ds.analog);
    let eval = |e| evaluate_expr(e, &ctx, &Default::default()).unwrap();
    assert_eq!(
        eval("edge_time(schmitt_in, 1)").as_scalar_real().unwrap(),
        edges[1]
    );
    assert_eq!(
        eval("edge_time(falling(schmitt_in), 1)")
            .as_scalar_real()
            .unwrap(),
        edges[3]
    );
    let ExprValue::VecReal { x, y } = eval("sample(v(vc), rising(schmitt_in))") else {
        panic!()
    };
    assert_eq!(x.len(), 4);
    // Recorder cadence is 100 ps. The peak between recorder rows belongs to
    // the bridge receipt, whereas sample() must interpolate the saved rows.
    let block = ctx.dataset.first_plot().unwrap();
    let time = block.variable("time").unwrap().values.as_real().unwrap();
    let vc = block.variable("v(vc)").unwrap().values.as_real().unwrap();
    for (&t, &v) in x.iter().zip(&y) {
        let j = time.partition_point(|p| *p < t);
        let expected =
            (vc[j - 1] * (time[j] - t) + vc[j] * (t - time[j - 1])) / (time[j] - time[j - 1]);
        assert!((v - expected).abs() < 1e-12);
    }
    assert!(
        ctx.dataset
            .mixed
            .as_ref()
            .unwrap()
            .bridge_events
            .iter()
            .filter(|e| e.kind == "a2d_crossing" && e.to == "1")
            .all(|e| (e.analog_v - 0.8).abs() < 1e-5)
    );
}

#[test]
fn live_sar_and_stacked_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ds = live(dir, "bench_b_sar_adc/cosim_functional.json");
    let dout = &ds.digital_signals["dout"];
    assert_eq!(dout.formatted_at(380e-9, BusFormat::Hex), "0x80");
    assert_eq!(ds.digital_signals["eoc"].at(400e-9), Some("1"));
    let path = dir.join("results/mixed_dataset.json");
    // The ideal bench never produces X/Z. Add a separate display-only stimulus
    // after checking the original receipt and conversion.
    let mut doc = read(&path);
    doc["digital_signals"]["pad"] = json!({"name":"pad","width":1,"left":0,"right":0,"signed":false,
        "transitions":[[0,"0"],[90000000,"1"],[170000000,"X"],[280000000,"Z"]]});
    save(&path, &doc);
    #[cfg(feature = "gui")]
    {
        use rustschem_app::{
            DockTab, ViewportBridge, WorkbenchState,
            panels::load_dataset,
            runner::{collect_painted_text, dock_with_active_tab, drive_headless_frames},
        };
        let mut state = WorkbenchState::new(Default::default());
        let mut bridge = ViewportBridge::default();
        load_dataset(&mut state, &mut bridge, &path);
        let mut dock = dock_with_active_tab(DockTab::Plot);
        bridge.plot_panel.expressions = vec!["v(vin)".into(), "v(vdac)".into()];
        bridge.plot_panel.cursor_x1 = Some(200e-9);
        bridge.plot_panel.cursor_x2 = Some(400e-9);
        let (output, primitives) =
            drive_headless_frames(&mut state, &mut dock, &mut bridge, &[], 3);
        let text = collect_painted_text(&output.shapes);
        assert!(!primitives.is_empty());
        for label in ["Mixed", "dout", "0x80", "Δt", "v(vdac)"] {
            assert!(text.contains(label), "{label} missing in {text}");
        }
        eprintln!("Mixed egui {} tessellated primitives", primitives.len());
    }
    for ext in ["svg", "pdf", "png"] {
        let out = format!("wave.{ext}");
        let report = cli(
            dir,
            0,
            &[
                "plot",
                if ext == "svg" {
                    "results/run.json"
                } else {
                    "results/mixed_dataset.json"
                },
                "--kind",
                "mixed",
                "--trace",
                "v(vin)",
                "--trace",
                "v(vdac)",
                "--digital",
                "clk",
                "--digital",
                "pad",
                "--bus",
                "dout",
                "--expanded",
                "--x1",
                "200n",
                "--x2",
                "400n",
                "--out",
                &out,
            ],
        );
        let summary = &report["payload"]["summary"];
        assert_eq!(summary["cursors"].as_array().unwrap().len(), 2);
        assert_eq!(summary["digital_cursors"]["dout"], json!(["0x00", "0x80"]));
        assert_eq!(summary["digital_cursors"]["pad"], json!(["X", "Z"]));
        let data = fs::read(dir.join(out)).unwrap();
        eprintln!("{ext} {} bytes", data.len());
        match ext {
            "svg" => {
                let text = String::from_utf8(data).unwrap();
                for s in [
                    "v(vin)",
                    "v(vdac)",
                    "0x80",
                    "dout[7]",
                    "dout[0]",
                    "C1",
                    "C2",
                    "Δt",
                    ">Z<",
                    ">X<",
                    "#B42318",
                    "stroke-dasharray",
                    "plot-bridges",
                ] {
                    assert!(text.contains(s), "{s}")
                }
            }
            "pdf" => assert!(
                data.starts_with(b"%PDF")
                    && !String::from_utf8_lossy(&data).contains("/Subtype /Image")
            ),
            _ => assert!(data.starts_with(b"\x89PNG") && data.len() > 10000),
        }
    }
}

fn rc_sheet(dir: &Path) -> SheetDoc {
    let src = bench("bench_a_rc_schmitt/rc_schmitt_fsm.sv");
    cli(
        dir,
        0,
        &[
            "import-module",
            src.to_str().unwrap(),
            "--top",
            "rc_schmitt_fsm",
            "--sheet",
            "rc.rschem",
            "--instance",
            "U1",
        ],
    );
    let mut sheet: SheetDoc = parse(&fs::read_to_string(dir.join("rc.rschem")).unwrap()).unwrap();
    let mut cell=rustschem_formats::hdl::verilog_a("module rc_cell(drv,vc); inout drv,vc; electrical drv,vc; analog begin I(drv,vc)<+V(drv,vc)/10000; end endmodule").unwrap();
    cell.kind = CellKind::Analog;
    cell.views.insert("spice".into(), "rc.sp".into());
    fs::write(
        dir.join("rc.sp"),
        ".subckt rc_cell drv vc\nR1 drv vc 10k\nC1 vc 0 1p\n.ends rc_cell\n",
    )
    .unwrap();
    let mut x = sheet.new_instance("X1", &cell.id);
    x.origin = PointI64::new(700000, 0);
    for pin in &cell.symbol.pins {
        x.pin_nets.insert(pin.port_id.clone(), pin.name.clone());
    }
    sheet.cells.insert(cell.id.clone(), cell);
    sheet.instances.push(x);
    let native = read(&bench("bench_a_rc_schmitt/cosim_config.json"));
    sheet.power_domains = serde_json::from_value(native["power_domains"].clone()).unwrap();
    sheet.bridge_policies = vec![
        BridgePolicy {
            bridge_id: "sense".into(),
            kind: BridgeKind::A2d,
            analog_net: "vc".into(),
            digital_signal: "schmitt_in".into(),
            domain_id: "VDD_CORE".into(),
            params: [
                ("v_hi_frac".into(), (2. / 3f64).to_string()),
                ("v_lo_frac".into(), (1. / 3f64).to_string()),
            ]
            .into(),
        },
        BridgePolicy {
            bridge_id: "drive".into(),
            kind: BridgeKind::D2a,
            analog_net: "drv".into(),
            digital_signal: "fb_drive".into(),
            domain_id: "VDD_CORE".into(),
            params: [("r_on_ohm".into(), "10".into())].into(),
        },
    ];
    let mut config = std::collections::BTreeMap::new();
    for key in ["stop_time_fs", "tstep_s", "tmax_s", "crossing_tol_fs"] {
        config.insert(key.into(), native[key].clone());
    }
    config.insert("stimulus".into(), native["digital"]["stimulus"].clone());
    sheet.analyses.push(AnalysisRec {
        id: "tran1".into(),
        kind: AnalysisKind::Tran,
        enabled: true,
        config,
    });
    save(&dir.join("rc.rschem"), &sheet);
    sheet
}

#[test]
fn functional_va_and_timed_sdf_views() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut sheet = rc_sheet(dir);
    fs::write(
        dir.join("rc.va"),
        r#"`include "disciplines.vams"
module rc_cell(drv,vc);
    inout drv,vc;
    electrical drv,vc;
    analog begin
        I(drv,vc) <+ V(drv,vc)/10000.0;
        I(vc) <+ ddt(1.0e-12*V(vc));
    end
endmodule
"#,
    )
    .unwrap();
    cli(
        dir,
        0,
        &[
            "import-va",
            "rc.va",
            "--spice",
            "rc.sp",
            "--sheet",
            "va.rschem",
            "--instance",
            "X1",
        ],
    );
    let mut va: SheetDoc = parse(&fs::read_to_string(dir.join("va.rschem")).unwrap()).unwrap();
    sheet
        .cells
        .insert("rc_cell".into(), va.cells.remove("rc_cell").unwrap());
    save(&dir.join("rc.rschem"), &sheet);
    cli(dir, 0, &["sim", "rc.rschem", "--out", "functional"]);
    let data =
        MixedDataset::load_path(&dir.join("functional/run.json"), &Default::default()).unwrap();
    assert_eq!(data.stats.crossing_count, 8);
    let ctx = ExprContext::from_dataset(data.analog);
    let ExprValue::VecReal { y, .. } = evaluate_expr(
        "sample(v(vc), rising(schmitt_in))",
        &ctx,
        &Default::default(),
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(y.len(), 4);
    assert!(y.iter().all(|v| (v - 0.8).abs() < 0.01));

    let logic = sheet.cells.get_mut("rc_schmitt_fsm").unwrap();
    logic.views.insert("mapped".into(), "mapped.v".into());
    logic.views.insert("sdf".into(), "mapped.sdf".into());
    fs::write(
        dir.join("mapped.v"),
        r#"module drive_gate(input a, input b, output y);
    assign y = a & ~b;
endmodule
module rc_schmitt_fsm(input rst_n, input schmitt_in, output fb_drive, output [3:0] cycle_count);
    drive_gate g (.a(rst_n), .b(schmitt_in), .y(fb_drive));
    assign cycle_count = 4'b0000;
endmodule
"#,
    )
    .unwrap();
    fs::write(
        dir.join("mapped.sdf"),
        r#"(DELAYFILE
  (SDFVERSION "3.0") (DESIGN "rc_schmitt_fsm") (TIMESCALE 1ps)
  (CELL (CELLTYPE "drive_gate") (INSTANCE g)
    (DELAY (ABSOLUTE (IOPATH b y (5:10:15) (5:10:15))))))"#,
    )
    .unwrap();
    save(&dir.join("rc.rschem"), &sheet);
    let args = ["sim", "rc.rschem", "--config", "timed", "--out", "timed"];
    cli(dir, 0, &args);
    let digital = &read(&dir.join("timed/ams_run.json"))["digital"];
    assert!(digital["sdf"].as_str().unwrap().ends_with("mapped.sdf"));
    assert_eq!(
        read(&dir.join("timed/mixed_dataset.json"))["stats"]["crossing_count"],
        8
    );
    fs::write(dir.join("mapped.sdf"), "bad delay file").unwrap();
    let failed = cli(dir, 1, &args);
    assert_eq!(failed["diagnostic"]["code"], "RSCHEM_SIM_FAILED");
    assert!(failed.to_string().contains("SDF_SYNTAX"));
}

#[test]
fn automatic_v2_partition_and_signoff_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut sheet = rc_sheet(dir);
    cli(
        dir,
        0,
        &["sim", "rc.rschem", "--config", "transistor", "--out", "run"],
    );
    #[cfg(feature = "gui")]
    {
        use rustschem_app::{
            JobKind, KeymapAction, ViewportBridge, WorkbenchState,
            panels::{apply_job_outcome, dispatch_action},
        };
        let mut state = WorkbenchState::new(Default::default());
        let mut bridge = ViewportBridge::default();
        state.load_file(&dir.join("rc.rschem")).unwrap();
        state.sim_config = "transistor".into();
        dispatch_action(&mut state, &mut bridge, KeymapAction::RunSim);
        let result = state
            .jobs
            .wait(JobKind::Ams, std::time::Duration::from_secs(30))
            .unwrap();
        apply_job_outcome(&mut state, &mut bridge, result);
        assert_eq!(
            bridge.plot_panel.active_kind,
            rustschem_render::PlotKind::Mixed,
            "{}",
            state.status_banner
        );
        assert_eq!(
            state
                .last_dataset
                .unwrap()
                .mixed
                .unwrap()
                .stats
                .crossing_count,
            8
        );
    }
    assert_eq!(
        read(&dir.join("run/ams_run.json"))["schema"],
        "rusteda.ams-run.v1"
    );
    assert_eq!(
        read(&dir.join("run/ams_design.json"))["schema"],
        "rusteda.ams-design.v1"
    );
    assert_eq!(
        read(&dir.join("run/mixed_dataset.json"))["stats"]["crossing_count"],
        8
    );
    sheet
        .cells
        .get_mut("rc_cell")
        .unwrap()
        .views
        .insert("abstract".into(), "abstract.json".into());
    let mut cfg = ViewConfig::preset("extracted").unwrap();
    cfg.digital = "rtl".into();
    sheet.view_configs.insert("extracted".into(), cfg);
    save(&dir.join("rc.rschem"), &sheet);
    let mut doc = json!({"schema":"rusteda.macro-abstract.v1","master":"rc_cell","tier":3,
        "source":{"layout_rev":"l","elec_rev":"e"},"views":{"gds_real":{"path":"real.gds","sha256":"a"}},
        "evidence":{"contract":{"status":"conforming"},"drc":{"status":"clean","layout_rev":"l"},"lvs":{"status":"pass","elec_rev":"e","layout_rev":"l"},"pex":{"status":"verified","layout_rev":"old"}}});
    let args = [
        "sim",
        "rc.rschem",
        "--config",
        "extracted",
        "--out",
        "extracted",
    ];
    let manifest = dir.join("abstract.json");
    for reason in ["Tier3Signoff", "views.pex_spice"] {
        save(&manifest, &doc);
        let failure = cli(dir, 2, &args);
        assert!(
            failure.to_string().contains("RSCHEM_EXTRACTED_LOCKED")
                && failure.to_string().contains(reason),
            "{failure}"
        );
        doc["evidence"]["pex"]["layout_rev"] = json!("l");
    }
    let pex = fs::read_to_string(dir.join("rc.sp"))
        .unwrap()
        .replace("10k", "12k");
    fs::write(dir.join("rc.pex.sp"), &pex).unwrap();
    doc["views"]["pex_spice"] = json!({"path":"rc.pex.sp","sha256":digest(&pex)});
    save(&manifest, &doc);
    cli(dir, 0, &args);
    assert!(
        fs::read_to_string(dir.join("extracted/analog.sp"))
            .unwrap()
            .contains("12k")
    );
    assert_ne!(
        read(&dir.join("run/mixed_dataset.json"))["digest_sha256"],
        read(&dir.join("extracted/mixed_dataset.json"))["digest_sha256"]
    );
    fs::write(dir.join("rc.pex.sp"), "stale").unwrap();
    assert!(cli(dir, 2, &args).to_string().contains("digest mismatch"));
}

fn gds() -> PathBuf {
    let suffix = "libs.tech/klayout/tech/lvs/testing/testcases/sg13g2_cells/sg13g2_inv_1/layout/sg13g2_inv_1.gds";
    if let Some(p) =
        std::env::var_os("RUSTLVS_IHP_PDK").or_else(|| std::env::var_os("RUSTEDA_IHP_PDK_ROOT"))
    {
        let gds = PathBuf::from(p).join(suffix);
        if gds.is_file() {
            return gds;
        }
    }
    fs::read_dir(PathBuf::from(std::env::var_os("HOME").unwrap()).join("pdks/ihp-open-pdk"))
        .unwrap()
        .flatten()
        .map(|v| v.path().join("root/ihp-sg13g2").join(suffix))
        .find(|p| p.is_file())
        .expect("IHP open PDK inverter fixture")
}

#[test]
fn direct_gds_and_compressed_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let layout = gds();
    let mut gz = flate2::write::GzEncoder::new(
        fs::File::create(dir.join("inv.gds.gz")).unwrap(),
        Default::default(),
    );
    gz.write_all(&fs::read(&layout).unwrap()).unwrap();
    gz.finish().unwrap();
    let port =
        |name: &str, dir: &str, x: i64| json!({"name":name,"direction":dir,"pos":{"x":x,"y":0}});
    let mos = |id: &str, kind: &str, rail: &str, w: &str, y: i64| {
        json!({"refdes":id,"symbol":format!("ihp:sg13_lv_{kind}mos"),
        "origin":{"x":0,"y":y},"pin_nets":{"D":"Y","G":"A","S":rail,"B":rail},"params":{"w":w,"l":"130n"}})
    };
    for lib in ["a", "b"] {
        fs::write(
            dir.join(format!("{lib}.cdl")),
            format!("* unused library\n.subckt cell_{lib} P N\nR1 P N 10k\n.ends\n"),
        )
        .unwrap();
    }
    for (width, code, gds) in [
        ("740n", 0, layout.to_str().unwrap()),
        ("1.3u", 1, "inv.gds.gz"),
        ("740n", 2, "missing.gds"),
    ] {
        save(
            &dir.join("inv.rschem"),
            &json!({"schema":"rustschem.sheet.v1","name":"sg13g2_inv_1","pdk":"ihp-sg13g2",
            "ports":[port("A","input",-300000),port("VDD","in_out",-200000),port("VSS","in_out",200000),port("Y","output",300000)],
            "instances":[mos("M1","n","VSS",width,100000),mos("M2","p","VDD","1.12u",200000)]}),
        );
        let report = cli(
            dir,
            code,
            &[
                "lvs",
                "inv.rschem",
                "--layout",
                gds,
                "--work-dir",
                "work",
                "--cell-cdl",
                "a.cdl",
                "--cell-cdl",
                "b.cdl",
                "--out-svg",
                "inv.svg",
                "--out-overlay",
                "overlay.json",
            ],
        );
        if code == 2 {
            continue;
        }
        assert_eq!(report["payload"]["matched"], code == 0);
        assert_eq!(
            read(&dir.join("work/rustlvs.overlay.json"))["schema"],
            "rustlayout.overlay.v1"
        );
        if code == 1 {
            assert_eq!(report["payload"]["mismatches"][0]["schematic_refdes"], "M1");
            assert!(
                fs::read_to_string(dir.join("inv.svg"))
                    .unwrap()
                    .contains("#B42318")
            );
            assert_eq!(
                read(&dir.join("overlay.json"))["erc_markers"][0]["code"],
                "LVS_PropertyMismatch"
            );
        }
    }
}
