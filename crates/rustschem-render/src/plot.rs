// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Publication-grade Paper & Ink scientific plotter: Cartesian Waveform (pixel-bounded min-max envelope
//! mipmap for 10M+ points + dual cursors), Bode (auto DC Gain / -3 dB BW / UGBW / PM / GM),
//! RF Smith Chart (Z/Y grid, constant VSWR & Q circles), FFT spectrum (SNR/SFDR/THD/ENOB),
//! Eye Diagram, Parametric Sweep family, and Monte Carlo Histogram — all exportable to
//! Vector SVG, Vector PDF, and AA PNG.

use std::collections::BTreeMap;
use std::f64::consts::{LOG10_2, TAU};
use std::fmt::Write as _;
use std::path::Path;

use pdf_writer::types::{LineCapStyle, LineJoinStyle};
use pdf_writer::{Content, Pdf, Rect, Ref};
use rayon::prelude::*;

use rustschem_core::{SchemError, SchemResult};
use serde::{Deserialize, Serialize};

use crate::cpu_raster::RgbaImage;
use crate::theme::{Rgba8, ThemePalette};
use crate::{
    CapsulePrim, CirclePrim, DisplayList, GridSpec, LayerGroup, MathTextRun, TextAlign, TextPrim,
    TextVAlign, TriPrim, Viewport, render_cpu_rgba,
};

mod mixed;
mod rf;
pub use mixed::{
    BridgePlotMarker, BusFormat, DigitalPlotSeries, MixedPrimitive, paint_mixed_scene,
};
pub use rf::{
    ContourSet, PaSweepMarkers, RfPlotData, RfPlotSummary, SoaBox, StabilityCircle,
    StabilityResult, compute_stability_circles, paint_rf_scene,
};

/// Supported scientific plot modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlotKind {
    Mixed,
    Waveform,
    Bode,
    Smith,
    Fft,
    Eye,
    Sweep,
    Histogram,
    LoadPullSmith,
    StabilityCircles,
    DynamicLoadLine,
    PaPowerSweep,
    Polar,
}

impl PlotKind {
    pub fn parse(s: &str) -> SchemResult<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mixed" => Ok(Self::Mixed),
            "waveform" | "wave" | "tran" | "dc" | "xy" => Ok(Self::Waveform),
            "bode" | "ac" => Ok(Self::Bode),
            "smith" | "sp" | "rf" => Ok(Self::Smith),
            "fft" | "spectrum" => Ok(Self::Fft),
            "eye" => Ok(Self::Eye),
            "sweep" | "family" => Ok(Self::Sweep),
            "histogram" | "hist" | "mc" | "monte_carlo" => Ok(Self::Histogram),
            "load_pull_smith" | "loadpull" | "load_pull" | "source_pull" => Ok(Self::LoadPullSmith),
            "stability_circles" | "stability" => Ok(Self::StabilityCircles),
            "dynamic_load_line" | "load_line" | "loadline" | "iv_loop" => Ok(Self::DynamicLoadLine),
            "pa_power_sweep" | "pa_sweep" | "power_sweep" | "pin_sweep" => Ok(Self::PaPowerSweep),
            "polar" => Ok(Self::Polar),
            other => Err(SchemError::NotFound {
                kind: "plot_kind",
                name: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::Waveform => "waveform",
            Self::Bode => "bode",
            Self::Smith => "smith",
            Self::Fft => "fft",
            Self::Eye => "eye",
            Self::Sweep => "sweep",
            Self::Histogram => "histogram",
            Self::LoadPullSmith => "load_pull_smith",
            Self::StabilityCircles => "stability_circles",
            Self::DynamicLoadLine => "dynamic_load_line",
            Self::PaPowerSweep => "pa_power_sweep",
            Self::Polar => "polar",
        }
    }

    /// `true` for the five RF/PA specialized scene-replayed plot modes.
    #[must_use]
    pub const fn is_rf_special(self) -> bool {
        matches!(
            self,
            Self::LoadPullSmith
                | Self::StabilityCircles
                | Self::DynamicLoadLine
                | Self::PaPowerSweep
                | Self::Polar
        )
    }
}

/// Pre-decimated min-max envelope bin matching `rustschem_sim::EnvelopeBin` for pixel-bounded plotting.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlotEnvelopeBin {
    pub x_min: f64,
    pub x_max: f64,
    pub y_min: f64,
    pub y_max: f64,
    pub y_first: f64,
    pub y_last: f64,
}

/// Real waveform/sweep/histogram trace series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RealSeries {
    pub name: String,
    pub x: Vec<f64>,
    pub y: Vec<f64>,
    /// When present, replaces raw points for drawing and auto-ranging.
    /// Keep the raw arrays available for exact interval cursor statistics.
    #[serde(default)]
    pub envelope: Vec<PlotEnvelopeBin>,
    #[serde(default)]
    pub unit_y: String,
    #[serde(default)]
    pub axis_group: usize,
}

/// Complex frequency-domain trace series (Bode transfer function or RF reflection coefficient Gamma).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComplexSeries {
    pub name: String,
    pub freq_hz: Vec<f64>,
    /// Complex `(re, im)` values per frequency.
    pub values: Vec<(f64, f64)>,
}

/// Dual vertical cursor specification (`X1` and `X2`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DualCursorSpec {
    pub x1: f64,
    pub x2: f64,
}

/// Computed dual-cursor delta & interval statistics readout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorReadout {
    pub series_name: String,
    pub x1: f64,
    pub x2: f64,
    pub dx: f64,
    pub inv_dx: Option<f64>,
    pub y1: f64,
    pub y2: f64,
    pub dy: f64,
    pub rms: f64,
    pub avg: f64,
    pub min: f64,
    pub max: f64,
}

/// Automatically extracted Bode stability and bandwidth figures of merit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BodeMetrics {
    pub dc_gain_db: f64,
    pub bw_3db_hz: Option<f64>,
    pub ugbw_hz: Option<f64>,
    pub phase_margin_deg: Option<f64>,
    pub gain_margin_db: Option<f64>,
}

/// Point hover readout on a Smith chart (`Gamma` -> `Z`, `Y`, `RL`, `VSWR`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SmithPointReadout {
    pub freq_hz: Option<f64>,
    pub gamma_re: f64,
    pub gamma_im: f64,
    pub gamma_mag: f64,
    pub gamma_deg: f64,
    pub z_re: f64,
    pub z_im: f64,
    pub y_re: f64,
    pub y_im: f64,
    pub return_loss_db: f64,
    pub vswr: f64,
}

/// Spectral FFT summary metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FftMetrics {
    pub fundamental_hz: f64,
    pub fundamental_db: f64,
    pub snr_db: f64,
    pub sfdr_db: f64,
    pub thd_db: f64,
    pub enob: f64,
}

/// Eye diagram opening metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EyeMetrics {
    pub unit_interval_s: f64,
    pub eye_height: f64,
    pub eye_width_ui: f64,
    /// Number of two-UI windows, advanced one UI at a time.
    pub traces_folded: usize,
}

/// Monte Carlo histogram statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistogramMetrics {
    pub samples: usize,
    pub mean: f64,
    /// Sample standard deviation (n - 1 denominator).
    pub std_dev: f64,
    pub min: f64,
    pub max: f64,
    pub yield_pct: Option<f64>,
    pub cpk: Option<f64>,
}

/// Complete specification for rendering any scientific plot mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlotSpec {
    pub kind: PlotKind,
    pub title: String,
    /// FFT treats an axis labelled f, frequency, or Hz as a supplied
    /// spectrum. Otherwise it expects uniform sample times in seconds.
    pub x_label: String,
    pub y_label: String,
    pub width_px: u32,
    pub height_px: u32,
    #[serde(default)]
    pub log_x: bool,
    #[serde(default)]
    pub log_y: bool,
    #[serde(default)]
    pub real_series: Vec<RealSeries>,
    #[serde(default)]
    pub digital_series: Vec<DigitalPlotSeries>,
    #[serde(default)]
    pub bridge_markers: Vec<BridgePlotMarker>,
    #[serde(default)]
    pub time_window: Option<(f64, f64)>,
    #[serde(default)]
    pub complex_series: Vec<ComplexSeries>,
    #[serde(default)]
    pub cursors: Option<DualCursorSpec>,
    #[serde(default)]
    pub z0_ohm: f64,
    #[serde(default)]
    pub smith_show_admittance: bool,
    #[serde(default)]
    pub smith_vswr_circles: Vec<f64>,
    #[serde(default)]
    pub smith_q_circles: Vec<f64>,
    #[serde(default)]
    /// `None` estimates it from the steady-state record ([`estimate_eye_unit_interval`]),
    /// else 16 sample spacings.
    pub eye_unit_interval_s: Option<f64>,
    #[serde(default)]
    pub hist_bins: usize,
    #[serde(default)]
    pub hist_spec_low: Option<f64>,
    #[serde(default)]
    pub hist_spec_high: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rf: Option<RfPlotData>,
}

impl Default for PlotSpec {
    fn default() -> Self {
        Self {
            kind: PlotKind::Waveform,
            title: "RustSchem Plot".to_owned(),
            x_label: "x".to_owned(),
            y_label: "y".to_owned(),
            width_px: 1200,
            height_px: 720,
            log_x: false,
            log_y: false,
            real_series: Vec::new(),
            digital_series: vec![],
            bridge_markers: vec![],
            time_window: None,
            complex_series: Vec::new(),
            cursors: None,
            z0_ohm: 50.0,
            smith_show_admittance: true,
            smith_vswr_circles: vec![1.5, 2.0, 3.0],
            smith_q_circles: vec![1.0, 2.0, 5.0],
            eye_unit_interval_s: None,
            hist_bins: 24,
            hist_spec_low: None,
            hist_spec_high: None,
            rf: None,
        }
    }
}

/// Computed metrics bundle returned alongside rendered plot outputs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlotSummary {
    pub kind: Option<PlotKind>,
    #[serde(default)]
    pub cursors: Vec<CursorReadout>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub digital_cursors: BTreeMap<String, [String; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bode: Option<BodeMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fft: Option<FftMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eye: Option<EyeMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub histogram: Option<HistogramMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rf: Option<RfPlotSummary>,
}

/// Fast min-max envelope mipmap for 10M+ point plots (self-contained inside `rustschem-render`).
#[derive(Debug, Clone, PartialEq)]
pub struct PlotMipMap {
    pub base_len: usize,
    pub levels: Vec<Vec<PlotEnvelopeBin>>,
}

fn invalid(message: &str) -> SchemError {
    SchemError::InvalidOp(message.into())
}

impl PlotEnvelopeBin {
    fn sample(x: f64, y: f64) -> Self {
        Self {
            x_min: x,
            x_max: x,
            y_min: y,
            y_max: y,
            y_first: y,
            y_last: y,
        }
    }

    fn join(self, next: Self) -> Self {
        Self {
            x_min: self.x_min,
            x_max: next.x_max,
            y_min: self.y_min.min(next.y_min),
            y_max: self.y_max.max(next.y_max),
            y_first: self.y_first,
            y_last: next.y_last,
        }
    }
}

impl PlotMipMap {
    // A pair retains both raw (x,y) samples, even at duplicate timestamps.
    // Fan-out eight above the leaves keeps the upper levels below 1/7 of
    // the leaf storage (apart from rounding), with bounded work per pixel.
    const FANOUT: usize = 8;

    /// Build from finite, monotone samples. Descending sweeps are normalized
    /// to increasing x. Malformed input yields an empty hierarchy.
    #[must_use]
    pub fn build(xs: &[f64], ys: &[f64]) -> Self {
        let empty = Self {
            base_len: 0,
            levels: vec![],
        };
        let n = xs.len();
        if n == 0 || n != ys.len() {
            return empty;
        }
        let descending = xs[0] > xs[n - 1];
        const BLOCK: usize = 32_768;
        let bad = xs
            .par_chunks(BLOCK)
            .zip(ys.par_chunks(BLOCK))
            .enumerate()
            .any(|(i, (x, y))| {
                let prev = xs[(i * BLOCK).saturating_sub(1)];
                let monotone = |a: f64, b: f64| if descending { a >= b } else { a <= b };
                !monotone(prev, x[0])
                    || !x.windows(2).all(|p| monotone(p[0], p[1]))
                    || !x.iter().chain(y).all(|v| v.is_finite())
            });
        if bad {
            return empty;
        }
        let pair = |i: usize, j: usize| {
            PlotEnvelopeBin::sample(xs[i], ys[i]).join(PlotEnvelopeBin::sample(xs[j], ys[j]))
        };
        let leaves: Vec<_> = (0..n.div_ceil(2))
            .into_par_iter()
            .with_min_len(4096)
            .map(|i| {
                if descending {
                    let j = n - 1 - i * 2;
                    pair(j, j.saturating_sub(1))
                } else {
                    pair(i * 2, (i * 2 + 1).min(n - 1))
                }
            })
            .collect();
        let mut levels = vec![leaves];
        while let Some(prev) = levels.last().filter(|v| v.len() > 1) {
            let next = prev
                .par_chunks(Self::FANOUT)
                .with_min_len(1024)
                .map(|bins| {
                    bins[1..]
                        .iter()
                        .copied()
                        .fold(bins[0], PlotEnvelopeBin::join)
                })
                .collect();
            levels.push(next);
        }
        Self {
            base_len: n,
            levels,
        }
    }

    fn sample(&self, index: usize) -> PlotEnvelopeBin {
        let pair = self.levels[0][index / 2];
        if index.is_multiple_of(2) {
            PlotEnvelopeBin::sample(pair.x_min, pair.y_first)
        } else {
            PlotEnvelopeBin::sample(pair.x_max, pair.y_last)
        }
    }

    // Decompose a clipped interval into maximal aligned blocks. Only the
    // outer two bins in a query need this logarithmic walk.
    fn clipped(&self, mut i: usize, end: usize) -> Option<PlotEnvelopeBin> {
        let mut bin: Option<PlotEnvelopeBin> = None;
        while i < end {
            let bits = i.trailing_zeros().min((end - i).ilog2());
            let next = if bits == 0 {
                let sample = self.sample(i);
                i += 1;
                sample
            } else {
                let level = (bits - 1) / Self::FANOUT.ilog2();
                let shift = 1 + level * Self::FANOUT.ilog2();
                let block = *self.levels.get(level as usize)?.get(i >> shift)?;
                i += 1 << shift;
                block
            };
            bin = Some(bin.map_or(next, |b| b.join(next)));
        }
        bin
    }

    /// Inclusive viewport, exact extrema, and at most `max_bins` bins.
    /// Two binary searches plus O(log N + max_bins) reduction, independent
    /// of the number of visible samples at a fixed plotting resolution.
    #[must_use]
    pub fn query(&self, x0: f64, x1: f64, max_bins: usize) -> Vec<PlotEnvelopeBin> {
        let Some(pairs) = self.levels.first() else {
            return vec![];
        };
        if max_bins == 0
            || x0 > x1
            || x0.is_nan()
            || x1.is_nan()
            || pairs.len() != self.base_len.div_ceil(2)
        {
            return vec![];
        }
        let bound = |before: fn(f64, f64) -> bool, x| {
            let p = pairs.partition_point(|b| before(b.x_max, x));
            (2 * p + usize::from(pairs.get(p).is_some_and(|b| before(b.x_min, x))))
                .min(self.base_len)
        };
        let start = bound(|a, b| a < b, x0);
        let end = bound(|a, b| a <= b, x1);
        if start >= end {
            return vec![];
        }
        if end - start <= max_bins {
            return (start..end).map(|i| self.sample(i)).collect();
        }
        let mut width = 2;
        for level in &self.levels {
            let first = start / width;
            let last = (end - 1) / width;
            let stride = (last - first + 1).div_ceil(max_bins);
            if stride > Self::FANOUT {
                width *= Self::FANOUT;
                continue;
            }
            let Some(bins) = level.get(first..=last) else {
                return vec![];
            };
            let mut out = Vec::with_capacity(bins.len().div_ceil(stride));
            for (j, chunk) in bins.chunks(stride).enumerate() {
                let lo = (first + j * stride) * width;
                let hi = lo + chunk.len() * width;
                let bin = if lo < start || hi > end {
                    let Some(b) = self.clipped(lo.max(start), hi.min(end)) else {
                        return vec![];
                    };
                    b
                } else {
                    chunk[1..]
                        .iter()
                        .copied()
                        .fold(chunk[0], PlotEnvelopeBin::join)
                };
                out.push(bin);
            }
            return out;
        }
        vec![]
    }
}

/// Evaluate Z and Y independently to retain the open/short limits. A
/// perfect match has infinite return loss. Total reflection has infinite VSWR.
#[must_use]
pub fn smith_point_readout(
    gamma: (f64, f64),
    z0_ohm: f64,
    freq_hz: Option<f64>,
) -> SmithPointReadout {
    let (a, b) = gamma;
    let mag = a.hypot(b);
    let load = |re: f64, im: f64, scale: f64| {
        let d = (1.0 - re).powi(2) + im * im;
        if d == 0.0 {
            (f64::INFINITY, 0.0)
        } else {
            (
                scale * ((1.0 - re) * (1.0 + re) - im * im) / d,
                scale * 2.0 * im / d,
            )
        }
    };
    let (z_re, z_im) = load(a, b, z0_ohm);
    let (y_re, y_im) = load(-a, -b, z0_ohm.recip());
    SmithPointReadout {
        freq_hz,
        gamma_re: a,
        gamma_im: b,
        gamma_mag: mag,
        gamma_deg: b.atan2(a).to_degrees(),
        z_re,
        z_im,
        y_re,
        y_im,
        return_loss_db: -20.0 * mag.log10(),
        vswr: (1.0 + mag) / (1.0 - mag),
    }
}

fn check_complex(series: &ComplexSeries) -> SchemResult<()> {
    if series.values.is_empty()
        || series.values.len() != series.freq_hz.len()
        || series
            .values
            .iter()
            .any(|(a, b)| !a.is_finite() || !b.is_finite())
        || series.freq_hz.iter().any(|f| !f.is_finite() || *f < 0.0)
        || series.freq_hz.windows(2).any(|p| p[1] < p[0])
    {
        return Err(invalid(
            "expected finite complex samples and increasing nonnegative frequencies",
        ));
    }
    Ok(())
}

struct BodeResponse {
    db: Vec<f64>,
    deg: Vec<f64>,
    metrics: BodeMetrics,
    phase_crossing: Option<f64>,
}

fn bode_response(series: &ComplexSeries) -> SchemResult<BodeResponse> {
    check_complex(series)?;
    let freq = &series.freq_hz;
    let mut db = Vec::with_capacity(freq.len());
    let mut deg = Vec::with_capacity(freq.len());
    let mut previous = 0.0;
    for &(re, im) in &series.values {
        db.push(20.0 * re.hypot(im).log10());
        let mut phase = im.atan2(re).to_degrees();
        if !deg.is_empty() && (previous - phase).abs() > 180.0 {
            phase += 360.0 * ((previous - phase) / 360.0).round();
        }
        deg.push(phase);
        previous = phase;
    }
    // Interpolate both ordinates with the same fractional log-frequency
    // offset. Only the segment starting at DC has a linear frequency scale.
    let crossing = |values: &[f64], other: &[f64], target: f64| {
        if !target.is_finite() {
            return None;
        }
        for i in 0..values.len() {
            if values[i] == target {
                return Some((freq[i], other[i]));
            }
            if i == 0 {
                continue;
            }
            let (a, b) = (values[i - 1], values[i]);
            if a.is_finite()
                && b.is_finite()
                && ((a < target && b > target) || (a > target && b < target))
            {
                let t = (target - a) / (b - a);
                let (lo, hi) = (freq[i - 1], freq[i]);
                let f = if lo > 0.0 {
                    (lo.ln() + (hi.ln() - lo.ln()) * t).exp()
                } else {
                    hi * t
                };
                let y = other[i - 1] + (other[i] - other[i - 1]) * t;
                if f.is_finite() && y.is_finite() {
                    return Some((f, y));
                }
            }
        }
        None
    };
    let dc_gain_db = db[0];
    let bandwidth = crossing(&db, &deg, dc_gain_db - 10.0 * LOG10_2);
    let unity = crossing(&db, &deg, 0.0);
    let phase = crossing(&deg, &db, -180.0);
    let metrics = BodeMetrics {
        dc_gain_db,
        bw_3db_hz: bandwidth.map(|p| p.0),
        ugbw_hz: unity.map(|p| p.0),
        phase_margin_deg: unity.map(|p| 180.0 + p.1),
        gain_margin_db: phase.map(|p| -p.1),
    };
    Ok(BodeResponse {
        db,
        deg,
        metrics,
        phase_crossing: phase.map(|p| p.0),
    })
}

/// The conventional "-3 dB" bandwidth uses exact half power,
/// |H(0)| / sqrt(2), or -10 log10(2) = -3.010299956639812 dB.
/// DC gain is measured at the first sample. Missing crossings stay absent.
pub fn compute_bode_metrics(series: &ComplexSeries) -> SchemResult<BodeMetrics> {
    Ok(bode_response(series)?.metrics)
}

fn check_real(series: &RealSeries) -> SchemResult<()> {
    if series.x.is_empty()
        || series.x.len() != series.y.len()
        || !series.x.iter().chain(&series.y).all(|v| v.is_finite())
    {
        return Err(invalid(
            "expected equally sized, finite, nonempty x and y arrays",
        ));
    }
    Ok(())
}

/// Integrate the piecewise-linear interpolant, including both fractional
/// end segments. RMS uses the exact integral of the square of each line.
pub fn compute_cursor_readout(
    series: &RealSeries,
    cursors: DualCursorSpec,
) -> SchemResult<CursorReadout> {
    check_real(series)?;
    let DualCursorSpec { x1, x2 } = cursors;
    let n = series.x.len();
    let reverse = series.x[0] > series.x[n - 1];
    let at = |i: usize| {
        let j = if reverse { n - 1 - i } else { i };
        (series.x[j], series.y[j])
    };
    let (lo, hi) = (x1.min(x2), x1.max(x2));
    if !x1.is_finite()
        || !x2.is_finite()
        || lo < at(0).0
        || hi > at(n - 1).0
        || series
            .x
            .windows(2)
            .any(|p| if reverse { p[0] < p[1] } else { p[0] > p[1] })
    {
        return Err(invalid(
            "cursors require monotone raw samples covering both positions",
        ));
    }
    let bound = |x| {
        if reverse {
            n - series.x.partition_point(|&v| v > x)
        } else {
            series.x.partition_point(|&v| v <= x)
        }
    };
    let interpolate = |x| {
        let i = bound(x);
        let (a, b) = at(i - 1);
        if i == n || a == x {
            return b;
        }
        let (c, d) = at(i);
        b + (d - b) * ((x - a) / (c - a))
    };
    let (y1, y2) = (interpolate(x1), interpolate(x2));
    let (mut min, mut max) = (y1.min(y2), y1.max(y2));
    let (mut avg, mut square) = (0.0, 0.0);
    let (mut x, mut y) = (lo, interpolate(lo));
    if lo == hi {
        avg = y;
        square = y * y;
    } else {
        for (next, z) in (bound(lo)..bound(hi))
            .map(at)
            .chain([(hi, interpolate(hi))])
        {
            let weight = (next - x) / (hi - lo);
            avg += weight * (y + z) * 0.5;
            square += weight * (y * y + y * z + z * z) / 3.0;
            min = min.min(z);
            max = max.max(z);
            (x, y) = (next, z);
        }
    }
    let dx = x2 - x1;
    Ok(CursorReadout {
        series_name: series.name.clone(),
        x1,
        x2,
        dx,
        inv_dx: (dx != 0.0).then(|| dx.recip()),
        y1,
        y2,
        dy: y2 - y1,
        rms: square.sqrt(),
        avg,
        min,
        max,
    })
}

// Spectrum amplitudes are one-sided peak values. The periodic Hann window
// has a coherent gain of 1/2. Keep the entire acquisition by zero-padding.
fn fft(series: &RealSeries) -> SchemResult<(Vec<f64>, Vec<f64>)> {
    let len = series.x.len();
    if len < 8 {
        return Err(invalid("FFT needs at least eight samples"));
    }
    let dt = (series.x[len - 1] - series.x[0]) / (len - 1) as f64;
    if dt <= 0.0
        || !dt.is_finite()
        || series
            .x
            .windows(2)
            .any(|p| ((p[1] - p[0]) - dt).abs() > dt * 1e-5)
    {
        return Err(invalid("FFT needs uniform, increasing sample times"));
    }
    let n = len.next_power_of_two();
    let mean = series.y.iter().sum::<f64>() / len as f64;
    let mut buffer = vec![(0.0, 0.0); n];
    for (i, &sample) in series.y.iter().enumerate() {
        let w = 0.5 - 0.5 * (TAU * i as f64 / len as f64).cos();
        buffer[i.reverse_bits() >> (usize::BITS - n.ilog2())] = ((sample - mean) * w, 0.0);
    }
    for power in 1..=n.ilog2() {
        let width = 1 << power;
        let (sin, cos) = (-TAU / width as f64).sin_cos();
        for block in buffer.chunks_exact_mut(width) {
            let (left, right) = block.split_at_mut(width / 2);
            let (mut wr, mut wi) = (1.0, 0.0);
            for (a, b) in left.iter_mut().zip(right) {
                let (r, i) = (b.0 * wr - b.1 * wi, b.0 * wi + b.1 * wr);
                *b = (a.0 - r, a.1 - i);
                *a = (a.0 + r, a.1 + i);
                (wr, wi) = (wr * cos - wi * sin, wr * sin + wi * cos);
            }
        }
    }
    Ok((0..=n / 2)
        .map(|i| {
            let scale = if i == 0 || i == n / 2 { 2.0 } else { 4.0 };
            (
                i as f64 / (n as f64 * dt),
                buffer[i].0.hypot(buffer[i].1) * scale / len as f64,
            )
        })
        .unzip())
}

struct Spectrum {
    freq: Vec<f64>,
    db: Vec<f64>,
    metrics: FftMetrics,
}

fn spectrum(series: &RealSeries, label: &str) -> SchemResult<Spectrum> {
    check_real(series)?;
    let label = label.trim().to_ascii_lowercase();
    let direct = label.contains("freq") || label.contains("hz") || label == "f";
    let (freq, mut values) = if direct {
        if series.x[0] < 0.0 || series.x.windows(2).any(|p| p[1] <= p[0]) {
            return Err(invalid(
                "spectrum frequencies must be nonnegative and increasing",
            ));
        }
        (series.x.clone(), series.y.clone())
    } else {
        fft(series)?
    };
    let already_db = direct
        && (series.unit_y.to_ascii_lowercase().starts_with("db")
            || values.iter().any(|&v| v < 0.0));
    if !already_db {
        for v in &mut values {
            *v = 20.0 * v.max(1e-15).log10();
        }
    }
    if !freq.iter().chain(&values).all(|v| v.is_finite()) {
        return Err(invalid("non-finite spectrum"));
    }
    let peak = (0..freq.len())
        .filter(|&i| freq[i] > 0.0)
        .max_by(|&a, &b| values[a].total_cmp(&values[b]))
        .ok_or_else(|| invalid("no positive spectral frequencies"))?;
    let fundamental_hz = freq[peak];
    let fundamental_db = values[peak];
    // Integrate the Hann main lobe. Direct spectra are taken as bin powers
    // without assuming a window. Separate harmonics 2..10 from random noise.
    let radius = if direct {
        0
    } else {
        (2 * series.y.len().next_power_of_two()).div_ceil(series.y.len()) - 1
    };
    let mut harmonics = Vec::new();
    for h in 2..=10 {
        let f = h as f64 * fundamental_hz;
        if f > freq[freq.len() - 1] {
            break;
        }
        let j = freq.partition_point(|&x| x < f);
        harmonics.push(if j > 0 && f - freq[j - 1] < freq[j] - f {
            j - 1
        } else {
            j
        });
    }
    let (mut signal, mut noise, mut distortion, mut spur) = (0.0, 0.0, 0.0, 0.0_f64);
    for (i, &db) in values.iter().enumerate() {
        if freq[i] == 0.0 {
            continue;
        }
        let power = 10.0_f64.powf((db - fundamental_db) / 10.0);
        if i.abs_diff(peak) <= radius {
            signal += power;
            continue;
        }
        spur = spur.max(power);
        if harmonics.iter().any(|&j| j.abs_diff(i) <= radius) {
            distortion += power;
        } else {
            noise += power;
        }
    }
    let ratio = |power: f64| 10.0 * (power / signal).log10();
    let metrics = FftMetrics {
        fundamental_hz,
        fundamental_db,
        snr_db: -ratio(noise),
        sfdr_db: -10.0 * spur.log10(),
        thd_db: ratio(distortion),
        enob: (-ratio(noise + distortion) - 1.76) / 6.02,
    };
    Ok(Spectrum {
        freq,
        db: values,
        metrics,
    })
}

type Point = [f64; 2];

struct Eye {
    paths: Vec<Vec<Point>>,
    metrics: EyeMetrics,
    low: f64,
    high: f64,
    left: f64,
    right: f64,
}

fn eye(series: &RealSeries, ui: Option<f64>) -> SchemResult<Eye> {
    check_real(series)?;
    if series.x.len() < 2 || series.x.windows(2).any(|p| p[1] <= p[0]) {
        return Err(invalid("eye diagram needs increasing time samples"));
    }
    let ui = ui
        .or_else(|| estimate_eye_unit_interval(&series.x, &series.y))
        .unwrap_or(16.0 * (series.x[1] - series.x[0]));
    if !ui.is_finite() || ui <= 0.0 {
        return Err(invalid("unit interval must be positive"));
    }
    let (min, max) = extents(&series.y);
    let mid = min.midpoint(max);
    let (mut low, mut high) = (f64::NEG_INFINITY, f64::INFINITY);
    let (mut left, mut right) = (0.0_f64, 1.0_f64);
    let mut paths = Vec::new();
    let mut path = vec![[0.0, series.y[0]]];
    let mut t0 = 0.0;
    for i in 1..series.x.len() {
        let t1 = (series.x[i] - series.x[0]) / ui;
        if !t1.is_finite() || t1 - t0 > 1.0 {
            return Err(invalid("eye samples must resolve each UI"));
        }
        let (a, b) = (series.y[i - 1], series.y[i]);
        let at = |t: f64| a + (b - a) * ((t - t0) / (t1 - t0));
        let center = (t0 - 0.5).floor() + 1.5;
        if center <= t1 {
            let level = at(center);
            if level >= mid {
                high = high.min(level);
            } else {
                low = low.max(level);
            }
        }
        if (a < mid && b >= mid) || (a > mid && b <= mid) {
            let cross = (t0 + (t1 - t0) * ((mid - a) / (b - a))).rem_euclid(1.0);
            if cross <= 0.5 {
                left = left.max(cross);
            } else {
                right = right.min(cross);
            }
        }
        let edge = t0.floor() + 1.0;
        if edge <= t1 {
            let y = at(edge);
            path.push([1.0, y]);
            paths.push(std::mem::replace(&mut path, vec![[0.0, y]]));
        }
        if t1 != edge {
            path.push([t1.fract(), b]);
        }
        t0 = t1;
    }
    if path.len() > 1 {
        paths.push(path);
    }
    if !low.is_finite() || !high.is_finite() {
        return Err(invalid(
            "eye needs both logic levels at the center of the UI",
        ));
    }
    if paths.len() < 2 {
        return Err(invalid("eye diagram requires at least two intervals"));
    }
    let metrics = EyeMetrics {
        unit_interval_s: ui,
        eye_height: high - low,
        eye_width_ui: right - left,
        traces_folded: paths.len() - 1,
    };
    Ok(Eye {
        paths,
        metrics,
        low,
        high,
        left,
        right,
    })
}

/// Fraction of the record treated as start-up (power-on flatline, oscillator build-up) and
/// ignored by [`estimate_eye_unit_interval`] / [`estimate_steady_period`].
const STARTUP_FRACTION: f64 = 0.4;

/// Mid-level crossings `(time, rising)` of the steady-state window `[t0 + 0.4 (t1 - t0), t1]`
/// (the whole record when that window is too short), with 10 % hysteresis so ringing and
/// start-up glitches never register as edges.
fn steady_crossings(x: &[f64], y: &[f64]) -> Vec<(f64, bool)> {
    let len = x.len().min(y.len());
    if len < 4 {
        return Vec::new();
    }
    let (t0, t1) = (x[0], x[len - 1]);
    let scan = |start: usize| -> Vec<(f64, bool)> {
        let (lo, hi) = extents(&y[start..len]);
        if !lo.is_finite() || !hi.is_finite() || hi <= lo {
            return Vec::new();
        }
        let mid = lo.midpoint(hi);
        let band = 0.1 * (hi - lo);
        let mut state: Option<bool> = None;
        let mut out = Vec::new();
        // Last sample index on each side of `mid` (for interpolating the crossing time).
        let mut last_low: Option<usize> = None;
        let mut last_high: Option<usize> = None;
        for i in start..len {
            let v = y[i];
            if !v.is_finite() || !x[i].is_finite() {
                continue;
            }
            if v < mid {
                last_low = Some(i);
            } else {
                last_high = Some(i);
            }
            let next = if v > mid + band {
                Some(true)
            } else if v < mid - band {
                Some(false)
            } else {
                None
            };
            let (Some(level), Some(prev)) = (next, state) else {
                if next.is_some() {
                    state = next;
                }
                continue;
            };
            if level != prev {
                // Interpolate the mid crossing just after the last sample on the old side.
                let j = if level { last_low } else { last_high };
                if let Some(j) = j.filter(|&j| j + 1 < len) {
                    let (a, b) = (y[j], y[j + 1]);
                    let f = if b == a {
                        0.0
                    } else {
                        ((mid - a) / (b - a)).clamp(0.0, 1.0)
                    };
                    out.push((x[j] + f * (x[j + 1] - x[j]), level));
                }
                state = Some(level);
            }
        }
        out
    };
    let start = x[..len].partition_point(|&t| t < t0 + STARTUP_FRACTION * (t1 - t0));
    let steady = if len - start >= 8 {
        scan(start)
    } else {
        Vec::new()
    };
    if steady.len() >= 3 { steady } else { scan(0) }
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.retain(|d| d.is_finite() && *d > 0.0);
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(v[v.len() / 2])
}

/// Steady-state period of a periodic (clock / oscillator) signal: the median spacing of
/// rising mid-level crossings after the start-up window, accepted only when every period is
/// within 10 % of the median. `None` for aperiodic data or too few edges.
#[must_use]
pub fn estimate_steady_period(x: &[f64], y: &[f64]) -> Option<f64> {
    let rising: Vec<f64> = steady_crossings(x, y)
        .into_iter()
        .filter_map(|(t, up)| up.then_some(t))
        .collect();
    if rising.len() < 3 {
        return None;
    }
    let periods: Vec<f64> = rising.windows(2).map(|w| w[1] - w[0]).collect();
    let period = median(periods.clone())?;
    periods
        .iter()
        .all(|p| (p - period).abs() <= 0.1 * period)
        .then_some(period)
}

/// Eye-diagram unit interval estimated from the steady-state part of the record (the first
/// 40 % is ignored so a start-up flatline or build-up glitch cannot win). A periodic clock /
/// oscillator locks onto its steady period `T` and folds at the `1010` bit time `T / 2`, so
/// both logic levels appear at the eye center; aperiodic data uses the typical shortest
/// crossing spacing (mean of spacings near the 20th percentile).
#[must_use]
pub fn estimate_eye_unit_interval(x: &[f64], y: &[f64]) -> Option<f64> {
    if let Some(period) = estimate_steady_period(x, y) {
        return Some(0.5 * period);
    }
    let edges = steady_crossings(x, y);
    let mut spacings: Vec<f64> = edges
        .windows(2)
        .map(|w| w[1].0 - w[0].0)
        .filter(|d| d.is_finite() && *d > 0.0)
        .collect();
    if spacings.is_empty() {
        return None;
    }
    spacings.sort_by(f64::total_cmp);
    let q = spacings[(spacings.len() - 1) / 5];
    let near: Vec<f64> = spacings
        .iter()
        .copied()
        .filter(|d| (0.75 * q..=1.25 * q).contains(d))
        .collect();
    Some(near.iter().sum::<f64>() / near.len().max(1) as f64).filter(|u| *u > 0.0)
}

fn nice_ceil(v: f64) -> f64 {
    if !(v.is_finite() && v > 0.0) {
        return v;
    }
    let p = 10f64.powf(v.log10().floor());
    [1.0, 1.2, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0]
        .into_iter()
        .map(|m| m * p)
        .find(|c| *c >= v * (1.0 - 1e-12))
        .unwrap_or(10.0 * p)
}

/// Default upper frequency of an FFT view: when the Nyquist frequency exceeds 20x the detected
/// fundamental (e.g. a 3.6 GHz ring oscillator sampled to 800 GHz), cap the axis at a clean
/// rounded value of about 10.5x-13x the fundamental so at least 10 harmonics stay visible
/// instead of squashing the spectrum into the leftmost few percent. `None` keeps the full
/// range.
#[must_use]
pub fn fft_auto_x_max(freq: &[f64], db: &[f64]) -> Option<f64> {
    let n = freq.len().min(db.len());
    let peak = (0..n)
        .filter(|&i| freq[i] > 0.0 && db[i].is_finite())
        .max_by(|&a, &b| db[a].total_cmp(&db[b]))?;
    let f0 = freq[peak];
    let nyquist = *freq[..n].last()?;
    if !(f0 > 0.0 && nyquist > 20.0 * f0) {
        return None;
    }
    Some(nice_ceil(10.5 * f0).min(nyquist))
}

/// Axis caption and unit for an x label: `temp-sweep` / `temp` become `Temperature` in `°C`.
fn x_axis_caption(label: &str) -> (String, &str) {
    if label.to_ascii_lowercase().contains("temp") {
        ("Temperature (°C)".to_owned(), "°C")
    } else {
        (label.to_owned(), axis_unit(label))
    }
}

fn extents(data: &[f64]) -> (f64, f64) {
    data.iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &v| {
            (a.min(v), b.max(v))
        })
}

fn histogram(spec: &PlotSpec, series: &RealSeries) -> SchemResult<HistogramMetrics> {
    let ys = &series.y;
    let (lo, hi) = (spec.hist_spec_low, spec.hist_spec_high);
    if ys.is_empty()
        || ys.iter().any(|v| !v.is_finite())
        || lo.into_iter().chain(hi).any(|v| !v.is_finite())
        || matches!((lo,hi),(Some(a),Some(b)) if a>b)
    {
        return Err(invalid(
            "histogram needs finite samples and ordered specification limits",
        ));
    }
    let (mut mean, mut m2, mut pass) = (0.0, 0.0, 0usize);
    for (i, &v) in ys.iter().enumerate() {
        let d = v - mean;
        mean += d / (i + 1) as f64;
        m2 += d * (v - mean);
        pass += usize::from(lo.is_none_or(|a| v >= a) && hi.is_none_or(|b| v <= b));
    }
    let (min, max) = extents(ys);
    let std_dev = (m2 / ys.len().saturating_sub(1).max(1) as f64).sqrt();
    let yield_pct = lo.or(hi).map(|_| 100.0 * pass as f64 / ys.len() as f64);
    let cpk = if std_dev > 0.0 {
        lo.map(|a| mean - a)
            .into_iter()
            .chain(hi.map(|b| b - mean))
            .reduce(f64::min)
            .map(|d| d / (3.0 * std_dev))
    } else {
        None
    };
    Ok(HistogramMetrics {
        samples: ys.len(),
        mean,
        std_dev,
        min,
        max,
        yield_pct,
        cpk,
    })
}
// All backends consume the same paper-space scene. Coordinates have a
// top-left origin, with a uniform scale for compact panel thumbnails.
#[derive(Clone, Copy)]
struct Pen {
    color: Rgba8,
    width: f64,
    dash: &'static [f64],
}

impl Pen {
    fn new(color: Rgba8, width: f64) -> Self {
        Self {
            color,
            width,
            dash: &[],
        }
    }
    fn dashed(self, dash: &'static [f64]) -> Self {
        Self { dash, ..self }
    }
}

fn rgb(hex: u32) -> Rgba8 {
    Rgba8::rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

fn mix(a: Rgba8, b: Rgba8, t: f64) -> Rgba8 {
    Rgba8(std::array::from_fn(|i| {
        (f64::from(a.0[i]) * (1.0 - t) + f64::from(b.0[i]) * t).round() as u8
    }))
}

#[derive(Clone, Copy)]
struct Palette {
    paper: Rgba8,
    ink: Rgba8,
    muted: Rgba8,
    grid: Rgba8,
    panel: Rgba8,
    series: [Rgba8; 6],
    mono: bool,
    dark: bool,
}

impl Palette {
    fn new(theme: &ThemePalette) -> Self {
        let mono = theme.name == "publication-bw";
        let dark = theme.is_dark;
        let (ink, muted, grid, panel) = match theme.name.as_str() {
            "publication-bw" => (rgb(0x101010), rgb(0x363636), rgb(0xdddddd), rgb(0xffffff)),
            "paper-light" => (rgb(0x181a1f), rgb(0x4a505c), rgb(0xe0ddd4), rgb(0xffffff)),
            _ => (
                theme.ink_text_primary,
                theme.ink_text_param,
                theme.grid_major,
                theme.chrome_panel,
            ),
        };
        let series = if mono {
            [0x101010, 0x444444, 0x242424, 0x555555, 0x191919, 0x373737]
        } else if dark {
            [0x87baff, 0xff8989, 0x68dfa9, 0xffba70, 0xbda2ff, 0x5cdbdf]
        } else {
            [0x0b57d0, 0xc62828, 0x16794f, 0xb45309, 0x6d28d9, 0x0f766e]
        };
        Self {
            paper: theme.canvas_paper,
            ink,
            muted,
            grid,
            panel,
            series: series.map(rgb),
            mono,
            dark,
        }
    }

    fn trace(self, i: usize, sweep: Option<usize>) -> Pen {
        const PATTERNS: [&[f64]; 6] = [
            &[],
            &[8., 4.],
            &[2., 3.],
            &[9., 3., 2., 3.],
            &[5., 3.],
            &[12., 4., 3., 4.],
        ];
        let color = match sweep {
            Some(n) if !self.mono && n > 1 => {
                mix(self.series[0], self.series[3], i as f64 / (n - 1) as f64)
            }
            _ => self.series[i % 6],
        };
        let dash = if self.mono { PATTERNS[i % 6] } else { &[] };
        Pen::new(color, 1.8).dashed(dash)
    }
}

#[derive(Clone, Copy)]
struct Area {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Area {
    fn right(self) -> f64 {
        self.x + self.w
    }
    fn bottom(self) -> f64 {
        self.y + self.h
    }
    fn outline(self) -> [Point; 5] {
        [
            [self.x, self.y],
            [self.right(), self.y],
            [self.right(), self.bottom()],
            [self.x, self.bottom()],
            [self.x, self.y],
        ]
    }
}

enum Shape {
    Path(Vec<Point>, Pen),
    Rect(Area, Rgba8),
    Circle(Point, f64, Pen, bool),
    Text(Point, String, f64, Rgba8, TextAlign),
}

struct Layer {
    id: String,
    clip: Option<Area>,
    rank: LayerGroup,
    shapes: Vec<Shape>,
}

struct PlotCanvas {
    width: f64,
    height: f64,
    scale: f64,
    colors: Palette,
    layers: Vec<Layer>,
    sidebar_y: f64,
    row_height: f64,
}

impl PlotCanvas {
    fn new(spec: &PlotSpec, theme: &ThemePalette) -> SchemResult<Self> {
        let (w, h) = (f64::from(spec.width_px), f64::from(spec.height_px));
        if w == 0.0 || h == 0.0 || w * h > 100_000_000.0 || w.max(h) > 65_536.0 {
            return Err(invalid("invalid plot dimensions"));
        }
        let (cards, rows) = match spec.kind {
            PlotKind::Mixed => (
                2,
                5 + (spec.real_series.len() + spec.digital_series.len()) * 2,
            ),
            PlotKind::Waveform | PlotKind::Sweep if spec.cursors.is_some() => {
                (2, spec.real_series.len() + 11)
            }
            PlotKind::Waveform | PlotKind::Sweep => (1, spec.real_series.len()),
            PlotKind::Bode => (2, spec.complex_series.len() + 5),
            PlotKind::Smith => (3, spec.complex_series.len() + 5),
            PlotKind::Fft => (2, spec.real_series.len() + 6),
            PlotKind::Eye => (1, 4),
            PlotKind::Histogram => (1, 7),
            PlotKind::LoadPullSmith => (
                2,
                spec.rf.as_ref().map_or(0, |r| r.contours.len()) + spec.complex_series.len() + 7,
            ),
            PlotKind::StabilityCircles => (2, 8),
            PlotKind::DynamicLoadLine => (2, spec.real_series.len() + 7),
            PlotKind::PaPowerSweep => (2, spec.real_series.len() + 8),
            PlotKind::Polar => (2, spec.complex_series.len() + spec.real_series.len() + 3),
        };
        let row_height = if h < 500. { 17. } else { 21. };
        let needed = (62. + 48. * cards as f64 + row_height * rows as f64).max(380.);
        let needed = if spec.kind == PlotKind::Mixed {
            needed.max(230. + mixed::lane_count(spec) as f64 * 28.)
        } else {
            needed
        };
        let scale = (w / 680.0).min(h / needed).min(1.0);
        let (width, height) = (w / scale, h / scale);
        let colors = Palette::new(theme);
        let mut c = Self {
            width,
            height,
            scale,
            colors,
            layers: vec![],
            sidebar_y: 62.0,
            row_height,
        };
        c.layer("header", None, LayerGroup::Grid);
        c.text([24., 32.], &spec.title, 21., colors.ink, TextAlign::Left);
        c.text(
            [width - 22., 30.],
            spec.kind.as_str().to_ascii_uppercase(),
            12.,
            colors.muted,
            TextAlign::Right,
        );
        c.line([22., 46.], [width - 22., 46.], Pen::new(colors.grid, 1.));
        Ok(c)
    }

    fn layer(&mut self, id: impl Into<String>, clip: Option<Area>, rank: LayerGroup) {
        self.layers.push(Layer {
            id: id.into(),
            clip,
            rank,
            shapes: vec![],
        });
    }
    fn push(&mut self, shape: Shape) {
        self.layers
            .last_mut()
            .expect("header layer")
            .shapes
            .push(shape);
    }
    fn path(&mut self, points: impl Into<Vec<Point>>, pen: Pen) {
        let points = points.into();
        if points.len() > 1 {
            self.push(Shape::Path(points, pen));
        } else if let Some(&p) = points.first() {
            self.dot(p, 2., pen.color);
        }
    }
    fn line(&mut self, a: Point, b: Point, pen: Pen) {
        self.path([a, b], pen);
    }
    fn dot(&mut self, p: Point, r: f64, color: Rgba8) {
        self.push(Shape::Circle(p, r, Pen::new(color, 0.), true));
    }
    fn ring(&mut self, p: Point, r: f64, pen: Pen) {
        self.push(Shape::Circle(p, r, pen, false));
    }
    fn marker(&mut self, p: Point, color: Rgba8) {
        self.dot(p, 4.0, self.colors.paper);
        self.ring(p, 3.8, Pen::new(color, 1.8));
    }
    fn text(&mut self, p: Point, s: impl Into<String>, size: f64, color: Rgba8, align: TextAlign) {
        self.push(Shape::Text(p, s.into(), size, color, align));
    }

    fn pane(&self, i: usize, n: usize) -> Area {
        let pitch = (self.height - 98.) / n as f64;
        Area {
            x: 92.,
            y: 80. + i as f64 * pitch,
            w: self.width - 336.,
            h: pitch - 40.,
        }
    }

    fn card(&mut self, id: &str, title: &str, rows: Vec<(String, String, Option<Pen>)>) {
        let col = self.colors;
        let y = self.sidebar_y;
        let x = self.width - 208.;
        let dy = self.row_height;
        let area = Area {
            x,
            y,
            w: 186.,
            h: 36. + rows.len() as f64 * dy,
        };
        self.layer(id, None, LayerGroup::Annotations);
        self.push(Shape::Rect(area, col.panel));
        self.path(area.outline(), Pen::new(col.grid, 1.));
        self.text([x + 11., y + 20.], title, 12., col.ink, TextAlign::Left);
        for (i, (key, value, pen)) in rows.into_iter().enumerate() {
            let base = y + 21. + dy * (i + 1) as f64;
            let mut start = x + 11.;
            if let Some(pen) = pen {
                self.line([start, base - 4.], [start + 23., base - 4.], pen);
                start += 31.;
            }
            self.text([start, base], key, 12., col.muted, TextAlign::Left);
            self.text([x + 175., base], value, 12., col.ink, TextAlign::Right);
        }
        self.sidebar_y = area.bottom() + 12.;
    }

    fn legend<'a>(&mut self, items: impl Iterator<Item = (&'a str, Pen)>) {
        let rows = items
            .map(|(name, pen)| (name.to_owned(), String::new(), Some(pen)))
            .collect();
        self.card("legend", "Traces", rows);
    }

    fn badge<const N: usize>(&mut self, id: &str, title: &str, items: [(&str, String); N]) {
        self.card(
            id,
            title,
            items
                .into_iter()
                .map(|(key, value)| (key.into(), value, None))
                .collect(),
        );
    }
}

fn decimal(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value.abs() < 0.5 * 10.0_f64.powi(-(digits as i32)) {
        return "0".into();
    }
    let s = format!("{value:.digits$}");
    if digits == 0 {
        s
    } else {
        s.trim_end_matches('0').trim_end_matches('.').into()
    }
}

fn si(v: f64, unit: &str) -> String {
    let exp = if v == 0.0
        || !v.is_finite()
        || matches!(unit, "dB" | "dBm" | "dBc" | "°" | "°C" | "UI" | "%" | "deg")
    {
        0
    } else {
        ((v.abs().log10() / 3.0).floor() as i32).clamp(-5, 5)
    };
    let prefix = ["f", "p", "n", "µ", "m", "", "k", "M", "G", "T", "P"][(exp + 5) as usize];
    let num = decimal(v / 10.0_f64.powi(3 * exp), 3);
    format!("{num} {prefix}{unit}").trim_end().to_owned()
}

fn axis_unit(label: &str) -> &str {
    let label = label.trim();
    if let Some((_, u)) = label.rsplit_once(['(', '[']) {
        return u.trim_end_matches([')', ']']);
    }
    match label.to_ascii_lowercase().as_str() {
        "time" | "t" | "s" => "s",
        "freq" | "frequency" | "hz" => "Hz",
        "voltage" | "v" => "V",
        "current" | "a" => "A",
        _ => "",
    }
}

#[derive(Clone, Copy)]
struct Scale {
    lo: f64,
    hi: f64,
    log: bool,
    integer_ticks: bool,
}

impl Scale {
    fn empty(log: bool) -> Self {
        Self {
            lo: f64::INFINITY,
            hi: f64::NEG_INFINITY,
            log,
            integer_ticks: false,
        }
    }
    fn include(&mut self, v: f64) {
        if v.is_finite() && (!self.log || v > 0.) {
            self.lo = self.lo.min(v);
            self.hi = self.hi.max(v);
        }
    }
    fn fit(mut self, margin: f64) -> SchemResult<Self> {
        if self.lo > self.hi {
            return Err(invalid("no plottable values on axis"));
        }
        if self.log {
            self.lo = self.lo.log10();
            self.hi = self.hi.log10();
        }
        let pad = if self.lo == self.hi {
            if self.log {
                0.5
            } else if self.lo == 0.0 {
                1.0
            } else {
                self.lo.abs() * 0.1
            }
        } else {
            (self.hi - self.lo) * margin
        };
        self.lo -= pad;
        self.hi += pad;
        if !(self.hi - self.lo).is_finite() || self.lo == self.hi {
            return Err(invalid("axis range overflow"));
        }
        Ok(self)
    }
    fn span(lo: f64, hi: f64) -> Self {
        Self {
            lo,
            hi,
            log: false,
            integer_ticks: false,
        }
    }
    fn pos(self, v: f64) -> f64 {
        let v = if self.log { v.log10() } else { v };
        (v - self.lo) / (self.hi - self.lo)
    }

    fn ticks(self, count: usize) -> Vec<f64> {
        let range = self.hi - self.lo;
        let raw = range / count.max(2) as f64;
        let power = 10.0_f64.powf(raw.log10().floor());
        let nice = [1., 2., 2.5, 5., 10.]
            .into_iter()
            .find(|k| k * power >= raw)
            .unwrap_or(10.);
        let step = if self.log && range >= 1.0 {
            raw.ceil()
        } else if self.integer_ticks {
            (nice * power).ceil().max(1.)
        } else {
            nice * power
        };
        let first = (self.lo / step - 1e-10).ceil();
        (0..=count + 1)
            .map(|i| (first + i as f64) * step)
            .take_while(|&v| v <= self.hi + step * 1e-10)
            .map(|v| if self.log { 10.0_f64.powf(v) } else { v })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Axes {
    area: Area,
    x: Scale,
    y: Scale,
}

impl Axes {
    fn px(self, x: f64) -> f64 {
        self.area.x + self.x.pos(x) * self.area.w
    }
    fn py(self, y: f64) -> f64 {
        self.area.bottom() - self.y.pos(y) * self.area.h
    }
    fn point(self, x: f64, y: f64) -> Point {
        [self.px(x), self.py(y)]
    }

    fn draw(
        self,
        c: &mut PlotCanvas,
        id: usize,
        x_label: &str,
        x_unit: &str,
        y_label: &str,
        y_unit: &str,
        last: bool,
    ) {
        let a = self.area;
        let col = c.colors;
        let grid = Pen::new(col.grid, 0.9);
        let ink = Pen::new(col.ink, 1.15);
        c.layer(format!("axes-{id}"), None, LayerGroup::Grid);
        c.text([a.x, a.y - 11.], y_label, 13., col.ink, TextAlign::Left);
        for tick in self.x.ticks((a.w / 85.) as usize) {
            let x = self.px(tick);
            c.line([x, a.y], [x, a.bottom()], grid);
            c.line([x, a.bottom()], [x, a.bottom() + 4.], ink);
            if last {
                c.text(
                    [x, a.bottom() + 19.],
                    si(tick, x_unit),
                    12.,
                    col.muted,
                    TextAlign::Center,
                );
            }
        }
        for tick in self.y.ticks((a.h / 46.) as usize) {
            let y = self.py(tick);
            c.line([a.x, y], [a.right(), y], grid);
            c.line([a.x - 4., y], [a.x, y], ink);
            c.text(
                [a.x - 10., y + 4.],
                si(tick, y_unit),
                12.,
                col.muted,
                TextAlign::Right,
            );
        }
        c.path(
            [[a.x, a.y], [a.x, a.bottom()], [a.right(), a.bottom()]],
            ink,
        );
        if last {
            c.text(
                [a.x + a.w / 2., a.bottom() + 43.],
                x_label,
                14.,
                col.ink,
                TextAlign::Center,
            );
        }
        c.layer(format!("data-{id}"), Some(a), LayerGroup::Wires);
    }

    fn guide(self, c: &mut PlotCanvas, x: f64, pen: Pen) {
        let px = self.px(x);
        if (self.area.x..=self.area.right()).contains(&px) {
            c.line(
                [px, self.area.y],
                [px, self.area.bottom()],
                pen.dashed(&[5., 4.]),
            );
        }
    }

    fn envelope(self, c: &mut PlotCanvas, bins: &[PlotEnvelopeBin], pen: Pen) {
        let mut points = Vec::with_capacity(4 * bins.len());
        for b in bins {
            if (self.x.log && b.x_max <= 0.) || (self.y.log && b.y_max <= 0.) {
                c.path(std::mem::take(&mut points), pen);
                continue;
            }
            let x = self.px(b.x_min).max(self.area.x).midpoint(self.px(b.x_max));
            // Enter each column at y_first, stroke the full vertical
            // envelope, then connect y_last to the next y_first.
            for v in [b.y_first, b.y_min, b.y_max, b.y_last] {
                let p = [x, self.py(v).min(self.area.bottom())];
                if points.last() != Some(&p) {
                    points.push(p);
                }
            }
        }
        c.path(points, pen);
    }

    fn trace(self, c: &mut PlotCanvas, xs: &[f64], ys: &[f64], pen: Pen) {
        let dense = xs.len() > 2 * self.area.w.ceil() as usize;
        let mut points = Vec::new();
        let mut bins: Vec<PlotEnvelopeBin> = vec![];
        let mut column = None;
        for (&x, &y) in xs.iter().zip(ys) {
            if (self.x.log && x <= 0.0) || (self.y.log && y <= 0.0) || !y.is_finite() {
                if dense {
                    self.envelope(c, &bins, pen);
                    bins.clear();
                    column = None;
                } else {
                    c.path(std::mem::take(&mut points), pen);
                }
                continue;
            }
            if dense {
                let pixel = self.px(x).floor() as i64;
                let b = PlotEnvelopeBin::sample(x, y);
                if column == Some(pixel) {
                    let last = bins.last_mut().expect("current column");
                    *last = last.join(b);
                } else {
                    bins.push(b);
                    column = Some(pixel);
                }
            } else {
                points.push(self.point(x, y));
            }
        }
        if dense {
            self.envelope(c, &bins, pen);
        } else {
            c.path(points, pen);
        }
    }
}

fn optional(v: Option<f64>, unit: &str) -> String {
    v.map_or_else(|| "n/a".into(), |x| si(x, unit))
}

fn draw_waveform(c: &mut PlotCanvas, s: &PlotSpec, summary: &mut PlotSummary) -> SchemResult<()> {
    let palette = c.colors;
    let sweep = (s.kind == PlotKind::Sweep).then_some(s.real_series.len());
    let mut groups = BTreeMap::new();
    let mut xrange = Scale::empty(s.log_x);
    let (x_caption, x_unit) = x_axis_caption(&s.x_label);
    for (i, series) in s.real_series.iter().enumerate() {
        let (ys, ids) = groups
            .entry(series.axis_group)
            .or_insert_with(|| (Scale::empty(s.log_y), vec![]));
        ids.push(i);
        if series.envelope.is_empty() {
            check_real(series)?;
            for (&x, &y) in series.x.iter().zip(&series.y) {
                if (!s.log_x || x > 0.) && (!s.log_y || y > 0.) {
                    xrange.include(x);
                    ys.include(y);
                }
            }
        } else {
            for b in &series.envelope {
                if ![b.x_min, b.x_max, b.y_min, b.y_max, b.y_first, b.y_last]
                    .iter()
                    .all(|v| v.is_finite())
                    || b.x_min > b.x_max
                    || b.y_min > b.y_max
                    || !(b.y_min..=b.y_max).contains(&b.y_first)
                    || !(b.y_min..=b.y_max).contains(&b.y_last)
                {
                    return Err(invalid("invalid waveform envelope bin"));
                }
                xrange.include(b.x_min);
                xrange.include(b.x_max);
                for y in [b.y_min, b.y_max, b.y_first, b.y_last] {
                    ys.include(y);
                }
            }
        }
        if let Some(cursor) = s.cursors {
            summary
                .cursors
                .push(compute_cursor_readout(series, cursor)?);
        }
    }
    let x = xrange.fit(0.)?;
    let n = groups.len();
    if c.pane(0, n).h < 25. {
        return Err(invalid("too many stacked panes for the requested height"));
    }
    for (k, (y, ids)) in groups.values().enumerate() {
        let axes = Axes {
            area: c.pane(k, n),
            x,
            y: y.fit(0.08)?,
        };
        let first = &s.real_series[ids[0]];
        let label = if n == 1 {
            s.y_label.as_str()
        } else {
            &first.name
        };
        axes.draw(c, k, &x_caption, x_unit, label, &first.unit_y, k + 1 == n);
        for &i in ids {
            let series = &s.real_series[i];
            let pen = palette.trace(i, sweep);
            if series.envelope.is_empty() {
                axes.trace(c, &series.x, &series.y, pen);
            } else {
                axes.envelope(c, &series.envelope, pen);
            }
        }
        if let Some(cursor) = s.cursors {
            c.layer(
                format!("cursors-{k}"),
                Some(axes.area),
                LayerGroup::Junctions,
            );
            for (j, x) in [cursor.x1, cursor.x2].into_iter().enumerate() {
                let color = palette.series[1 + j];
                axes.guide(c, x, Pen::new(color, 1.25));
                for &i in ids {
                    let r = &summary.cursors[i];
                    let p = axes.point(x, if j == 0 { r.y1 } else { r.y2 });
                    if (axes.area.x..=axes.area.right()).contains(&p[0])
                        && (axes.area.y..=axes.area.bottom()).contains(&p[1])
                    {
                        c.marker(p, color);
                    }
                }
            }
        }
    }
    c.legend(
        s.real_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), palette.trace(i, sweep))),
    );
    if let Some(r) = summary.cursors.first() {
        let unit = &s.real_series[0].unit_y;
        c.badge(
            "readout",
            &format!("Cursors   {}", r.series_name),
            [
                ("X1", si(r.x1, x_unit)),
                ("X2", si(r.x2, x_unit)),
                ("ΔX", si(r.dx, x_unit)),
                (
                    "1/ΔX",
                    optional(r.inv_dx, if x_unit == "s" { "Hz" } else { "" }),
                ),
                ("Y1", si(r.y1, unit)),
                ("Y2", si(r.y2, unit)),
                ("ΔY", si(r.dy, unit)),
                ("RMS", si(r.rms, unit)),
                ("Avg", si(r.avg, unit)),
                ("Min", si(r.min, unit)),
                ("Max", si(r.max, unit)),
            ],
        );
    }
    Ok(())
}

fn draw_bode(c: &mut PlotCanvas, s: &PlotSpec, summary: &mut PlotSummary) -> SchemResult<()> {
    let responses = s
        .complex_series
        .iter()
        .map(bode_response)
        .collect::<SchemResult<Vec<_>>>()?;
    let mut f = Scale::empty(true);
    let mut ys = [Scale::empty(false); 2];
    for (series, r) in s.complex_series.iter().zip(&responses) {
        for (i, &freq) in series.freq_hz.iter().enumerate() {
            if freq > 0.0 {
                f.include(freq);
                ys[0].include(r.db[i]);
                ys[1].include(r.deg[i]);
            }
        }
    }
    let x = f.fit(0.)?;
    let col = c.colors;
    for (k, (name, unit)) in [("Magnitude", "dB"), ("Phase", "°")]
        .into_iter()
        .enumerate()
    {
        let axes = Axes {
            area: c.pane(k, 2),
            x,
            y: ys[k].fit(0.09)?,
        };
        axes.draw(c, k, "Frequency", "Hz", name, unit, k == 1);
        for (i, (series, r)) in s.complex_series.iter().zip(&responses).enumerate() {
            axes.trace(
                c,
                &series.freq_hz,
                if k == 0 { &r.db } else { &r.deg },
                col.trace(i, None),
            );
        }
        let m = &responses[0].metrics;
        if k == 0 && (0.0..=1.0).contains(&axes.y.pos(m.dc_gain_db)) {
            // DC itself is outside a logarithmic domain. Indicate the
            // reference gain at the left edge of the frequency sweep.
            let y = axes.py(m.dc_gain_db);
            c.line(
                [axes.area.x, y],
                [axes.area.x + 16., y],
                Pen::new(col.ink, 1.3),
            );
        }
        let mut mark = |freq: Option<f64>, value: Option<f64>, index: usize| {
            if let (Some(f), Some(y)) = (freq, value) {
                if (0.0..=1.0).contains(&x.pos(f)) && (0.0..=1.0).contains(&axes.y.pos(y)) {
                    axes.guide(c, f, Pen::new(col.series[index], 1.));
                    c.marker(axes.point(f, y), col.series[index]);
                }
            }
        };
        if k == 0 {
            mark(m.bw_3db_hz, Some(m.dc_gain_db - 10.0 * LOG10_2), 3);
            mark(m.ugbw_hz, Some(0.), 2);
            mark(responses[0].phase_crossing, m.gain_margin_db.map(|v| -v), 1);
        } else {
            mark(m.ugbw_hz, m.phase_margin_deg.map(|v| v - 180.), 2);
            mark(responses[0].phase_crossing, Some(-180.), 1);
        }
    }
    c.legend(
        s.complex_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), col.trace(i, None))),
    );
    let m = &responses[0].metrics;
    c.badge(
        "stability",
        "Stability",
        [
            ("DC Gain", si(m.dc_gain_db, "dB")),
            ("BW (-3 dB)", optional(m.bw_3db_hz, "Hz")),
            ("UGBW", optional(m.ugbw_hz, "Hz")),
            ("PM", optional(m.phase_margin_deg, "°")),
            ("GM", optional(m.gain_margin_db, "dB")),
        ],
    );
    summary.bode = Some(m.clone());
    Ok(())
}

fn draw_smith(c: &mut PlotCanvas, s: &PlotSpec) -> SchemResult<()> {
    if s.complex_series.is_empty() {
        return Err(invalid("Smith chart requires reflection coefficients"));
    }
    if s.smith_vswr_circles
        .iter()
        .any(|&v| !v.is_finite() || v < 1.0)
        || s.smith_q_circles
            .iter()
            .any(|&v| !v.is_finite() || v <= 0.0)
    {
        return Err(invalid("Smith chart requires VSWR >= 1 and positive Q"));
    }
    let mut limit = 1.0_f64;
    for series in &s.complex_series {
        check_complex(series)?;
        for &(re, im) in &series.values {
            limit = limit.max(re.hypot(im));
        }
    }
    let z0 = if s.z0_ohm == 0.0 { 50.0 } else { s.z0_ohm };
    if !z0.is_finite() || z0 < 0.0 || !limit.is_finite() {
        return Err(invalid("invalid Smith chart scale"));
    }
    let col = c.colors;
    let center = [(c.width - 208.) / 2., (c.height + 41.) / 2.];
    let size = (c.height - 112.).min(c.width - 294.) / 2.;
    let radius = size / limit;
    let point = |re: f64, im: f64| [center[0] + radius * re, center[1] - radius * im];
    let clip = Area {
        x: center[0] - size - 1.,
        y: center[1] - size - 1.,
        w: size * 2. + 2.,
        h: size * 2. + 2.,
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
        c.layer(id, Some(clip), LayerGroup::Grid);
        for r in levels {
            c.ring(point(direction * r / (1. + r), 0.), radius / (1. + r), pen);
            // The arc from the open to the purely reactive load spans
            // exactly 2 atan(|x|). Its center is (1, 1/x).
            for sign in [-1., 1.] {
                let end = 2. * r.atan();
                let arc: Vec<_> = (0..=128)
                    .map(|i| {
                        let t = end * i as f64 / 128.;
                        point(
                            direction * (1. - t.sin() / r),
                            direction * sign * (1. - t.cos()) / r,
                        )
                    })
                    .collect();
                c.path(arc, pen);
            }
        }
    }
    c.layer("vswr", Some(clip), LayerGroup::Grid);
    for &v in &s.smith_vswr_circles {
        c.ring(
            center,
            radius * ((v - 1.) / (v + 1.)),
            Pen::new(mix(col.paper, col.series[3], 0.65), 1.1).dashed(&[5., 4.]),
        );
    }
    c.layer("q", Some(clip), LayerGroup::Grid);
    for &q in &s.smith_q_circles {
        let alpha = q.atan();
        for sign in [-1., 1.] {
            // Unit-disk portion of u² + (v ± 1/Q)² = 1 + 1/Q².
            let arc: Vec<_> = (0..=160)
                .map(|i| {
                    let t = alpha * (i as f64 / 80. - 1.);
                    let y = 2. * ((alpha + t) / 2.).sin() * ((alpha - t) / 2.).sin() / alpha.sin();
                    point(t.sin() / alpha.sin(), sign * y)
                })
                .collect();
            c.path(
                arc,
                Pen::new(mix(col.paper, col.series[5], 0.58), 1.).dashed(&[2., 4.]),
            );
        }
    }
    c.layer("smith-grid", None, LayerGroup::Grid);
    c.ring(center, radius, Pen::new(col.ink, 1.4));
    c.line(point(-1., 0.), point(1., 0.), Pen::new(col.muted, 1.));
    for r in levels {
        let [x, y] = point((r - 1.) / (r + 1.), 0.);
        c.text(
            [x, y - 5.],
            decimal(r, 1),
            11.,
            col.muted,
            TextAlign::Center,
        );
        for sign in [-1., 1.] {
            let [x, y] = point((r * r - 1.) / (1. + r * r), sign * 2. * r / (1. + r * r));
            let offset = 1. + 16. / size;
            let p = [
                center[0] + (x - center[0]) * offset,
                center[1] + (y - center[1]) * offset + 4.,
            ];
            c.text(
                p,
                format!("{}j{}", if sign < 0. { "-" } else { "+" }, decimal(r, 1)),
                11.,
                col.muted,
                TextAlign::Center,
            );
        }
    }
    c.layer("smith-traces", Some(clip), LayerGroup::Wires);
    for (i, series) in s.complex_series.iter().enumerate() {
        let pen = col.trace(i, None);
        let points: Vec<_> = series.values.iter().map(|&(a, b)| point(a, b)).collect();
        let endpoints = [points[0], points[points.len() - 1]];
        c.path(points, pen);
        c.marker(endpoints[0], pen.color);
        c.dot(endpoints[1], 3.7, pen.color);
    }
    c.legend(
        s.complex_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), col.trace(i, None))),
    );
    let freqs = &s.complex_series[0].freq_hz;
    c.badge(
        "smith-scale",
        "Reflection",
        [
            ("Z0", si(z0, "Ω")),
            ("Start", si(freqs[0], "Hz")),
            ("End", si(freqs[freqs.len() - 1], "Hz")),
        ],
    );
    let list = |values: &[f64]| {
        values
            .iter()
            .map(|&v| decimal(v, 2))
            .collect::<Vec<_>>()
            .join(", ")
    };
    c.badge(
        "smith-contours",
        "Contours",
        [
            ("VSWR", list(&s.smith_vswr_circles)),
            ("Q", list(&s.smith_q_circles)),
        ],
    );
    Ok(())
}
fn draw_fft(c: &mut PlotCanvas, s: &PlotSpec, summary: &mut PlotSummary) -> SchemResult<()> {
    let spectra = s
        .real_series
        .iter()
        .map(|series| spectrum(series, &s.x_label))
        .collect::<SchemResult<Vec<_>>>()?;
    let (mut x, mut y) = (Scale::empty(s.log_x), Scale::empty(false));
    // Linear axes zoom onto the first ~10 harmonics when Nyquist is far above them.
    let x_max = if s.log_x {
        None
    } else {
        fft_auto_x_max(&spectra[0].freq, &spectra[0].db)
    };
    for r in &spectra {
        for (&freq, &db) in r.freq.iter().zip(&r.db) {
            if (!s.log_x || freq > 0.0) && x_max.is_none_or(|m| freq <= m) {
                x.include(freq);
                y.include(db);
            }
        }
    }
    if let Some(m) = x_max {
        x.include(m);
    }
    let axes = Axes {
        area: c.pane(0, 1),
        x: x.fit(0.)?,
        y: y.fit(0.06)?,
    };
    let unit = if s.real_series[0].unit_y.eq_ignore_ascii_case("dBc") {
        "dBc"
    } else {
        "dB"
    };
    axes.draw(c, 0, "Frequency", "Hz", "Spectrum", unit, true);
    let col = c.colors;
    for (i, r) in spectra.iter().enumerate() {
        if let Some(limit) = x_max {
            let cut = r.freq.partition_point(|&f| f <= limit);
            let mut fx = r.freq[..cut].to_vec();
            let mut dy = r.db[..cut].to_vec();
            if let (Some(&f0), Some(&f1), Some(&y0), Some(&y1)) =
                (fx.last(), r.freq.get(cut), dy.last(), r.db.get(cut))
                && f0 < limit
                && f1 > f0
            {
                let t = (limit - f0) / (f1 - f0);
                fx.push(limit);
                dy.push(y0 + t * (y1 - y0));
            }
            axes.trace(c, &fx, &dy, col.trace(i, None));
        } else {
            axes.trace(c, &r.freq, &r.db, col.trace(i, None));
        }
    }
    let m = &spectra[0].metrics;
    c.marker(
        axes.point(m.fundamental_hz, m.fundamental_db),
        col.series[1],
    );
    c.legend(
        s.real_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), col.trace(i, None))),
    );
    c.badge(
        "spectrum",
        "Spectrum",
        [
            ("Fundamental", si(m.fundamental_hz, "Hz")),
            ("Level", si(m.fundamental_db, unit)),
            ("SNR", si(m.snr_db, "dB")),
            ("SFDR", si(m.sfdr_db, "dB")),
            ("THD", si(m.thd_db, "dB")),
            ("ENOB", format!("{} bits", decimal(m.enob, 2))),
        ],
    );
    summary.fft = Some(m.clone());
    Ok(())
}

fn draw_eye(c: &mut PlotCanvas, s: &PlotSpec, summary: &mut PlotSummary) -> SchemResult<()> {
    let series = &s.real_series[0];
    let Eye {
        paths,
        metrics,
        low,
        high,
        left,
        right,
    } = eye(series, s.eye_unit_interval_s)?;
    let (min, max) = extents(&series.y);
    let axes = Axes {
        area: c.pane(0, 1),
        x: Scale::span(0., 2.),
        y: Scale::span(min, max).fit(0.1)?,
    };
    axes.draw(c, 0, "Time  (UI)", "UI", &series.name, &series.unit_y, true);
    let col = c.colors;
    // Advance a two-UI window by one UI. Disjoint pairs would hide
    // every other transition in a repeating 0101 sequence.
    for pair in paths.windows(2) {
        let points: Vec<_> = pair[0]
            .iter()
            .map(|&[t, y]| axes.point(t, y))
            .chain(pair[1].iter().skip(1).map(|&[t, y]| axes.point(1.0 + t, y)))
            .collect();
        c.path(points, Pen::new(mix(col.paper, col.series[0], 0.7), 1.1));
    }
    let mid = min.midpoint(max);
    c.layer("eye-opening", Some(axes.area), LayerGroup::Junctions);
    c.path(
        [
            axes.point(left, mid),
            axes.point(0.5, high),
            axes.point(right, mid),
            axes.point(0.5, low),
            axes.point(left, mid),
        ],
        Pen::new(col.series[1], 1.6).dashed(&[6., 4.]),
    );
    c.marker(axes.point(0.5, high), col.series[1]);
    c.marker(axes.point(0.5, low), col.series[1]);
    c.badge(
        "eye-metrics",
        "Eye opening",
        [
            ("Height", si(metrics.eye_height, &series.unit_y)),
            ("Width", si(metrics.eye_width_ui, "UI")),
            ("Interval", si(metrics.unit_interval_s, "s")),
            ("Traces", metrics.traces_folded.to_string()),
        ],
    );
    summary.eye = Some(metrics);
    Ok(())
}

fn draw_histogram(c: &mut PlotCanvas, s: &PlotSpec, summary: &mut PlotSummary) -> SchemResult<()> {
    let series = &s.real_series[0];
    let m = histogram(s, series)?;
    let count = if s.hist_bins == 0 { 24 } else { s.hist_bins };
    if count > 65_536 {
        return Err(invalid("histogram exceeds 65536 bins"));
    }
    let span = Scale::span(m.min, m.max).fit(0.)?;
    let step = (span.hi - span.lo) / count as f64;
    let mut bins = vec![0usize; count];
    for &y in &series.y {
        bins[((span.pos(y) * count as f64) as usize).min(count - 1)] += 1;
    }
    let mut range = span;
    for v in s.hist_spec_low.into_iter().chain(s.hist_spec_high) {
        range.include(v);
    }
    let peak = if m.std_dev > 0. {
        m.samples as f64 * step / (m.std_dev * TAU.sqrt())
    } else {
        0.
    };
    let top = peak.max(*bins.iter().max().expect("nonempty bins") as f64);
    let axes = Axes {
        area: c.pane(0, 1),
        x: range.fit(0.04)?,
        y: Scale {
            integer_ticks: true,
            ..Scale::span(0., top * 1.12)
        },
    };
    axes.draw(c, 0, &series.name, &series.unit_y, "Samples", "", true);
    let col = c.colors;
    let width = axes.px(span.lo + step) - axes.px(span.lo);
    let gap = (width * 0.12).min(2.);
    for (i, &n) in bins.iter().enumerate() {
        let x = axes.px(span.lo + i as f64 * step);
        let y = axes.py(n as f64);
        c.push(Shape::Rect(
            Area {
                x: x + gap / 2.,
                y,
                w: width - gap,
                h: axes.area.bottom() - y,
            },
            mix(col.paper, col.series[0], 0.75),
        ));
    }
    if peak > 0. {
        let curve: Vec<_> = (0..=320)
            .map(|i| {
                let x = axes.x.lo + (axes.x.hi - axes.x.lo) * i as f64 / 320.;
                axes.point(x, peak * (-0.5 * ((x - m.mean) / m.std_dev).powi(2)).exp())
            })
            .collect();
        c.path(curve, Pen::new(col.series[1], 2.));
    }
    for (label, x) in [("LSL", s.hist_spec_low), ("USL", s.hist_spec_high)] {
        if let Some(x) = x {
            axes.guide(c, x, Pen::new(col.ink, 1.4));
            c.text(
                [axes.px(x) + 4., axes.area.y + 13.],
                label,
                11.,
                col.ink,
                TextAlign::Left,
            );
        }
    }
    let unit = &series.unit_y;
    c.badge(
        "statistics",
        "Statistics",
        [
            ("Samples", m.samples.to_string()),
            ("Mean", si(m.mean, unit)),
            ("Std dev", si(m.std_dev, unit)),
            ("Min", si(m.min, unit)),
            ("Max", si(m.max, unit)),
            ("Yield", optional(m.yield_pct, "%")),
            ("Cpk", m.cpk.map_or_else(|| "n/a".into(), |v| decimal(v, 3))),
        ],
    );
    summary.histogram = Some(m);
    Ok(())
}

fn compose(spec: &PlotSpec, theme: &ThemePalette) -> SchemResult<(PlotCanvas, PlotSummary)> {
    let mut c = PlotCanvas::new(spec, theme)?;
    let mut summary = PlotSummary {
        kind: Some(spec.kind),
        ..PlotSummary::default()
    };
    if spec.real_series.is_empty()
        && !matches!(
            spec.kind,
            PlotKind::Smith
                | PlotKind::Bode
                | PlotKind::LoadPullSmith
                | PlotKind::StabilityCircles
                | PlotKind::Polar
        )
    {
        return Err(invalid("plot requires at least one real series"));
    }
    match spec.kind {
        PlotKind::Mixed => mixed::draw_mixed(&mut c, spec, &mut summary)?,
        PlotKind::Waveform | PlotKind::Sweep => draw_waveform(&mut c, spec, &mut summary)?,
        PlotKind::Smith => draw_smith(&mut c, spec)?,
        PlotKind::Bode => draw_bode(&mut c, spec, &mut summary)?,
        PlotKind::Fft => draw_fft(&mut c, spec, &mut summary)?,
        PlotKind::Eye => draw_eye(&mut c, spec, &mut summary)?,
        PlotKind::Histogram => draw_histogram(&mut c, spec, &mut summary)?,
        PlotKind::LoadPullSmith => rf::draw_load_pull_smith(&mut c, spec, &mut summary)?,
        PlotKind::StabilityCircles => rf::draw_stability_circles(&mut c, spec, &mut summary)?,
        PlotKind::DynamicLoadLine => rf::draw_dynamic_load_line(&mut c, spec, &mut summary)?,
        PlotKind::PaPowerSweep => rf::draw_pa_power_sweep(&mut c, spec, &mut summary)?,
        PlotKind::Polar => rf::draw_polar(&mut c, spec, &mut summary)?,
    }
    Ok((c, summary))
}

fn svg_pen(out: &mut String, pen: Pen) {
    write!(
        out,
        r#" fill="none" stroke="{}" stroke-width="{}""#,
        pen.color.to_svg_hex(),
        pen.width
    )
    .unwrap();
    if !pen.dash.is_empty() {
        out.push_str(" stroke-dasharray=\"");
        for d in pen.dash {
            write!(out, "{d} ").unwrap();
        }
        out.push('"');
    }
}

fn svg_rect(out: &mut String, a: Area, color: Option<Rgba8>) {
    write!(
        out,
        r#"<rect x="{:.3}" y="{:.3}" width="{:.3}" height="{:.3}""#,
        a.x, a.y, a.w, a.h
    )
    .unwrap();
    if let Some(color) = color {
        write!(out, r#" fill="{}""#, color.to_svg_hex()).unwrap();
    }
    out.push_str("/>");
}

fn svg_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{0}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => out.push(' '),
            _ => out.push(ch),
        }
    }
}

/// Render a scientific plot to clean standalone Paper & Ink Vector SVG.
pub fn render_plot_svg(
    spec: &PlotSpec,
    theme: &ThemePalette,
) -> SchemResult<(String, PlotSummary)> {
    let (c, summary) = compose(spec, theme)?;
    let mut out = String::with_capacity(16384);
    write!(out,r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {} {}" width="{}" height="{}" font-family="Inter, Helvetica, Arial, sans-serif" stroke-linejoin="round" stroke-linecap="round"><title>"#,
        c.width,c.height,spec.width_px,spec.height_px).unwrap();
    svg_text(&mut out, &spec.title);
    out.push_str("</title><defs>");
    for layer in &c.layers {
        if let Some(clip) = layer.clip {
            write!(out, r#"<clipPath id="clip-{}">"#, layer.id).unwrap();
            svg_rect(&mut out, clip, None);
            out.push_str("</clipPath>");
        }
    }
    out.push_str("</defs>");
    svg_rect(
        &mut out,
        Area {
            x: 0.,
            y: 0.,
            w: c.width,
            h: c.height,
        },
        Some(c.colors.paper),
    );
    for layer in &c.layers {
        write!(out, r#"<g id="plot-{}""#, layer.id).unwrap();
        if layer.clip.is_some() {
            write!(out, r#" clip-path="url(#clip-{})""#, layer.id).unwrap();
        }
        out.push('>');
        for shape in &layer.shapes {
            match shape {
                Shape::Path(points, pen) => {
                    out.push_str("<path d=\"");
                    for (i, [x, y]) in points.iter().enumerate() {
                        let op = if i == 0 { 'M' } else { 'L' };
                        write!(out, "{op}{x:.5} {y:.5}").unwrap();
                    }
                    out.push('"');
                    svg_pen(&mut out, *pen);
                    out.push_str("/>");
                }
                Shape::Circle([x, y], r, pen, filled) => {
                    write!(out, r#"<circle cx="{x:.4}" cy="{y:.4}" r="{r:.4}""#).unwrap();
                    if *filled {
                        write!(out, r#" fill="{}""#, pen.color.to_svg_hex()).unwrap();
                    } else {
                        svg_pen(&mut out, *pen);
                    }
                    out.push_str("/>");
                }
                Shape::Rect(a, color) => svg_rect(&mut out, *a, Some(*color)),
                Shape::Text([x, y], text, size, color, align) => {
                    if text.is_empty() {
                        continue;
                    }
                    let anchor = match align {
                        TextAlign::Left => "start",
                        TextAlign::Center => "middle",
                        TextAlign::Right => "end",
                    };
                    let weight = if *size >= 14. { "600" } else { "400" };
                    write!(out,r#"<text x="{x:.3}" y="{y:.3}" font-size="{size}" font-weight="{weight}" text-anchor="{anchor}" fill="{}">"#,color.to_svg_hex()).unwrap();
                    svg_text(&mut out, text);
                    out.push_str("</text>");
                }
            }
        }
        out.push_str("</g>\n");
    }
    out.push_str("</svg>");
    Ok((out, summary))
}

fn pdf_pen(content: &mut Content, pen: Pen) {
    let [r, g, b, _] = pen.color.to_f32_array();
    content
        .set_stroke_rgb(r, g, b)
        .set_line_width(pen.width as f32)
        .set_dash_pattern(pen.dash.iter().map(|&d| d as f32), 0.);
}

fn pdf_fill(content: &mut Content, color: Rgba8) {
    let [r, g, b, _] = color.to_f32_array();
    content.set_fill_rgb(r, g, b).fill_nonzero();
}

fn pdf_area(content: &mut Content, a: Area) {
    content.rect(a.x as f32, a.y as f32, a.w as f32, a.h as f32);
}

/// Render a publication Vector PDF with the same upright stroke glyphs
/// as the raster output, including Δ, Ω and SI prefixes.
pub fn render_plot_pdf(
    spec: &PlotSpec,
    theme: &ThemePalette,
) -> SchemResult<(Vec<u8>, PlotSummary)> {
    let (c, summary) = compose(spec, theme)?;
    let (w, h) = (spec.width_px as f32, spec.height_px as f32);
    let scale = c.scale as f32;
    let mut content = Content::new();
    content
        .set_line_cap(LineCapStyle::RoundCap)
        .set_line_join(LineJoinStyle::RoundJoin)
        .transform([scale, 0., 0., -scale, 0., h])
        .rect(0., 0., c.width as f32, c.height as f32);
    pdf_fill(&mut content, c.colors.paper);
    for layer in &c.layers {
        content.save_state();
        if let Some(a) = layer.clip {
            pdf_area(&mut content, a);
            content.clip_nonzero().end_path();
        }
        for shape in &layer.shapes {
            match shape {
                Shape::Path(points, pen) => {
                    pdf_pen(&mut content, *pen);
                    let [x, y] = points[0];
                    content.move_to(x as f32, y as f32);
                    for &[x, y] in &points[1..] {
                        content.line_to(x as f32, y as f32);
                    }
                    content.stroke();
                }
                Shape::Rect(a, color) => {
                    pdf_area(&mut content, *a);
                    pdf_fill(&mut content, *color);
                }
                Shape::Circle([x, y], r, pen, filled) => {
                    let (x, y, r) = (*x as f32, *y as f32, *r as f32);
                    let k = r * 0.552_284_8;
                    if !*filled {
                        pdf_pen(&mut content, *pen);
                    }
                    content
                        .move_to(x + r, y)
                        .cubic_to(x + r, y + k, x + k, y + r, x, y + r)
                        .cubic_to(x - k, y + r, x - r, y + k, x - r, y)
                        .cubic_to(x - r, y - k, x - k, y - r, x, y - r)
                        .cubic_to(x + k, y - r, x + r, y - k, x + r, y)
                        .close_path();
                    if *filled {
                        pdf_fill(&mut content, pen.color);
                    } else {
                        content.stroke();
                    }
                }
                Shape::Text([x, y], text, size, color, align) => {
                    let cap = size * 0.74;
                    pdf_pen(&mut content, Pen::new(*color, cap * 0.105));
                    crate::vector_font::for_each_math_stroke(
                        &MathTextRun::plain(text),
                        [x * 1000., -y * 1000.],
                        cap,
                        *align,
                        TextVAlign::Baseline,
                        |s| {
                            content
                                .move_to((s.p0[0] / 1000.) as f32, (-s.p0[1] / 1000.) as f32)
                                .line_to((s.p1[0] / 1000.) as f32, (-s.p1[1] / 1000.) as f32);
                        },
                    );
                    content.stroke();
                }
            }
        }
        content.restore_state();
    }
    let mut pdf = Pdf::new();
    pdf.set_version(1, 7);
    let [catalog, pages, page, stream] = [1, 2, 3, 4].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.page(page)
        .parent(pages)
        .media_box(Rect::new(0., 0., w, h))
        .contents(stream)
        .resources();
    pdf.stream(stream, &content.finish());
    Ok((pdf.finish(), summary))
}

// Advance the dash phase across polyline vertices (including tiny segments
// of sampled arcs). Restarting it per segment would turn dots into solids.
fn raster_path(points: &[Point], pen: Pen, mut emit: impl FnMut(Point, Point)) {
    let mut idx = 0;
    let mut remaining = pen.dash.first().copied().unwrap_or(0.);
    for pair in points.windows(2) {
        let [a, b] = [pair[0], pair[1]];
        if pen.dash.is_empty() {
            emit(a, b);
            continue;
        }
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let length = dx.hypot(dy);
        let at = |t: f64| [a[0] + dx * t / length, a[1] + dy * t / length];
        let mut start = 0.;
        while start < length {
            let end = (start + remaining).min(length);
            if idx % 2 == 0 {
                emit(at(start), at(end));
            }
            remaining -= end - start;
            start = end;
            if remaining < 1e-8 {
                idx = (idx + 1) % pen.dash.len();
                remaining = pen.dash[idx];
            }
        }
    }
}

/// Rasterize a scientific plot to an anti-aliased RGBA image.
pub fn render_plot_rgba(
    spec: &PlotSpec,
    theme: &ThemePalette,
) -> SchemResult<(RgbaImage, PlotSummary)> {
    let (c, summary) = compose(spec, theme)?;
    let vp = Viewport {
        width_px: spec.width_px,
        height_px: spec.height_px,
        center_mgu: [c.width * 500., -c.height * 500.],
        mgu_per_px: 1000. / c.scale,
    };
    let mut list = DisplayList {
        background: c.colors.paper,
        bounds_mgu: Default::default(),
        grid: GridSpec {
            show: false,
            minor_step_mgu: 1,
            major_every: 1,
            minor_color: c.colors.grid,
            major_color: c.colors.grid,
            minor_dot_mgu: 0.,
            major_dot_mgu: 0.,
            fade_below_px: 0.,
        },
        capsules: vec![],
        triangles: vec![],
        circles: vec![],
        texts: vec![],
        unknown_symbols: vec![],
    };
    let world = |[x, y]: Point| [x * 1000., -y * 1000.];
    for group in &c.layers {
        let layer = group.rank;
        let mut path = |points: &[Point], pen: Pen| {
            raster_path(points, pen, |a, b| {
                list.capsules.push(CapsulePrim {
                    p0: world(a),
                    p1: world(b),
                    width_mgu: pen.width * 1000.,
                    color: pen.color,
                    dashed: false,
                    layer,
                })
            });
        };
        for shape in &group.shapes {
            match shape {
                Shape::Path(points, pen) => path(points, *pen),
                Shape::Rect(area, color) => {
                    // Independent triangle antialiasing leaves a translucent
                    // shared edge. Seal the interior diagonal with the fill.
                    let inset = 1.0 / c.scale;
                    if area.w > inset * 2. && area.h > inset * 2. {
                        path(
                            &[
                                [area.x + inset, area.y + inset],
                                [area.right() - inset, area.bottom() - inset],
                            ],
                            Pen::new(*color, 2.0 * inset),
                        );
                    }
                    let [a, b, c, d, _] = area.outline().map(world);
                    for [a, b, c] in [[a, b, c], [a, c, d]] {
                        list.triangles.push(TriPrim {
                            a,
                            b,
                            c,
                            color: *color,
                            layer,
                        });
                    }
                }
                Shape::Circle(p, r, pen, filled) => {
                    if !pen.dash.is_empty() {
                        let points: Vec<_> = (0..=256)
                            .map(|i| {
                                let t = TAU * i as f64 / 256.;
                                [p[0] + r * t.cos(), p[1] + r * t.sin()]
                            })
                            .collect();
                        path(&points, *pen);
                    } else {
                        list.circles.push(CirclePrim {
                            center: world(*p),
                            radius_mgu: r * 1000.,
                            stroke_width_mgu: pen.width * 1000.,
                            color: pen.color,
                            filled: *filled,
                            layer,
                        });
                    }
                }
                Shape::Text(p, text, size, color, align) => list.texts.push(TextPrim {
                    anchor: world(*p),
                    run: MathTextRun::plain(text),
                    size_pt: size * 0.74,
                    color: *color,
                    h_align: *align,
                    v_align: TextVAlign::Baseline,
                    layer,
                }),
            }
        }
    }
    list.validate()?;
    Ok((render_cpu_rgba(&list, &vp), summary))
}

/// Write a scientific plot directly to `.svg`, `.pdf`, or `.png` based on file extension.
pub fn write_plot_file(
    path: &Path,
    spec: &PlotSpec,
    theme: &ThemePalette,
) -> SchemResult<PlotSummary> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "svg" => {
            let (svg, summary) = render_plot_svg(spec, theme)?;
            crate::write_export(path, svg.as_bytes())?;
            Ok(summary)
        }
        "pdf" => {
            let (pdf, summary) = render_plot_pdf(spec, theme)?;
            crate::write_export(path, &pdf)?;
            Ok(summary)
        }
        "png" => {
            let (img, summary) = render_plot_rgba(spec, theme)?;
            let mut png_bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png_bytes, img.width, img.height);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder
                    .write_header()
                    .map_err(|e| SchemError::Io(format!("png header: {e}")))?;
                writer
                    .write_image_data(&img.pixels)
                    .map_err(|e| SchemError::Io(format!("png data: {e}")))?;
            }
            crate::write_export(path, &png_bytes)?;
            Ok(summary)
        }
        other => Err(SchemError::InvalidOp(format!(
            "unsupported plot export extension `.{other}` (expected .svg, .pdf, or .png)"
        ))),
    }
}
