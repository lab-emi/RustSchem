// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Streaming SPICE Binary & ASCII `.raw` reader, Touchstone v1.1/v2.0 `.sNp` reader
//! (`MA`/`DB`/`RI`, `S`/`Y`/`Z`/`ABCD` conversions), CSV dataset loader, and
//! a min-max envelope mipmap with constant-time access per interior bin.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use crate::rustspice::SpAnalysisJson;
use num_complex::Complex64;
use rustschem_core::{ResourceLimits, SchemError, SchemResult};
use serde::{Deserialize, Serialize};

/// Physical quantity kind of a waveform/trace variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceKind {
    Voltage,
    Current,
    Time,
    Frequency,
    Noise,
    SParam,
    Scalar,
    Unknown,
}

/// Real or complex numeric trace vector.
#[derive(Debug, Clone, PartialEq)]
pub enum TraceVector {
    Real(Vec<f64>),
    Complex(Vec<Complex64>),
}

impl TraceVector {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Real(v) => v.len(),
            Self::Complex(v) => v.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn is_complex(&self) -> bool {
        matches!(self, Self::Complex(_))
    }

    #[must_use]
    pub fn as_real(&self) -> Option<&[f64]> {
        match self {
            Self::Real(v) => Some(v),
            Self::Complex(_) => None,
        }
    }

    #[must_use]
    pub fn as_complex(&self) -> Option<&[Complex64]> {
        match self {
            Self::Complex(v) => Some(v),
            Self::Real(_) => None,
        }
    }
}

/// Metadata + values for a single named variable inside a [`PlotBlock`].
#[derive(Debug, Clone, PartialEq)]
pub struct TraceVariable {
    pub name: String,
    pub unit: String,
    pub kind: TraceKind,
    pub values: TraceVector,
}

/// One analysis block inside a SPICE `.raw` file or unified dataset (e.g. OP, DC, AC, TRAN, NOISE, SP).
#[derive(Debug, Clone, PartialEq)]
pub struct PlotBlock {
    pub title: String,
    pub plot_name: String,
    pub is_complex: bool,
    pub num_points: usize,
    pub x_name: Option<String>,
    pub variables: Vec<TraceVariable>,
}

impl PlotBlock {
    #[must_use]
    pub fn variable(&self, name: &str) -> Option<&TraceVariable> {
        self.variables
            .iter()
            .find(|v| v.name.eq_ignore_ascii_case(name.trim()))
    }

    #[must_use]
    pub fn x_values(&self) -> Option<Vec<f64>> {
        let x = self.x_name.as_deref().and_then(|n| self.variable(n))?;
        match &x.values {
            TraceVector::Real(v) => Some(v.clone()),
            TraceVector::Complex(v) => Some(v.iter().map(|c| c.re).collect()),
        }
    }
}

/// Unified container for multi-analysis simulation datasets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SimDataset {
    pub plots: Vec<PlotBlock>,
    pub touchstone: Option<TouchstoneNetwork>,
    pub metadata: BTreeMap<String, String>,
    pub mixed: Option<std::sync::Arc<crate::MixedSignals>>,
}

impl SimDataset {
    /// Load a simulator raw file, Touchstone network, CSV table or RustSpice SP JSON.
    pub fn load_path(path: &Path, limits: &ResourceLimits) -> SchemResult<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match ext.as_str() {
            "json"
                if matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("mixed_dataset.json" | "run.json")
                ) =>
            {
                Ok(crate::MixedDataset::load_path(path, limits)?.analog)
            }
            "json" => {
                let mut text = String::new();
                open_file(path, limits)?
                    .read_to_string(&mut text)
                    .map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
                match crate::rf_dataset::peek_json_schema(&text).as_deref() {
                    Some(crate::rf_dataset::HB_SCHEMA_V1 | crate::rf_dataset::PSS_SCHEMA_V1) => {
                        Ok(crate::rf_dataset::HbDatasetJson::from_json_str(
                            &text,
                            &path.display().to_string(),
                        )?
                        .to_sim_dataset())
                    }
                    Some(crate::rf_dataset::RF_SWEEP_SCHEMA_V1) => {
                        Ok(crate::rf_dataset::RfSweepJson::from_json_str(
                            &text,
                            &path.display().to_string(),
                        )?
                        .to_sim_dataset())
                    }
                    _ => parse_sp_json_file(path, limits),
                }
            }
            "csv" => {
                let mut text = String::new();
                open_file(path, limits)?
                    .read_to_string(&mut text)
                    .map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
                parse_csv_str(&text, limits)
            }
            e if e.len() >= 3 && e.starts_with('s') && e.ends_with('p') => Ok(Self {
                touchstone: Some(parse_touchstone_file(path, limits)?),
                ..Self::default()
            }),
            _ => parse_raw_file(path, limits),
        }
    }

    #[must_use]
    pub fn first_plot(&self) -> Option<&PlotBlock> {
        self.plots.first()
    }

    #[must_use]
    pub fn plot_matching(&self, needle: &str) -> Option<&PlotBlock> {
        let low = needle.to_ascii_lowercase();
        self.plots
            .iter()
            .find(|p| p.plot_name.to_ascii_lowercase().contains(&low))
    }
}

/// Read and validate RustSpice's row-major S matrices before allocating traces.
pub(crate) fn read_sp_json(path: &Path, limits: &ResourceLimits) -> SchemResult<SpAnalysisJson> {
    let sp: SpAnalysisJson = serde_json::from_reader(open_file(path, limits)?)
        .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", path.display())))?;
    limits.check_usize("SP ports", sp.num_ports, limits.max_ports.min(MAX_PORTS))?;
    limits.check_usize("SP points", sp.frequencies.len(), limits.max_sim_points)?;
    limits.check_usize("SP plots", 1, limits.max_analyses)?;
    if sp.num_ports == 0
        || sp.frequencies.is_empty()
        || sp.s_matrices.len() != sp.frequencies.len()
        || sp
            .s_matrices
            .iter()
            .any(|m| m.len() != sp.num_ports * sp.num_ports)
    {
        return Err(invalid(
            "empty or inconsistent RustSpice S-parameter matrix dimensions",
        ));
    }
    Ok(sp)
}

/// Convert a RustSpice SP analysis into the same plot representation as raw files.
#[must_use]
pub fn sp_json_to_plot(sp: &SpAnalysisJson) -> PlotBlock {
    let mut variables = vec![TraceVariable {
        name: "frequency".into(),
        unit: "Hz".into(),
        kind: TraceKind::Frequency,
        values: TraceVector::Real(sp.frequencies.clone()),
    }];
    let n = sp.num_ports;
    if (1..=MAX_PORTS).contains(&n)
        && sp.s_matrices.len() == sp.frequencies.len()
        && sp.s_matrices.iter().all(|m| m.len() == n * n)
    {
        for index in 0..n * n {
            let (r, c) = (index / n + 1, index % n + 1);
            let name = if r < 10 && c < 10 {
                format!("s{r}{c}")
            } else {
                format!("s({r},{c})")
            };
            variables.push(TraceVariable {
                name,
                unit: "s-param".into(),
                kind: TraceKind::SParam,
                values: TraceVector::Complex(
                    sp.s_matrices
                        .iter()
                        .map(|m| Complex64::new(m[index].0, m[index].1))
                        .collect(),
                ),
            });
        }
    }
    for (name, values) in [
        ("rollett_k", &sp.rollett_k),
        ("nf_db", &sp.nf_db),
        ("nf_min_db", &sp.nf_min_db),
        ("mag_msg_db", &sp.mag_msg_db),
    ] {
        if !values.is_empty() && values.len() == sp.frequencies.len() {
            variables.push(TraceVariable {
                name: name.into(),
                unit: if name.ends_with("_db") {
                    "dB"
                } else {
                    "dimensionless"
                }
                .into(),
                kind: if name.starts_with("nf_") {
                    TraceKind::Noise
                } else {
                    TraceKind::Scalar
                },
                values: TraceVector::Real(values.clone()),
            });
        }
    }
    PlotBlock {
        title: "RustSpice".into(),
        plot_name: "S-Parameter Analysis".into(),
        is_complex: true,
        num_points: sp.frequencies.len(),
        x_name: Some("frequency".into()),
        variables,
    }
}

/// Parse a standalone RustSpice `.sp.json` result.
pub fn parse_sp_json_file(path: &Path, limits: &ResourceLimits) -> SchemResult<SimDataset> {
    let sp = read_sp_json(path, limits)?;
    Ok(SimDataset {
        plots: vec![sp_json_to_plot(&sp)],
        ..Default::default()
    })
}

/// Parsed Touchstone v1.1 / v2.0 N-port S-parameter network.
#[derive(Debug, Clone, PartialEq)]
pub struct TouchstoneNetwork {
    pub num_ports: usize,
    /// Common reference. Unequal per-port references are converted to the
    /// option-line reference (50 ohms when omitted) on import.
    pub z0_ohm: f64,
    pub frequencies_hz: Vec<f64>,
    /// Row-major `N x N` complex S-matrix per frequency point (`[freq_idx][r * N + c]`).
    pub s_matrices: Vec<Vec<Complex64>>,
    pub comments: Vec<String>,
}

/// Single min-max envelope bin for O(1) peak-preserving multi-resolution waveform rendering.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EnvelopeBin {
    pub x_min: f64,
    pub x_max: f64,
    pub y_min: f64,
    pub y_max: f64,
    pub y_first: f64,
    pub y_last: f64,
}

/// Power-of-two min-max envelope mipmap hierarchy over a large real waveform.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvelopeMipMap {
    pub base_len: usize,
    pub levels: Vec<Vec<EnvelopeBin>>,
}

impl EnvelopeBin {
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

impl EnvelopeMipMap {
    // Pair bins retain both original samples, even at duplicate x coordinates.
    fn sample(&self, i: usize) -> Option<EnvelopeBin> {
        let pair = self.levels.first()?.get(i / 2)?;
        Some(if i.is_multiple_of(2) {
            EnvelopeBin::sample(pair.x_min, pair.y_first)
        } else {
            EnvelopeBin::sample(pair.x_max, pair.y_last)
        })
    }

    // Only the two clipped boundary bins need a dyadic range decomposition.
    fn range(&self, mut start: usize, end: usize) -> Option<EnvelopeBin> {
        let mut bin: Option<EnvelopeBin> = None;
        while start < end {
            let shift = start.trailing_zeros().min((end - start).ilog2());
            let next = if shift == 0 {
                self.sample(start)?
            } else {
                *self.levels.get(shift as usize - 1)?.get(start >> shift)?
            };
            bin = Some(bin.map_or(next, |b| b.join(next)));
            start += 1 << shift;
        }
        bin
    }

    /// Return the highest-resolution aligned bins fitting the pixel budget.
    /// Both endpoints are inclusive. No out-of-window peaks enter a clipped bin.
    #[must_use]
    pub fn query(&self, x0: f64, x1: f64, max_bins: usize) -> Vec<EnvelopeBin> {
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
        let lower = pairs.partition_point(|b| b.x_max < x0);
        let upper = pairs.partition_point(|b| b.x_max <= x1);
        let start = 2 * lower + usize::from(pairs.get(lower).is_some_and(|b| b.x_min < x0));
        let end = (2 * upper + usize::from(pairs.get(upper).is_some_and(|b| b.x_min <= x1)))
            .min(self.base_len);
        if start >= end {
            return vec![];
        }
        if end - start <= max_bins {
            return (start..end).filter_map(|i| self.sample(i)).collect();
        }
        for (level, bins) in self.levels.iter().enumerate() {
            let Some(width) = 2usize.checked_shl(level as u32) else {
                break;
            };
            let first = start / width;
            let last = (end - 1) / width;
            if last - first >= max_bins {
                continue;
            }
            let mut out = Vec::with_capacity(last - first + 1);
            for i in first..=last {
                let left = i * width;
                let right = left + width;
                let bin = if left < start || right > end {
                    self.range(left.max(start), right.min(end))
                } else {
                    bins.get(i).copied()
                };
                let Some(bin) = bin else { return vec![] };
                out.push(bin);
            }
            return out;
        }
        vec![]
    }
}

/// Build a hierarchy for finite samples with monotonic x. Bins always run
/// from low x to high x, including for descending DC sweeps. Invalid inputs
/// produce an empty map because the public builder has no error channel.
#[must_use]
pub fn build_envelope_mipmap(xs: &[f64], ys: &[f64]) -> EnvelopeMipMap {
    let mut map = EnvelopeMipMap {
        base_len: 0,
        levels: vec![],
    };
    if xs.len() != ys.len() || xs.is_empty() || xs.iter().chain(ys).any(|v| !v.is_finite()) {
        return map;
    }
    let descending = xs[0] > xs[xs.len() - 1];
    if xs
        .windows(2)
        .any(|p| if descending { p[0] < p[1] } else { p[0] > p[1] })
    {
        return map;
    }
    let sample = |i: usize| {
        let index = if descending { xs.len() - 1 - i } else { i };
        EnvelopeBin::sample(xs[index], ys[index])
    };
    map.base_len = xs.len();
    map.levels.push(
        (0..xs.len())
            .step_by(2)
            .map(|i| {
                let j = (i + 1).min(xs.len() - 1);
                sample(i).join(sample(j))
            })
            .collect(),
    );
    while let Some(prev) = map.levels.last().filter(|v| v.len() > 1) {
        let level = prev.chunks(2).map(|b| b[0].join(b[b.len() - 1])).collect();
        map.levels.push(level);
    }
    map
}

fn invalid(reason: &str) -> SchemError {
    SchemError::InvalidOp(reason.to_owned())
}

fn number(value: &str) -> SchemResult<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| invalid("expected finite number"))
}

fn count(value: &str) -> SchemResult<usize> {
    value
        .parse()
        .map_err(|_| invalid("expected nonnegative integer"))
}

const MAX_VARIABLES: usize = 65_536;
const MAX_LINE: usize = 1024 * 1024;
const MAX_PORTS: usize = 32;

fn open_file(path: &Path, limits: &ResourceLimits) -> SchemResult<impl BufRead> {
    let io = |e| SchemError::Io(format!("{}: {e}", path.display()));
    let file = File::open(path).map_err(io)?;
    let len = file.metadata().map_err(io)?.len();
    limits.check_usize(
        "file bytes",
        usize::try_from(len).unwrap_or(usize::MAX),
        limits.max_file_bytes,
    )?;
    Ok(BufReader::new(
        file.take((limits.max_file_bytes as u64).saturating_add(1)),
    ))
}

// Track bytes consumed as well as file metadata, including if a file grows.
struct Input<'a, R> {
    reader: R,
    limits: &'a ResourceLimits,
    consumed: usize,
    line: String,
}

impl<'a, R: BufRead> Input<'a, R> {
    fn new(reader: R, limits: &'a ResourceLimits) -> Self {
        Self {
            reader,
            limits,
            consumed: 0,
            line: String::new(),
        }
    }

    fn charge(&mut self, n: usize) -> SchemResult<()> {
        self.consumed = self.consumed.saturating_add(n);
        self.limits
            .check_usize("file bytes", self.consumed, self.limits.max_file_bytes)
    }

    fn next_line(&mut self) -> SchemResult<Option<&str>> {
        loop {
            self.line.clear();
            let n = self
                .reader
                .by_ref()
                .take(MAX_LINE as u64 + 1)
                .read_line(&mut self.line)
                .map_err(|_| invalid("malformed text in simulation data"))?;
            if n == 0 {
                return Ok(None);
            }
            self.charge(n)?;
            self.limits
                .check_usize("simulation line bytes", n, MAX_LINE)?;
            if !self.line.trim().is_empty() {
                return Ok(Some(self.line.trim()));
            }
        }
    }

    fn required_line(&mut self) -> SchemResult<&str> {
        self.next_line()?
            .ok_or_else(|| invalid("truncated raw file"))
    }
}

fn trace_kind(name: &str, unit: &str) -> TraceKind {
    let name = name.to_ascii_lowercase();
    let unit = unit.to_ascii_lowercase();
    match (name.as_str(), unit.as_str()) {
        ("time", _) | (_, "time" | "s" | "sec") => TraceKind::Time,
        ("freq" | "frequency" | "hz", _) | (_, "frequency" | "hz") => TraceKind::Frequency,
        _ if name.contains("noise") || unit.contains("noise") || name == "nf_db" => {
            TraceKind::Noise
        }
        _ if unit.starts_with("sparam")
            || unit == "s-param"
            || name.starts_with("s_")
                && name[2..].split_once('_').is_some_and(|(r, c)| {
                    r.parse::<usize>().is_ok() && c.parse::<usize>().is_ok()
                })
            || name.starts_with("s(")
            || name.starts_with("s[")
            || (name.len() >= 3
                && name.starts_with('s')
                && name[1..].bytes().all(|c| c.is_ascii_digit())) =>
        {
            TraceKind::SParam
        }
        _ if matches!(unit.as_str(), "current" | "a" | "amp")
            || name.starts_with("i(")
            || name.ends_with("#branch") =>
        {
            TraceKind::Current
        }
        _ if matches!(unit.as_str(), "voltage" | "v" | "volt") || name.starts_with("v(") => {
            TraceKind::Voltage
        }
        (_, "scalar" | "notype" | "dimensionless") => TraceKind::Scalar,
        _ => TraceKind::Unknown,
    }
}

fn variable(name: &str, unit: &str, complex: bool) -> TraceVariable {
    TraceVariable {
        name: name.to_owned(),
        unit: unit.to_owned(),
        kind: trace_kind(name, unit),
        values: if complex {
            TraceVector::Complex(vec![])
        } else {
            TraceVector::Real(vec![])
        },
    }
}

fn push_value(v: &mut TraceVariable, re: f64, im: f64) -> SchemResult<()> {
    if !re.is_finite() || !im.is_finite() {
        return Err(invalid("non-finite raw data"));
    }
    match &mut v.values {
        TraceVector::Real(y) => y.push(re),
        TraceVector::Complex(y) => y.push(Complex64::new(re, im)),
    }
    Ok(())
}

pub fn parse_raw_bytes(bytes: &[u8], limits: &ResourceLimits) -> SchemResult<SimDataset> {
    limits.check_usize("file bytes", bytes.len(), limits.max_file_bytes)?;
    parse_raw(Input::new(bytes, limits))
}

pub fn parse_raw_file(path: &Path, limits: &ResourceLimits) -> SchemResult<SimDataset> {
    parse_raw(Input::new(open_file(path, limits)?, limits))
}

fn parse_raw<R: BufRead>(mut input: Input<R>) -> SchemResult<SimDataset> {
    let limits = input.limits;
    let mut data = SimDataset::default();
    let mut total_variables = 0;
    while let Some(line) = input.next_line()? {
        limits.check_usize("raw plots", data.plots.len() + 1, limits.max_analyses)?;
        let mut header = line.to_owned();
        let mut title = String::new();
        let mut plot_name = String::new();
        let mut complex = None;
        let (mut n, mut points) = (0, 0);
        loop {
            let (key, value) = header
                .split_once(':')
                .ok_or_else(|| invalid("invalid raw header"))?;
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "title" => title = value.to_owned(),
                "date" => {
                    let key = if data.plots.is_empty() {
                        "date".to_string()
                    } else {
                        format!("date.{}", data.plots.len())
                    };
                    data.metadata.insert(key, value.to_owned());
                }
                "plotname" => plot_name = value.to_owned(),
                "flags" => {
                    let flags = value.to_ascii_lowercase();
                    let real = flags.split_whitespace().any(|f| f == "real");
                    let c = flags.split_whitespace().any(|f| f == "complex");
                    if real == c || flags.contains("fastaccess") {
                        return Err(invalid("unsupported raw flags"));
                    }
                    complex = Some(c);
                }
                "no. variables" => n = count(value)?,
                "no. points" => points = count(value)?,
                "variables" => break,
                "binary" | "values" => return Err(invalid("missing raw variables")),
                _ => {} // Optional producer-specific header (Command, Dimensions, ...).
            }
            header = input.required_line()?.to_owned();
        }
        let complex = complex.ok_or_else(|| invalid("missing raw flags"))?;
        if n == 0 || points == 0 || plot_name.is_empty() {
            return Err(invalid("incomplete raw plot header"));
        }
        limits.check_usize("raw points", points, limits.max_sim_points)?;
        total_variables = usize::saturating_add(total_variables, n);
        limits.check_usize("raw variables", total_variables, MAX_VARIABLES)?;
        // Never reserve storage using an untrusted point count.
        let mut variables = Vec::new();
        for index in 0..n {
            let mut fields = input.required_line()?.split_whitespace();
            if count(fields.next().unwrap_or(""))? != index {
                return Err(invalid("bad raw variable index"));
            }
            let name = fields
                .next()
                .ok_or_else(|| invalid("missing raw variable name"))?;
            let unit = fields
                .next()
                .ok_or_else(|| invalid("missing raw variable unit"))?;
            variables.push(variable(name, unit, complex));
        }
        let first = &variables[0];
        let axis = matches!(first.kind, TraceKind::Frequency | TraceKind::Time)
            || first.name.to_ascii_lowercase().contains("sweep")
            || points > 1;
        let x_name = axis.then(|| first.name.clone());
        match input.required_line()?.to_ascii_lowercase().as_str() {
            "binary:" => {
                let stride = if complex { 16 } else { 8 };
                let mut row = vec![0u8; n * stride];
                input.charge(row.len().saturating_mul(points))?;
                for _ in 0..points {
                    input
                        .reader
                        .read_exact(&mut row)
                        .map_err(|_| invalid("truncated raw binary data"))?;
                    for (v, bytes) in variables.iter_mut().zip(row.chunks_exact(stride)) {
                        // stride is exactly one or two little-endian doubles.
                        let words = bytes.as_chunks::<8>().0;
                        let re = f64::from_le_bytes(words[0]);
                        let im = if complex {
                            f64::from_le_bytes(words[1])
                        } else {
                            0.0
                        };
                        push_value(v, re, im)?;
                    }
                }
            }
            "values:" => {
                let mut point = 0;
                let mut col = 0;
                while point < points {
                    let mut words = input.required_line()?.split_whitespace();
                    while let Some(word) = words.next() {
                        if point == points {
                            return Err(invalid("extra raw data"));
                        }
                        if col == 0 {
                            if count(word)? != point {
                                return Err(invalid("bad raw sample index"));
                            }
                        } else {
                            let (re, im) = if complex {
                                let (a, b) = word
                                    .split_once(',')
                                    .ok_or_else(|| invalid("expected complex raw pair"))?;
                                let b = if b.is_empty() {
                                    words.next().unwrap_or("")
                                } else {
                                    b
                                };
                                (number(a)?, number(b)?)
                            } else {
                                (number(word)?, 0.0)
                            };
                            push_value(&mut variables[col - 1], re, im)?;
                        }
                        col += 1;
                        if col > n {
                            point += 1;
                            col = 0;
                        }
                    }
                }
            }
            _ => return Err(invalid("missing raw data marker")),
        }
        data.plots.push(PlotBlock {
            title,
            plot_name,
            is_complex: complex,
            num_points: points,
            x_name,
            variables,
        });
    }
    if data.plots.is_empty() {
        return Err(invalid("no raw plots"));
    }
    Ok(data)
}

// A comma inside a port selector such as S(2,1) belongs to its name,
// including in a whitespace-delimited PRN header.
fn table_header(header: &str) -> SchemResult<(Vec<&str>, bool)> {
    let mut quoted = false;
    let mut depth = 0usize;
    let mut start = 0;
    let mut names = vec![];
    let mut comma = false;
    for (i, c) in header.char_indices() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => (),
            '(' | '[' => depth += 1,
            ')' | ']' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid("unbalanced table header"))?
            }
            ',' if depth == 0 => {
                if names.len() >= MAX_VARIABLES {
                    return Err(invalid("too many table columns"));
                }
                comma = true;
                names.push(header[start..i].trim());
                start = i + 1;
            }
            _ => (),
        }
    }
    if quoted || depth != 0 {
        return Err(invalid("unbalanced table header"));
    }
    if comma {
        names.push(header[start..].trim());
    } else {
        names.extend(header.split_whitespace().take(MAX_VARIABLES + 1));
    }
    for name in &mut names {
        *name = name.trim_matches('"');
    }
    Ok((names, comma))
}

pub fn parse_csv_str(text: &str, limits: &ResourceLimits) -> SchemResult<SimDataset> {
    limits.check_usize("file bytes", text.len(), limits.max_file_bytes)?;
    let mut lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
    let header = lines
        .next()
        .ok_or_else(|| invalid("missing table header"))?
        .trim_start_matches('#')
        .trim();
    let (names, comma) = table_header(header)?;
    fn fields(line: &str, comma: bool) -> impl Iterator<Item = &str> {
        line.split(move |c: char| if comma { c == ',' } else { c.is_whitespace() })
            .map(str::trim)
            .filter(move |s| comma || !s.is_empty())
    }
    limits.check_usize("table columns", names.len(), MAX_VARIABLES)?;
    if names.is_empty() || names.iter().any(|s| s.is_empty() || number(s).is_ok()) {
        return Err(invalid("invalid table header"));
    }
    let mut variables: Vec<_> = names.iter().map(|name| variable(name, "", false)).collect();
    let mut num_points = 0;
    for line in lines {
        num_points += 1;
        limits.check_usize("table points", num_points, limits.max_sim_points)?;
        let mut row = fields(line, comma);
        for v in &mut variables {
            let s = row.next().ok_or_else(|| invalid("too few table columns"))?;
            push_value(v, number(s)?, 0.0)?;
        }
        if row.next().is_some() {
            return Err(invalid("too many table columns"));
        }
    }
    if num_points == 0 {
        return Err(invalid("empty table"));
    }
    let plot = PlotBlock {
        title: "CSV".into(),
        plot_name: "CSV".into(),
        is_complex: false,
        num_points,
        x_name: Some(names[0].to_owned()),
        variables,
    };
    Ok(SimDataset {
        plots: vec![plot],
        ..Default::default()
    })
}

pub fn parse_touchstone_str(
    text: &str,
    default_ports: usize,
    limits: &ResourceLimits,
) -> SchemResult<TouchstoneNetwork> {
    limits.check_usize("file bytes", text.len(), limits.max_file_bytes)?;
    parse_touchstone(Input::new(text.as_bytes(), limits), default_ports)
}

pub fn parse_touchstone_file(
    path: &Path,
    limits: &ResourceLimits,
) -> SchemResult<TouchstoneNetwork> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let ports = match ext.strip_prefix('s').and_then(|s| s.strip_suffix('p')) {
        Some(s) => count(s)?,
        None => 2,
    };
    parse_touchstone(Input::new(open_file(path, limits)?, limits), ports)
}

#[derive(Clone, Copy)]
enum Encoding {
    Ri,
    Ma,
    Db,
}

struct Options {
    scale: f64,
    parameter: char,
    encoding: Encoding,
    z0: f64,
    row_major: bool,
}

impl Options {
    fn parse(line: &str) -> SchemResult<Self> {
        let mut options = Self {
            scale: 1e9,
            parameter: 's',
            encoding: Encoding::Ma,
            z0: 50.,
            row_major: false,
        };
        let lower = line.to_ascii_lowercase();
        let mut words = lower.split_whitespace();
        while let Some(word) = words.next() {
            match word {
                "hz" => options.scale = 1.,
                "khz" => options.scale = 1e3,
                "mhz" => options.scale = 1e6,
                "ghz" => options.scale = 1e9,
                "s" => options.parameter = 's',
                "y" => options.parameter = 'y',
                "z" => options.parameter = 'z',
                "ri" => options.encoding = Encoding::Ri,
                "ma" => options.encoding = Encoding::Ma,
                "db" => options.encoding = Encoding::Db,
                "r" => options.z0 = number(words.next().unwrap_or(""))?,
                _ => return Err(invalid("unsupported Touchstone option")),
            }
        }
        if options.z0 <= 0. {
            return Err(invalid("reference impedance must be positive"));
        }
        Ok(options)
    }

    fn decode(
        &self,
        row: &[f64],
        net: &mut TouchstoneNetwork,
        references: &[f64],
    ) -> SchemResult<()> {
        let n = net.num_ports;
        let f = row[0] * self.scale;
        if !f.is_finite() || f < 0. || net.frequencies_hz.last().is_some_and(|last| f <= *last) {
            return Err(invalid("invalid or unordered Touchstone frequencies"));
        }
        let mut m = Vec::with_capacity(n * n);
        for pair in row[1..].as_chunks::<2>().0 {
            let (a, b) = (pair[0], pair[1]);
            let z = match self.encoding {
                Encoding::Ri => Complex64::new(a, b),
                Encoding::Ma if a >= 0. => Complex64::from_polar(a, b.to_radians()),
                Encoding::Ma => return Err(invalid("negative magnitude")),
                Encoding::Db => Complex64::from_polar(10f64.powf(a / 20.), b.to_radians()),
            };
            if !z.is_finite() {
                return Err(invalid("non-finite network parameter"));
            }
            m.push(z);
        }
        if n == 2 && !self.row_major {
            m.swap(1, 2);
        }
        let s = match self.parameter {
            'y' => y_to_s(&m, n, net.z0_ohm)?,
            'z' => z_to_s(&m, n, net.z0_ohm)?,
            _ if references.iter().any(|&r| r != net.z0_ohm) => {
                renormalize(&m, references, net.z0_ohm)?
            }
            _ => m,
        };
        net.frequencies_hz.push(f);
        net.s_matrices.push(s);
        Ok(())
    }
}

fn parse_touchstone<R: BufRead>(
    mut input: Input<R>,
    default_ports: usize,
) -> SchemResult<TouchstoneNetwork> {
    let limits = input.limits;
    let mut net = TouchstoneNetwork {
        num_ports: default_ports,
        z0_ohm: 50.,
        frequencies_hz: vec![],
        s_matrices: vec![],
        comments: vec![],
    };
    let mut options = None;
    let mut row = Vec::new();
    let mut expected = None;
    let mut references = Vec::new();
    let (mut version2, mut reading_refs, mut network, mut ended) = (false, false, false, false);
    while let Some(line) = input.next_line()? {
        let line = if let Some((text, comment)) = line.split_once('!') {
            limits.check_usize("Touchstone comments", net.comments.len() + 1, MAX_VARIABLES)?;
            net.comments.push(comment.trim().to_owned());
            text.trim()
        } else {
            line
        };
        if line.is_empty() {
            continue;
        }
        if ended {
            return Err(invalid("data after Touchstone end"));
        }
        if let Some(opt) = line.strip_prefix('#') {
            if options.is_some() || network || reading_refs {
                return Err(invalid("duplicate or misplaced option line"));
            }
            let opt = Options::parse(opt)?;
            net.z0_ohm = opt.z0;
            options = Some(opt);
            continue;
        }
        let mut values = line;
        if let Some(keyword) = line.strip_prefix('[') {
            let (key, value) = keyword
                .split_once(']')
                .ok_or_else(|| invalid("malformed Touchstone keyword"))?;
            let value = value.trim();
            let key = key.trim().to_ascii_lowercase();
            if network && key != "end" {
                return Err(invalid("unexpected keyword in network data"));
            }
            if reading_refs && references.is_empty() {
                return Err(invalid("empty Touchstone reference"));
            }
            reading_refs = false;
            match key.as_str() {
                "version" if matches!(value, "1.0" | "1.1" | "2.0") => version2 = value == "2.0",
                "number of ports" => net.num_ports = count(value)?,
                "number of frequencies" => {
                    let n = count(value)?;
                    limits.check_usize("Touchstone points", n, limits.max_sim_points)?;
                    expected = Some(n);
                }
                "two-port data order" => {
                    let opt = options
                        .as_mut()
                        .ok_or_else(|| invalid("missing Touchstone options"))?;
                    opt.row_major = match value {
                        "12_21" => true,
                        "21_12" => false,
                        _ => return Err(invalid("invalid two-port order")),
                    };
                }
                "reference" if references.is_empty() => {
                    reading_refs = true;
                    values = value;
                }
                "matrix format" if value.eq_ignore_ascii_case("full") => {}
                "network data" if value.is_empty() => network = true,
                "end" if value.is_empty() => ended = true,
                _ => return Err(invalid("unsupported Touchstone keyword or value")),
            }
            if !reading_refs {
                continue;
            }
        }
        if reading_refs {
            for word in values.split_whitespace() {
                let z = number(word)?;
                if z <= 0. || references.len() >= MAX_PORTS {
                    return Err(invalid("invalid Touchstone reference impedance"));
                }
                references.push(z);
            }
            continue;
        }
        let opt = options
            .as_ref()
            .ok_or_else(|| invalid("missing Touchstone option line"))?;
        if version2 && !network {
            return Err(invalid("missing [Network Data]"));
        }
        network = true;
        if !(1..=MAX_PORTS).contains(&net.num_ports) {
            return Err(invalid("expected 1 to 32 ports"));
        }
        if references.len() > 1 && references.len() != net.num_ports {
            return Err(invalid("wrong number of Touchstone reference impedances"));
        }
        if let Some(&first) = references.first()
            && references.iter().all(|&r| r == first)
        {
            net.z0_ohm = first;
        }
        let width = 1 + 2 * net.num_ports * net.num_ports;
        for word in values.split_whitespace() {
            row.push(number(word)?);
            if row.len() == width {
                limits.check_usize(
                    "Touchstone points",
                    net.frequencies_hz.len() + 1,
                    limits.max_sim_points,
                )?;
                opt.decode(&row, &mut net, &references)?;
                row.clear();
            }
        }
    }
    if net.s_matrices.is_empty()
        || !row.is_empty()
        || (version2 && !ended)
        || expected.is_some_and(|n| n != net.frequencies_hz.len())
    {
        return Err(invalid("incomplete or inconsistent Touchstone network"));
    }
    Ok(net)
}

// Transform the incident and reflected power waves directly. Unlike a route
// through Z, this remains defined for ideal open circuits and through lines.
fn renormalize(s: &[Complex64], references: &[f64], z0: f64) -> SchemResult<Vec<Complex64>> {
    let n = references.len();
    let mut incident = vec![Complex64::ZERO; n * n];
    let mut reflected = incident.clone();
    for (r, &reference) in references.iter().enumerate() {
        let k = reference.sqrt() / z0.sqrt();
        let (p, q) = ((k + 1. / k) * 0.5, (k - 1. / k) * 0.5);
        for col in 0..n {
            let value = s[r * n + col];
            // Solve A^T S_new^T = B^T because S_new = B A^-1.
            incident[col * n + r] = q * value;
            reflected[col * n + r] = p * value;
        }
        incident[r * n + r] += p;
        reflected[r * n + r] += q;
    }
    let mut out = solve(incident, reflected, n)?;
    for r in 0..n {
        for col in 0..r {
            out.swap(r * n + col, col * n + r);
        }
    }
    Ok(out)
}

// Numerator and denominator are affine functions of the same matrix and
// commute. Solve D*X=N by pivoted Gauss-Jordan elimination to apply D^-1
// directly, without forming a separate inverse or subtracting near-equal terms.
fn convert(
    m: &[Complex64],
    n: usize,
    z0: f64,
    num: (f64, f64),
    den: (f64, f64),
) -> SchemResult<Vec<Complex64>> {
    if n == 0
        || n.checked_mul(n) != Some(m.len())
        || !z0.is_finite()
        || z0 <= 0.
        || m.iter().any(|z| !z.is_finite())
    {
        return Err(invalid(
            "invalid matrix dimensions, entries or reference impedance",
        ));
    }
    let affine = |(identity, scale): (f64, f64)| -> Vec<Complex64> {
        m.iter()
            .enumerate()
            .map(|(i, &z)| {
                if i / n == i % n {
                    z * scale + identity
                } else {
                    z * scale
                }
            })
            .collect()
    };
    solve(affine(den), affine(num), n)
}

fn solve(mut d: Vec<Complex64>, mut out: Vec<Complex64>, n: usize) -> SchemResult<Vec<Complex64>> {
    let norm = d.iter().map(|z| z.norm()).fold(0., f64::max);
    for col in 0..n {
        let mut pivot = col;
        for r in col + 1..n {
            if d[r * n + col].norm() > d[pivot * n + col].norm() {
                pivot = r;
            }
        }
        let divisor = d[pivot * n + col];
        if divisor.norm() <= f64::EPSILON * norm * (n as f64) {
            return Err(invalid("singular network conversion"));
        }
        for j in 0..n {
            d.swap(pivot * n + j, col * n + j);
            out.swap(pivot * n + j, col * n + j);
            d[col * n + j] /= divisor;
            out[col * n + j] /= divisor;
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = d[r * n + col];
            for j in 0..n {
                d[r * n + j] = d[r * n + j] - factor * d[col * n + j];
                out[r * n + j] = out[r * n + j] - factor * out[col * n + j];
            }
        }
    }
    if out.iter().any(|z| !z.is_finite()) {
        return Err(invalid("non-finite network conversion"));
    }
    Ok(out)
}

pub fn s_to_y(s: &[Complex64], n: usize, z0: f64) -> SchemResult<Vec<Complex64>> {
    convert(s, n, z0, (1. / z0, -1. / z0), (1., 1.))
}
pub fn y_to_s(y: &[Complex64], n: usize, z0: f64) -> SchemResult<Vec<Complex64>> {
    convert(y, n, z0, (1., -z0), (1., z0))
}
pub fn s_to_z(s: &[Complex64], n: usize, z0: f64) -> SchemResult<Vec<Complex64>> {
    convert(s, n, z0, (z0, z0), (1., -1.))
}
pub fn z_to_s(z: &[Complex64], n: usize, z0: f64) -> SchemResult<Vec<Complex64>> {
    convert(z, n, z0, (-z0, 1.), (z0, 1.))
}
pub fn s_to_abcd(s: &[Complex64], z0: f64) -> SchemResult<[Complex64; 4]> {
    let &[a, b, c, d] = s else {
        return Err(invalid("ABCD requires a two-port"));
    };
    if !z0.is_finite() || z0 <= 0. || c.norm() == 0. {
        return Err(invalid("invalid impedance or zero S21"));
    }
    let result = [
        ((1. + a) * (1. - d) + b * c) / (2. * c),
        z0 * ((1. + a) * (1. + d) - b * c) / (2. * c),
        ((1. - a) * (1. - d) - b * c) / (2. * z0 * c),
        ((1. - a) * (1. + d) + b * c) / (2. * c),
    ];
    if result.iter().any(|z| !z.is_finite()) {
        return Err(invalid("invalid ABCD conversion"));
    }
    Ok(result)
}
