// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 3 CLI interop: clean-room `xschem` / `Qucs-S` codecs, `netlist` / `import` / `export`
//! commands, and black-box `ngspice` cross-verification of imported schematics against
//! analytical results and a hand-written reference deck.
//!
//! The `ngspice` test requires a real `ngspice` binary (`$NGSPICE` or `PATH`). It fails when none
//! is found unless `RUSTSCHEM_ALLOW_MISSING_NGSPICE=1` is set explicitly.

use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn fixture(dir: &str, name: &str) -> PathBuf {
    workspace_root().join("fixtures").join(dir).join(name)
}

fn s(p: &Path) -> &str {
    p.to_str().expect("utf8 path")
}

/// Run the `rustschem` binary in JSON mode; returns `(exit code, rusteda.v1 envelope)`.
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

/// Run a command expected to succeed and return its payload.
fn ok(args: &[&str]) -> Value {
    let (code, env) = rustschem(args);
    assert_eq!(code, 0, "{args:?} failed: {env:#}");
    assert_eq!(env["ok"], true, "{args:?}: {env:#}");
    env["payload"].clone()
}

fn diag_code(env: &Value) -> &str {
    env["diagnostic"]["code"].as_str().unwrap_or("")
}

fn diag_codes(payload: &Value) -> Vec<String> {
    payload["diagnostics"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d["code"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("read json")).expect("json")
}

fn instance<'a>(sheet: &'a Value, refdes: &str) -> &'a Value {
    sheet["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .find(|i| i["refdes"] == refdes)
        .unwrap_or_else(|| panic!("instance {refdes} missing"))
}

fn analysis<'a>(sheet: &'a Value, id: &str) -> &'a Value {
    sheet["analyses"]
        .as_array()
        .expect("analyses")
        .iter()
        .find(|a| a["id"] == id)
        .unwrap_or_else(|| panic!("analysis {id} missing in {:#}", sheet["analyses"]))
}

/// Two-terminal device connectivity from a SPICE netlist: `name -> [n+, n-]`.
fn two_terminal_nodes(netlist: &str) -> BTreeMap<String, [String; 2]> {
    netlist
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(['*', '.', '+']))
        .filter_map(|l| {
            let t: Vec<&str> = l.split_whitespace().collect();
            let kind = t[0].chars().next()?.to_ascii_uppercase();
            matches!(kind, 'R' | 'C' | 'L' | 'V' | 'I')
                .then(|| (t[0].to_owned(), [t[1].to_owned(), t[2].to_owned()]))
        })
        .collect()
}

/// Unordered node pair (passives are symmetric).
fn pair(n: &[String; 2]) -> [String; 2] {
    let mut p = n.clone();
    p.sort();
    p
}

fn sorted(a: &str, b: &str) -> [String; 2] {
    pair(&[a.to_owned(), b.to_owned()])
}

// =============================================================================================
// 1. xschem import -> export -> re-import, plus hostile TCL rejection
// =============================================================================================

#[test]
fn xschem_import_export_roundtrip_and_hostile_tcl() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (fixture_name, instances, analyses) in
        [("rc_lowpass.sch", 4, 3), ("diff_amp_ihp.sch", 16, 2)]
    {
        let src = fixture("xschem_compat", fixture_name);
        let stem = fixture_name.trim_end_matches(".sch");
        let a = tmp.path().join(format!("{stem}.rschem"));
        let p = ok(&["import", "--from", "xschem", s(&src), "--out", s(&a)]);
        assert_eq!(p["from"], "xschem");
        assert_eq!(p["instances"], instances, "{stem}: {p:#}");
        assert_eq!(p["analyses"], analyses, "{stem}: {p:#}");
        assert!(p["rev"].as_str().unwrap().starts_with("sha256:"), "{p:#}");
        assert!(
            !diag_codes(&p)
                .iter()
                .any(|c| c == "RSCHEM_XSCHEM_UNKNOWN_SYMBOL"),
            "{stem}: unexpected unknown symbol: {p:#}"
        );
        // Imported geometry is electrically clean.
        let erc = ok(&["erc", s(&a), "--strict"]);
        assert_eq!(erc["error_count"], 0, "{stem}: {erc:#}");

        // Export to xschem v1.3 and re-import: electrically identical.
        let b = tmp.path().join(format!("{stem}_rt.sch"));
        let e = ok(&["export", s(&a), "--to", "xschem", "--out", s(&b)]);
        assert_eq!(e["to"], "xschem");
        let text = std::fs::read_to_string(&b).expect("read export");
        assert!(
            text.starts_with("v {xschem version=3.4.5 file_version=1.3}\n"),
            "{text}"
        );
        for record in ["\nG {", "\nK {", "\nV {", "\nS {", "\nE {", "\nN ", "\nC {"] {
            assert!(
                text.contains(record),
                "{stem}: missing `{record}` in:\n{text}"
            );
        }
        assert!(text.contains("devices/code_shown.sym"), "{text}");
        let c = tmp.path().join(format!("{stem}_rt.rschem"));
        let p2 = ok(&["import", "--from", "xschem", s(&b), "--out", s(&c)]);
        assert_eq!(p2["instances"], instances);
        assert_eq!(
            p2["rev"], p["rev"],
            "{stem}: round trip is not revision-exact"
        );
        let (code, env) = rustschem(&["diff", s(&a), s(&c)]);
        assert_eq!(code, 0, "{stem}: round trip not identical: {env:#}");
        assert_eq!(env["payload"]["identical"], true);
        // Exporting the re-imported sheet is a fixed point.
        let b2 = tmp.path().join(format!("{stem}_rt2.sch"));
        ok(&["export", s(&c), "--to", "xschem", "--out", s(&b2)]);
        assert_eq!(
            std::fs::read_to_string(&b2).expect("read"),
            text,
            "{stem}: export is not a fixed point"
        );

        // Never overwrite without --force (exit 2), bytes untouched.
        let before = std::fs::read(&a).expect("read");
        let (code, env) = rustschem(&["import", "--from", "xschem", s(&src), "--out", s(&a)]);
        assert_eq!(code, 2, "{env:#}");
        assert_eq!(diag_code(&env), "RSCHEM_INVALID_OP");
        assert_eq!(std::fs::read(&a).expect("read"), before);
        ok(&[
            "import",
            "--from",
            "xschem",
            s(&src),
            "--out",
            s(&a),
            "--force",
        ]);
    }

    // Every single-sheet canonical fixture survives export -> import revision-exactly.
    for name in ["bandgap", "diff_amp", "folded_cascode_ota", "lna_28ghz_em"] {
        let src = workspace_root()
            .join("fixtures/canonical")
            .join(format!("{name}.rschem"));
        let sch = tmp.path().join(format!("canon_{name}.sch"));
        ok(&["export", s(&src), "--to", "xschem", "--out", s(&sch)]);
        let back = tmp.path().join(format!("canon_{name}.rschem"));
        let p = ok(&["import", "--from", "xschem", s(&sch), "--out", s(&back)]);
        let orig = ok(&["inspect", s(&src)]);
        assert_eq!(
            p["rev"], orig["rev"],
            "{name}: xschem round trip is not exact"
        );
        let (code, env) = rustschem(&["diff", s(&src), s(&back)]);
        assert_eq!(code, 0, "{name}: {env:#}");
    }
    // Hierarchical sheets are refused (single-sheet xschem export), exit 2.
    let (code, env) = rustschem(&[
        "export",
        s(&workspace_root().join("fixtures/canonical/ring_osc.rschem")),
        "--to",
        "xschem",
        "--out",
        s(&tmp.path().join("ring_osc.sch")),
    ]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(diag_code(&env), "RSCHEM_INVALID_OP");

    // Semantic content of the RC fixture.
    let rc = read_json(&tmp.path().join("rc_lowpass.rschem"));
    assert_eq!(instance(&rc, "V1")["symbol"], "analog_basic:vac");
    assert_eq!(instance(&rc, "V1")["params"]["dc"], "VIN");
    assert_eq!(instance(&rc, "V1")["params"]["ac_mag"], "1");
    assert_eq!(instance(&rc, "R1")["params"]["r"], "1k");
    assert_eq!(instance(&rc, "C1")["params"]["c"], "1u");
    assert_eq!(rc["params"]["VIN"], "1");
    assert_eq!(analysis(&rc, "op")["kind"], "op");
    assert_eq!(analysis(&rc, "ac")["config"]["points_per_decade"], 20);
    assert_eq!(analysis(&rc, "ac")["config"]["f_stop"], "100k");
    assert_eq!(analysis(&rc, "tran")["config"]["uic"], true);
    // The IHP fixture: PDK inferred, IHP sizing kept, the hard-coded `model` dropped with Info.
    let da_path = tmp.path().join("diff_amp_ihp.rschem");
    let da = read_json(&da_path);
    assert_eq!(da["pdk"], "ihp-sg13g2", "{:#}", da["pdk"]);
    let m1 = instance(&da, "M1");
    assert_eq!(m1["symbol"], "ihp:sg13_lv_nmos");
    assert_eq!(m1["params"]["w"], "2u");
    assert_eq!(m1["params"]["l"], "0.5u");
    assert!(m1["params"].get("model").is_none(), "{m1:#}");
    assert_eq!(da["ports"].as_array().map(Vec::len), Some(3));
    let net = ok(&["netlist", s(&da_path), "--dialect", "ngspice"]);
    let text = net["netlist"].as_str().expect("inline netlist");
    for line in [
        "XM1 n1 inp tail 0 sg13_lv_nmos",
        "XM2 out inn tail 0 sg13_lv_nmos",
        "XM3 n1 n1 VDD VDD sg13_lv_pmos",
        "XM4 out n1 VDD VDD sg13_lv_pmos",
        "XM5 tail bias 0 0 sg13_lv_nmos",
        "XM6 bias bias 0 0 sg13_lv_nmos",
        "I_BIAS VDD bias DC 20u",
    ] {
        assert!(text.contains(line), "missing `{line}` in:\n{text}");
    }

    // Hostile embedded TCL: coded error, exit 2, nothing written.
    let hostile = fixture("xschem_compat", "hostile_tcleval.sch");
    let out = tmp.path().join("hostile.rschem");
    let (code, env) = rustschem(&["import", "--from", "xschem", s(&hostile), "--out", s(&out)]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(env["ok"], false);
    assert_eq!(diag_code(&env), "RSCHEM_UNSUPPORTED_XSCHEM_TCL", "{env:#}");
    assert!(!out.exists(), "hostile import must not write output");
}

// =============================================================================================
// 2. Qucs-S import: components, wires, equations, analyses
// =============================================================================================

#[test]
fn qucs_import_components_wires_eqn_analyses() {
    let tmp = tempfile::tempdir().expect("tempdir");

    // RC low-pass: Vdc + Vac stack, R, C, two grounds, Eqn, .DC/.AC/.TR.
    let rc_path = tmp.path().join("rc.rschem");
    let p = ok(&[
        "import",
        "--from",
        "qucs",
        s(&fixture("qucs_compat", "rc_lowpass.sch")),
        "--out",
        s(&rc_path),
    ]);
    assert_eq!(p["instances"], 6, "{p:#}");
    assert_eq!(p["analyses"], 3);
    assert_eq!(p["params"], 3);
    let codes = diag_codes(&p);
    for code in [
        "RSCHEM_QUCS_PIN_ADAPTED",
        "RSCHEM_QUCS_SECTION_SKIPPED",
        "RSCHEM_QUCS_PROPERTY_IGNORED",
    ] {
        assert!(codes.iter().any(|c| c == code), "missing {code}: {p:#}");
    }
    let rc = read_json(&rc_path);
    assert_eq!(instance(&rc, "V1")["symbol"], "analog_basic:vdc");
    assert_eq!(instance(&rc, "V1")["params"]["dc"], "1");
    assert_eq!(instance(&rc, "V2")["symbol"], "analog_basic:vac");
    assert_eq!(instance(&rc, "V2")["params"]["ac_mag"], "1");
    assert_eq!(instance(&rc, "R1")["params"]["r"], "1k");
    assert_eq!(instance(&rc, "C1")["params"]["c"], "1u");
    assert_eq!(rc["params"]["Rval"], "1k");
    assert_eq!(rc["params"]["Cval"], "1u");
    assert_eq!(rc["params"]["fc"], "1/(6.283185307179586*Rval*Cval)");
    assert_eq!(analysis(&rc, "dc1")["kind"], "op");
    let ac = &analysis(&rc, "ac1")["config"];
    assert_eq!(ac["sweep"], "dec");
    assert_eq!(ac["points_per_decade"], 20);
    assert_eq!(ac["f_start"], "1");
    assert_eq!(ac["f_stop"], "100k");
    let tr = &analysis(&rc, "tr1")["config"];
    assert_eq!(tr["t_step"], "1e-6");
    assert_eq!(tr["t_stop"], "5m");
    assert_eq!(tr["uic"], true, "initialDC=no maps to uic");
    let erc = ok(&["erc", s(&rc_path), "--strict"]);
    assert_eq!(erc["error_count"], 0, "{erc:#}");
    // Exact connectivity: V1(+mid, -gnd), V2(+in, -mid), R1(in,out), C1(out,gnd).
    let net = ok(&["netlist", s(&rc_path), "--dialect", "ngspice"]);
    let nodes = two_terminal_nodes(net["netlist"].as_str().expect("netlist"));
    assert_eq!(nodes.len(), 4, "{nodes:?}");
    assert_eq!(pair(&nodes["R1"]), sorted("in", "out"));
    assert_eq!(pair(&nodes["C1"]), sorted("out", "0"));
    assert_eq!(nodes["V2"][0], "in");
    assert_eq!(nodes["V1"][1], "0");
    assert_eq!(nodes["V2"][1], nodes["V1"][0], "series source stack");
    assert!(!["in", "out", "0"].contains(&nodes["V1"][0].as_str()));

    // RLC divider: .DC + linear .AC + Eqn; three grounds; T-free wiring with a 3-way node.
    let rlc_path = tmp.path().join("rlc.rschem");
    let p = ok(&[
        "import",
        "--from",
        "qucs",
        s(&fixture("qucs_compat", "rlc_divider.sch")),
        "--out",
        s(&rlc_path),
    ]);
    assert_eq!(p["instances"], 9, "{p:#}");
    assert_eq!(p["analyses"], 2);
    assert_eq!(p["params"], 2);
    let rlc = read_json(&rlc_path);
    assert_eq!(rlc["params"]["Rdiv"], "1k");
    assert_eq!(rlc["params"]["f0"], "1/(2*pi*sqrt(10m*100n))");
    assert_eq!(instance(&rlc, "L1")["params"]["l"], "10m");
    assert_eq!(instance(&rlc, "C1")["params"]["c"], "100n");
    assert_eq!(analysis(&rlc, "dc1")["kind"], "op");
    let ac = &analysis(&rlc, "ac1")["config"];
    assert_eq!(ac["sweep"], "lin");
    assert_eq!(ac["points"], 10);
    assert_eq!(ac["f_start"], "1k");
    assert_eq!(ac["f_stop"], "10k");
    let erc = ok(&["erc", s(&rlc_path), "--strict"]);
    assert_eq!(erc["error_count"], 0, "{erc:#}");
    let net = ok(&["netlist", s(&rlc_path), "--dialect", "ngspice"]);
    let nodes = two_terminal_nodes(net["netlist"].as_str().expect("netlist"));
    assert_eq!(nodes.len(), 6, "{nodes:?}");
    assert_eq!(pair(&nodes["R1"]), sorted("in", "out"));
    assert_eq!(pair(&nodes["R2"]), sorted("out", "0"));
    assert_eq!(pair(&nodes["L1"]), sorted("out", "lc"));
    assert_eq!(pair(&nodes["C1"]), sorted("lc", "0"));
    assert_eq!(nodes["V2"][0], "in");
    assert_eq!(nodes["V2"][1], nodes["V1"][0]);
    assert_eq!(nodes["V1"][1], "0");

    // Unknown component types are skipped with a coded warning, never silently.
    let odd = tmp.path().join("odd.sch");
    std::fs::write(
        &odd,
        "<Qucs Schematic 26.1.1>\n<Components>\n  <R R1 1 100 100 -26 15 0 0 \"1 kOhm\" 1>\n  \
         <Sub SUB1 1 200 100 0 0 0 0 \"amp.sch\" 0>\n  <GND * 1 70 100 0 0 0 0>\n  \
         <GND * 1 130 100 0 0 0 0>\n</Components>\n<Wires>\n</Wires>\n",
    )
    .expect("write");
    let p = ok(&[
        "import",
        "--from",
        "qucs",
        s(&odd),
        "--out",
        s(&tmp.path().join("odd.rschem")),
    ]);
    assert!(
        diag_codes(&p)
            .iter()
            .any(|c| c == "RSCHEM_QUCS_UNKNOWN_COMPONENT"),
        "{p:#}"
    );
    assert_eq!(p["instances"], 3, "{p:#}");
    // A non-Qucs document is rejected with exit 2.
    let (code, env) = rustschem(&[
        "import",
        "--from",
        "qucs",
        s(&fixture("xschem_compat", "rc_lowpass.sch")),
        "--out",
        s(&tmp.path().join("bad.rschem")),
    ]);
    assert_eq!(code, 2, "{env:#}");
}

// =============================================================================================
// 3. ngspice black-box cross-verification
// =============================================================================================

const R: f64 = 1.0e3;
const C: f64 = 1.0e-6;
const TOL: f64 = 1.0e-6;

const REFERENCE_DECK: &str = "\
* hand-written reference: RC low-pass, R = 1k, C = 1u, fc = 159.155 Hz, tau = 1 ms
VREF in 0 DC 1 AC 1
RREF in out 1k
CREF out 0 1u
.op
.ac dec 20 1 100k
.tran 1u 5m uic
.end
";

fn ngspice_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("NGSPICE") {
        return Some(PathBuf::from(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("ngspice"))
        .find(|p| p.is_file())
}

/// Measurement harness appended to a deck: run the deck's own analyses, then probe OP, the
/// deck's `.ac dec 20` sweep at exactly 1 kHz / 10 kHz, an exact AC point at fc, and the
/// linearized `.tran ... uic` step response at 1, 2 and 5 time constants.
fn control_block(fc: f64) -> String {
    format!(
        "\
.control
set numdgt=15
run
setplot tran1
linearize v(out)
echo RSMARK tran
print time[1000] v(out)[1000] time[2000] v(out)[2000] time[5000] v(out)[5000]
setplot ac1
echo RSMARK acdec
print frequency[60] vm(out)[60] vp(out)[60] frequency[80] vm(out)[80] vp(out)[80]
op
echo RSMARK op
print v(out) v(in)
ac lin 1 {fc:.17e} {fc:.17e}
echo RSMARK acfc
print frequency[0] vm(out)[0] vp(out)[0]
quit
.endc
.end
"
    )
}

type Probes = BTreeMap<String, f64>;

/// Run `ngspice -b` on `netlist` (whose `.end` is replaced by the measurement harness).
fn run_ngspice(bin: &Path, dir: &Path, tag: &str, netlist: &str, fc: f64) -> Probes {
    let body: String = netlist
        .lines()
        .filter(|l| !l.trim().eq_ignore_ascii_case(".end"))
        .map(|l| format!("{l}\n"))
        .collect();
    let deck = dir.join(format!("{tag}.cir"));
    std::fs::write(&deck, format!("{body}{}", control_block(fc))).expect("write deck");
    let out = Command::new(bin)
        .arg("-b")
        .arg(&deck)
        .current_dir(dir)
        .output()
        .expect("spawn ngspice");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "ngspice failed on {tag}:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut probes = Probes::new();
    let mut section = String::new();
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(sec) = line.strip_prefix("RSMARK ") {
            section = sec.trim().to_owned();
            continue;
        }
        let Some((name, value)) = line.split_once(" = ") else {
            continue;
        };
        let value = value.split(',').next().unwrap_or("").trim();
        if let (false, Ok(v)) = (section.is_empty(), value.parse::<f64>()) {
            probes.insert(format!("{section}:{}", name.trim()), v);
        }
    }
    for key in [
        "op:v(out)",
        "acdec:vm(out)[60]",
        "acdec:vp(out)[80]",
        "tran:v(out)[5000]",
        "acfc:vm(out)[0]",
    ] {
        assert!(
            probes.contains_key(key),
            "{tag}: probe {key} missing; ngspice stdout:\n{stdout}"
        );
    }
    probes
}

fn rel(sim: f64, reference: f64) -> f64 {
    (sim - reference).abs() / reference.abs().max(f64::MIN_POSITIVE)
}

/// Compare every probe against the analytical RC response; returns the worst relative error.
fn check_analytic(tag: &str, p: &Probes, report: &mut Vec<String>) -> f64 {
    let fc = 1.0 / (2.0 * PI * R * C);
    let tau = R * C;
    let mut worst = 0.0f64;
    let mut check = |what: String, sim: f64, exact: f64| {
        let e = rel(sim, exact);
        report.push(format!(
            "{tag:<10} {what:<22} sim={sim:+.15e} exact={exact:+.15e} rel_err={e:.3e}"
        ));
        assert!(e <= TOL, "{tag}: {what} rel err {e:.3e} > {TOL:e}");
        worst = worst.max(e);
    };
    check("OP v(out)".into(), p["op:v(out)"], 1.0);
    for (sec, idx) in [("acdec", 60), ("acdec", 80), ("acfc", 0)] {
        let f = p[&format!("{sec}:frequency[{idx}]")];
        let x = f / fc;
        check(
            format!("AC |H| @ {f:.4} Hz"),
            p[&format!("{sec}:vm(out)[{idx}]")],
            1.0 / (1.0 + x * x).sqrt(),
        );
        check(
            format!("AC arg H @ {f:.4} Hz"),
            p[&format!("{sec}:vp(out)[{idx}]")],
            -x.atan(),
        );
    }
    for idx in [1000, 2000, 5000] {
        let t = p[&format!("tran:time[{idx}]")];
        check(
            format!("TRAN v(out) @ {:.3} ms", t * 1e3),
            p[&format!("tran:v(out)[{idx}]")],
            1.0 - (-t / tau).exp(),
        );
    }
    worst
}

#[test]
fn ngspice_blackbox_cross_verification() {
    let Some(bin) = ngspice_binary() else {
        assert!(
            std::env::var("RUSTSCHEM_ALLOW_MISSING_NGSPICE").as_deref() == Ok("1"),
            "ngspice not found on PATH (or $NGSPICE); set RUSTSCHEM_ALLOW_MISSING_NGSPICE=1 to skip explicitly"
        );
        eprintln!("SKIPPED: ngspice not found and RUSTSCHEM_ALLOW_MISSING_NGSPICE=1");
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let fc = 1.0 / (2.0 * PI * R * C);
    let mut report = Vec::new();

    let reference = run_ngspice(&bin, tmp.path(), "reference", REFERENCE_DECK, fc);
    let worst_ref = check_analytic("reference", &reference, &mut report);

    let mut worst = BTreeMap::new();
    for (from, dir) in [("xschem", "xschem_compat"), ("qucs", "qucs_compat")] {
        let sheet = tmp.path().join(format!("{from}_rc.rschem"));
        ok(&[
            "import",
            "--from",
            from,
            s(&fixture(dir, "rc_lowpass.sch")),
            "--out",
            s(&sheet),
        ]);
        let cir = tmp.path().join(format!("{from}_rc.cir"));
        let net = ok(&[
            "netlist",
            s(&sheet),
            "--dialect",
            "ngspice",
            "--out",
            s(&cir),
        ]);
        assert_eq!(net["dialect"], "ngspice");
        assert_eq!(net["output_path"], s(&cir));
        assert!(net["sha256"].as_str().unwrap_or("").len() >= 64, "{net:#}");
        let text = std::fs::read_to_string(&cir).expect("read netlist");
        for card in [".op", ".ac dec 20 1 100k", "uic"] {
            assert!(text.contains(card), "{from}: missing `{card}`:\n{text}");
        }
        let probes = run_ngspice(&bin, tmp.path(), from, &text, fc);
        let worst_analytic = check_analytic(from, &probes, &mut report);
        // Generated deck vs. hand-written reference deck, probe by probe.
        let mut worst_vs_ref = 0.0f64;
        for (key, r) in &reference {
            let v = probes
                .get(key)
                .unwrap_or_else(|| panic!("{from}: probe {key} missing"));
            let e = rel(*v, *r);
            assert!(
                e <= TOL,
                "{from}: {key} = {v:e} vs reference {r:e} (rel {e:.3e})"
            );
            worst_vs_ref = worst_vs_ref.max(e);
        }
        worst.insert(from, (worst_analytic, worst_vs_ref));
    }
    for line in &report {
        eprintln!("{line}");
    }
    eprintln!("reference deck worst analytic rel_err = {worst_ref:.3e}");
    for (from, (a, r)) in &worst {
        eprintln!("{from:<10} worst analytic rel_err = {a:.3e}, worst vs reference = {r:.3e}");
    }
}

// =============================================================================================
// 4. export (xschem / svg / pdf / png / cdl / ngspice) and SPICE import with auto-layout
// =============================================================================================

#[test]
fn cli_export_and_spice_import_auto_layout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sheet = tmp.path().join("diff_amp_ihp.rschem");
    ok(&[
        "import",
        "--from",
        "xschem",
        s(&fixture("xschem_compat", "diff_amp_ihp.sch")),
        "--out",
        s(&sheet),
    ]);

    let check = |to: &str, ext: &str, magic: &[u8]| -> Value {
        let out = tmp.path().join(format!("export_{to}.{ext}"));
        let p = ok(&["export", s(&sheet), "--to", to, "--out", s(&out)]);
        assert_eq!(p["to"], to);
        let bytes = std::fs::read(&out).expect("read export");
        assert_eq!(p["bytes"], bytes.len() as u64);
        assert!(
            bytes.windows(magic.len()).any(|w| w == magic),
            "{to}: `{}` not found",
            String::from_utf8_lossy(magic)
        );
        p
    };
    check(
        "xschem",
        "sch",
        b"v {xschem version=3.4.5 file_version=1.3}",
    );
    let svg = check("svg", "svg", b"<svg");
    assert_eq!(svg["theme"], "paper-light");
    check("pdf", "pdf", b"%PDF-");
    check("png", "png", b"\x89PNG");
    let cdl = check("cdl", "cdl", b".SUBCKT");
    assert!(cdl["sha256"].as_str().unwrap_or("").len() >= 64, "{cdl:#}");
    let cdl_text = std::fs::read_to_string(tmp.path().join("export_cdl.cdl")).expect("cdl");
    assert!(cdl_text.contains("sg13_lv_nmos"), "{cdl_text}");
    let ng = check("ngspice", "cir", b"sg13_lv_pmos");
    // `export --to ngspice` and `netlist --dialect ngspice` agree byte-for-byte.
    let net = ok(&["netlist", s(&sheet), "--dialect", "ngspice"]);
    assert_eq!(ng["sha256"], net["sha256"]);
    assert_eq!(ng["device_count"], net["device_count"]);
    // A figure extension must match `--to` (exit 2).
    let (code, env) = rustschem(&[
        "export",
        s(&sheet),
        "--to",
        "svg",
        "--out",
        s(&tmp.path().join("wrong.pdf")),
    ]);
    assert_eq!(code, 2, "{env:#}");
    assert_eq!(diag_code(&env), "RSCHEM_INVALID_OP");

    // SPICE import of a coordinate-free deck with Razavi auto-layout + A* routing.
    let deck = tmp.path().join("rc_deck.cir");
    std::fs::write(
        &deck,
        "* rc low-pass deck\n.param VIN=1\nV1 in 0 DC VIN AC 1\nR1 in out 1k\nC1 out 0 1u\n\
         .op\n.ac dec 20 1 100k\n.tran 1u 5m uic\n.end\n",
    )
    .expect("write deck");
    let placed = tmp.path().join("placed.rschem");
    let p = ok(&[
        "import",
        "--from",
        "spice",
        s(&deck),
        "--out",
        s(&placed),
        "--auto-layout",
    ]);
    assert_eq!(p["instances"], 3, "{p:#}");
    assert_eq!(p["analyses"], 3);
    assert_eq!(p["auto_layout"]["placed_instances"], 3, "{p:#}");
    assert!(p["wires"].as_u64().unwrap_or(0) > 0, "{p:#}");
    let erc = ok(&["erc", s(&placed), "--strict"]);
    assert_eq!(erc["error_count"], 0, "{erc:#}");
    // Auto-layout preserves the imported connectivity exactly.
    let raw = tmp.path().join("raw.rschem");
    ok(&["import", "--from", "spice", s(&deck), "--out", s(&raw)]);
    let (code, env) = rustschem(&["diff", s(&raw), s(&placed)]);
    assert_eq!(code, 0, "auto-layout changed connectivity: {env:#}");
    let net = ok(&["netlist", s(&placed), "--dialect", "ngspice"]);
    let nodes = two_terminal_nodes(net["netlist"].as_str().expect("netlist"));
    assert_eq!(pair(&nodes["R1"]), sorted("in", "out"));
    assert_eq!(pair(&nodes["C1"]), sorted("out", "0"));
    assert_eq!(nodes["V1"], ["in".to_owned(), "0".to_owned()]);
    // Placed sheet exports to xschem and survives the round trip.
    let sch = tmp.path().join("placed.sch");
    ok(&["export", s(&placed), "--to", "xschem", "--out", s(&sch)]);
    let back = tmp.path().join("placed_back.rschem");
    ok(&["import", "--from", "xschem", s(&sch), "--out", s(&back)]);
    let (code, env) = rustschem(&["diff", s(&placed), s(&back)]);
    assert_eq!(code, 0, "{env:#}");
    // Refuses to overwrite without --force.
    let (code, env) = rustschem(&[
        "import",
        "--from",
        "spice",
        s(&deck),
        "--out",
        s(&placed),
        "--auto-layout",
    ]);
    assert_eq!(code, 2, "{env:#}");
}
