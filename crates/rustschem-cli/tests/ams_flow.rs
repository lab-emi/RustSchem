// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Live mixed-signal gates run the installed companions against Benchmark B.
use rustschem_core::{PointI64, ResourceLimits, WireRec, v2::*};
use rustschem_formats::{PdkKind, ProcessCorner, hdl::rtl_interface, resolve_pdk_context};
use rustschem_sim::{hdl::discover, parse_raw_file};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

fn bench(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../benchmarks/mixed_signal/bench_b_sar_adc")
        .join(file)
        .canonicalize()
        .unwrap()
}
fn cli(p: &Path, args: &[&str]) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .current_dir(p)
        .args(args)
        .args(["--format", "json", "--timing"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let msg: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(msg["ok"], true);
    msg["payload"].clone()
}
fn doc(p: &Path) -> SheetDoc {
    SheetDoc::from_json_str(
        &fs::read_to_string(p.join("top.rschem")).unwrap(),
        &ResourceLimits::default(),
    )
    .unwrap()
}
fn save(p: &Path, d: &SheetDoc) {
    fs::write(p.join("top.rschem"), canonical(d).unwrap()).unwrap()
}
fn json(p: &Path) -> Value {
    serde_json::from_slice(&fs::read(p).unwrap()).unwrap()
}

#[test]
fn sar_controller_live_sync() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let rtl = fs::read_to_string(bench("rtl/sar_ctrl.sv")).unwrap();
    let src = p.join("ctrl.sv");
    fs::write(&src, &rtl).unwrap();
    let payload = cli(
        p,
        &[
            "import-module",
            "ctrl.sv",
            "--top",
            "sar_ctrl",
            "--sheet",
            "top.rschem",
            "--instance",
            "U1",
        ],
    );
    for key in [
        "interface_elaborated",
        "rtl_sim_supported",
        "synthesis_supported",
    ] {
        assert_eq!(payload["rtl"][key], true, "{key}")
    }
    let mut d = doc(p);
    let id = d.instances[0].uid.clone();
    let mut s = d.cells["sar_ctrl"].symbol.clone();
    for (n, pin) in s.pins.iter_mut().enumerate() {
        pin.pos.y += 100 * (n + 1) as i64;
        d.wires.push(WireRec {
            p0: pin.pos,
            p1: PointI64::new(pin.pos.x + pin.pos.x.signum() * 10000, pin.pos.y),
            bus_width: pin.shape.width().unwrap(),
            net_hint: Some(format!("net_{}", pin.name)),
            locked: true,
        })
    }
    s.body
        .primitives
        .push(rustschem_core::SymbolPrimitive::Text {
            pos: PointI64::ZERO,
            text: "local".into(),
            size_pt: 7.5,
            role: rustschem_core::StrokeRole::TextPrimary,
        });
    fs::write(p.join("sar_ctrl.rsym"), canonical(&s).unwrap()).unwrap();
    save(p, &d);
    let sync = ["sync", "top.rschem", "--source", "rtl", "--apply"];
    let prev = fs::read(p.join("top.rschem")).unwrap();
    let preview = cli(p, &["sync", "top.rschem", "--source", "rtl", "--dry-run"]);
    assert_eq!(fs::read(p.join("top.rschem")).unwrap(), prev);
    let mut apply = sync.to_vec();
    apply.extend(["--base-rev", preview["base_rev"].as_str().unwrap()]);
    cli(p, &apply);
    let stale = Command::new(env!("CARGO_BIN_EXE_rustschem"))
        .current_dir(p)
        .args(&apply)
        .output()
        .unwrap();
    assert!(!stale.status.success());
    let mut samples = vec![];
    let mut last = payload["rtl"]["rtl_sources_sha256"].clone();
    for n in 0..20 {
        fs::write(
            &src,
            rtl.replace(
                "assign sample_en = (state == 4'd0);",
                &format!("assign sample_en = (state == 4'd0) & (8'd{n} == 8'd{n});"),
            ),
        )
        .unwrap();
        let start = Instant::now();
        let response = cli(p, &sync);
        samples.push(start.elapsed().as_secs_f64() * 1000.);
        let hash = &response["changes"]["sar_ctrl"]["rtl"]["rtl_sources_sha256"];
        assert_ne!(&last, hash);
        last = hash.clone();
        let next = doc(p);
        assert_eq!(next.instances[0].uid, id);
        assert_eq!(next.cells["sar_ctrl"].symbol, s);
        assert_eq!(next.wires, d.wires);
    }
    samples.sort_by(f64::total_cmp);
    eprintln!(
        "SAR warm sync CLI (20 body edits), P95 {:.3} ms, {} custom pins and {} locked wires",
        samples[18],
        s.pins.len(),
        d.wires.len()
    );
    assert!(samples[18] <= 500.);
    let reordered = rtl
        .replacen("clk,", "TEMP,", 1)
        .replacen("rst_n,", "clk,", 1)
        .replacen("TEMP,", "rst_n,", 1);
    fs::write(&src, reordered).unwrap();
    cli(p, &sync);
    assert_eq!(doc(p).cells["sar_ctrl"].symbol, s);
    cli(
        p,
        &[
            "render",
            "top.rschem",
            "--out",
            "schematic.svg",
            "--strict-symbols",
        ],
    );
    assert!(p.join("schematic.svg").metadata().unwrap().len() > 1024);
    let bundle = cli(p, &["partition", "top.rschem", "--out", "out"]);
    assert_eq!(
        bundle["bindings_sha256"],
        digest(fs::read(p.join("out/bindings.json")).unwrap())
    );
    let file = p.join("out/handoff/digital.sv");
    let inspect = Command::new(discover("RUSTSYS_BIN", "RustSys", "rustsys").unwrap())
        .args(["inspect-interface", "--top", "top", "--format", "json"])
        .arg(&src)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "{}",
        String::from_utf8_lossy(&inspect.stdout)
    );
}

#[test]
fn rtl_width_change_and_rename() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let write = |width, name| {
        fs::write(p.join("s.sv"),format!("module m(input wire [{width}:0] d, output wire {name}); assign {name} = d[0]; endmodule")).unwrap()
    };
    write(3, "q");
    cli(
        p,
        &[
            "import-module",
            "s.sv",
            "--top",
            "m",
            "--sheet",
            "top.rschem",
            "--instance",
            "U",
        ],
    );
    let mut d = doc(p);
    let pos = d.cells["m"].symbol.pins[0].pos;
    d.wires.push(WireRec {
        p0: pos,
        p1: PointI64::new(pos.x - 10000, pos.y),
        bus_width: 4,
        net_hint: Some("data[3:0]".into()),
        locked: true,
    });
    save(p, &d);
    let sync = ["sync", "top.rschem", "--source", "rtl", "--apply"];
    write(7, "q");
    cli(p, &sync);
    let snapshot = cli(p, &["inspect", "top.rschem"]);
    for bit in 0..4 {
        let name = format!("data[{bit}]");
        let net = snapshot["bit_nets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["name"] == name)
            .unwrap();
        assert_eq!(net["endpoints"][0]["declared_index"], bit);
    }
    write(1, "y");
    let response = cli(p, &sync);
    let merge = &response["changes"]["m"]["merge"];
    assert_eq!(merge["dangling"].as_array().unwrap().len(), 2);
    assert_eq!(merge["proposed_mappings"]["q"][0], "y");
    assert!(
        merge["dangling"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "ERC_DANGLING_RTL_BIT")
    );
    assert_eq!(doc(p).wires, d.wires);
}

#[test]
fn rustsys_interface_corpus() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("ports.sv");
    let bin = discover("RUSTSYS_BIN", "RustSys", "rustsys").unwrap();
    for n in 0..300 {
        let (l, r) = match n % 4 {
            0 => (n + 1, 0),
            1 => (0, n + 1),
            2 => (3, -n - 1),
            _ => (-n - 1, 2),
        };
        let sign = if n % 3 == 0 { "signed" } else { "" };
        let spec = if n < 200 {
            format!("input wire {sign} [L:{r}] data, output logic y")
        } else {
            match n % 3 {
                0 => format!("input wire [MISSING_{n}:0] data"),
                1 => format!("input wire [L:{r}] data, output logic data"),
                _ => format!("input wire [L:{r} data"),
            }
        };
        let top = format!("case_{n}");
        fs::write(
            &file,
            format!("module {top} #(parameter integer L = 1)({spec}); endmodule"),
        )
        .unwrap();
        let out = Command::new(&bin)
            .arg("inspect-interface")
            .arg(&file)
            .args([
                "--top",
                &top,
                "--param",
                &format!("L={l}"),
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        let s = String::from_utf8(out.stdout).unwrap();
        let v: Value = parse(&s).unwrap();
        assert_eq!(v["ok"], n < 200, "fixture {n}: {s}");
        let cell = rtl_interface(
            &top,
            &s,
            RtlSource {
                files: vec!["ports.sv".into()],
                ..Default::default()
            },
        );
        if n < 200 {
            let d = cell.unwrap();
            let pin = &d.symbol.pins[0];
            assert_eq!(pin.shape, PortShape::Packed { left: l, right: r });
            assert_eq!(pin.signed, n % 3 == 0);
        } else {
            assert!(cell.is_err());
            assert!(!v["diagnostics"].as_array().unwrap().is_empty())
        }
    }
}

fn measure(p: &Path, cfg: &str, osdi: &Path) -> [f64; 3] {
    let out = p.join(cfg);
    let response = cli(
        p,
        &["partition", "top.rschem", "--config", cfg, "--out", cfg],
    );
    assert!(response["erc"]["ok"].as_bool().unwrap());
    let design = json(&out.join("ams_design.json"));
    assert_eq!(design["schema"], "rusteda.ams-design.v1");
    assert_eq!(design["instances"].as_array().unwrap().len(), 1);
    let functional = cfg == "functional";
    assert_eq!(
        design["instances"][0]["view_selected"],
        if functional { "verilog_a" } else { "spice" }
    );
    for path in [
        "ams_design.json",
        "bindings.json",
        "handoff/analog.sp",
        "handoff/analog_stubs.sv",
        "handoff/power-intent.json",
        "handoff/constraints.sdc",
        "handoff/digital.sv",
    ] {
        let text = fs::read_to_string(out.join(path)).unwrap();
        assert!(!text.contains("TB_ONLY") && !text.contains(&escape_spice("TB_ONLY")));
    }
    let mut deck = String::from("* comparator TT, VDD = 1.2 V\n");
    if !functional {
        let ctx = resolve_pdk_context(Some(PdkKind::IhpSg13g2), ProcessCorner::Tt);
        let mos = ctx
            .include_lines
            .iter()
            .find(|line| line.contains("cornerMOSlv.lib"))
            .unwrap();
        deck.push_str(mos);
        deck.push('\n');
    }
    deck.push_str(&fs::read_to_string(out.join("handoff/analog.sp")).unwrap());
    deck.push_str(&format!("Vdd {} 0 1.2\nVinn {} 0 0.6\nVinp {} 0 DC 0.59 PWL(0 0.59 5n 0.59 1005n 0.61 1020n 0.61 2020n 0.59 2040n 0.59)\n.dc Vinp 0.59 0.61 0.00001\n.tran 0.2n 2040n\n.end\n",escape_spice("vdd"),escape_spice("vinn"),escape_spice("vinp")));
    fs::write(out.join("test.sp"), deck).unwrap();
    let result = Command::new(discover("RUSTSPICE_BIN", "RustSpice", "rustspice").unwrap())
        .current_dir(&out)
        .args([
            "run",
            "test.sp",
            "--device",
            "cpu",
            "--threads",
            "1",
            "--format",
            "json",
            "--osdi",
        ])
        .arg(osdi)
        .args(["--raw", "wave.raw"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let wave = parse_raw_file(&out.join("wave.raw"), &ResourceLimits::default()).unwrap();
    assert_eq!(wave.plots.len(), 2);
    let mut crossings = Vec::new();
    for (k, plot) in wave.plots.iter().enumerate() {
        let trace = |name: &str| {
            plot.variable(&format!("v({})", escape_spice(name)))
                .unwrap()
                .values
                .as_real()
                .unwrap()
        };
        let (x, y) = (trace("vinp"), trace("vout"));
        assert!(
            y[0] < 0.05
                && (k == 0 || y[y.len() / 2 + 5] > 1.15)
                && if k == 0 {
                    y[y.len() - 1] > 1.15
                } else {
                    y[y.len() - 1] < 0.05
                }
        );
        for j in 1..x.len() {
            if (y[j - 1] < 0.6) != (y[j] < 0.6) {
                assert_eq!(y[j] > y[j - 1], x[j] > x[j - 1], "wrong polarity");
                let t = (0.6 - y[j - 1]) / (y[j] - y[j - 1]);
                crossings.push(x[j - 1] + t * (x[j] - x[j - 1]));
            }
        }
        assert_eq!(
            crossings.len(),
            if k == 0 { 1 } else { 3 },
            "{cfg} {crossings:?}"
        );
    }
    eprintln!("{cfg}: DC, transient rising/falling 0.6 V crossings {crossings:.9?} V");
    crossings.try_into().unwrap()
}

#[test]
fn sar_comparator_dual_view() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path();
    let va = bench("va/sar_cmp.va");
    let sp = bench("spice/sar_cmp_ihp.sp");
    let import = |name: &str| {
        cli(
            p,
            &[
                "import-va",
                va.to_str().unwrap(),
                "--spice",
                sp.to_str().unwrap(),
                "--sheet",
                "top.rschem",
                "--instance",
                name,
                "--cache-dir",
                "models",
            ],
        )
    };
    let cold = import("X1");
    let start = Instant::now();
    let hit = import("TB_ONLY");
    let elapsed = start.elapsed().as_secs_f64() * 1000.;
    assert_eq!(cold["cache"]["cache_hit"], false);
    assert_eq!(hit["cache"]["cache_hit"], true);
    assert_eq!(cold["cache"]["cache_key"], hit["cache"]["cache_key"]);
    eprintln!("sar_cmp OSDI warm hit (full CLI import) {elapsed:.3} ms");
    let mut d = doc(p);
    d.instances[1].testbench_only = true;
    for name in ["vinp", "vinn", "vdd", "vss", "vout"] {
        d.instances[0]
            .pin_nets
            .insert(name.into(), if name == "vss" { "0" } else { name }.into());
    }
    save(p, &d);
    let osdi = p.join(cold["cache"]["path"].as_str().unwrap());
    let psp = resolve_pdk_context(Some(PdkKind::IhpSg13g2), ProcessCorner::Tt)
        .osdi_paths
        .into_iter()
        .find(|path| path.ends_with("psp103.osdi"))
        .unwrap();
    let behavioral = measure(p, "functional", &osdi);
    let transistor = measure(p, "transistor", &psp);
    for k in 0..3 {
        assert!((behavioral[k] - 0.6).abs() < 0.0001);
        assert!((transistor[k] - behavioral[k]).abs() < 0.0005);
    }
}
