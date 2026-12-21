// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

use rustschem_rf_synth::{
    MATCH_REPORT_SCHEMA, MatchRequest, MatchTopologyKind, build_layout_edit_batch,
    build_schematic_edit_batch, gamma_to_z, load_z_from_loadpull_json, load_z_from_sp_json,
    parse_complex_ohm, synthesize,
};
use serde_json::json;

struct XorShift64(u64);
impl XorShift64 {
    fn next_f64(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        (x >> 11) as f64 / ((1u64 << 53) as f64)
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }
}

#[test]
fn hundred_random_complex_targets_lossless_and_finite_q() {
    let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
    let mut worst_lossless_db = f64::NEG_INFINITY;
    let mut worst_finite_q_db = f64::NEG_INFINITY;

    for i in 0..100 {
        let zs = [rng.range(4.0, 200.0), rng.range(-100.0, 100.0)];
        let zl = [rng.range(4.0, 200.0), rng.range(-100.0, 100.0)];
        let f0 = rng.range(1.0e9, 60.0e9);

        let mut req_ideal = MatchRequest::lossless(zs, zl, f0);
        req_ideal.topology = MatchTopologyKind::LSection;
        let rep_ideal = synthesize(&req_ideal).expect("lossless L-section always exists");
        assert_eq!(rep_ideal.schema, MATCH_REPORT_SCHEMA);
        let best_s11 = rep_ideal
            .candidates
            .iter()
            .map(|c| c.s11_db)
            .fold(f64::INFINITY, f64::min);
        worst_lossless_db = worst_lossless_db.max(best_s11);
        assert!(
            best_s11 <= -80.0,
            "case {i}: Zs={zs:?} ZL={zl:?} f0={f0} lossless L-section s11={best_s11:.2} dB"
        );

        let req_q = MatchRequest {
            z_src: zs,
            z_load: zl,
            f0_hz: f0,
            q_target: None,
            pdk: "ihp-sg13g2".into(),
            topology: MatchTopologyKind::Auto,
            q_l: 20.0,
            q_c: 80.0,
            tl_alpha_np_per_m: 12.0,
            tl_z0_ohm: 50.0,
            tl_eps_eff: 3.9,
            xfmr_k: 0.9,
        };
        let rep_q = synthesize(&req_q).expect("finite-Q auto succeeds");
        let best_q_s11 = rep_q
            .candidates
            .iter()
            .map(|c| c.s11_db)
            .fold(f64::INFINITY, f64::min);
        worst_finite_q_db = worst_finite_q_db.max(best_q_s11);
        assert!(
            best_q_s11 <= -25.0,
            "case {i}: Zs={zs:?} ZL={zl:?} f0={f0} finite-Q best s11={best_q_s11:.2} dB (top={})",
            rep_q.candidates[0].variant
        );
    }
    assert!(worst_lossless_db <= -80.0);
    assert!(worst_finite_q_db <= -25.0);
}

#[test]
fn every_topology_matches_typical_28ghz_pa_load() {
    let zs = [18.0, 12.0]; // Typical 28 GHz PA transistor Z_opt*
    let zl = [50.0, 0.0];
    let f0 = 28.0e9;

    for topo in [
        MatchTopologyKind::LSection,
        MatchTopologyKind::Pi,
        MatchTopologyKind::Tee,
        MatchTopologyKind::TlineSingleStub,
        MatchTopologyKind::QuarterWave,
        MatchTopologyKind::TransformerLCap,
        MatchTopologyKind::TransformerBalun,
        MatchTopologyKind::HarmonicTrap2f03f0,
    ] {
        let mut req = MatchRequest::lossless(zs, zl, f0);
        req.topology = topo;
        let rep = synthesize(&req).unwrap_or_else(|e| panic!("{topo:?} failed: {e}"));
        let best = &rep.candidates[0];
        assert!(
            best.s11_db <= -60.0,
            "{topo:?} best {} had s11={:.2} dB",
            best.variant,
            best.s11_db
        );
        if topo == MatchTopologyKind::HarmonicTrap2f03f0 {
            let s2 = best.s21_2f0_db.expect("2f0 reported");
            let s3 = best.s21_3f0_db.expect("3f0 reported");
            assert!(s2 <= -60.0 && s3 <= -60.0, "trap s2={s2} s3={s3}");
        }
    }

    // Double-stub works cleanly outside the forbidden circle (e.g. Zs=50, ZL=60-20j).
    let mut ds = MatchRequest::lossless([50.0, 0.0], [60.0, -20.0], f0);
    ds.topology = MatchTopologyKind::TlineDoubleStub;
    let ds_rep = synthesize(&ds).expect("double stub");
    assert!(ds_rep.candidates[0].s11_db <= -60.0);
}

#[test]
fn parses_impedances_loadpull_sp_and_emits_edit_batches() {
    assert_eq!(parse_complex_ohm("50").unwrap(), [50.0, 0.0]);
    assert_eq!(parse_complex_ohm("20 + 15j").unwrap(), [20.0, 15.0]);
    assert_eq!(parse_complex_ohm("20-j15").unwrap(), [20.0, -15.0]);
    assert_eq!(parse_complex_ohm("(12.5, -8.25)").unwrap(), [12.5, -8.25]);
    assert!(parse_complex_ohm("not_an_ohm").is_err());

    let z_from_g = gamma_to_z([0.0, 0.0], 50.0).unwrap();
    assert!((z_from_g[0] - 50.0).abs() < 1e-12);

    let sweep = json!({
        "schema": "rusteda.rf-sweep.v1",
        "axes": { "freq_hz": [28.0e9] },
        "optimum": { "gamma_opt_pae": [-0.3, 0.25] }
    });
    let (z_opt, f_opt) = load_z_from_loadpull_json(&sweep, "pae", 50.0).unwrap();
    assert_eq!(f_opt, Some(28.0e9));
    assert!(z_opt[0] > 0.0 && z_opt[0] < 50.0);

    let sp = json!({
        "frequencies_hz": [27.0e9, 28.0e9],
        "s_matrices": [
            [[0.1, 0.0], [0.0, 0.0], [0.0, 0.0], [0.1, 0.0]],
            [[-0.2, 0.1], [0.5, 0.0], [0.5, 0.0], [0.0, 0.0]]
        ]
    });
    let zin_conj = load_z_from_sp_json(&sp, 1, 28.0e9, 50.0, true).unwrap();
    let zin = load_z_from_sp_json(&sp, 1, 28.0e9, 50.0, false).unwrap();
    assert!((zin_conj[0] - zin[0]).abs() < 1e-12);
    assert!((zin_conj[1] + zin[1]).abs() < 1e-12);

    let req = MatchRequest::lossless([18.0, 12.0], [50.0, 0.0], 28.0e9);
    let rep = synthesize(&req).unwrap();
    let best = &rep.candidates[0];
    let sb = build_schematic_edit_batch(best, Some("sha256:s1"), "PA_OUT", "RF_OUT", "0");
    assert_eq!(sb["schema"], "rustschem.edit.v1");
    assert_eq!(sb["base_rev"], "sha256:s1");
    assert!(!sb["ops"].as_array().unwrap().is_empty());

    let lb = build_layout_edit_batch(best, Some("sha256:l1"), "OMN_28G");
    assert_eq!(lb["schema"], "rustlayout.edit.v1");
    assert_eq!(lb["base_rev"], "sha256:l1");
    assert!(!lb["ops"].as_array().unwrap().is_empty());
}
