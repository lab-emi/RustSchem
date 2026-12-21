// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Analytic clean-room synthesis routines for lumped and distributed matching topologies
//! (derived directly from Pozar *Microwave Engineering* and Gonzalez *Microwave Transistor
//! Amplifiers*).

use std::f64::consts::{PI, TAU};

use num_complex::Complex64;

use crate::{
    C0, MatchCandidate, MatchElementKind, MatchRequest, MatchTopologyKind, score_candidate,
};

const EPS_REACT: f64 = 1.0e-9;

fn push_series_x(out: &mut Vec<MatchElementKind>, x_ohm: f64, w: f64) {
    if !x_ohm.is_finite() || x_ohm.abs() < EPS_REACT {
        return;
    }
    if x_ohm > 0.0 {
        out.push(MatchElementKind::SeriesInd { l_h: x_ohm / w });
    } else {
        out.push(MatchElementKind::SeriesCap {
            c_f: -1.0 / (w * x_ohm),
        });
    }
}

fn push_shunt_b(out: &mut Vec<MatchElementKind>, b_siemens: f64, w: f64) {
    if !b_siemens.is_finite() || b_siemens.abs() < 1.0e-12 {
        return;
    }
    if b_siemens > 0.0 {
        out.push(MatchElementKind::ShuntCap { c_f: b_siemens / w });
    } else {
        out.push(MatchElementKind::ShuntInd {
            l_h: -1.0 / (w * b_siemens),
        });
    }
}

fn wrap_phase_pi(theta: f64) -> f64 {
    let mut t = theta.rem_euclid(PI);
    if t < 1.0e-4 {
        t += PI;
    }
    t
}

/// Returns `(b_shunt, x_series)` pairs matching `zs` (left) to `zl` (right) with shunt at source
/// and series at load: `1 / (1 / (zl + j x_ser) + j b_shunt) == zs*`.
fn solve_shunt_series(zs: Complex64, zl: Complex64) -> Vec<(f64, f64)> {
    let ys_conj = Complex64::new(1.0, 0.0) / zs.conj();
    let gs = ys_conj.re;
    let bs = ys_conj.im;
    let disc = zl.re / gs - zl.re * zl.re;
    if disc < -1.0e-12 {
        return Vec::new();
    }
    let root = disc.max(0.0).sqrt();
    let signs: &[f64] = if root < 1.0e-12 {
        &[0.0]
    } else {
        &[root, -root]
    };
    signs
        .iter()
        .map(|&u| {
            let x_ser = u - zl.im;
            let b_shunt = bs + u * gs / zl.re;
            (b_shunt, x_ser)
        })
        .collect()
}

/// Returns `(x_series, b_shunt)` pairs matching `zs` (left) to `zl` (right) with series at source
/// and shunt at load: `j x_ser + 1 / (1 / zl + j b_shunt) == zs*`.
fn solve_series_shunt(zs: Complex64, zl: Complex64) -> Vec<(f64, f64)> {
    let yl = Complex64::new(1.0, 0.0) / zl;
    let gl = yl.re;
    let bl = yl.im;
    let disc = gl / zs.re - gl * gl;
    if disc < -1.0e-12 {
        return Vec::new();
    }
    let root = disc.max(0.0).sqrt();
    let signs: &[f64] = if root < 1.0e-12 {
        &[0.0]
    } else {
        &[root, -root]
    };
    signs
        .iter()
        .map(|&v| {
            let b_shunt = v - bl;
            let x_ser = -zs.im + v * zs.re / gl;
            (x_ser, b_shunt)
        })
        .collect()
}

fn kind_tag(e: &MatchElementKind) -> &'static str {
    match e {
        MatchElementKind::SeriesInd { .. } => "serL",
        MatchElementKind::ShuntInd { .. } => "shL",
        MatchElementKind::SeriesCap { .. } => "serC",
        MatchElementKind::ShuntCap { .. } => "shC",
        _ => "x",
    }
}

/// Synthesizes all valid L-section matches (covers all 8 lumped Smith-chart regions).
pub(crate) fn synth_l_sections(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
) -> Vec<MatchCandidate> {
    let w = TAU * req.f0_hz;
    let mut out = Vec::new();
    for (idx, (b, x)) in solve_shunt_series(zs, zl).into_iter().enumerate() {
        let mut elems = Vec::new();
        push_shunt_b(&mut elems, b, w);
        push_series_x(&mut elems, x, w);
        if elems.is_empty() {
            // Already conjugate matched: emit a minimal thru line.
            elems.push(MatchElementKind::SeriesTline {
                z0_ohm: zs.re.max(1.0),
                len_m: 1.0e-6,
                eps_eff: req.tl_eps_eff,
            });
        }
        let label = format!(
            "l_shunt_series_{}_{idx}",
            elems.iter().map(kind_tag).collect::<Vec<_>>().join("_")
        );
        if let Some(c) = score_candidate(MatchTopologyKind::LSection, label, elems, req, false) {
            out.push(c);
        }
    }
    for (idx, (x, b)) in solve_series_shunt(zs, zl).into_iter().enumerate() {
        let mut elems = Vec::new();
        push_series_x(&mut elems, x, w);
        push_shunt_b(&mut elems, b, w);
        if elems.is_empty() {
            continue;
        }
        let label = format!(
            "l_series_shunt_{}_{idx}",
            elems.iter().map(kind_tag).collect::<Vec<_>>().join("_")
        );
        if let Some(c) = score_candidate(MatchTopologyKind::LSection, label, elems, req, false) {
            out.push(c);
        }
    }
    out
}

/// Synthesizes 3-element Pi networks (`shunt - series - shunt`) via virtual resistance `R_v`.
pub(crate) fn synth_pi(zs: Complex64, zl: Complex64, req: &MatchRequest) -> Vec<MatchCandidate> {
    let w = TAU * req.f0_hz;
    let rs_p = zs.norm_sqr() / zs.re;
    let rl_p = zl.norm_sqr() / zl.re;
    let r_max = rs_p.max(rl_p);
    let r_min = rs_p.min(rl_p);
    let q_min = (r_max / r_min - 1.0).max(0.0).sqrt();
    let q = req.q_target.unwrap_or_else(|| (q_min + 1.0).max(2.0));
    if q <= q_min + 1.0e-3 {
        return Vec::new();
    }
    let rv = Complex64::new(r_max / (q * q + 1.0), 0.0);
    let left = solve_shunt_series(zs, rv);
    let right = solve_series_shunt(rv, zl);
    let mut out = Vec::new();
    for (li, &(b1, x1)) in left.iter().enumerate() {
        for (ri, &(x2, b2)) in right.iter().enumerate() {
            let mut elems = Vec::new();
            push_shunt_b(&mut elems, b1, w);
            push_series_x(&mut elems, x1 + x2, w);
            push_shunt_b(&mut elems, b2, w);
            let label = format!(
                "pi_{}_{li}{ri}",
                elems.iter().map(kind_tag).collect::<Vec<_>>().join("_")
            );
            if let Some(c) = score_candidate(MatchTopologyKind::Pi, label, elems, req, false) {
                out.push(c);
            }
        }
    }
    out
}

/// Synthesizes 3-element Tee networks (`series - shunt - series`) via virtual resistance `R_v`.
pub(crate) fn synth_tee(zs: Complex64, zl: Complex64, req: &MatchRequest) -> Vec<MatchCandidate> {
    let w = TAU * req.f0_hz;
    let r_max = zs.re.max(zl.re);
    let r_min = zs.re.min(zl.re);
    let q_min = (r_max / r_min - 1.0).max(0.0).sqrt();
    let q = req.q_target.unwrap_or_else(|| (q_min + 1.0).max(2.0));
    if q <= q_min + 1.0e-3 {
        return Vec::new();
    }
    let rv = Complex64::new(r_min * (q * q + 1.0), 0.0);
    let left = solve_series_shunt(zs, rv);
    let right = solve_shunt_series(rv, zl);
    let mut out = Vec::new();
    for (li, &(x1, b1)) in left.iter().enumerate() {
        for (ri, &(b2, x2)) in right.iter().enumerate() {
            let mut elems = Vec::new();
            push_series_x(&mut elems, x1, w);
            push_shunt_b(&mut elems, b1 + b2, w);
            push_series_x(&mut elems, x2, w);
            let label = format!(
                "tee_{}_{li}{ri}",
                elems.iter().map(kind_tag).collect::<Vec<_>>().join("_")
            );
            if let Some(c) = score_candidate(MatchTopologyKind::Tee, label, elems, req, false) {
                out.push(c);
            }
        }
    }
    out
}

fn stub_for_susceptance(
    b_stub: f64,
    z0: f64,
    beta: f64,
    eps_eff: f64,
    open: bool,
) -> MatchElementKind {
    let theta = if open {
        wrap_phase_pi((b_stub * z0).atan())
    } else if b_stub.abs() < 1.0e-12 {
        0.5 * PI
    } else {
        wrap_phase_pi((-1.0 / (b_stub * z0)).atan())
    };
    let len_m = theta / beta;
    if open {
        MatchElementKind::ShuntOpenStub {
            z0_ohm: z0,
            len_m,
            eps_eff,
        }
    } else {
        MatchElementKind::ShuntShortStub {
            z0_ohm: z0,
            len_m,
            eps_eff,
        }
    }
}

/// Synthesizes single-stub shunt tuners (open & short stub, both roots, both `stub_at_src`
/// and `stub_at_load` orientations, Pozar §5.2).
pub(crate) fn synth_single_stub(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
) -> Vec<MatchCandidate> {
    let mut out = synth_single_stub_oriented(zs, zl, req, false);
    out.extend(synth_single_stub_oriented(zl, zs, req, true));
    out
}

fn synth_single_stub_oriented(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
    reversed: bool,
) -> Vec<MatchCandidate> {
    let z0 = req.tl_z0_ohm;
    let eps = req.tl_eps_eff;
    let beta = TAU * req.f0_hz * eps.sqrt() / C0;
    let ys_conj = Complex64::new(1.0, 0.0) / zs.conj();
    let gs = ys_conj.re;
    let bs = ys_conj.im;
    let rl = zl.re;
    let xl = zl.im;

    // Re(Y(d)) = R_L (1 + t^2) / (R_L^2 + (X_L + Z_0 t)^2) = G_s, where t = tan(beta d).
    let a = rl - gs * z0 * z0;
    let b = -2.0 * gs * xl * z0;
    let c = rl - gs * (rl * rl + xl * xl);
    let mut roots = Vec::new();
    if a.abs() < 1.0e-14 {
        if b.abs() > 1.0e-14 {
            roots.push(-c / b);
        }
    } else {
        let disc = b * b - 4.0 * a * c;
        if disc >= -1.0e-12 {
            let sd = disc.max(0.0).sqrt();
            roots.push((-b + sd) / (2.0 * a));
            if sd > 1.0e-12 {
                roots.push((-b - sd) / (2.0 * a));
            }
        }
    }

    let mut out = Vec::new();
    let j = Complex64::new(0.0, 1.0);
    let side = if reversed { "load" } else { "src" };
    for (ri, &t) in roots.iter().enumerate() {
        let theta_d = wrap_phase_pi(t.atan());
        let d_m = theta_d / beta;
        let yd =
            (Complex64::new(z0, 0.0) + j * zl * t) / (z0 * (zl + j * Complex64::new(z0 * t, 0.0)));
        let b_stub = bs - yd.im;
        for open in [true, false] {
            let mut elems = vec![
                stub_for_susceptance(b_stub, z0, beta, eps, open),
                MatchElementKind::SeriesTline {
                    z0_ohm: z0,
                    len_m: d_m,
                    eps_eff: eps,
                },
            ];
            if reversed {
                elems.reverse();
            }
            let label = format!(
                "single_stub_{side}_{}_r{ri}",
                if open { "open" } else { "short" }
            );
            if let Some(cand) =
                score_candidate(MatchTopologyKind::TlineSingleStub, label, elems, req, false)
            {
                out.push(cand);
            }
        }
    }
    out
}

/// Synthesizes double-stub shunt tuners at `d = λ/8` and `3λ/8` spacing (Pozar §5.3).
pub(crate) fn synth_double_stub(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
) -> Vec<MatchCandidate> {
    let z0 = req.tl_z0_ohm;
    let y0 = 1.0 / z0;
    let eps = req.tl_eps_eff;
    let beta = TAU * req.f0_hz * eps.sqrt() / C0;
    let ys_conj = Complex64::new(1.0, 0.0) / zs.conj();
    let gs = ys_conj.re;
    let bs = ys_conj.im;
    let yl = Complex64::new(1.0, 0.0) / zl;
    let gl = yl.re;
    let bl = yl.im;

    let mut out = Vec::new();
    let j = Complex64::new(0.0, 1.0);
    for (tag, theta_d) in [("lam8", 0.25 * PI), ("3lam8", 0.75 * PI)] {
        let t = theta_d.tan();
        let d_m = theta_d / beta;
        // Let Y_1 = gl + j u (u = bl + b1). Through lossless line d:
        // Re(Y_2) = y0^2 gl (1 + t^2) / ((y0 - u t)^2 + (gl t)^2) = gs.
        let rhs = y0 * y0 * gl * (1.0 + t * t) / gs - gl * gl * t * t;
        if rhs < -1.0e-12 {
            continue;
        }
        let sr = rhs.max(0.0).sqrt();
        for (si, &s) in [1.0, -1.0].iter().enumerate() {
            let u = (y0 - s * sr) / t;
            let b1 = u - bl;
            let y1 = Complex64::new(gl, u);
            let y2 = y0 * (y1 + j * y0 * t) / (Complex64::new(y0, 0.0) + j * y1 * t);
            let b2 = bs - y2.im;
            for open in [true, false] {
                let elems = vec![
                    stub_for_susceptance(b2, z0, beta, eps, open),
                    MatchElementKind::SeriesTline {
                        z0_ohm: z0,
                        len_m: d_m,
                        eps_eff: eps,
                    },
                    stub_for_susceptance(b1, z0, beta, eps, open),
                ];
                let label = format!(
                    "double_stub_{tag}_{}_r{si}",
                    if open { "open" } else { "short" }
                );
                if let Some(cand) =
                    score_candidate(MatchTopologyKind::TlineDoubleStub, label, elems, req, false)
                {
                    out.push(cand);
                }
            }
        }
    }
    out
}

/// Synthesizes a quarter-wave transformer with series reactance cancellation on both sides.
pub(crate) fn synth_quarter_wave(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
) -> Vec<MatchCandidate> {
    let w = TAU * req.f0_hz;
    let eps = req.tl_eps_eff;
    let beta = w * eps.sqrt() / C0;
    let zq = (zs.re * zl.re).sqrt();
    let len_qw = (0.5 * PI) / beta;
    let mut elems = Vec::new();
    push_series_x(&mut elems, -zs.im, w);
    elems.push(MatchElementKind::SeriesTline {
        z0_ohm: zq,
        len_m: len_qw,
        eps_eff: eps,
    });
    push_series_x(&mut elems, -zl.im, w);
    let mut out = Vec::new();
    if let Some(c) = score_candidate(
        MatchTopologyKind::QuarterWave,
        "quarter_wave_series_x",
        elems,
        req,
        false,
    ) {
        out.push(c);
    }
    // Also shunt-susceptance cancellation variant.
    let ys_conj = Complex64::new(1.0, 0.0) / zs.conj();
    let yl = Complex64::new(1.0, 0.0) / zl;
    let rs_p = 1.0 / ys_conj.re;
    let rl_p = 1.0 / yl.re;
    let zq_p = (rs_p * rl_p).sqrt();
    let mut elems_p = Vec::new();
    push_shunt_b(&mut elems_p, ys_conj.im, w);
    elems_p.push(MatchElementKind::SeriesTline {
        z0_ohm: zq_p,
        len_m: len_qw,
        eps_eff: eps,
    });
    push_shunt_b(&mut elems_p, -yl.im, w);
    if let Some(c) = score_candidate(
        MatchTopologyKind::QuarterWave,
        "quarter_wave_shunt_b",
        elems_p,
        req,
        false,
    ) {
        out.push(c);
    }
    out
}

/// Synthesizes an ideal/coupled transformer (or balun) with shunt-susceptance & series-reactance
/// resonance tuning.
pub(crate) fn synth_transformer(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
    balun: bool,
) -> Vec<MatchCandidate> {
    let w = TAU * req.f0_hz;
    let topo = if balun {
        MatchTopologyKind::TransformerBalun
    } else {
        MatchTopologyKind::TransformerLCap
    };
    let pfx = if balun { "balun" } else { "xfmr" };
    let mut out = Vec::new();

    // 1. Ideal 1:n transformer with series reactance cancellation.
    let n_ser = (zl.re / zs.re).sqrt();
    let mut e_ser = Vec::new();
    push_series_x(&mut e_ser, -zs.im, w);
    e_ser.push(MatchElementKind::Transformer {
        turns_ratio: n_ser,
        k: 1.0,
        balun,
        l_pri_h: None,
    });
    push_series_x(&mut e_ser, -zl.im, w);
    if let Some(c) = score_candidate(topo, format!("{pfx}_ideal_series_tune"), e_ser, req, false) {
        out.push(c);
    }

    // 2. Shunt-resonated finite-k coupled transformer (when `xfmr_k < 1` and `k >= 0.4`).
    let k = req.xfmr_k.clamp(0.4, 1.0);
    if k < 0.999_999 {
        let ys_conj = Complex64::new(1.0, 0.0) / zs.conj();
        let yl = Complex64::new(1.0, 0.0) / zl;
        let rs_p = 1.0 / ys_conj.re;
        let rl_p = 1.0 / yl.re;
        let n_par = (rl_p / rs_p).sqrt();
        // Pick primary inductance so w*Lp ~ 3 * rs_p (reasonable on-chip reactance), then
        // compensate transformer magnetizing susceptance B_m = -1 / (w Lp (1 - k^2)) in shunt.
        let lp = (3.0 * rs_p / w).clamp(50.0e-12, 20.0e-9);
        let ls = lp * n_par * n_par;
        let b_p = ys_conj.im + 1.0 / (w * lp * (1.0 - k * k + 1.0e-6));
        let b_s = -yl.im + 1.0 / (w * ls * (1.0 - k * k + 1.0e-6));
        let mut e_k = Vec::new();
        push_shunt_b(&mut e_k, b_p, w);
        e_k.push(MatchElementKind::Transformer {
            turns_ratio: n_par,
            k,
            balun,
            l_pri_h: Some(lp),
        });
        push_shunt_b(&mut e_k, b_s, w);
        if let Some(c) = score_candidate(topo, format!("{pfx}_coupled_shunt_tune"), e_k, req, false)
        {
            out.push(c);
        }
    }
    out
}

/// Synthesizes fundamental conjugate match with `2f0` and `3f0` shunt harmonic traps (both
/// distributed λ/8 + λ/12 open stubs and lumped series-LC traps), absorbing the exact trap
/// fundamental susceptance into the effective load before designing the L-section.
pub(crate) fn synth_harmonic_trap(
    zs: Complex64,
    zl: Complex64,
    req: &MatchRequest,
) -> Vec<MatchCandidate> {
    let w = TAU * req.f0_hz;
    let z0 = req.tl_z0_ohm;
    let eps = req.tl_eps_eff;
    let beta = w * eps.sqrt() / C0;
    let mut out = Vec::new();

    // Variant 1: λ/8 (shorts 2f0) + λ/12 (shorts 3f0) open stubs placed at source side.
    let len_2f0 = PI / (4.0 * beta); // theta(f0) = pi/4, theta(2f0) = pi/2
    let len_3f0 = PI / (6.0 * beta); // theta(f0) = pi/6, theta(3f0) = pi/2
    let b_stubs_f0 = ((0.25 * PI).tan() + (PI / 6.0).tan()) / z0;
    let yl_eff = Complex64::new(1.0, 0.0) / zl + Complex64::new(0.0, b_stubs_f0);
    let zl_eff = Complex64::new(1.0, 0.0) / yl_eff;
    let stub_pair = [
        MatchElementKind::ShuntOpenStub {
            z0_ohm: z0,
            len_m: len_2f0,
            eps_eff: eps,
        },
        MatchElementKind::ShuntOpenStub {
            z0_ohm: z0,
            len_m: len_3f0,
            eps_eff: eps,
        },
    ];
    for (idx, (b, x)) in solve_shunt_series(zs, zl_eff).into_iter().enumerate() {
        let mut elems = Vec::new();
        push_shunt_b(&mut elems, b, w);
        push_series_x(&mut elems, x, w);
        elems.extend(stub_pair.iter().cloned());
        if let Some(c) = score_candidate(
            MatchTopologyKind::HarmonicTrap2f03f0,
            format!("trap_stubs_shunt_series_{idx}"),
            elems,
            req,
            true,
        ) {
            out.push(c);
        }
    }
    for (idx, (x, b)) in solve_series_shunt(zs, zl_eff).into_iter().enumerate() {
        let mut elems = Vec::new();
        push_series_x(&mut elems, x, w);
        push_shunt_b(&mut elems, b, w);
        elems.extend(stub_pair.iter().cloned());
        if let Some(c) = score_candidate(
            MatchTopologyKind::HarmonicTrap2f03f0,
            format!("trap_stubs_series_shunt_{idx}"),
            elems,
            req,
            true,
        ) {
            out.push(c);
        }
    }

    // Variant 2: Lumped series-LC shunt traps tuned to 2f0 and 3f0.
    let c2 = 1.0 / (4.0 * w * z0);
    let l2 = 1.0 / ((2.0 * w) * (2.0 * w) * c2);
    let c3 = 1.0 / (6.0 * w * z0);
    let l3 = 1.0 / ((3.0 * w) * (3.0 * w) * c3);
    // At f0: X_LC = w L - 1/(w C) = (1/4 - 1)/(w C2) = -3/(4 w C2), so B = +4 w C2 / 3.
    let b_lc_f0 = (4.0 / 3.0) * w * c2 + (9.0 / 8.0) * w * c3;
    let zl_eff_lc =
        Complex64::new(1.0, 0.0) / (Complex64::new(1.0, 0.0) / zl + Complex64::new(0.0, b_lc_f0));
    let lc_pair = [
        MatchElementKind::ShuntSeriesLcTrap {
            l_h: l2,
            c_f: c2,
            f_notch_hz: 2.0 * req.f0_hz,
        },
        MatchElementKind::ShuntSeriesLcTrap {
            l_h: l3,
            c_f: c3,
            f_notch_hz: 3.0 * req.f0_hz,
        },
    ];
    for (idx, (x, b)) in solve_series_shunt(zs, zl_eff_lc).into_iter().enumerate() {
        let mut elems = Vec::new();
        push_series_x(&mut elems, x, w);
        push_shunt_b(&mut elems, b, w);
        elems.extend(lc_pair.iter().cloned());
        if let Some(c) = score_candidate(
            MatchTopologyKind::HarmonicTrap2f03f0,
            format!("trap_lc_series_shunt_{idx}"),
            elems,
            req,
            true,
        ) {
            out.push(c);
        }
    }
    for (idx, (b, x)) in solve_shunt_series(zs, zl_eff_lc).into_iter().enumerate() {
        let mut elems = Vec::new();
        push_shunt_b(&mut elems, b, w);
        push_series_x(&mut elems, x, w);
        elems.extend(lc_pair.iter().cloned());
        if let Some(c) = score_candidate(
            MatchTopologyKind::HarmonicTrap2f03f0,
            format!("trap_lc_shunt_series_{idx}"),
            elems,
            req,
            true,
        ) {
            out.push(c);
        }
    }
    out
}
