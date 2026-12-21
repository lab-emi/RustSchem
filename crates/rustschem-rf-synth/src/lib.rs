// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room RF/mmWave impedance matching network synthesizer (`rustschem-rf-synth`).
//!
//! Synthesizes, evaluates (exact 2-port ABCD with finite `Q_L`, `Q_C`, and transmission-line
//! attenuation `alpha`), polishes for finite-Q match accuracy, ranks by transducer insertion
//! loss, and emits ready-to-place `rustschem.edit.v2` and `rustlayout.edit.v1` batches for:
//! - `l_section` (all 8 Smith-chart lumped L-section topologies)
//! - `pi` and `tee` (3-element Q-controlled networks)
//! - `tline_single_stub` and `tline_double_stub` (Pozar §5.2–5.3 shunt open/short stubs)
//! - `quarter_wave` (λ/4 transformer with reactance absorption)
//! - `transformer_l_cap` and `transformer_balun` (ideal/coupled transformer + resonator)
//! - `harmonic_trap_2f0_3f0` (fundamental match with `2f0` and `3f0` harmonic traps)

#![deny(unsafe_code)]

mod emit;
mod topologies;

use std::collections::BTreeMap;
use std::f64::consts::TAU;

use num_complex::Complex64;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use emit::{build_layout_edit_batch, build_schematic_edit_batch, estimate_pdk_geometry};

/// Speed of light in vacuum (m/s).
pub const C0: f64 = 299_792_458.0;

/// Schema identifier emitted by [`MatchReport`].
pub const MATCH_REPORT_SCHEMA: &str = "rustschem.match.v1";

/// Errors produced during impedance parsing or matching synthesis.
#[derive(Debug, Error)]
pub enum SynthError {
    #[error("invalid synthesis parameter: {0}")]
    InvalidInput(String),
    #[error("no feasible matching topology found: {0}")]
    NoSolution(String),
    #[error("invalid JSON input: {0}")]
    Json(String),
}

/// Requested matching topology family.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchTopologyKind {
    #[default]
    Auto,
    LSection,
    Pi,
    Tee,
    TlineSingleStub,
    TlineDoubleStub,
    QuarterWave,
    TransformerLCap,
    TransformerBalun,
    HarmonicTrap2f03f0,
}

impl MatchTopologyKind {
    /// Parses a CLI topology name (case-insensitive).
    pub fn parse(s: &str) -> Result<Self, SynthError> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "auto" | "all" => Ok(Self::Auto),
            "l" | "l_section" | "lsection" => Ok(Self::LSection),
            "pi" => Ok(Self::Pi),
            "t" | "tee" => Ok(Self::Tee),
            "single_stub" | "tline_single_stub" | "stub" => Ok(Self::TlineSingleStub),
            "double_stub" | "tline_double_stub" => Ok(Self::TlineDoubleStub),
            "qw" | "qwave" | "quarter_wave" => Ok(Self::QuarterWave),
            "xfmr" | "transformer" | "transformer_l_cap" => Ok(Self::TransformerLCap),
            "balun" | "transformer_balun" => Ok(Self::TransformerBalun),
            "trap" | "harmonic_trap" | "harmonic_trap_2f0_3f0" => Ok(Self::HarmonicTrap2f03f0),
            other => Err(SynthError::InvalidInput(format!(
                "unknown topology `{other}`"
            ))),
        }
    }
}

/// Input specification for [`synthesize`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchRequest {
    /// Source impedance `[re, im]` in ohms (`re > 0`).
    pub z_src: [f64; 2],
    /// Load impedance `[re, im]` in ohms (`re > 0`).
    pub z_load: [f64; 2],
    /// Design center frequency in Hz (`> 0`).
    pub f0_hz: f64,
    /// Optional target loaded `Q` for `pi` / `tee` networks (defaults to `max(2.0, 1.5 * Q_min)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q_target: Option<f64>,
    /// Target PDK for physical PCell geometry estimation (`ihp-sg13g2`, `sky130A`, `gf180mcuD`).
    #[serde(default = "default_pdk")]
    pub pdk: String,
    /// Topology family to synthesize (`auto` evaluates all).
    #[serde(default)]
    pub topology: MatchTopologyKind,
    /// Inductor quality factor at `f0_hz` (`<= 0` or `>= 1e9` treated as lossless).
    #[serde(default = "default_ql")]
    pub q_l: f64,
    /// Capacitor quality factor at `f0_hz` (`<= 0` or `>= 1e9` treated as lossless).
    #[serde(default = "default_qc")]
    pub q_c: f64,
    /// Transmission-line attenuation constant `alpha` at `f0_hz` in Np/m (`0.0` = lossless).
    #[serde(default = "default_alpha")]
    pub tl_alpha_np_per_m: f64,
    /// Default transmission-line characteristic impedance in ohms (`50.0`).
    #[serde(default = "default_z0")]
    pub tl_z0_ohm: f64,
    /// Effective dielectric permittivity `eps_eff` for transmission-line length conversion.
    #[serde(default = "default_eps_eff")]
    pub tl_eps_eff: f64,
    /// Coupled-transformer magnetic coupling coefficient `k` (`1.0` = ideal).
    #[serde(default = "default_k")]
    pub xfmr_k: f64,
}

fn default_pdk() -> String {
    "ihp-sg13g2".into()
}
const fn default_ql() -> f64 {
    20.0
}
const fn default_qc() -> f64 {
    80.0
}
const fn default_alpha() -> f64 {
    12.0
}
const fn default_z0() -> f64 {
    50.0
}
const fn default_eps_eff() -> f64 {
    3.9
}
const fn default_k() -> f64 {
    0.95
}

impl MatchRequest {
    /// Returns a lossless request at `f0_hz` (ideal `Q_L`, `Q_C`, zero line loss).
    #[must_use]
    pub fn lossless(z_src: [f64; 2], z_load: [f64; 2], f0_hz: f64) -> Self {
        Self {
            z_src,
            z_load,
            f0_hz,
            q_target: None,
            pdk: default_pdk(),
            topology: MatchTopologyKind::Auto,
            q_l: 0.0,
            q_c: 0.0,
            tl_alpha_np_per_m: 0.0,
            tl_z0_ohm: 50.0,
            tl_eps_eff: 3.9,
            xfmr_k: 1.0,
        }
    }
}

/// One two-port cascade element ordered from **source** toward **load**.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatchElementKind {
    SeriesInd {
        l_h: f64,
    },
    ShuntInd {
        l_h: f64,
    },
    SeriesCap {
        c_f: f64,
    },
    ShuntCap {
        c_f: f64,
    },
    SeriesTline {
        z0_ohm: f64,
        len_m: f64,
        eps_eff: f64,
    },
    ShuntOpenStub {
        z0_ohm: f64,
        len_m: f64,
        eps_eff: f64,
    },
    ShuntShortStub {
        z0_ohm: f64,
        len_m: f64,
        eps_eff: f64,
    },
    /// Shunt series-LC harmonic trap resonating at `f_notch = 1 / (2π sqrt(L C))`.
    ShuntSeriesLcTrap {
        l_h: f64,
        c_f: f64,
        f_notch_hz: f64,
    },
    /// Ideal/coupled transformer with turns ratio `n = V_load / V_src = sqrt(Z_load / Z_src)`.
    Transformer {
        turns_ratio: f64,
        k: f64,
        balun: bool,
        l_pri_h: Option<f64>,
    },
}

/// Annotated synthesized element with estimated PDK PCell parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchElement {
    pub refdes: String,
    #[serde(flatten)]
    pub kind: MatchElementKind,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pdk_estimate: BTreeMap<String, String>,
}

/// One ranked matching candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchCandidate {
    pub topology: MatchTopologyKind,
    pub variant: String,
    /// Conjugate input return loss `20 log10 |(Z_in - Z_s*) / (Z_in + Z_s)|` at `f0` (dB).
    pub s11_db: f64,
    /// Transducer insertion loss `-10 log10(P_L / P_av)` at `f0` (dB, `>= 0` for passive).
    pub il_db: f64,
    /// Continuous `-10 dB` conjugate return-loss bandwidth around `f0` (GHz).
    pub bw_10db_ghz: f64,
    /// Optional 2nd-harmonic transmission `|S21(2 f0)|` in dB (populated for harmonic traps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s21_2f0_db: Option<f64>,
    /// Optional 3rd-harmonic transmission `|S21(3 f0)|` in dB (populated for harmonic traps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s21_3f0_db: Option<f64>,
    /// Ordered from source to load.
    pub elements: Vec<MatchElement>,
}

/// Full ranked report returned by [`synthesize`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchReport {
    pub schema: String,
    pub pdk: String,
    pub f0_hz: f64,
    pub z_src: [f64; 2],
    pub z_load: [f64; 2],
    pub candidates: Vec<MatchCandidate>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Abcd {
    pub a: Complex64,
    pub b: Complex64,
    pub c: Complex64,
    pub d: Complex64,
}

impl Abcd {
    pub const IDENTITY: Self = Self {
        a: Complex64::new(1.0, 0.0),
        b: Complex64::new(0.0, 0.0),
        c: Complex64::new(0.0, 0.0),
        d: Complex64::new(1.0, 0.0),
    };

    pub fn series(z: Complex64) -> Self {
        Self {
            a: Complex64::new(1.0, 0.0),
            b: z,
            c: Complex64::new(0.0, 0.0),
            d: Complex64::new(1.0, 0.0),
        }
    }

    pub fn shunt(y: Complex64) -> Self {
        Self {
            a: Complex64::new(1.0, 0.0),
            b: Complex64::new(0.0, 0.0),
            c: y,
            d: Complex64::new(1.0, 0.0),
        }
    }

    pub fn mul(self, r: Self) -> Self {
        Self {
            a: self.a * r.a + self.b * r.c,
            b: self.a * r.b + self.b * r.d,
            c: self.c * r.a + self.d * r.c,
            d: self.c * r.b + self.d * r.d,
        }
    }
}

fn is_lossless_q(q: f64) -> bool {
    !q.is_finite() || q <= 0.0 || q >= 1.0e9
}

fn ind_impedance(l_h: f64, f_hz: f64, f0_hz: f64, q_l: f64) -> Complex64 {
    let w = TAU * f_hz;
    let x = w * l_h;
    if is_lossless_q(q_l) {
        Complex64::new(0.0, x)
    } else {
        // Skin-effect scaled series resistance anchored at `f0_hz`.
        let r0 = (TAU * f0_hz * l_h) / q_l;
        let r = r0 * (f_hz / f0_hz).max(1.0e-6).sqrt();
        Complex64::new(r, x)
    }
}

fn cap_impedance(c_f: f64, f_hz: f64, f0_hz: f64, q_c: f64) -> Complex64 {
    let w = TAU * f_hz.max(1.0);
    let x = -1.0 / (w * c_f);
    if is_lossless_q(q_c) {
        Complex64::new(0.0, x)
    } else {
        let r0 = 1.0 / (TAU * f0_hz * c_f * q_c);
        Complex64::new(r0, x)
    }
}

fn tline_gamma_l(len_m: f64, f_hz: f64, f0_hz: f64, eps_eff: f64, alpha_f0: f64) -> Complex64 {
    let beta = TAU * f_hz * eps_eff.sqrt() / C0;
    let alpha = if alpha_f0 > 0.0 && alpha_f0.is_finite() {
        alpha_f0 * (f_hz / f0_hz).max(1.0e-6).sqrt()
    } else {
        0.0
    };
    Complex64::new(alpha * len_m, beta * len_m)
}

pub(crate) fn element_abcd(elem: &MatchElementKind, f_hz: f64, req: &MatchRequest) -> Abcd {
    match *elem {
        MatchElementKind::SeriesInd { l_h } => {
            Abcd::series(ind_impedance(l_h, f_hz, req.f0_hz, req.q_l))
        }
        MatchElementKind::ShuntInd { l_h } => {
            Abcd::shunt(Complex64::new(1.0, 0.0) / ind_impedance(l_h, f_hz, req.f0_hz, req.q_l))
        }
        MatchElementKind::SeriesCap { c_f } => {
            Abcd::series(cap_impedance(c_f, f_hz, req.f0_hz, req.q_c))
        }
        MatchElementKind::ShuntCap { c_f } => {
            Abcd::shunt(Complex64::new(1.0, 0.0) / cap_impedance(c_f, f_hz, req.f0_hz, req.q_c))
        }
        MatchElementKind::SeriesTline {
            z0_ohm,
            len_m,
            eps_eff,
        } => {
            let gl = tline_gamma_l(len_m, f_hz, req.f0_hz, eps_eff, req.tl_alpha_np_per_m);
            let ch = gl.cosh();
            let sh = gl.sinh();
            Abcd {
                a: ch,
                b: sh * z0_ohm,
                c: sh / z0_ohm,
                d: ch,
            }
        }
        MatchElementKind::ShuntOpenStub {
            z0_ohm,
            len_m,
            eps_eff,
        } => {
            let gl = tline_gamma_l(len_m, f_hz, req.f0_hz, eps_eff, req.tl_alpha_np_per_m);
            Abcd::shunt(gl.tanh() / z0_ohm)
        }
        MatchElementKind::ShuntShortStub {
            z0_ohm,
            len_m,
            eps_eff,
        } => {
            let gl = tline_gamma_l(len_m, f_hz, req.f0_hz, eps_eff, req.tl_alpha_np_per_m);
            let th = gl.tanh();
            let y = if th.norm() < 1.0e-15 {
                Complex64::new(1.0e12, 0.0)
            } else {
                Complex64::new(1.0 / z0_ohm, 0.0) / th
            };
            Abcd::shunt(y)
        }
        MatchElementKind::ShuntSeriesLcTrap { l_h, c_f, .. } => {
            let z = ind_impedance(l_h, f_hz, req.f0_hz, req.q_l)
                + cap_impedance(c_f, f_hz, req.f0_hz, req.q_c);
            let y = if z.norm() < 1.0e-15 {
                Complex64::new(1.0e12, 0.0)
            } else {
                Complex64::new(1.0, 0.0) / z
            };
            Abcd::shunt(y)
        }
        MatchElementKind::Transformer {
            turns_ratio,
            k,
            l_pri_h,
            ..
        } => {
            if let Some(lp) = l_pri_h
                && k < 0.999_999
                && k > 0.0
            {
                let ls = lp * turns_ratio * turns_ratio;
                let w = TAU * f_hz;
                let m = k * (lp * ls).sqrt();
                let z11 = ind_impedance(lp, f_hz, req.f0_hz, req.q_l);
                let z22 = ind_impedance(ls, f_hz, req.f0_hz, req.q_l);
                let z12 = Complex64::new(0.0, w * m);
                let det = z11 * z22 - z12 * z12;
                Abcd {
                    a: z11 / z12,
                    b: det / z12,
                    c: Complex64::new(1.0, 0.0) / z12,
                    d: z22 / z12,
                }
            } else {
                // Ideal 1:n transformer (V2 = n V1, I1 = n I2 => V1 = (1/n) V2, I1 = n (-I2))
                Abcd {
                    a: Complex64::new(1.0 / turns_ratio, 0.0),
                    b: Complex64::new(0.0, 0.0),
                    c: Complex64::new(0.0, 0.0),
                    d: Complex64::new(turns_ratio, 0.0),
                }
            }
        }
    }
}

pub(crate) fn cascade_abcd(elems: &[MatchElementKind], f_hz: f64, req: &MatchRequest) -> Abcd {
    elems
        .iter()
        .fold(Abcd::IDENTITY, |acc, e| acc.mul(element_abcd(e, f_hz, req)))
}

/// Evaluates conjugate input `|S11|` (linear) and transducer gain `G_t = P_L / P_av` (linear).
pub(crate) fn eval_s11_and_gt(
    elems: &[MatchElementKind],
    f_hz: f64,
    req: &MatchRequest,
) -> (f64, f64) {
    let m = cascade_abcd(elems, f_hz, req);
    let zs = Complex64::new(req.z_src[0], req.z_src[1]);
    let zl = Complex64::new(req.z_load[0], req.z_load[1]);
    let num = m.a * zl + m.b;
    let den = m.c * zl + m.d;
    let s11 = if den.norm() < 1.0e-30 {
        1.0
    } else {
        let zin = num / den;
        let refl = (zin - zs.conj()) / (zin + zs);
        if refl.re.is_finite() && refl.im.is_finite() {
            refl.norm().clamp(0.0, 1.0e6)
        } else {
            1.0
        }
    };
    let gt_den = m.a * zl + m.b + m.c * zs * zl + m.d * zs;
    let gt = if gt_den.norm_sqr() < 1.0e-30 {
        0.0
    } else {
        (4.0 * zs.re * zl.re / gt_den.norm_sqr()).clamp(0.0, 1.0 + 1.0e-12)
    };
    (s11, gt)
}

fn lin_to_db(v: f64) -> f64 {
    20.0 * v.max(1.0e-10).log10()
}

fn estimate_bw_10db_ghz(elems: &[MatchElementKind], req: &MatchRequest) -> f64 {
    let (s0, _) = eval_s11_and_gt(elems, req.f0_hz, req);
    let thresh = 10.0_f64.powf(-10.0 / 20.0); // -10 dB = 0.31623
    if s0 > thresh {
        return 0.0;
    }
    let steps = 100usize;
    let f_min = 0.5 * req.f0_hz;
    let f_max = 1.5 * req.f0_hz;
    let mut f_lo = req.f0_hz;
    for i in 1..=steps {
        let f = req.f0_hz - (req.f0_hz - f_min) * (i as f64 / steps as f64);
        let (s, _) = eval_s11_and_gt(elems, f, req);
        if s > thresh {
            break;
        }
        f_lo = f;
    }
    let mut f_hi = req.f0_hz;
    for i in 1..=steps {
        let f = req.f0_hz + (f_max - req.f0_hz) * (i as f64 / steps as f64);
        let (s, _) = eval_s11_and_gt(elems, f, req);
        if s > thresh {
            break;
        }
        f_hi = f;
    }
    (f_hi - f_lo) * 1.0e-9
}

/// Evaluates `elems` with a tiny coordinate/Nelder-Mead polish on finite-Q lumped `L`/`C` values
/// when finite-Q loss detunes `|S11|` above `-35 dB`.
pub(crate) fn score_candidate(
    topology: MatchTopologyKind,
    variant: impl Into<String>,
    mut elems: Vec<MatchElementKind>,
    req: &MatchRequest,
    with_harmonics: bool,
) -> Option<MatchCandidate> {
    if elems.is_empty() {
        return None;
    }
    let (s11_init, _) = eval_s11_and_gt(&elems, req.f0_hz, req);
    if !s11_init.is_finite() {
        return None;
    }
    if s11_init > 10.0_f64.powf(-35.0 / 20.0) && !with_harmonics {
        polish_lumped_loss(&mut elems, req);
    }
    let (s11, gt) = eval_s11_and_gt(&elems, req.f0_hz, req);
    if !s11.is_finite() || !gt.is_finite() {
        return None;
    }
    let il_db = (-10.0 * gt.max(1.0e-15).log10()).max(0.0);
    let (s21_2f0_db, s21_3f0_db) = if with_harmonics {
        let (_, g2) = eval_s11_and_gt(&elems, 2.0 * req.f0_hz, req);
        let (_, g3) = eval_s11_and_gt(&elems, 3.0 * req.f0_hz, req);
        (
            Some(10.0 * g2.max(1.0e-15).log10()),
            Some(10.0 * g3.max(1.0e-15).log10()),
        )
    } else {
        (None, None)
    };
    let bw_10db_ghz = estimate_bw_10db_ghz(&elems, req);

    let mut counters: BTreeMap<&'static str, usize> = BTreeMap::new();
    let annotated: Vec<MatchElement> = elems
        .into_iter()
        .map(|kind| {
            let pfx = match kind {
                MatchElementKind::SeriesInd { .. } | MatchElementKind::ShuntInd { .. } => "L",
                MatchElementKind::SeriesCap { .. } | MatchElementKind::ShuntCap { .. } => "C",
                MatchElementKind::SeriesTline { .. }
                | MatchElementKind::ShuntOpenStub { .. }
                | MatchElementKind::ShuntShortStub { .. } => "T",
                MatchElementKind::ShuntSeriesLcTrap { .. } => "XTRAP",
                MatchElementKind::Transformer { .. } => "XXF",
            };
            let n = counters.entry(pfx).or_insert(0);
            *n += 1;
            let pdk_estimate = estimate_pdk_geometry(&kind, req.f0_hz, &req.pdk);
            MatchElement {
                refdes: format!("{pfx}_m{n}"),
                kind,
                pdk_estimate,
            }
        })
        .collect();

    Some(MatchCandidate {
        topology,
        variant: variant.into(),
        s11_db: lin_to_db(s11),
        il_db,
        bw_10db_ghz,
        s21_2f0_db,
        s21_3f0_db,
        elements: annotated,
    })
}

fn polish_lumped_loss(elems: &mut [MatchElementKind], req: &MatchRequest) {
    let tunable: Vec<usize> = elems
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match e {
            MatchElementKind::SeriesInd { .. }
            | MatchElementKind::ShuntInd { .. }
            | MatchElementKind::SeriesCap { .. }
            | MatchElementKind::ShuntCap { .. }
            | MatchElementKind::SeriesTline { .. }
            | MatchElementKind::ShuntOpenStub { .. }
            | MatchElementKind::ShuntShortStub { .. } => Some(i),
            _ => None,
        })
        .collect();
    if tunable.is_empty() || tunable.len() > 4 {
        return;
    }
    let get = |es: &[MatchElementKind], i: usize| -> f64 {
        match es[i] {
            MatchElementKind::SeriesInd { l_h } | MatchElementKind::ShuntInd { l_h } => l_h,
            MatchElementKind::SeriesCap { c_f } | MatchElementKind::ShuntCap { c_f } => c_f,
            MatchElementKind::SeriesTline { len_m, .. }
            | MatchElementKind::ShuntOpenStub { len_m, .. }
            | MatchElementKind::ShuntShortStub { len_m, .. } => len_m,
            _ => 1.0,
        }
    };
    let set = |es: &mut [MatchElementKind], i: usize, v: f64| match &mut es[i] {
        MatchElementKind::SeriesInd { l_h } | MatchElementKind::ShuntInd { l_h } => *l_h = v,
        MatchElementKind::SeriesCap { c_f } | MatchElementKind::ShuntCap { c_f } => *c_f = v,
        MatchElementKind::SeriesTline { len_m, .. }
        | MatchElementKind::ShuntOpenStub { len_m, .. }
        | MatchElementKind::ShuntShortStub { len_m, .. } => *len_m = v,
        _ => {}
    };

    // Deterministic Nelder-Mead in log-parameter space (keeps every value strictly positive).
    let n = tunable.len();
    let base: Vec<f64> = tunable
        .iter()
        .map(|&i| get(elems, i).max(1.0e-18).ln())
        .collect();
    let mut trial = elems.to_vec();
    let eval = |logv: &[f64], t: &mut [MatchElementKind]| -> f64 {
        for (&idx, &lv) in tunable.iter().zip(logv.iter()) {
            set(t, idx, lv.clamp(-42.0, 2.0).exp());
        }
        let (s11, _) = eval_s11_and_gt(t, req.f0_hz, req);
        if s11.is_finite() { s11 } else { 1.0e6 }
    };
    let mut simplex: Vec<(Vec<f64>, f64)> = Vec::with_capacity(n + 1);
    let f_base = eval(&base, &mut trial);
    simplex.push((base.clone(), f_base));
    for k in 0..n {
        let mut p = base.clone();
        p[k] += 0.05;
        let fp = eval(&p, &mut trial);
        simplex.push((p, fp));
    }
    for _ in 0..160 {
        simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
        if simplex[0].1 < 1.0e-5 {
            break;
        }
        let mut centroid = vec![0.0; n];
        for (p, _) in &simplex[..n] {
            for k in 0..n {
                centroid[k] += p[k] / (n as f64);
            }
        }
        let worst = &simplex[n].0;
        let refl: Vec<f64> = (0..n)
            .map(|k| centroid[k] + (centroid[k] - worst[k]))
            .collect();
        let fr = eval(&refl, &mut trial);
        if fr < simplex[0].1 {
            let exp: Vec<f64> = (0..n)
                .map(|k| centroid[k] + 2.0 * (refl[k] - centroid[k]))
                .collect();
            let fe = eval(&exp, &mut trial);
            simplex[n] = if fe < fr { (exp, fe) } else { (refl, fr) };
        } else if fr < simplex[n - 1].1 {
            simplex[n] = (refl, fr);
        } else {
            let cont: Vec<f64> = (0..n)
                .map(|k| centroid[k] + 0.5 * (worst[k] - centroid[k]))
                .collect();
            let fc = eval(&cont, &mut trial);
            if fc < simplex[n].1 {
                simplex[n] = (cont, fc);
            } else {
                let best = simplex[0].0.clone();
                for entry in simplex.iter_mut().skip(1) {
                    for k in 0..n {
                        entry.0[k] = best[k] + 0.5 * (entry.0[k] - best[k]);
                    }
                    entry.1 = eval(&entry.0, &mut trial);
                }
            }
        }
    }
    simplex.sort_by(|a, b| a.1.total_cmp(&b.1));
    if simplex[0].1 < f_base {
        for (&idx, &lv) in tunable.iter().zip(simplex[0].0.iter()) {
            set(elems, idx, lv.clamp(-42.0, 2.0).exp());
        }
    }
}

/// Synthesizes and ranks matching network candidates for `req`.
pub fn synthesize(req: &MatchRequest) -> Result<MatchReport, SynthError> {
    if !req.f0_hz.is_finite() || req.f0_hz <= 0.0 {
        return Err(SynthError::InvalidInput(
            "f0_hz must be finite and positive".into(),
        ));
    }
    if !req.z_src[0].is_finite() || !req.z_src[1].is_finite() || req.z_src[0] <= 0.0 {
        return Err(SynthError::InvalidInput(
            "z_src must be finite with Re(z_src) > 0".into(),
        ));
    }
    if !req.z_load[0].is_finite() || !req.z_load[1].is_finite() || req.z_load[0] <= 0.0 {
        return Err(SynthError::InvalidInput(
            "z_load must be finite with Re(z_load) > 0".into(),
        ));
    }
    if !req.tl_z0_ohm.is_finite() || req.tl_z0_ohm <= 0.0 {
        return Err(SynthError::InvalidInput(
            "tl_z0_ohm must be finite and positive".into(),
        ));
    }
    if !req.tl_eps_eff.is_finite() || req.tl_eps_eff < 1.0 {
        return Err(SynthError::InvalidInput(
            "tl_eps_eff must be finite and >= 1.0".into(),
        ));
    }
    if let Some(q) = req.q_target
        && (!q.is_finite() || q <= 0.0)
    {
        return Err(SynthError::InvalidInput(
            "q_target must be finite and positive".into(),
        ));
    }

    let zs = Complex64::new(req.z_src[0], req.z_src[1]);
    let zl = Complex64::new(req.z_load[0], req.z_load[1]);
    let mut candidates = Vec::new();
    let run_all = req.topology == MatchTopologyKind::Auto;

    if run_all || req.topology == MatchTopologyKind::LSection {
        candidates.extend(topologies::synth_l_sections(zs, zl, req));
    }
    if run_all || req.topology == MatchTopologyKind::Pi {
        candidates.extend(topologies::synth_pi(zs, zl, req));
    }
    if run_all || req.topology == MatchTopologyKind::Tee {
        candidates.extend(topologies::synth_tee(zs, zl, req));
    }
    if run_all || req.topology == MatchTopologyKind::TlineSingleStub {
        candidates.extend(topologies::synth_single_stub(zs, zl, req));
    }
    if run_all || req.topology == MatchTopologyKind::TlineDoubleStub {
        candidates.extend(topologies::synth_double_stub(zs, zl, req));
    }
    if run_all || req.topology == MatchTopologyKind::QuarterWave {
        candidates.extend(topologies::synth_quarter_wave(zs, zl, req));
    }
    if run_all || req.topology == MatchTopologyKind::TransformerLCap {
        candidates.extend(topologies::synth_transformer(zs, zl, req, false));
    }
    if run_all || req.topology == MatchTopologyKind::TransformerBalun {
        candidates.extend(topologies::synth_transformer(zs, zl, req, true));
    }
    if run_all || req.topology == MatchTopologyKind::HarmonicTrap2f03f0 {
        candidates.extend(topologies::synth_harmonic_trap(zs, zl, req));
    }

    if candidates.is_empty() {
        return Err(SynthError::NoSolution(format!(
            "topology {:?} had no real solution for Zs={:?}, ZL={:?} at {} Hz",
            req.topology, req.z_src, req.z_load, req.f0_hz
        )));
    }

    // Rank well-matched candidates (`|S11| <= -15 dB`) ahead of poorly-matched ones, then by
    // lowest insertion loss `il_db`, then by deepest `s11_db`, then deterministically by variant.
    candidates.sort_by(|a, b| {
        let ma = a.s11_db <= -15.0;
        let mb = b.s11_db <= -15.0;
        mb.cmp(&ma)
            .then_with(|| a.il_db.total_cmp(&b.il_db))
            .then_with(|| a.s11_db.total_cmp(&b.s11_db))
            .then_with(|| a.variant.cmp(&b.variant))
    });

    Ok(MatchReport {
        schema: MATCH_REPORT_SCHEMA.into(),
        pdk: req.pdk.clone(),
        f0_hz: req.f0_hz,
        z_src: req.z_src,
        z_load: req.z_load,
        candidates,
    })
}

/// Parses a complex impedance string (`50`, `20+15j`, `20-j15`, `(20,15)`, `12.5, -8`).
pub fn parse_complex_ohm(raw: &str) -> Result<[f64; 2], SynthError> {
    let s: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty() {
        return Err(SynthError::InvalidInput("empty impedance string".into()));
    }
    let inner = s
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(&s);
    if let Some((a, b)) = inner.split_once(',') {
        let re = a
            .parse::<f64>()
            .map_err(|_| SynthError::InvalidInput(format!("invalid real part `{a}` in `{raw}`")))?;
        let im = b
            .parse::<f64>()
            .map_err(|_| SynthError::InvalidInput(format!("invalid imag part `{b}` in `{raw}`")))?;
        return Ok([re, im]);
    }
    if let Ok(re) = inner.parse::<f64>() {
        return Ok([re, 0.0]);
    }
    // Find last `+` or `-` that is not at index 0 and not immediately after `e`/`E` or `j`/`J`.
    let bytes = inner.as_bytes();
    let mut split = None;
    for i in 1..bytes.len() {
        if (bytes[i] == b'+' || bytes[i] == b'-')
            && !matches!(bytes[i - 1], b'e' | b'E' | b'j' | b'J')
        {
            split = Some(i);
        }
    }
    if let Some(pos) = split {
        let (left, right) = inner.split_at(pos);
        let sign = if right.starts_with('-') { -1.0 } else { 1.0 };
        let mag_str = &right[1..];
        let cleaned = mag_str
            .strip_prefix('j')
            .or_else(|| mag_str.strip_prefix('J'))
            .or_else(|| mag_str.strip_suffix('j'))
            .or_else(|| mag_str.strip_suffix('J'))
            .ok_or_else(|| SynthError::InvalidInput(format!("expected `j` in `{raw}`")))?;
        let re = left.parse::<f64>().map_err(|_| {
            SynthError::InvalidInput(format!("invalid real part `{left}` in `{raw}`"))
        })?;
        let im = if cleaned.is_empty() {
            sign
        } else {
            sign * cleaned.parse::<f64>().map_err(|_| {
                SynthError::InvalidInput(format!("invalid imag part `{right}` in `{raw}`"))
            })?
        };
        return Ok([re, im]);
    }
    Err(SynthError::InvalidInput(format!(
        "could not parse complex impedance `{raw}` (use e.g. `20+15j`, `20-j15`, or `(20,15)`)"
    )))
}

/// Converts reflection coefficient `gamma` at real `z0_ohm` to impedance `Z = Z0 (1+Γ)/(1-Γ)`.
#[must_use]
pub fn gamma_to_z(gamma: [f64; 2], z0_ohm: f64) -> Option<[f64; 2]> {
    let g = Complex64::new(gamma[0], gamma[1]);
    let one = Complex64::new(1.0, 0.0);
    let den = one - g;
    if den.norm() < 1.0e-15 {
        return None;
    }
    let z = z0_ohm * (one + g) / den;
    (z.re.is_finite() && z.im.is_finite() && z.re > 0.0).then_some([z.re, z.im])
}

/// Extracts `(z_opt, f0_hz)` from a `rusteda.rf-sweep.v1` load-pull JSON file for `metric`
/// (`"pae"` or `"pout"` or `"gain"`).
pub fn load_z_from_loadpull_json(
    value: &Value,
    metric: &str,
    z0_ohm: f64,
) -> Result<([f64; 2], Option<f64>), SynthError> {
    let schema = value.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema != "rusteda.rf-sweep.v1" {
        return Err(SynthError::Json(format!(
            "expected schema `rusteda.rf-sweep.v1`, got `{schema}`"
        )));
    }
    let key = match metric.trim().to_ascii_lowercase().as_str() {
        "pae" | "pae_pct" => "gamma_opt_pae",
        "pout" | "pout_dbm" => "gamma_opt_pout",
        "gain" | "gain_db" => "gamma_opt_gain",
        other => {
            return Err(SynthError::InvalidInput(format!(
                "unknown load-pull metric `{other}` (use pae, pout, or gain)"
            )));
        }
    };
    let arr = value
        .get("optimum")
        .and_then(|o| o.get(key))
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .ok_or_else(|| SynthError::Json(format!("missing `optimum.{key}` in load-pull JSON")))?;
    let g = [
        arr[0]
            .as_f64()
            .ok_or_else(|| SynthError::Json("non-numeric gamma.re".into()))?,
        arr[1]
            .as_f64()
            .ok_or_else(|| SynthError::Json("non-numeric gamma.im".into()))?,
    ];
    let z = gamma_to_z(g, z0_ohm).ok_or_else(|| {
        SynthError::InvalidInput(format!("gamma {g:?} does not map to Re(Z) > 0"))
    })?;
    let f0 = value
        .get("axes")
        .and_then(|a| a.get("freq_hz"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_f64)
        .or_else(|| {
            value
                .get("points")
                .and_then(Value::as_array)
                .and_then(|p| p.first())
                .and_then(|p| p.get("freq_hz"))
                .and_then(Value::as_f64)
        });
    Ok((z, f0))
}

/// Extracts port impedance `Z_port` (or its conjugate `Z_port*` when `conjugate == true`) from a
/// `RustSpice` `--sp-json` file at the frequency closest to `f0_hz` for 1-based `port`.
pub fn load_z_from_sp_json(
    value: &Value,
    port: usize,
    f0_hz: f64,
    z0_ohm: f64,
    conjugate: bool,
) -> Result<[f64; 2], SynthError> {
    if port == 0 {
        return Err(SynthError::InvalidInput("port must be >= 1".into()));
    }
    let freqs = value
        .get("frequencies")
        .or_else(|| value.get("frequencies_hz"))
        .and_then(Value::as_array)
        .ok_or_else(|| SynthError::Json("missing `frequencies` in sp-json".into()))?;
    let mats = value
        .get("s_matrices")
        .and_then(Value::as_array)
        .ok_or_else(|| SynthError::Json("missing `s_matrices` in sp-json".into()))?;
    if freqs.is_empty() || freqs.len() != mats.len() {
        return Err(SynthError::Json(
            "empty or mismatched frequencies_hz/s_matrices".into(),
        ));
    }
    let (best_idx, _) = freqs
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.as_f64().map(|f| (i, (f - f0_hz).abs())))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .ok_or_else(|| SynthError::Json("non-numeric frequencies_hz".into()))?;
    let row = mats[best_idx]
        .as_array()
        .ok_or_else(|| SynthError::Json("s_matrices entry is not an array".into()))?;
    let n = (row.len() as f64).sqrt().round() as usize;
    if n * n != row.len() || port > n {
        return Err(SynthError::InvalidInput(format!(
            "port {port} out of range for {n}-port S-matrix"
        )));
    }
    let diag = &row[(port - 1) * n + (port - 1)];
    let (re, im) = if let Some(a) = diag.as_array().filter(|a| a.len() == 2) {
        (a[0].as_f64().unwrap_or(0.0), a[1].as_f64().unwrap_or(0.0))
    } else if let Some(o) = diag.as_object() {
        (
            o.get("re").and_then(Value::as_f64).unwrap_or(0.0),
            o.get("im").and_then(Value::as_f64).unwrap_or(0.0),
        )
    } else {
        return Err(SynthError::Json("unsupported S-matrix entry format".into()));
    };
    let mut z = gamma_to_z([re, im], z0_ohm)
        .ok_or_else(|| SynthError::InvalidInput("S_ii maps to non-positive Re(Z)".into()))?;
    if conjugate {
        z[1] = -z[1];
    }
    Ok(z)
}
