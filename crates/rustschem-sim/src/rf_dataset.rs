// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Loaders for `RustSpice` large-signal RF JSON outputs (`rustspice.hb.v1`, `rustspice.pss.v1`)
//! and `rusteda.rf-sweep.v1` load-pull / source-pull / power-sweep files.
//!
//! `RustSchem` never adds a Cargo dependency on `apps/`; it parses the exact stable JSON wire
//! format emitted by `rustspice run --hb-json / --pss-json / --sweep-json`.

use std::collections::BTreeMap;
use std::f64::consts::TAU;
use std::fs;
use std::path::Path;

use num_complex::Complex64;
use rustschem_core::{ResourceLimits, SchemError, SchemResult};
use serde::{Deserialize, Serialize};

use crate::dataset::{PlotBlock, SimDataset, TraceKind, TraceVariable, TraceVector};

pub const HB_SCHEMA_V1: &str = "rustspice.hb.v1";
pub const PSS_SCHEMA_V1: &str = "rustspice.pss.v1";
pub const RF_SWEEP_SCHEMA_V1: &str = "rusteda.rf-sweep.v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HbHarmonic {
    pub index: usize,
    pub orders: Vec<i32>,
    pub freq_hz: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HbPortData {
    pub portnum: usize,
    pub z0_ohm: [f64; 2],
    #[serde(default)]
    pub a: Vec<[f64; 2]>,
    #[serde(default)]
    pub b: Vec<[f64; 2]>,
    #[serde(default)]
    pub pav_w: Option<f64>,
    #[serde(default)]
    pub pin_w: Option<f64>,
    #[serde(default)]
    pub pout_w: Option<f64>,
    #[serde(default)]
    pub harmonics_dbm: Vec<Option<f64>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HbSummary {
    #[serde(default)]
    pub pdc_w: Option<f64>,
    #[serde(default)]
    pub pout_dbm: Option<f64>,
    #[serde(default)]
    pub pin_dbm: Option<f64>,
    #[serde(default)]
    pub pin_delivered_dbm: Option<f64>,
    #[serde(default)]
    pub gain_db: Option<f64>,
    #[serde(default)]
    pub gt_db: Option<f64>,
    #[serde(default)]
    pub gp_db: Option<f64>,
    #[serde(default)]
    pub de_pct: Option<f64>,
    #[serde(default)]
    pub pae_pct: Option<f64>,
    #[serde(default)]
    pub imd3_dbc: Option<f64>,
    #[serde(default)]
    pub iip3_dbm: Option<f64>,
    #[serde(default)]
    pub oip3_dbm: Option<f64>,
    #[serde(default)]
    pub max_dt_k: Option<f64>,
    #[serde(default)]
    pub am_pm_deg: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoaViolationJson {
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub rule: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub measured: f64,
    #[serde(default)]
    pub limit: f64,
    #[serde(default)]
    pub phase_deg_or_time_s: Option<f64>,
}

/// Deserialized `rustspice.hb.v1` or `rustspice.pss.v1` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HbDatasetJson {
    pub schema: String,
    #[serde(default)]
    pub tones_hz: Vec<f64>,
    #[serde(default)]
    pub harmonics: Vec<HbHarmonic>,
    #[serde(default)]
    pub converged: bool,
    #[serde(default)]
    pub iterations: usize,
    #[serde(default)]
    pub residual_norm: f64,
    #[serde(default)]
    pub solver_mode: String,
    #[serde(default)]
    pub node_phasors: BTreeMap<String, Vec<[f64; 2]>>,
    #[serde(default)]
    pub branch_phasors: BTreeMap<String, Vec<[f64; 2]>>,
    #[serde(default)]
    pub ports: Vec<HbPortData>,
    #[serde(default)]
    pub summary: HbSummary,
    #[serde(default)]
    pub soa_violations: Vec<SoaViolationJson>,
}

impl HbDatasetJson {
    pub fn from_json_str(text: &str, label: &str) -> SchemResult<Self> {
        let doc: Self = serde_json::from_str(text)
            .map_err(|e| SchemError::InvalidJson(format!("{label}: {e}")))?;
        if doc.schema != HB_SCHEMA_V1 && doc.schema != PSS_SCHEMA_V1 {
            return Err(SchemError::InvalidJson(format!(
                "{label}: unexpected HB/PSS schema `{}`",
                doc.schema
            )));
        }
        Ok(doc)
    }

    pub fn load_path(path: &Path, limits: &ResourceLimits) -> SchemResult<Self> {
        let text = read_bounded(path, limits)?;
        Self::from_json_str(&text, &path.display().to_string())
    }

    /// Reconstruct one fundamental period (`n_samples + 1` uniform points) for single-tone HB/PSS
    /// using peak cosine phasors: `x(t) = X_0 + sum_{k>0} Re(X_k * exp(j 2 pi f_k t))`.
    #[must_use]
    pub fn reconstruct_waveform(
        &self,
        phasors: &[[f64; 2]],
        n_samples: usize,
    ) -> Option<(Vec<f64>, Vec<f64>)> {
        if self.tones_hz.len() != 1
            || self.tones_hz[0] <= 0.0
            || phasors.len() != self.harmonics.len()
        {
            return None;
        }
        let n = n_samples.clamp(16, 4096);
        let period = 1.0 / self.tones_hz[0];
        let mut ts = Vec::with_capacity(n + 1);
        let mut ys = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let t = period * (i as f64) / (n as f64);
            let mut val = 0.0;
            for (h, &[re, im]) in self.harmonics.iter().zip(phasors) {
                if h.index == 0 {
                    val += re;
                } else {
                    let ang = TAU * h.freq_hz * t;
                    val += re * ang.cos() - im * ang.sin();
                }
            }
            ts.push(t);
            ys.push(val);
        }
        Some((ts, ys))
    }

    /// Convert into a unified [`SimDataset`] containing the complex harmonic spectrum block and
    /// (for single-tone results) a reconstructed 256-sample one-period transient block.
    #[must_use]
    pub fn to_sim_dataset(&self) -> SimDataset {
        let freqs: Vec<f64> = self.harmonics.iter().map(|h| h.freq_hz).collect();
        let n_h = freqs.len();
        let mut vars = Vec::new();
        vars.push(TraceVariable {
            name: "frequency".to_owned(),
            unit: "Hz".to_owned(),
            kind: TraceKind::Frequency,
            values: TraceVector::Complex(freqs.iter().map(|&f| Complex64::new(f, 0.0)).collect()),
        });
        for (node, ph) in &self.node_phasors {
            if ph.len() == n_h {
                vars.push(TraceVariable {
                    name: format!("v({node})"),
                    unit: "V".to_owned(),
                    kind: TraceKind::Voltage,
                    values: TraceVector::Complex(
                        ph.iter().map(|&[r, i]| Complex64::new(r, i)).collect(),
                    ),
                });
            }
        }
        for (br, ph) in &self.branch_phasors {
            if ph.len() == n_h {
                vars.push(TraceVariable {
                    name: format!("i({br})"),
                    unit: "A".to_owned(),
                    kind: TraceKind::Current,
                    values: TraceVector::Complex(
                        ph.iter().map(|&[r, i]| Complex64::new(r, i)).collect(),
                    ),
                });
            }
        }
        for port in &self.ports {
            if port.a.len() == n_h {
                vars.push(TraceVariable {
                    name: format!("a{}", port.portnum),
                    unit: "sqrt(W)".to_owned(),
                    kind: TraceKind::SParam,
                    values: TraceVector::Complex(
                        port.a.iter().map(|&[r, i]| Complex64::new(r, i)).collect(),
                    ),
                });
            }
            if port.b.len() == n_h {
                vars.push(TraceVariable {
                    name: format!("b{}", port.portnum),
                    unit: "sqrt(W)".to_owned(),
                    kind: TraceKind::SParam,
                    values: TraceVector::Complex(
                        port.b.iter().map(|&[r, i]| Complex64::new(r, i)).collect(),
                    ),
                });
            }
        }
        let plot_name = if self.schema == PSS_SCHEMA_V1 {
            "Periodic Steady State"
        } else {
            "Harmonic Balance"
        };
        let mut plots = vec![PlotBlock {
            title: plot_name.to_owned(),
            plot_name: plot_name.to_owned(),
            is_complex: true,
            num_points: n_h,
            x_name: Some("frequency".to_owned()),
            variables: vars,
        }];

        if self.tones_hz.len() == 1 && self.tones_hz[0] > 0.0 && !self.harmonics.is_empty() {
            const NSAMP: usize = 256;
            let period = 1.0 / self.tones_hz[0];
            let ts: Vec<f64> = (0..=NSAMP)
                .map(|i| period * (i as f64) / (NSAMP as f64))
                .collect();
            let mut tvars = vec![TraceVariable {
                name: "time".to_owned(),
                unit: "s".to_owned(),
                kind: TraceKind::Time,
                values: TraceVector::Real(ts),
            }];
            for (node, ph) in &self.node_phasors {
                if let Some((_, ys)) = self.reconstruct_waveform(ph, NSAMP) {
                    tvars.push(TraceVariable {
                        name: format!("v({node})"),
                        unit: "V".to_owned(),
                        kind: TraceKind::Voltage,
                        values: TraceVector::Real(ys),
                    });
                }
            }
            for (br, ph) in &self.branch_phasors {
                if let Some((_, ys)) = self.reconstruct_waveform(ph, NSAMP) {
                    tvars.push(TraceVariable {
                        name: format!("i({br})"),
                        unit: "A".to_owned(),
                        kind: TraceKind::Current,
                        values: TraceVector::Real(ys),
                    });
                }
            }
            plots.push(PlotBlock {
                title: "HB Time Waveform".to_owned(),
                plot_name: "Transient Analysis".to_owned(),
                is_complex: false,
                num_points: NSAMP + 1,
                x_name: Some("time".to_owned()),
                variables: tvars,
            });
        }

        let mut metadata = BTreeMap::new();
        metadata.insert("schema".into(), self.schema.clone());
        metadata.insert("solver_mode".into(), self.solver_mode.clone());
        metadata.insert("converged".into(), self.converged.to_string());
        SimDataset {
            plots,
            touchstone: None,
            metadata,
            mixed: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RfSweepAxes {
    #[serde(default)]
    pub pin_dbm: Vec<f64>,
    #[serde(default)]
    pub freq_hz: Vec<f64>,
    #[serde(default)]
    pub gamma_load: Vec<[f64; 2]>,
    #[serde(default)]
    pub gamma_source: Vec<[f64; 2]>,
    #[serde(default)]
    pub params: BTreeMap<String, Vec<f64>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RfSweepPoint {
    #[serde(default)]
    pub pin_dbm: Option<f64>,
    #[serde(default)]
    pub freq_hz: Option<f64>,
    #[serde(default)]
    pub gamma_load: Option<[f64; 2]>,
    #[serde(default)]
    pub gamma_source: Option<[f64; 2]>,
    #[serde(default)]
    pub params: BTreeMap<String, f64>,
    #[serde(default)]
    pub converged: bool,
    #[serde(default)]
    pub pout_dbm: Option<f64>,
    #[serde(default)]
    pub gain_db: Option<f64>,
    #[serde(default)]
    pub gt_db: Option<f64>,
    #[serde(default)]
    pub gp_db: Option<f64>,
    #[serde(default)]
    pub de_pct: Option<f64>,
    #[serde(default)]
    pub pae_pct: Option<f64>,
    #[serde(default)]
    pub am_pm_deg: Option<f64>,
    #[serde(default)]
    pub imd3_dbc: Option<f64>,
    #[serde(default)]
    pub oip3_dbm: Option<f64>,
    #[serde(default)]
    pub pdc_w: Option<f64>,
    #[serde(default)]
    pub max_dt_k: Option<f64>,
    #[serde(default)]
    pub soa_violations: Vec<SoaViolationJson>,
}

impl RfSweepPoint {
    /// Return the swept complex reflection coefficient (`gamma_load` or `gamma_source`).
    #[must_use]
    pub fn gamma(&self) -> Option<[f64; 2]> {
        self.gamma_load.or(self.gamma_source)
    }

    #[must_use]
    pub fn metric(&self, name: &str) -> Option<f64> {
        match name.trim().to_ascii_lowercase().as_str() {
            "pout" | "pout_dbm" => self.pout_dbm,
            "gain" | "gain_db" => self.gain_db,
            "gt" | "gt_db" => self.gt_db,
            "gp" | "gp_db" => self.gp_db,
            "de" | "de_pct" => self.de_pct,
            "pae" | "pae_pct" => self.pae_pct,
            "am_pm" | "am_pm_deg" => self.am_pm_deg,
            "imd3" | "imd3_dbc" => self.imd3_dbc,
            "oip3" | "oip3_dbm" => self.oip3_dbm,
            "pdc" | "pdc_w" => self.pdc_w,
            "dt" | "max_dt_k" => self.max_dt_k,
            _ => None,
        }
    }

    /// `0.0` = clean, `1.0` = warning only, `2.0` = error violation.
    #[must_use]
    pub fn soa_severity(&self) -> f64 {
        let mut sev = 0.0_f64;
        for v in &self.soa_violations {
            let s = v.severity.to_ascii_lowercase();
            if s.contains("err") || s.contains("fatal") {
                return 2.0;
            }
            if s.contains("warn") {
                sev = 1.0;
            }
        }
        sev
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RfSweepOptimum {
    #[serde(default)]
    pub max_pae_pct: Option<f64>,
    #[serde(default)]
    pub gamma_opt_pae: Option<[f64; 2]>,
    #[serde(default)]
    pub max_pout_dbm: Option<f64>,
    #[serde(default)]
    pub gamma_opt_pout: Option<[f64; 2]>,
    #[serde(default)]
    pub max_gain_db: Option<f64>,
    #[serde(default)]
    pub gamma_opt_gain: Option<[f64; 2]>,
}

/// Deserialized `rusteda.rf-sweep.v1` payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RfSweepJson {
    pub schema: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub design: String,
    #[serde(default)]
    pub pdk: String,
    #[serde(default)]
    pub axes: RfSweepAxes,
    #[serde(default)]
    pub points: Vec<RfSweepPoint>,
    #[serde(default)]
    pub optimum: Option<RfSweepOptimum>,
}

impl RfSweepJson {
    pub fn from_json_str(text: &str, label: &str) -> SchemResult<Self> {
        let doc: Self = serde_json::from_str(text)
            .map_err(|e| SchemError::InvalidJson(format!("{label}: {e}")))?;
        if doc.schema != RF_SWEEP_SCHEMA_V1 {
            return Err(SchemError::InvalidJson(format!(
                "{label}: unexpected RF sweep schema `{}`",
                doc.schema
            )));
        }
        Ok(doc)
    }

    pub fn load_path(path: &Path, limits: &ResourceLimits) -> SchemResult<Self> {
        let text = read_bounded(path, limits)?;
        Self::from_json_str(&text, &path.display().to_string())
    }

    /// Return converged `[gamma_re, gamma_im, metric, severity]` rows at a fixed `pin_dbm` (when
    /// `pin_dbm` is `None`, selects the `Pin` slice that contains the maximum value of the first
    /// metric or `pae_pct`).
    #[must_use]
    pub fn pick_pin_slice(&self, pin_override: Option<f64>, metric: &str) -> Option<f64> {
        if let Some(p) = pin_override {
            return self
                .points
                .iter()
                .filter_map(|pt| pt.pin_dbm)
                .min_by(|a, b| (a - p).abs().total_cmp(&(b - p).abs()))
                .or(Some(p));
        }
        self.points
            .iter()
            .filter(|pt| pt.converged)
            .filter_map(|pt| pt.pin_dbm.zip(pt.metric(metric)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(pin, _)| pin)
            .or_else(|| self.points.iter().find_map(|pt| pt.pin_dbm))
    }

    /// Extract converged points sorted by `pin_dbm` nearest `gamma_target` (or `[0, 0]` / optimal).
    #[must_use]
    pub fn pin_sweep_at_gamma(&self, gamma_target: [f64; 2]) -> Vec<&RfSweepPoint> {
        let best_g = self
            .points
            .iter()
            .filter_map(RfSweepPoint::gamma)
            .min_by(|a, b| {
                let da = (a[0] - gamma_target[0]).hypot(a[1] - gamma_target[1]);
                let db = (b[0] - gamma_target[0]).hypot(b[1] - gamma_target[1]);
                da.total_cmp(&db)
            });
        let mut pts: Vec<&RfSweepPoint> = self
            .points
            .iter()
            .filter(|pt| {
                if !pt.converged || pt.pin_dbm.is_none() {
                    return false;
                }
                match (best_g, pt.gamma()) {
                    (Some(g), Some(pg)) => (g[0] - pg[0]).hypot(g[1] - pg[1]) <= 1e-6,
                    (None, None) => true,
                    _ => false,
                }
            })
            .collect();
        pts.sort_by(|a, b| {
            a.pin_dbm
                .unwrap_or(0.0)
                .total_cmp(&b.pin_dbm.unwrap_or(0.0))
        });
        pts
    }

    /// Convert converged points into a flat `DC transfer characteristic`-like sweep [`SimDataset`].
    #[must_use]
    pub fn to_sim_dataset(&self) -> SimDataset {
        let n = self.points.len();
        let col = |f: fn(&RfSweepPoint) -> f64| -> Vec<f64> { self.points.iter().map(f).collect() };
        let index: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let vars = vec![
            TraceVariable {
                name: "index".into(),
                unit: String::new(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(index),
            },
            TraceVariable {
                name: "pin_dbm".into(),
                unit: "dBm".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.pin_dbm.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "pout_dbm".into(),
                unit: "dBm".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.pout_dbm.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "gain_db".into(),
                unit: "dB".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.gain_db.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "pae_pct".into(),
                unit: "%".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.pae_pct.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "de_pct".into(),
                unit: "%".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.de_pct.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "am_pm_deg".into(),
                unit: "deg".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.am_pm_deg.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "pdc_w".into(),
                unit: "W".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.pdc_w.unwrap_or(f64::NAN))),
            },
            TraceVariable {
                name: "max_dt_k".into(),
                unit: "K".into(),
                kind: TraceKind::Scalar,
                values: TraceVector::Real(col(|p| p.max_dt_k.unwrap_or(f64::NAN))),
            },
        ];
        let x_name = if self.axes.gamma_load.len() <= 1 && !self.axes.pin_dbm.is_empty() {
            "pin_dbm"
        } else {
            "index"
        };
        let mut metadata = BTreeMap::new();
        metadata.insert("schema".into(), self.schema.clone());
        metadata.insert("kind".into(), self.kind.clone());
        SimDataset {
            plots: vec![PlotBlock {
                title: format!("RF Sweep ({})", self.kind),
                plot_name: "RF Sweep".into(),
                is_complex: false,
                num_points: n,
                x_name: Some(x_name.into()),
                variables: vars,
            }],
            touchstone: None,
            metadata,
            mixed: None,
        }
    }
}

/// Peek at the top-level `"schema"` string of a JSON file if it is one of our RF datasets.
#[must_use]
pub fn peek_json_schema(text: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Head {
        schema: Option<String>,
    }
    serde_json::from_str::<Head>(text).ok()?.schema
}

fn read_bounded(path: &Path, limits: &ResourceLimits) -> SchemResult<String> {
    let meta =
        fs::metadata(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
    limits.check_usize(
        "file_bytes",
        usize::try_from(meta.len()).unwrap_or(usize::MAX),
        limits.max_file_bytes,
    )?;
    fs::read_to_string(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))
}
