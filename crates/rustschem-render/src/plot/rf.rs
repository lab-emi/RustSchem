// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Publication-grade Paper & Ink RF/PA scientific plot modes:
//! - [`PlotKind::LoadPullSmith`]: Smith chart with IDW-gridded marching-squares PAE / Pout
//!   contours, optimal `Γ_opt` / `Z_opt` marker, sample-point SOA status dots, and optional
//!   load-modulation trajectory.
//! - [`PlotKind::StabilityCircles`]: Smith chart with source/load Rollett stability circles,
//!   inward/outward instability ticks, and `K` / `μ1` summary card (auto-computed from
//!   2-port `S` parameters when `rf.stability_circles` is omitted).
//! - [`PlotKind::DynamicLoadLine`]: Parametric `I(t)` vs `V(t)` RF load-line loop with dashed
//!   SOA rectangle (`V_max`, `I_max`) and constant-dissipation hyperbola `V * I = P_diss_max`.
//! - [`PlotKind::PaPowerSweep`]: Stacked Paper & Ink `P_out` / `Gain` / `PAE` / `DE` / `AM-PM`
//!   vs `P_in` power sweep with automatic `OP1dB` / `IP1dB` / `P_sat` / `PAE_peak` markers.
//! - [`PlotKind::Polar`]: Concentric magnitude rings with 30° radial spokes for complex phasor
//!   or S-parameter traces.

use super::*;

/// One scalar contour family rendered over the Smith-chart `Γ` plane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContourSet {
    pub label: String,
    #[serde(default)]
    pub unit: String,
    /// Palette slot index (`0` = cobalt, `1` = crimson, `2` = emerald, ...).
    #[serde(default)]
    pub color_slot: usize,
    /// Explicit iso-contour levels. When empty, 6 deterministic levels are chosen below peak.
    #[serde(default)]
    pub levels: Vec<f64>,
    /// Scattered or regular `[gamma_re, gamma_im, value]` samples.
    pub samples: Vec<[f64; 3]>,
}

/// Source or load stability circle in the `Γ` plane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StabilityCircle {
    pub label: String,
    pub is_source: bool,
    pub center: [f64; 2],
    pub radius: f64,
    /// `true` when the interior of the circle is unstable; `false` when the exterior is unstable.
    pub center_unstable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freq_hz: Option<f64>,
}

/// Safe-operating-area envelope overlaid on [`PlotKind::DynamicLoadLine`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SoaBox {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_diss_max_w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Large-signal PA power-sweep markers and figure-of-merit annotations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaSweepMarkers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op1db_dbm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip1db_dbm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psat_dbm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pae_peak_pct: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pae_peak_pin_dbm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ss_gain_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imd3_dbc: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oip3_dbm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dt_k: Option<f64>,
}

/// Optional structured RF/PA payload attached to [`PlotSpec::rf`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RfPlotData {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contours: Vec<ContourSet>,
    /// Optional raw `[gamma_re, gamma_im, severity]` dots (`0` = ok, `1` = warn, `2` = error).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_dots: Vec<[f64; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gamma_opt: Option<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub z_opt: Option<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opt_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freq_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_dbm: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stability_circles: Vec<StabilityCircle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollett_k: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mu1: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soa_limits: Option<SoaBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pa_markers: Option<PaSweepMarkers>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polar_max_radius: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polar_unit: Option<String>,
}

/// Summary statistics emitted alongside rendered RF/PA figures.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RfPlotSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contour_segments: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gamma_opt: Option<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollett_k_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mu1_min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v_peak: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i_peak: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soa_violated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pa_markers: Option<PaSweepMarkers>,
}

#[derive(Clone, Copy)]
pub(super) struct SmithFrame {
    pub center: Point,
    pub radius: f64,
    pub clip: Area,
}

impl SmithFrame {
    pub(super) fn point(self, re: f64, im: f64) -> Point {
        [
            self.center[0] + self.radius * re,
            self.center[1] - self.radius * im,
        ]
    }
}

pub(super) fn draw_smith_grid(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    limit: f64,
    draw_outer_clip_ring: bool,
) -> SmithFrame {
    let col = c.colors;
    let center = [(c.width - 208.) / 2., (c.height + 41.) / 2.];
    let size = (c.height - 112.).min(c.width - 294.) / 2.;
    let radius = size / limit;
    let frame = SmithFrame {
        center,
        radius,
        clip: Area {
            x: center[0] - size - 1.,
            y: center[1] - size - 1.,
            w: size * 2. + 2.,
            h: size * 2. + 2.,
        },
    };
    let grid = mix(col.grid, col.muted, 0.28);
    let blue = if col.mono {
        col.grid
    } else if col.dark {
        rgb(0x2d475d)
    } else {
        rgb(0xc7d7e5)
    };
    let levels = [0.2, 0.5, 1., 2., 5.];
    for admittance in [true, false] {
        if admittance && !s.smith_show_admittance {
            continue;
        }
        let (direction, pen, id) = if admittance {
            (-1., Pen::new(blue, 0.9), "admittance")
        } else {
            (1., Pen::new(grid, 1.), "impedance")
        };
        c.layer(id, Some(frame.clip), LayerGroup::Grid);
        for r in levels {
            c.ring(
                frame.point(direction * r / (1. + r), 0.),
                radius / (1. + r),
                pen,
            );
            for sign in [-1., 1.] {
                let end = 2. * r.atan();
                let arc: Vec<_> = (0..=128)
                    .map(|i| {
                        let t = end * i as f64 / 128.;
                        frame.point(
                            direction * (1. - t.sin() / r),
                            direction * sign * (1. - t.cos()) / r,
                        )
                    })
                    .collect();
                c.path(arc, pen);
            }
        }
    }
    if !s.smith_vswr_circles.is_empty() {
        c.layer("vswr", Some(frame.clip), LayerGroup::Grid);
        for &v in &s.smith_vswr_circles {
            if v.is_finite() && v >= 1.0 {
                c.ring(
                    center,
                    radius * ((v - 1.) / (v + 1.)),
                    Pen::new(mix(col.paper, col.series[3], 0.65), 1.0).dashed(&[5., 4.]),
                );
            }
        }
    }
    if !s.smith_q_circles.is_empty() {
        c.layer("q", Some(frame.clip), LayerGroup::Grid);
        for &q in &s.smith_q_circles {
            if q.is_finite() && q > 0.0 {
                let alpha = q.atan();
                for sign in [-1., 1.] {
                    let arc: Vec<_> = (0..=160)
                        .map(|i| {
                            let t = alpha * (i as f64 / 80. - 1.);
                            let y = 2. * ((alpha + t) / 2.).sin() * ((alpha - t) / 2.).sin()
                                / alpha.sin();
                            frame.point(t.sin() / alpha.sin(), sign * y)
                        })
                        .collect();
                    c.path(
                        arc,
                        Pen::new(mix(col.paper, col.series[5], 0.58), 0.95).dashed(&[2., 4.]),
                    );
                }
            }
        }
    }
    c.layer("smith-grid", None, LayerGroup::Grid);
    if draw_outer_clip_ring && limit > 1.001 {
        c.ring(
            center,
            size,
            Pen::new(mix(col.grid, col.muted, 0.5), 0.9).dashed(&[3., 3.]),
        );
    }
    c.ring(center, radius, Pen::new(col.ink, 1.4));
    c.line(
        frame.point(-1., 0.),
        frame.point(1., 0.),
        Pen::new(col.muted, 1.),
    );
    for r in levels {
        let [x, y] = frame.point((r - 1.) / (r + 1.), 0.);
        c.text(
            [x, y - 5.],
            decimal(r, 1),
            10.5,
            col.muted,
            TextAlign::Center,
        );
        for sign in [-1., 1.] {
            let [x, y] = frame.point((r * r - 1.) / (1. + r * r), sign * 2. * r / (1. + r * r));
            let offset = 1. + 15. / radius;
            let p = [
                center[0] + (x - center[0]) * offset,
                center[1] + (y - center[1]) * offset + 4.,
            ];
            c.text(
                p,
                format!("{}j{}", if sign < 0. { "-" } else { "+" }, decimal(r, 1)),
                10.5,
                col.muted,
                TextAlign::Center,
            );
        }
    }
    frame
}

#[derive(Clone, Copy)]
struct Cx(f64, f64);

impl Cx {
    fn add(self, o: Self) -> Self {
        Self(self.0 + o.0, self.1 + o.1)
    }
    fn sub(self, o: Self) -> Self {
        Self(self.0 - o.0, self.1 - o.1)
    }
    fn mul(self, o: Self) -> Self {
        Self(self.0 * o.0 - self.1 * o.1, self.0 * o.1 + self.1 * o.0)
    }
    fn scale(self, s: f64) -> Self {
        Self(self.0 * s, self.1 * s)
    }
    fn conj(self) -> Self {
        Self(self.0, -self.1)
    }
    fn norm2(self) -> f64 {
        self.0 * self.0 + self.1 * self.1
    }
    fn abs(self) -> f64 {
        self.0.hypot(self.1)
    }
    fn div(self, o: Self) -> Option<Self> {
        let d = o.norm2();
        (d > 1e-30 && d.is_finite()).then(|| {
            Self(
                (self.0 * o.0 + self.1 * o.1) / d,
                (self.1 * o.0 - self.0 * o.1) / d,
            )
        })
    }
}

/// Source and load stability circles plus Rollett `K` and Edwards-Sinsky `μ1` for a 2-port `S` matrix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StabilityResult {
    pub source_center: [f64; 2],
    pub source_radius: f64,
    pub source_center_unstable: bool,
    pub load_center: [f64; 2],
    pub load_radius: f64,
    pub load_center_unstable: bool,
    pub rollett_k: f64,
    pub mu1: f64,
}

/// Compute exact Pozar source/load stability circles, Rollett `K`, and Edwards-Sinsky `μ1`.
#[must_use]
pub fn compute_stability_circles(
    s11: (f64, f64),
    s12: (f64, f64),
    s21: (f64, f64),
    s22: (f64, f64),
) -> Option<StabilityResult> {
    let (s11, s12, s21, s22) = (
        Cx(s11.0, s11.1),
        Cx(s12.0, s12.1),
        Cx(s21.0, s21.1),
        Cx(s22.0, s22.1),
    );
    let delta = s11.mul(s22).sub(s12.mul(s21));
    let prod = s12.mul(s21).abs();
    if prod <= 1e-18 || !delta.norm2().is_finite() {
        return None;
    }
    let ds = s11.norm2() - delta.norm2();
    let dl = s22.norm2() - delta.norm2();
    let cs = if ds.abs() > 1e-15 {
        s11.sub(delta.mul(s22.conj())).conj().scale(1.0 / ds)
    } else {
        Cx(1e6, 0.0)
    };
    let rs = if ds.abs() > 1e-15 {
        prod / ds.abs()
    } else {
        1e6
    };
    let cl = if dl.abs() > 1e-15 {
        s22.sub(delta.mul(s11.conj())).conj().scale(1.0 / dl)
    } else {
        Cx(1e6, 0.0)
    };
    let rl = if dl.abs() > 1e-15 {
        prod / dl.abs()
    } else {
        1e6
    };
    // Test stability of the center `Γ = 0`: source stable iff `|S22| < 1`, load stable iff `|S11| < 1`.
    let source_origin_inside = cs.abs() < rs;
    let source_origin_stable = s22.abs() < 1.0;
    let source_center_unstable = if source_origin_inside {
        !source_origin_stable
    } else {
        source_origin_stable
    };
    let load_origin_inside = cl.abs() < rl;
    let load_origin_stable = s11.abs() < 1.0;
    let load_center_unstable = if load_origin_inside {
        !load_origin_stable
    } else {
        load_origin_stable
    };
    let k = (1.0 - s11.norm2() - s22.norm2() + delta.norm2()) / (2.0 * prod);
    let mu_den = s22.sub(delta.mul(s11.conj())).abs() + prod;
    let mu1 = if mu_den > 1e-30 {
        (1.0 - s11.norm2()) / mu_den
    } else {
        f64::INFINITY
    };
    Some(StabilityResult {
        source_center: [cs.0, cs.1],
        source_radius: rs,
        source_center_unstable,
        load_center: [cl.0, cl.1],
        load_radius: rl,
        load_center_unstable,
        rollett_k: k,
        mu1,
    })
}

fn gamma_to_z(gamma: [f64; 2], z0: f64) -> Option<[f64; 2]> {
    let g = Cx(gamma[0], gamma[1]);
    let z = Cx(1.0, 0.0).add(g).div(Cx(1.0, 0.0).sub(g))?.scale(z0);
    Some([z.0, z.1])
}

fn fmt_complex_z(z: [f64; 2]) -> String {
    let sign = if z[1] < 0.0 { "-" } else { "+" };
    format!("{}{}j{} Ω", decimal(z[0], 2), sign, decimal(z[1].abs(), 2))
}

fn fmt_gamma_polar(g: [f64; 2]) -> String {
    let mag = g[0].hypot(g[1]);
    let deg = g[1].atan2(g[0]).to_degrees();
    format!("{} ∠ {}°", decimal(mag, 3), decimal(deg, 1))
}

fn auto_contour_levels(samples: &[[f64; 3]], unit: &str) -> Vec<f64> {
    let mut vals: Vec<f64> = samples
        .iter()
        .map(|s| s[2])
        .filter(|v| v.is_finite())
        .collect();
    if vals.is_empty() {
        return Vec::new();
    }
    vals.sort_by(f64::total_cmp);
    let lo = vals[0];
    let hi = vals[vals.len() - 1];
    if (hi - lo).abs() < 1e-12 {
        return vec![hi];
    }
    let u = unit.trim().to_ascii_lowercase();
    let steps: &[f64] = if u == "dbm" || u == "db" {
        &[0.5, 1.0, 2.0, 3.0, 5.0, 8.0]
    } else if u == "%" {
        let span = hi - lo;
        if span >= 25.0 {
            &[2.0, 5.0, 10.0, 15.0, 20.0, 30.0]
        } else {
            &[0.5, 1.0, 2.0, 3.0, 5.0, 8.0]
        }
    } else {
        &[]
    };
    let mut out = Vec::new();
    if !steps.is_empty() {
        for &d in steps {
            let lv = hi - d;
            if lv > lo + 1e-9 && lv < hi - 1e-9 {
                out.push(lv);
            }
        }
    }
    if out.len() < 3 {
        out.clear();
        for i in 1..=6 {
            out.push(hi - (hi - lo) * (i as f64) / 7.0);
        }
    }
    out
}

/// Deterministic inverse-distance interpolation (power 2.5, k-nearest-12) onto a `(n+1)x(n+1)` grid
/// over `[-r_lim, r_lim]^2`, returning `None` outside the sampled radius envelope.
fn idw_grid(samples: &[[f64; 3]], n: usize) -> (f64, Vec<Option<f64>>) {
    let valid: Vec<[f64; 3]> = samples
        .iter()
        .copied()
        .filter(|s| s[0].is_finite() && s[1].is_finite() && s[2].is_finite())
        .collect();
    let r_max = valid
        .iter()
        .map(|s| s[0].hypot(s[1]))
        .fold(0.0_f64, f64::max)
        .clamp(0.05, 0.999);
    let r_env = (r_max * 1.04).min(0.999);
    let stride = n + 1;
    let mut grid = vec![None; stride * stride];
    if valid.is_empty() {
        return (r_env, grid);
    }
    let k_keep = valid.len().min(12);
    let mut dists: Vec<(f64, f64)> = Vec::with_capacity(valid.len());
    for iy in 0..=n {
        let gy = -r_env + 2.0 * r_env * (iy as f64) / (n as f64);
        for ix in 0..=n {
            let gx = -r_env + 2.0 * r_env * (ix as f64) / (n as f64);
            if gx.hypot(gy) > r_env {
                continue;
            }
            dists.clear();
            let mut exact = None;
            for &s in &valid {
                let d2 = (gx - s[0]).powi(2) + (gy - s[1]).powi(2);
                if d2 <= 1e-24 {
                    exact = Some(s[2]);
                    break;
                }
                dists.push((d2, s[2]));
            }
            if let Some(v) = exact {
                grid[iy * stride + ix] = Some(v);
                continue;
            }
            dists.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut num = 0.0;
            let mut den = 0.0;
            for &(d2, v) in dists.iter().take(k_keep) {
                let w = 1.0 / (d2 * d2.sqrt());
                num += w * v;
                den += w;
            }
            if den > 0.0 && num.is_finite() {
                grid[iy * stride + ix] = Some(num / den);
            }
        }
    }
    (r_env, grid)
}

/// Deterministic 2D marching-squares contour extraction producing line segments in `Γ` space.
fn marching_squares(
    r_env: f64,
    n: usize,
    grid: &[Option<f64>],
    level: f64,
) -> Vec<([f64; 2], [f64; 2])> {
    let stride = n + 1;
    let step = 2.0 * r_env / (n as f64);
    let interp = |p0: [f64; 2], p1: [f64; 2], v0: f64, v1: f64| -> [f64; 2] {
        let denom = v1 - v0;
        let t = if denom.abs() <= 1e-18 {
            0.5
        } else {
            ((level - v0) / denom).clamp(0.0, 1.0)
        };
        [p0[0] + t * (p1[0] - p0[0]), p0[1] + t * (p1[1] - p0[1])]
    };
    let mut segs = Vec::new();
    for iy in 0..n {
        let y0 = -r_env + iy as f64 * step;
        let y1 = y0 + step;
        for ix in 0..n {
            let (Some(v0), Some(v1), Some(v2), Some(v3)) = (
                grid[iy * stride + ix],
                grid[iy * stride + ix + 1],
                grid[(iy + 1) * stride + ix + 1],
                grid[(iy + 1) * stride + ix],
            ) else {
                continue;
            };
            let mask = usize::from(v0 >= level)
                | (usize::from(v1 >= level) << 1)
                | (usize::from(v2 >= level) << 2)
                | (usize::from(v3 >= level) << 3);
            if mask == 0 || mask == 15 {
                continue;
            }
            let x0 = -r_env + ix as f64 * step;
            let x1 = x0 + step;
            let c0 = [x0, y0];
            let c1 = [x1, y0];
            let c2 = [x1, y1];
            let c3 = [x0, y1];
            let e = |edge: u8| match edge {
                0 => interp(c0, c1, v0, v1),
                1 => interp(c1, c2, v1, v2),
                2 => interp(c3, c2, v3, v2),
                _ => interp(c0, c3, v0, v3),
            };
            let center_hi = 0.25 * (v0 + v1 + v2 + v3) >= level;
            let pairs: &[(u8, u8)] = match mask {
                1 | 14 => &[(3, 0)],
                2 | 13 => &[(0, 1)],
                3 | 12 => &[(3, 1)],
                4 | 11 => &[(1, 2)],
                5 if center_hi => &[(3, 2), (0, 1)],
                5 => &[(3, 0), (1, 2)],
                6 | 9 => &[(0, 2)],
                7 | 8 => &[(3, 2)],
                10 if center_hi => &[(3, 0), (1, 2)],
                10 => &[(3, 2), (0, 1)],
                _ => &[],
            };
            for &(a, b) in pairs {
                segs.push((e(a), e(b)));
            }
        }
    }
    segs
}

fn draw_cross_marker(c: &mut PlotCanvas, p: Point, r: f64, pen: Pen) {
    c.line([p[0] - r, p[1] - r], [p[0] + r, p[1] + r], pen);
    c.line([p[0] - r, p[1] + r], [p[0] + r, p[1] - r], pen);
    c.ring(p, r * 0.9, pen);
}

pub(super) fn draw_load_pull_smith(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    summary: &mut PlotSummary,
) -> SchemResult<()> {
    let rf = s.rf.as_ref().cloned().unwrap_or_default();
    if rf.contours.is_empty() && s.complex_series.is_empty() && rf.sample_dots.is_empty() {
        return Err(invalid(
            "load-pull Smith chart requires rf.contours, rf.sample_dots, or complex_series",
        ));
    }
    let z0 = if s.z0_ohm > 0.0 && s.z0_ohm.is_finite() {
        s.z0_ohm
    } else {
        50.0
    };
    let frame = draw_smith_grid(c, s, 1.0, false);
    let col = c.colors;
    let mut total_segments = 0usize;
    let mut legend_items: Vec<(String, Pen)> = Vec::new();
    let mut auto_opt: Option<([f64; 2], f64, String)> = None;

    if !rf.sample_dots.is_empty() {
        c.layer("loadpull-samples", Some(frame.clip), LayerGroup::Grid);
        for &d in &rf.sample_dots {
            if d[0].is_finite() && d[1].is_finite() && d[0].hypot(d[1]) <= 1.01 {
                let color = if d[2] >= 1.5 {
                    col.series[1]
                } else if d[2] >= 0.5 {
                    col.series[3]
                } else {
                    mix(col.muted, col.paper, 0.45)
                };
                c.dot(
                    frame.point(d[0], d[1]),
                    if d[2] >= 0.5 { 2.3 } else { 1.6 },
                    color,
                );
            }
        }
    }

    const GRID_N: usize = 64;
    let mut placed_labels: Vec<Point> = Vec::new();
    for (ci, cs) in rf.contours.iter().enumerate() {
        let base_color = col.series[cs.color_slot % 6];
        let levels = if cs.levels.is_empty() {
            auto_contour_levels(&cs.samples, &cs.unit)
        } else {
            cs.levels.clone()
        };
        let (r_env, grid) = idw_grid(&cs.samples, GRID_N);
        let dash: &'static [f64] = if (col.mono || ci >= 2) && ci % 2 == 1 {
            &[6., 3.]
        } else {
            &[]
        };
        c.layer(
            format!("loadpull-contour-{ci}"),
            Some(frame.clip),
            LayerGroup::Wires,
        );
        let n_lv = levels.len().max(1);
        for (li, &lv) in levels.iter().enumerate() {
            let fade = if n_lv > 1 {
                0.55 * (li as f64) / ((n_lv - 1) as f64)
            } else {
                0.0
            };
            let pen = Pen::new(
                mix(base_color, col.paper, fade),
                if li == 0 { 2.0 } else { 1.35 },
            )
            .dashed(dash);
            let segs = marching_squares(r_env, GRID_N, &grid, lv);
            total_segments += segs.len();
            let mut label_pt: Option<Point> = None;
            for (a, b) in &segs {
                let pa = frame.point(a[0], a[1]);
                let pb = frame.point(b[0], b[1]);
                c.line(pa, pb, pen);
                if li < 3 {
                    let better = match label_pt {
                        None => true,
                        Some(cur) if ci % 2 == 0 => pa[0] > cur[0],
                        Some(cur) => pa[1] > cur[1],
                    };
                    if better {
                        label_pt = Some(pa);
                    }
                }
            }
            if let Some(pt) = label_pt {
                let (anchor, align) = if ci % 2 == 0 {
                    ([pt[0] + 4., pt[1] - 3.], TextAlign::Left)
                } else {
                    ([pt[0], pt[1] + 10.], TextAlign::Center)
                };
                let collides = placed_labels
                    .iter()
                    .any(|p| (p[0] - anchor[0]).abs() < 42. && (p[1] - anchor[1]).abs() < 12.);
                if !collides {
                    let lbl = if cs.unit.is_empty() {
                        decimal(lv, 2)
                    } else {
                        format!("{}{}", decimal(lv, 1), cs.unit)
                    };
                    c.text(anchor, lbl, 9.5, base_color, align);
                    placed_labels.push(anchor);
                }
            }
        }
        if let Some(best) = cs
            .samples
            .iter()
            .filter(|v| v[0].is_finite() && v[1].is_finite() && v[2].is_finite())
            .max_by(|a, b| a[2].total_cmp(&b[2]))
        {
            if auto_opt.is_none() {
                auto_opt = Some(([best[0], best[1]], best[2], cs.unit.clone()));
            }
            draw_cross_marker(
                c,
                frame.point(best[0], best[1]),
                4.5,
                Pen::new(base_color, 1.8),
            );
        }
        let step_tag = if levels.is_empty() {
            cs.label.clone()
        } else {
            format!("{} ({})", cs.label, cs.unit)
        };
        legend_items.push((step_tag, Pen::new(base_color, 2.0).dashed(dash)));
    }

    if !s.complex_series.is_empty() {
        c.layer("loadpull-trajectories", Some(frame.clip), LayerGroup::Wires);
        for (i, series) in s.complex_series.iter().enumerate() {
            check_complex(series)?;
            let pen = col.trace(i + 2, None);
            let pts: Vec<_> = series
                .values
                .iter()
                .map(|&(a, b)| frame.point(a, b))
                .collect();
            let first = pts[0];
            let last = pts[pts.len() - 1];
            c.path(pts, pen);
            c.marker(first, pen.color);
            c.dot(last, 3.7, pen.color);
            legend_items.push((series.name.clone(), pen));
        }
    }

    let gamma_opt = rf.gamma_opt.or_else(|| auto_opt.as_ref().map(|o| o.0));
    if let Some(go) = gamma_opt {
        c.layer("loadpull-opt", Some(frame.clip), LayerGroup::Annotations);
        draw_cross_marker(c, frame.point(go[0], go[1]), 6.0, Pen::new(col.ink, 2.0));
    }

    if !legend_items.is_empty() {
        c.legend(legend_items.iter().map(|(k, p)| (k.as_str(), *p)));
    }
    let mut rows = Vec::new();
    rows.push(("Z0".into(), si(z0, "Ω"), None));
    if let Some(f) = rf.freq_hz {
        rows.push(("Freq".into(), si(f, "Hz"), None));
    }
    if let Some(pin) = rf.pin_dbm {
        rows.push(("Pin".into(), format!("{} dBm", decimal(pin, 2)), None));
    }
    if let Some(go) = gamma_opt {
        rows.push(("Γopt".into(), fmt_gamma_polar(go), None));
        let z = rf.z_opt.or_else(|| gamma_to_z(go, z0));
        if let Some(z) = z {
            rows.push(("Zopt".into(), fmt_complex_z(z), None));
        }
    }
    if let Some(lbl) = &rf.opt_label {
        rows.push(("Peak".into(), lbl.clone(), None));
    } else if let Some((_, v, u)) = &auto_opt {
        rows.push((
            "Peak".into(),
            format!("{} {u}", decimal(*v, 2)).trim().into(),
            None,
        ));
    }
    rows.push(("Segments".into(), total_segments.to_string(), None));
    c.card("loadpull-meta", "Load Pull", rows);

    summary.rf = Some(RfPlotSummary {
        contour_segments: Some(total_segments),
        gamma_opt,
        ..RfPlotSummary::default()
    });
    Ok(())
}

pub(super) fn draw_stability_circles(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    summary: &mut PlotSummary,
) -> SchemResult<()> {
    let rf = s.rf.as_ref().cloned().unwrap_or_default();
    let mut circles = rf.stability_circles.clone();
    let mut k_min = rf.rollett_k;
    let mut mu_min = rf.mu1;

    if circles.is_empty() && s.complex_series.len() >= 4 {
        let find = |needle: &str| {
            s.complex_series.iter().find(|cs| {
                let l = cs
                    .name
                    .to_ascii_lowercase()
                    .replace(['(', ')', ',', ' '], "");
                l == needle
            })
        };
        if let (Some(s11), Some(s12), Some(s21), Some(s22)) =
            (find("s11"), find("s12"), find("s21"), find("s22"))
        {
            let n = s11
                .values
                .len()
                .min(s12.values.len())
                .min(s21.values.len())
                .min(s22.values.len());
            let mut pick_idx = Vec::new();
            if n <= 5 {
                pick_idx.extend(0..n);
            } else {
                for j in 0..5 {
                    pick_idx.push(j * (n - 1) / 4);
                }
            }
            for i in 0..n {
                if let Some(st) = compute_stability_circles(
                    s11.values[i],
                    s12.values[i],
                    s21.values[i],
                    s22.values[i],
                ) {
                    k_min = Some(k_min.map_or(st.rollett_k, |m| m.min(st.rollett_k)));
                    mu_min = Some(mu_min.map_or(st.mu1, |m| m.min(st.mu1)));
                    if pick_idx.contains(&i) {
                        let f = s11.freq_hz.get(i).copied();
                        let tag = f.map_or_else(|| format!("#{i}"), |hz| si(hz, "Hz"));
                        circles.push(StabilityCircle {
                            label: format!("Src {tag}"),
                            is_source: true,
                            center: st.source_center,
                            radius: st.source_radius,
                            center_unstable: st.source_center_unstable,
                            freq_hz: f,
                        });
                        circles.push(StabilityCircle {
                            label: format!("Load {tag}"),
                            is_source: false,
                            center: st.load_center,
                            radius: st.load_radius,
                            center_unstable: st.load_center_unstable,
                            freq_hz: f,
                        });
                    }
                }
            }
        }
    }
    if circles.is_empty() && k_min.is_none() {
        return Err(invalid(
            "stability circles require rf.stability_circles or 4 complex series (s11, s12, s21, s22)",
        ));
    }

    let limit = 1.25;
    let frame = draw_smith_grid(c, s, limit, true);
    let col = c.colors;
    c.layer("stability-circles", Some(frame.clip), LayerGroup::Wires);
    let mut drawn = 0usize;
    for sc in &circles {
        if !sc.radius.is_finite()
            || !sc.center[0].is_finite()
            || !sc.center[1].is_finite()
            || sc.radius <= 0.0
        {
            continue;
        }
        let dist = sc.center[0].hypot(sc.center[1]);
        if dist - sc.radius > limit * 1.1 {
            continue;
        }
        let color = if sc.is_source {
            col.series[0]
        } else {
            col.series[1]
        };
        let pen = Pen::new(color, 1.8).dashed(if sc.is_source { &[7., 4.] } else { &[] });
        // Sample arc segments inside the `limit` clip disk (handles giant radii cleanly).
        let steps = 360usize;
        let mut seg = Vec::new();
        let tick_dir = if sc.center_unstable { -1.0 } else { 1.0 };
        let tick_len = 0.032_f64.min(sc.radius * 0.42);
        let tick_stride = if sc.radius < 0.06 {
            60
        } else if sc.radius < 0.15 {
            30
        } else {
            15
        };
        for i in 0..=steps {
            let th = TAU * (i as f64) / (steps as f64);
            let gx = sc.center[0] + sc.radius * th.cos();
            let gy = sc.center[1] + sc.radius * th.sin();
            if gx.hypot(gy) <= limit * 1.02 {
                let pt = frame.point(gx, gy);
                seg.push(pt);
                if i < steps && i % tick_stride == 0 && tick_len >= 0.008 {
                    let tx = gx + tick_dir * tick_len * th.cos();
                    let ty = gy + tick_dir * tick_len * th.sin();
                    c.line(pt, frame.point(tx, ty), Pen::new(color, 1.0));
                }
            } else if !seg.is_empty() {
                c.path(std::mem::take(&mut seg), pen);
            }
        }
        if !seg.is_empty() {
            c.path(seg, pen);
        }
        drawn += 1;
    }

    c.legend(
        [
            (
                "Source circle",
                Pen::new(col.series[0], 1.8).dashed(&[7., 4.]),
            ),
            ("Load circle", Pen::new(col.series[1], 1.8)),
            ("Unit |Γ|=1", Pen::new(col.ink, 1.4)),
        ]
        .into_iter(),
    );
    let status = match (k_min, mu_min) {
        (Some(k), _) if k > 1.0 => "Unconditional",
        (_, Some(m)) if m > 1.0 => "Unconditional",
        (Some(_), _) | (_, Some(_)) => "Conditional",
        _ => "Circles only",
    };
    c.card(
        "stability-meta",
        "Stability",
        vec![
            ("Status".into(), status.into(), None),
            (
                "min K".into(),
                k_min.map_or_else(|| "—".into(), |v| format!("{v:.3}")),
                None,
            ),
            (
                "min μ1".into(),
                mu_min.map_or_else(|| "—".into(), |v| format!("{v:.3}")),
                None,
            ),
            ("Visible".into(), format!("{drawn}/{}", circles.len()), None),
            ("Ticks".into(), "→ unstable".into(), None),
        ],
    );
    summary.rf = Some(RfPlotSummary {
        rollett_k_min: k_min,
        mu1_min: mu_min,
        ..RfPlotSummary::default()
    });
    Ok(())
}

pub(super) fn draw_dynamic_load_line(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    summary: &mut PlotSummary,
) -> SchemResult<()> {
    if s.real_series.is_empty() {
        return Err(invalid(
            "dynamic load-line requires at least one real_series with x = V and y = I",
        ));
    }
    let rf = s.rf.as_ref();
    let soa = rf.and_then(|r| r.soa_limits.as_ref());
    let mut xs = Scale::empty(false);
    let mut ys = Scale::empty(false);
    let mut v_peak = f64::NEG_INFINITY;
    let mut i_peak = f64::NEG_INFINITY;
    let mut v_min = f64::INFINITY;
    let mut i_min = f64::INFINITY;
    let mut p_peak = 0.0_f64;
    for series in &s.real_series {
        check_real(series)?;
        for (&v, &i) in series.x.iter().zip(&series.y) {
            xs.include(v);
            ys.include(i);
            v_peak = v_peak.max(v);
            v_min = v_min.min(v);
            i_peak = i_peak.max(i);
            i_min = i_min.min(i);
            p_peak = p_peak.max(v * i);
        }
    }
    if let Some(box_) = soa {
        if let Some(v) = box_.v_max {
            xs.include(v);
        }
        if let Some(v) = box_.v_min {
            xs.include(v);
        }
        if let Some(i) = box_.i_max {
            ys.include(i);
        }
        if let Some(i) = box_.i_min {
            ys.include(i);
        }
    }
    let axes = Axes {
        area: c.pane(0, 1),
        x: xs.fit(0.08)?,
        y: ys.fit(0.10)?,
    };
    let x_lbl = if s.x_label == "x" {
        "Vce / Vds (V)"
    } else {
        &s.x_label
    };
    let y_lbl = if s.y_label == "y" {
        "Ic / Id (A)"
    } else {
        &s.y_label
    };
    fn probe_unit<'a>(lbl: &'a str, fallback: &'a str) -> &'a str {
        let l = lbl.to_ascii_lowercase();
        if l.contains("v(") {
            "V"
        } else if l.contains("i(") {
            "A"
        } else if !fallback.is_empty() {
            fallback
        } else {
            axis_unit(lbl)
        }
    }
    let x_unit = probe_unit(x_lbl, "");
    let y_unit = probe_unit(
        y_lbl,
        s.real_series.first().map_or("", |r| r.unit_y.as_str()),
    );
    axes.draw(c, 0, x_lbl, x_unit, y_lbl, y_unit, true);
    let col = c.colors;

    let mut violated = false;
    if let Some(box_) = soa {
        let pen = Pen::new(col.series[1], 1.5).dashed(&[6., 4.]);
        let x0 = box_.v_min.unwrap_or(axes.x.lo);
        let x1 = box_.v_max.unwrap_or(axes.x.hi);
        let y0 = box_.i_min.unwrap_or(axes.y.lo);
        let y1 = box_.i_max.unwrap_or(axes.y.hi);
        c.path(
            [
                axes.point(x0, y0),
                axes.point(x1, y0),
                axes.point(x1, y1),
                axes.point(x0, y1),
                axes.point(x0, y0),
            ],
            pen,
        );
        if box_.v_max.is_some_and(|m| v_peak > m)
            || box_.v_min.is_some_and(|m| v_min < m)
            || box_.i_max.is_some_and(|m| i_peak > m)
            || box_.i_min.is_some_and(|m| i_min < m)
        {
            violated = true;
        }
        if let Some(pd) = box_.p_diss_max_w.filter(|&p| p > 0.0 && p.is_finite()) {
            let hpen = Pen::new(col.series[3], 1.3).dashed(&[3., 3.]);
            let v_lo = axes.x.lo.max((axes.x.hi - axes.x.lo) * 0.02);
            let v_hi = axes.x.hi.max(v_lo + 1e-6);
            let pts: Vec<_> = (0..=160)
                .filter_map(|k| {
                    let v = v_lo + (v_hi - v_lo) * (k as f64) / 160.0;
                    let i = pd / v;
                    (i >= axes.y.lo && i <= axes.y.hi).then(|| axes.point(v, i))
                })
                .collect();
            if pts.len() >= 2 {
                c.path(pts, hpen);
            }
            if p_peak > pd {
                violated = true;
            }
        }
    }

    for (idx, series) in s.real_series.iter().enumerate() {
        let pen = col.trace(idx, None);
        let pts: Vec<_> = series
            .x
            .iter()
            .zip(&series.y)
            .map(|(&v, &i)| axes.point(v, i))
            .collect();
        c.path(pts, pen);
        if let (Some(&v0), Some(&i0)) = (series.x.first(), series.y.first()) {
            c.marker(axes.point(v0, i0), pen.color);
        }
    }

    c.legend(
        s.real_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), col.trace(i, None))),
    );
    let mut rows = vec![
        ("V peak".into(), si(v_peak, "V"), None),
        ("I peak".into(), si(i_peak, "A"), None),
        ("P_inst pk".into(), si(p_peak, "W"), None),
    ];
    if let Some(box_) = soa {
        if let Some(vm) = box_.v_max {
            rows.push(("V max".into(), si(vm, "V"), None));
        }
        if let Some(im) = box_.i_max {
            rows.push(("I max".into(), si(im, "A"), None));
        }
        if let Some(pd) = box_.p_diss_max_w {
            rows.push(("Pd max".into(), si(pd, "W"), None));
        }
        rows.push((
            "SOA".into(),
            if violated { "EXCEEDED" } else { "PASS" }.into(),
            None,
        ));
    }
    c.card("loadline-meta", "Load Line", rows);
    summary.rf = Some(RfPlotSummary {
        v_peak: Some(v_peak),
        i_peak: Some(i_peak),
        soa_violated: soa.map(|_| violated),
        ..RfPlotSummary::default()
    });
    Ok(())
}

fn infer_pa_markers(series: &[RealSeries], base: Option<&PaSweepMarkers>) -> PaSweepMarkers {
    let mut m = base.cloned().unwrap_or_default();
    let find = |keys: &[&str]| {
        series.iter().find(|r| {
            let l = r.name.to_ascii_lowercase();
            keys.iter().any(|k| l.contains(k))
        })
    };
    if let Some(pout) = find(&["pout"]) {
        if m.psat_dbm.is_none() {
            m.psat_dbm = pout
                .y
                .iter()
                .copied()
                .filter(|v| v.is_finite())
                .reduce(f64::max);
        }
        if (m.ip1db_dbm.is_none() || m.op1db_dbm.is_none() || m.ss_gain_db.is_none())
            && pout.x.len() >= 2
        {
            let gains: Vec<f64> = pout.x.iter().zip(&pout.y).map(|(x, y)| y - x).collect();
            let g_ss = gains[0];
            if m.ss_gain_db.is_none() && g_ss.is_finite() {
                m.ss_gain_db = Some(g_ss);
            }
            for i in 1..gains.len() {
                if gains[i - 1] >= g_ss - 1.0 && gains[i] < g_ss - 1.0 {
                    let denom = gains[i] - gains[i - 1];
                    let t = if denom.abs() > 1e-18 {
                        ((g_ss - 1.0) - gains[i - 1]) / denom
                    } else {
                        0.0
                    };
                    let ip1 = pout.x[i - 1] + t * (pout.x[i] - pout.x[i - 1]);
                    let op1 = ip1 + g_ss - 1.0;
                    if m.ip1db_dbm.is_none() {
                        m.ip1db_dbm = Some(ip1);
                    }
                    if m.op1db_dbm.is_none() {
                        m.op1db_dbm = Some(op1);
                    }
                    break;
                }
            }
        }
    }
    if let Some(pae) = find(&["pae"])
        && m.pae_peak_pct.is_none()
        && let Some((idx, &val)) = pae
            .y
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_finite())
            .max_by(|a, b| a.1.total_cmp(b.1))
    {
        m.pae_peak_pct = Some(val);
        m.pae_peak_pin_dbm = pae.x.get(idx).copied();
    }
    m
}

pub(super) fn draw_pa_power_sweep(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    summary: &mut PlotSummary,
) -> SchemResult<()> {
    if s.real_series.is_empty() {
        return Err(invalid("PA power sweep requires at least one real_series"));
    }
    let mut xs = Scale::empty(false);
    let mut pane_buckets: [Vec<(usize, &RealSeries)>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (i, series) in s.real_series.iter().enumerate() {
        check_real(series)?;
        for &x in &series.x {
            xs.include(x);
        }
        let l = series.name.to_ascii_lowercase();
        let u = series.unit_y.trim().to_ascii_lowercase();
        let bucket = if l.contains("am_pm")
            || l.contains("am-pm")
            || l.contains("phase")
            || u == "deg"
            || u == "°"
        {
            2
        } else if l.contains("pae") || l.contains("de") || l.contains("eff") || u == "%" {
            1
        } else {
            0
        };
        pane_buckets[bucket].push((i, series));
    }
    let active: Vec<(usize, &str, &str)> = [
        (0, "Pout / Gain (dBm, dB)", "dB"),
        (1, "PAE / DE (%)", "%"),
        (2, "AM-PM (°)", "°"),
    ]
    .into_iter()
    .filter(|(b, _, _)| !pane_buckets[*b].is_empty())
    .collect();
    let x_scale = xs.fit(0.03)?;
    let markers = infer_pa_markers(
        &s.real_series,
        s.rf.as_ref().and_then(|r| r.pa_markers.as_ref()),
    );
    let col = c.colors;
    let x_lbl = if s.x_label == "x" {
        "Pin (dBm)"
    } else {
        &s.x_label
    };

    for (pi, &(b, y_lbl, y_unit)) in active.iter().enumerate() {
        let mut ys = Scale::empty(false);
        for &(_, series) in &pane_buckets[b] {
            for &y in &series.y {
                ys.include(y);
            }
        }
        let axes = Axes {
            area: c.pane(pi, active.len()),
            x: x_scale,
            y: ys.fit(0.10)?,
        };
        axes.draw(c, pi, x_lbl, "dBm", y_lbl, y_unit, pi + 1 == active.len());
        if let Some(ip1) = markers.ip1db_dbm {
            axes.guide(c, ip1, Pen::new(col.series[3], 1.1));
        }
        if let Some(pp) = markers.pae_peak_pin_dbm {
            axes.guide(c, pp, Pen::new(col.series[1], 1.1));
        }
        for &(orig_i, series) in &pane_buckets[b] {
            let pen = col.trace(orig_i, None);
            axes.trace(c, &series.x, &series.y, pen);
        }
    }

    c.legend(
        s.real_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), col.trace(i, None))),
    );
    let mut rows = Vec::new();
    if let Some(g) = markers.ss_gain_db {
        rows.push(("Gain SS".into(), format!("{} dB", decimal(g, 2)), None));
    }
    if let Some(v) = markers.ip1db_dbm {
        rows.push(("IP1dB".into(), format!("{} dBm", decimal(v, 2)), None));
    }
    if let Some(v) = markers.op1db_dbm {
        rows.push(("OP1dB".into(), format!("{} dBm", decimal(v, 2)), None));
    }
    if let Some(v) = markers.psat_dbm {
        rows.push(("Psat".into(), format!("{} dBm", decimal(v, 2)), None));
    }
    if let Some(v) = markers.pae_peak_pct {
        rows.push(("PAE pk".into(), format!("{} %", decimal(v, 2)), None));
    }
    if let Some(v) = markers.imd3_dbc {
        rows.push(("IMD3".into(), format!("{} dBc", decimal(v, 2)), None));
    }
    if let Some(v) = markers.oip3_dbm {
        rows.push(("OIP3".into(), format!("{} dBm", decimal(v, 2)), None));
    }
    if let Some(v) = markers.max_dt_k {
        rows.push(("max ΔT".into(), format!("{} K", decimal(v, 1)), None));
    }
    if !rows.is_empty() {
        c.card("pa-sweep-meta", "PA Metrics", rows);
    }
    summary.rf = Some(RfPlotSummary {
        pa_markers: Some(markers),
        ..RfPlotSummary::default()
    });
    Ok(())
}

pub(super) fn draw_polar(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    summary: &mut PlotSummary,
) -> SchemResult<()> {
    if s.complex_series.is_empty() && s.real_series.is_empty() {
        return Err(invalid("polar plot requires complex_series or real_series"));
    }
    let rf = s.rf.as_ref();
    let mut r_max = rf.and_then(|r| r.polar_max_radius).unwrap_or(0.0);
    for cs in &s.complex_series {
        check_complex(cs)?;
        for &(re, im) in &cs.values {
            r_max = r_max.max(re.hypot(im));
        }
    }
    for rs in &s.real_series {
        check_real(rs)?;
        for &mag in &rs.y {
            r_max = r_max.max(mag.abs());
        }
    }
    if r_max <= 0.0 || !r_max.is_finite() {
        r_max = 1.0;
    }
    let col = c.colors;
    let center = [(c.width - 208.) / 2., (c.height + 41.) / 2.];
    let size = (c.height - 122.).min(c.width - 304.) / 2.;
    let clip = Area {
        x: center[0] - size - 1.,
        y: center[1] - size - 1.,
        w: size * 2. + 2.,
        h: size * 2. + 2.,
    };
    let pt = |re: f64, im: f64| {
        [
            center[0] + size * (re / r_max),
            center[1] - size * (im / r_max),
        ]
    };
    c.layer("polar-grid", None, LayerGroup::Grid);
    let grid = mix(col.grid, col.muted, 0.35);
    for k in 1..=4 {
        let frac = k as f64 / 4.0;
        let rr = size * frac;
        c.ring(
            center,
            rr,
            if k == 4 {
                Pen::new(col.ink, 1.3)
            } else {
                Pen::new(grid, 0.95)
            },
        );
        let (tx, talign) = if k == 4 {
            (center[0] + rr - 4., TextAlign::Right)
        } else {
            (center[0] + rr + 3., TextAlign::Left)
        };
        c.text(
            [tx, center[1] - 4.],
            decimal(r_max * frac, 2),
            10.,
            col.muted,
            talign,
        );
    }
    for deg in (0..360).step_by(30) {
        let th = (deg as f64).to_radians();
        let x = center[0] + size * th.cos();
        let y = center[1] - size * th.sin();
        c.line(center, [x, y], Pen::new(grid, 0.85));
        let lx = center[0] + (size + 16.) * th.cos();
        let ly = center[1] - (size + 16.) * th.sin() + 4.;
        c.text(
            [lx, ly],
            format!("{deg}°"),
            10.5,
            col.muted,
            TextAlign::Center,
        );
    }
    c.layer("polar-traces", Some(clip), LayerGroup::Wires);
    let mut legend = Vec::new();
    let mut best_mag = 0.0_f64;
    let mut best_deg = 0.0_f64;
    for (i, cs) in s.complex_series.iter().enumerate() {
        let pen = col.trace(i, None);
        let pts: Vec<_> = cs
            .values
            .iter()
            .map(|&(re, im)| {
                let m = re.hypot(im);
                if m > best_mag {
                    best_mag = m;
                    best_deg = im.atan2(re).to_degrees();
                }
                pt(re, im)
            })
            .collect();
        let first = pts[0];
        let last = pts[pts.len() - 1];
        c.path(pts, pen);
        c.marker(first, pen.color);
        c.dot(last, 3.6, pen.color);
        legend.push((cs.name.as_str(), pen));
    }
    let off = s.complex_series.len();
    for (i, rs) in s.real_series.iter().enumerate() {
        let pen = col.trace(off + i, None);
        let pts: Vec<_> =
            rs.x.iter()
                .zip(&rs.y)
                .map(|(&deg, &mag)| {
                    let th = deg.to_radians();
                    if mag.abs() > best_mag {
                        best_mag = mag.abs();
                        best_deg = deg;
                    }
                    pt(mag * th.cos(), mag * th.sin())
                })
                .collect();
        c.path(pts, pen);
        legend.push((rs.name.as_str(), pen));
    }
    c.legend(legend.into_iter());
    let unit = rf.and_then(|r| r.polar_unit.as_deref()).unwrap_or("");
    c.card(
        "polar-meta",
        "Polar",
        vec![
            ("Scale".into(), si(r_max, unit), None),
            ("Max |z|".into(), si(best_mag, unit), None),
            ("Angle".into(), format!("{}°", decimal(best_deg, 1)), None),
        ],
    );
    summary.rf = Some(RfPlotSummary::default());
    Ok(())
}

/// Replay any RF/PA plot scene as borrowed [`MixedPrimitive`] commands for the interactive dock.
pub fn paint_rf_scene(
    spec: &PlotSpec,
    theme: &ThemePalette,
    mut paint: impl FnMut(f64, Option<[f64; 4]>, MixedPrimitive<'_>),
) -> SchemResult<()> {
    let (c, _) = compose(spec, theme)?;
    let rect = |a: Area| [a.x, a.y, a.right(), a.bottom()];
    for layer in &c.layers {
        for shape in &layer.shapes {
            let primitive = match shape {
                Shape::Path(p, pen) => MixedPrimitive::Path(p, pen.color, pen.width, pen.dash),
                Shape::Text(p, s, size, color, align) => {
                    MixedPrimitive::Text(*p, s, *size, *color, *align)
                }
                Shape::Rect(a, color) => MixedPrimitive::Rect(rect(*a), *color),
                Shape::Circle(p, r, pen, filled) => {
                    MixedPrimitive::Circle(*p, *r, pen.color, pen.width, *filled)
                }
            };
            paint(c.scale, layer.clip.map(rect), primitive);
        }
    }
    Ok(())
}
