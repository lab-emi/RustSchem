// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Pure-Rust type-safe scientific vector/complex formula engine (`rustschem-expr`) with
//! 40+ analog, mixed-signal, and RF measurement functions.
//!
//! Scalars broadcast over a trace. Combining traces requires identical x coordinates.
//! Times and frequencies use the active sweep's units. Phase and unwrap use radians,
//! while phase margin uses degrees. Crossings are numbered from one. Bandwidth is
//! measured at 3.000 dB below the first sample, with interpolation in dB versus x.
//!
//! FFT windows are symmetric and applied before zero padding. A single-sided
//! spectrum uses peak amplitudes for real signals. ADC measurements assume a
//! coherent record with one fundamental and exclude DC. THD and SNR use the
//! second through fifth harmonics by default, folding aliases at Nyquist.

#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::f64::consts::{E, LOG10_2, PI, TAU};

use num_complex::Complex64;
use rustschem_core::{SchemError, SchemResult};
use serde::{Deserialize, Serialize};

use crate::dataset::{SimDataset, TouchstoneNetwork, TraceVector, s_to_y, s_to_z};

/// Windowing functions for spectral FFT evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    Rect,
    Hann,
    BlackmanHarris,
}

/// Resource limits for safe expression parsing and evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExprEvalLimits {
    /// Maximum nested parser calls, additionally subject to an internal stack guard.
    pub max_depth: usize,
    /// Budget for syntax nodes, operations, and blocks of vector or matrix work.
    pub max_steps: usize,
    /// Maximum samples per vector, including a zero-padded FFT buffer.
    pub max_vec_len: usize,
}

impl Default for ExprEvalLimits {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_steps: 50_000,
            max_vec_len: 16_777_216,
        }
    }
}

/// Typed result value of a `rustschem-expr` expression.
#[derive(Debug, Clone, PartialEq)]
pub enum ExprValue {
    ScalarReal(f64),
    ScalarComplex(Complex64),
    VecReal { x: Vec<f64>, y: Vec<f64> },
    VecComplex { x: Vec<f64>, y: Vec<Complex64> },
}

impl ExprValue {
    pub fn as_scalar_real(&self) -> SchemResult<f64> {
        match self {
            Self::ScalarReal(v) => Ok(*v),
            Self::ScalarComplex(c) if c.im.abs() <= 1e-12 => Ok(c.re),
            Self::VecReal { y, .. } if y.len() == 1 => Ok(y[0]),
            Self::VecComplex { y, .. } if y.len() == 1 && y[0].im.abs() <= 1e-12 => Ok(y[0].re),
            _ => Err(SchemError::InvalidOp(
                "expression did not evaluate to a real scalar".to_owned(),
            )),
        }
    }
}

/// Evaluation context backed by a [`SimDataset`], optional [`TouchstoneNetwork`], and named bindings.
#[derive(Debug, Clone, Default)]
pub struct ExprContext {
    pub dataset: SimDataset,
    pub active_plot: usize,
    pub z0_ohm: f64,
    pub bindings: BTreeMap<String, ExprValue>,
}

impl ExprContext {
    #[must_use]
    pub fn from_dataset(dataset: SimDataset) -> Self {
        let z0 = dataset.touchstone.as_ref().map_or(50.0, |t| t.z0_ohm);
        Self {
            dataset,
            active_plot: 0,
            z0_ohm: z0,
            bindings: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn from_touchstone(net: TouchstoneNetwork) -> Self {
        let z0 = net.z0_ohm;
        Self {
            dataset: SimDataset {
                touchstone: Some(net),
                ..SimDataset::default()
            },
            active_plot: 0,
            z0_ohm: z0,
            bindings: BTreeMap::new(),
        }
    }
}

/// Built-in scientific functions. Signal selectors are part of the expression grammar.
#[must_use]
pub fn builtin_function_names() -> &'static [&'static str] {
    &[
        "re",
        "im",
        "mag",
        "abs",
        "phase",
        "phase_deg",
        "unwrap",
        "db",
        "db20",
        "db10",
        "conj",
        "sqrt",
        "ln",
        "log10",
        "exp",
        "sin",
        "cos",
        "tan",
        "atan2",
        "pow",
        "deriv",
        "integ",
        "rms",
        "avg",
        "mean",
        "min",
        "max",
        "pp",
        "pk2pk",
        "freq",
        "period",
        "at_x",
        "cross",
        "rising",
        "falling",
        "edge_time",
        "sample",
        "rise_time",
        "fall_time",
        "delay",
        "bw3db",
        "ugbw",
        "pm",
        "gm_margin",
        "gm",
        "fft",
        "thd_db",
        "thd",
        "snr_db",
        "sfdr_db",
        "enob",
        "rollett_k",
        "k_factor",
        "mu_stability",
        "mu_1",
        "mu_2",
        "mag_db",
        "msg_db",
        "gmax_db",
        "vswr",
        "z_in",
        "y_in",
        "z_diff",
        "z_cm",
        "l_eff_nh",
        "c_eff_ff",
        "r_eff_ohm",
        "q_factor",
        "srf_ghz",
        "sdd",
        "scc",
        "sdc",
        "scd",
        "cmrr_db",
        "imb_amp_db",
        "imb_phase_deg",
        "lp_nh",
        "ls_nh",
        "qp",
        "qs",
        "k_coupling",
        "dbm",
        "drain_eff",
        "de",
        "pae",
        "p1db",
        "ip1db",
        "op1db",
        "psat",
        "imd3_dbc",
        "iip3_dbm",
        "oip3_dbm",
        "nf_db",
    ]
}

use ExprValue as Value;
type C = Complex64;
type ResultValue = SchemResult<Value>;

fn invalid(s: &str) -> SchemError {
    SchemError::InvalidOp(s.to_owned())
}

fn limit(resource: &'static str, actual: usize, limit: usize) -> SchemResult<()> {
    if actual > limit {
        return Err(SchemError::ResourceLimit {
            resource,
            actual,
            limit,
        });
    }
    Ok(())
}

impl ExprValue {
    fn axis(&self) -> Option<&[f64]> {
        match self {
            Self::VecReal { x, .. } | Self::VecComplex { x, .. } => Some(x),
            _ => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::VecReal { y, .. } => y.len(),
            Self::VecComplex { y, .. } => y.len(),
            _ => 1,
        }
    }

    fn complex(&self) -> bool {
        matches!(self, Self::ScalarComplex(_) | Self::VecComplex { .. })
    }

    fn sample(&self, i: usize) -> C {
        match self {
            Self::ScalarReal(v) => (*v).into(),
            Self::ScalarComplex(v) => *v,
            Self::VecReal { y, .. } => y[i].into(),
            Self::VecComplex { y, .. } => y[i],
        }
    }

    fn real_trace(&self) -> SchemResult<(&[f64], &[f64])> {
        if let Self::VecReal { x, y } = self {
            Ok((x, y))
        } else {
            Err(invalid("expected a real trace"))
        }
    }

    fn checked(self) -> ResultValue {
        self.checked_with(false)
    }

    /// Reject non-finite samples. `nan_ok` admits `NaN` (never `±Inf`): the documented
    /// "undefined at this point" value of `mag_db()` where `K < 1`.
    fn checked_with(self, nan_ok: bool) -> ResultValue {
        if let Some(x) = self.axis() {
            if x.is_empty() || x.len() != self.len() || x.iter().any(|a| !a.is_finite()) {
                return Err(invalid("empty or inconsistent sweep axis"));
            }
        }
        let bad = |z: C| {
            if nan_ok {
                z.re.is_infinite() || z.im.is_infinite()
            } else {
                !z.is_finite()
            }
        };
        if (0..self.len()).any(|i| bad(self.sample(i))) {
            return Err(invalid("non-finite expression result"));
        }
        Ok(self)
    }
}

fn scalar(z: C, complex: bool) -> Value {
    if complex || z.im != 0. {
        Value::ScalarComplex(z)
    } else {
        Value::ScalarReal(z.re)
    }
}

fn trace(x: &[f64], y: Vec<C>, complex: bool) -> Value {
    if complex || y.iter().any(|z| z.im != 0.) {
        Value::VecComplex { x: x.to_vec(), y }
    } else {
        Value::VecReal {
            x: x.to_vec(),
            y: y.into_iter().map(|z| z.re).collect(),
        }
    }
}

// One broadcasting rule for arithmetic, complex functions, and RF measurements.
// Each argument is already validated before its parent is evaluated.
fn elementwise(args: &[Value], complex: bool, f: impl Fn(&[C]) -> C) -> ResultValue {
    let mut samples = [C::ZERO; 4];
    if args.is_empty() || args.len() > samples.len() {
        return Err(invalid("invalid argument count"));
    }
    let mut apply = |i| {
        for (z, arg) in samples.iter_mut().zip(args) {
            *z = arg.sample(i);
        }
        f(&samples[..args.len()])
    };
    if let Some(x) = args.iter().find_map(Value::axis) {
        if args.iter().filter_map(Value::axis).any(|axis| axis != x) {
            return Err(invalid("incompatible sweep axes"));
        }
        Ok(trace(x, (0..x.len()).map(apply).collect(), complex))
    } else {
        Ok(scalar(apply(0), complex))
    }
}

fn arithmetic(op: u8, args: &[Value]) -> ResultValue {
    let complex = args.iter().any(Value::complex);
    elementwise(args, complex, |z| {
        let (a, b) = (z[0], z[1]);
        match op {
            b'+' => a + b,
            b'-' => a - b,
            b'*' => a * b,
            b'/' => {
                if complex {
                    a / b
                } else {
                    C::from(a.re / b.re)
                }
            }
            _ if !complex && (a.re >= 0. || b.re.fract() == 0.) => C::from(a.re.powf(b.re)),
            _ if b.im == 0. => a.powf(b.re),
            _ => a.powc(b),
        }
    })
}

/// Evaluate a formula in a bounded Pratt parser. Binding power for prefix + / -
/// is lower than exponentiation. No recursive syntax tree is retained.
pub fn evaluate_expr(
    expr: &str,
    ctx: &ExprContext,
    limits: &ExprEvalLimits,
) -> SchemResult<ExprValue> {
    limit(
        "expression bytes",
        expr.len(),
        limits.max_steps.saturating_mul(256).min(4 * 1024 * 1024),
    )?;
    let mut parser = Parser {
        rest: expr,
        ctx,
        limits,
        steps: 0,
        nan_ok: false,
    };
    let value = parser.parse(0, 1)?;
    if !parser.rest.trim().is_empty() {
        return Err(invalid("unexpected trailing tokens"));
    }
    Ok(value)
}

pub fn evaluate_expr_scalar(
    expr: &str,
    ctx: &ExprContext,
    limits: &ExprEvalLimits,
) -> SchemResult<f64> {
    evaluate_expr(expr, ctx, limits)?.as_scalar_real()
}

struct Parser<'a> {
    rest: &'a str,
    ctx: &'a ExprContext,
    limits: &'a ExprEvalLimits,
    steps: usize,
    /// Set once `mag_db()` contributes: its `K < 1` points are `NaN` by definition, so `NaN`
    /// samples (never `±Inf`) are admitted for the rest of this expression.
    nan_ok: bool,
}

impl<'a> Parser<'a> {
    fn charge(&mut self, steps: usize) -> SchemResult<()> {
        self.steps = self.steps.saturating_add(steps);
        limit("expression steps", self.steps, self.limits.max_steps)
    }

    fn vector(&mut self, len: usize) -> SchemResult<()> {
        limit("expression vector length", len, self.limits.max_vec_len)?;
        // Large vector operations also consume work budget, in 4K-sample chunks.
        self.charge(len / 4096)
    }

    fn peek(&mut self) -> Option<u8> {
        self.rest = self.rest.trim_start();
        self.rest.as_bytes().first().copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.rest = &self.rest[1..];
            true
        } else {
            false
        }
    }

    fn parse(&mut self, min_bp: u8, depth: usize) -> ResultValue {
        // A caller can tighten the recursion limit, never remove the stack guard.
        limit("expression depth", depth, self.limits.max_depth.min(96))?;
        self.charge(1)?;
        let mut lhs = match self.peek() {
            Some(sign @ (b'+' | b'-')) => {
                self.rest = &self.rest[1..];
                let v = self.parse(5, depth + 1)?;
                if sign == b'-' {
                    elementwise(std::slice::from_ref(&v), v.complex(), |z| -z[0])?
                } else {
                    v
                }
            }
            Some(b'(') => {
                self.rest = &self.rest[1..];
                let v = self.parse(0, depth + 1)?;
                if !self.eat(b')') {
                    return Err(invalid("missing closing parenthesis"));
                }
                v
            }
            Some(b'0'..=b'9' | b'.') => self.literal()?,
            Some(b'a'..=b'z' | b'A'..=b'Z' | b'_') => self.identifier(depth)?,
            _ => return Err(invalid("expected number, signal or function")),
        }
        .checked_with(self.nan_ok)?;
        while let Some(op) = self.peek() {
            let (left, right) = match op {
                b'+' | b'-' => (1, 2),
                b'*' | b'/' => (3, 4),
                b'^' => (6, 5),
                _ => break,
            };
            if left < min_bp {
                break;
            }
            self.rest = &self.rest[1..];
            let rhs = self.parse(right, depth + 1)?;
            self.charge(1 + lhs.len().max(rhs.len()) / 4096)?;
            lhs = arithmetic(op, &[lhs, rhs])?.checked_with(self.nan_ok)?;
        }
        Ok(lhs)
    }

    fn literal(&mut self) -> ResultValue {
        let start = self.rest;
        self.rest = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(rest) = self.rest.strip_prefix('.') {
            self.rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        }
        if let Some(rest) = self.rest.strip_prefix(['e', 'E']) {
            self.rest = rest
                .strip_prefix(['+', '-'])
                .unwrap_or(rest)
                .trim_start_matches(|c: char| c.is_ascii_digit());
        }
        let num = start[..start.len() - self.rest.len()]
            .parse::<f64>()
            .map_err(|_| invalid("malformed numeric literal"))?;
        let suffix = self.rest;
        self.rest = self
            .rest
            .trim_start_matches(|c: char| c.is_ascii_alphabetic());
        let suffix = suffix[..suffix.len() - self.rest.len()].to_ascii_lowercase();
        let imag = suffix.ends_with(['i', 'j']);
        let scale = match suffix.strip_suffix(['i', 'j']).unwrap_or(&suffix) {
            "" => 1.,
            "f" => 1e-15,
            "p" => 1e-12,
            "n" => 1e-9,
            "u" => 1e-6,
            "m" => 1e-3,
            "k" => 1e3,
            "meg" => 1e6,
            "g" => 1e9,
            "t" => 1e12,
            _ => return Err(invalid("unknown numeric suffix")),
        };
        Ok(if imag {
            Value::ScalarComplex(C::new(0., num * scale))
        } else {
            Value::ScalarReal(num * scale)
        })
    }

    fn identifier(&mut self, depth: usize) -> ResultValue {
        let start = self.rest;
        self.rest = self
            .rest
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'));
        let name = &start[..start.len() - self.rest.len()];
        let lower = name.to_ascii_lowercase();
        let id = lower.as_str();
        if self.eat(b'(') {
            if matches!(id, "v" | "i" | "s" | "y" | "z") {
                return self.selector(id);
            }
            return self.call(id, depth);
        }
        if let Some(v) = self.lookup(name)? {
            return Ok(v);
        }
        if let [b's', a @ b'1'..=b'9', b @ b'1'..=b'9'] = id.as_bytes() {
            return self.port("s", (a - b'0') as usize, (b - b'0') as usize);
        }
        let v = match id {
            "i" | "j" => return Ok(Value::ScalarComplex(C::I)),
            "pi" => PI,
            "e" => E,
            "c0" => 299_792_458.,
            "kb" => 1.380649e-23,
            "q_e" => 1.602176634e-19,
            "z0" => self.z0(),
            "x" | "freq" | "time" | "frequency" => {
                let x = self.axis()?;
                return Ok(Value::VecReal { x: x.clone(), y: x });
            }
            _ => return Err(invalid("unknown expression identifier")),
        };
        Ok(Value::ScalarReal(v))
    }

    fn selector(&mut self, id: &str) -> ResultValue {
        let (args, rest) = self
            .rest
            .split_once(')')
            .ok_or_else(|| invalid("unterminated signal reference"))?;
        self.rest = rest;
        let mut fields = args.split(',').map(str::trim);
        let a = fields.next().unwrap_or_default();
        let b = fields.next();
        if a.is_empty() || b == Some("") || fields.next().is_some() || args.contains('(') {
            return Err(invalid("invalid signal arguments"));
        }
        match (id, b) {
            ("v" | "i", None) => self.signal(id, a),
            ("v", Some(b)) => arithmetic(
                b'-',
                &[
                    self.signal("v", a)?.checked()?,
                    self.signal("v", b)?.checked()?,
                ],
            ),
            ("s" | "y" | "z", Some(b)) => {
                let index = |s: &str| {
                    s.parse::<usize>()
                        .ok()
                        .filter(|i| *i > 0)
                        .ok_or_else(|| invalid("invalid port index"))
                };
                self.port(id, index(a)?, index(b)?)
            }
            _ => Err(invalid("invalid selector arity")),
        }
    }

    fn signal(&mut self, id: &str, node: &str) -> ResultValue {
        if id == "v" && node == "0" {
            return Ok(Value::ScalarReal(0.));
        }
        if let Some(v) = self.lookup(&format!("{id}({node})"))? {
            return Ok(v);
        }
        // The v2 partition uses an injective SPICE encoding for arbitrary net names.
        if id == "v"
            && self.ctx.dataset.mixed.is_some()
            && let Some(v) =
                self.lookup(&format!("v({})", rustschem_core::v2::escape_spice(node)))?
        {
            return Ok(v);
        }
        if id == "i" {
            if let Some(v) = self.lookup(&format!("{node}#branch"))? {
                return Ok(v);
            }
            if let Some((device, pin)) = node.rsplit_once('.') {
                let negative = match pin.to_ascii_lowercase().as_str() {
                    "n" | "neg" | "-" | "2" | "b" => Some(true),
                    "p" | "pos" | "+" | "1" | "a" => Some(false),
                    _ => None,
                };
                if let Some(negative) = negative {
                    for alias in [format!("i({device})"), format!("{device}#branch")] {
                        if let Some(v) = self.lookup(&alias)? {
                            return if negative {
                                elementwise(std::slice::from_ref(&v), v.complex(), |z| -z[0])
                            } else {
                                Ok(v)
                            };
                        }
                    }
                }
            }
        }
        self.lookup(node)?
            .ok_or_else(|| invalid("missing voltage/current trace"))
    }

    fn z0(&self) -> f64 {
        if self.ctx.z0_ohm == 0. {
            self.ctx
                .dataset
                .touchstone
                .as_ref()
                .map_or(50., |net| net.z0_ohm)
        } else {
            self.ctx.z0_ohm
        }
    }

    fn axis(&mut self) -> SchemResult<Vec<f64>> {
        if let Some(plot) = self.ctx.dataset.plots.get(self.ctx.active_plot)
            && let Some(v) = plot.x_name.as_deref().and_then(|n| plot.variable(n))
        {
            self.vector(v.values.len())?;
            return plot.x_values().ok_or_else(|| invalid("missing plot axis"));
        }
        if let Some(net) = &self.ctx.dataset.touchstone {
            self.vector(net.frequencies_hz.len())?;
            return Ok(net.frequencies_hz.clone());
        }
        if let Some(x) = self.ctx.bindings.values().find_map(Value::axis) {
            self.vector(x.len())?;
            return Ok(x.to_vec());
        }
        Err(invalid("no active sweep"))
    }

    fn lookup(&mut self, name: &str) -> SchemResult<Option<Value>> {
        if let Some(bound) = self.ctx.bindings.get(name).or_else(|| {
            self.ctx
                .bindings
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v)
        }) {
            if let Some(x) = bound.axis() {
                self.vector(x.len().max(bound.len()))?;
            }
            return Ok(Some(bound.clone().checked()?));
        }
        let Some(plot) = self.ctx.dataset.plots.get(self.ctx.active_plot) else {
            return Ok(None);
        };
        let Some(v) = plot.variable(name) else {
            return Ok(None);
        };
        self.vector(v.values.len())?;
        let x = if plot.x_name.is_some() {
            self.axis()?
        } else {
            (0..v.values.len()).map(|i| i as f64).collect()
        };
        if v.values.len() != x.len() {
            return Err(invalid("inconsistent plot trace length"));
        }
        let value = if plot.x_name.as_ref() == Some(&v.name) {
            Value::VecReal { x: x.clone(), y: x }
        } else {
            match &v.values {
                TraceVector::Real(y) => Value::VecReal { x, y: y.clone() },
                TraceVector::Complex(y) => Value::VecComplex { x, y: y.clone() },
            }
        };
        Ok(Some(value.checked()?))
    }

    fn port(&mut self, id: &str, r: usize, c: usize) -> ResultValue {
        if let Some(v) = self.lookup(&format!("{id}({r},{c})"))? {
            return Ok(v);
        }
        if r < 10
            && c < 10
            && let Some(v) = self.lookup(&format!("{id}{r}{c}"))?
        {
            return Ok(v);
        }
        if let Some(v) = self.lookup(&format!("{id}[{r},{c}]"))? {
            return Ok(v);
        }
        // ngspice SP Analysis uses S_2_1, Y_2_1 and Z_2_1 in raw plots.
        if let Some(v) = self.lookup(&format!("{id}_{r}_{c}"))? {
            return Ok(v);
        }
        self.network(id != "s", |n, m, z0| {
            if r > n || c > n {
                return Err(invalid("port index out of range"));
            }
            let i = (r - 1) * n + c - 1;
            Ok(match id {
                "y" => s_to_y(m, n, z0)?[i],
                "z" => s_to_z(m, n, z0)?[i],
                _ => m[i],
            })
        })
    }

    fn network(
        &mut self,
        convert: bool,
        mut f: impl FnMut(usize, &[C], f64) -> SchemResult<C>,
    ) -> ResultValue {
        let net = self
            .ctx
            .dataset
            .touchstone
            .as_ref()
            .ok_or_else(|| invalid("missing Touchstone network"))?;
        let n = net.num_ports;
        let x = &net.frequencies_hz;
        self.vector(x.len())?;
        if !(1..=32).contains(&n) || net.s_matrices.len() != x.len() {
            return Err(invalid("inconsistent network dimensions"));
        }
        if convert {
            // Each Y/Z extraction performs a dense solve per frequency.
            self.charge(x.len().saturating_mul(n * n * n) / 4096)?;
        }
        let mut y = Vec::with_capacity(x.len());
        for m in &net.s_matrices {
            if m.len() != n * n {
                return Err(invalid("inconsistent network matrix"));
            }
            y.push(f(n, m, net.z0_ohm)?);
        }
        Value::VecComplex { x: x.clone(), y }.checked()
    }

    /// edge_time(signal, n) counts both polarities starting at zero.
    /// edge_time(rising(signal), n) restricts the count to one polarity.
    fn event_call(&mut self, id: &str, depth: usize) -> ResultValue {
        let polarity = match id {
            "rising" => Some(true),
            "falling" => Some(false),
            _ => None,
        };
        let input = self.rest.trim_start();
        let name = input.split([',', ')']).next().unwrap_or_default().trim();
        let times = if let Some(trace) = self
            .ctx
            .dataset
            .mixed
            .as_ref()
            .and_then(|m| m.digital_signals.get(name))
        {
            if trace.width != 1 {
                return Err(invalid("edge detection requires a single bit"));
            }
            self.vector(trace.transitions.len())?;
            self.rest = &input[name.len()..];
            trace.edges(polarity)
        } else {
            let nested = id == "edge_time"
                && input.split_once('(').is_some_and(|(f, _)| {
                    matches!(f.trim().to_ascii_lowercase().as_str(), "rising" | "falling")
                });
            let v = self.parse(0, depth + 1)?;
            let (x, y) = v.real_trace()?;
            if nested {
                y.to_vec()
            } else {
                increasing(x)?;
                let (lo, hi) = levels(y);
                let mid = lo.midpoint(hi);
                y.windows(2)
                    .enumerate()
                    .filter_map(|(i, p)| {
                        let up = p[0] < mid && p[1] >= mid;
                        let down = p[0] > mid && p[1] <= mid;
                        ((up || down) && polarity.is_none_or(|r| r == up))
                            .then(|| x[i] + (x[i + 1] - x[i]) * (mid - p[0]) / (p[1] - p[0]))
                    })
                    .collect()
            }
        };
        let value = if id == "edge_time" {
            if !self.eat(b',') {
                return Err(invalid("edge_time requires a zero-based edge index"));
            }
            let i = integer(&self.parse(0, depth + 1)?, 0)?;
            Value::ScalarReal(
                *times
                    .get(i)
                    .ok_or_else(|| invalid("edge index outside trace"))?,
            )
        } else {
            if times.is_empty() {
                return Err(invalid("no matching edges"));
            }
            Value::VecReal {
                x: times.clone(),
                y: times,
            }
        };
        if !self.eat(b')') {
            return Err(invalid("expected end of edge function"));
        }
        Ok(value)
    }

    fn call(&mut self, id: &str, depth: usize) -> ResultValue {
        if matches!(id, "rising" | "falling" | "edge_time") {
            return self.event_call(id, depth);
        }
        let id = match id {
            "thd" => "thd_db",
            "gm" => "gm_margin",
            "pk2pk" => "pp",
            "k_factor" => "rollett_k",
            "mu_1" => "mu_stability",
            "de" => "drain_eff",
            other => other,
        };
        let mut args = Vec::new();
        let mut window = WindowKind::Rect;
        if !self.eat(b')') {
            loop {
                if args.len() >= 4 {
                    return Err(invalid("too many arguments"));
                }
                if self.eat(b'"') {
                    let (word, rest) = self
                        .rest
                        .split_once('"')
                        .ok_or_else(|| invalid("unterminated string"))?;
                    self.rest = rest;
                    match (id, args.len()) {
                        ("fft", 1) => {
                            window = match word.to_ascii_lowercase().as_str() {
                                "rect" => WindowKind::Rect,
                                "hann" => WindowKind::Hann,
                                "blackman_harris" => WindowKind::BlackmanHarris,
                                _ => return Err(invalid("unknown FFT window")),
                            };
                            if !self.eat(b')') {
                                return Err(invalid("expected end of fft"));
                            }
                            break;
                        }
                        ("cross", 2) => {
                            args.push(Value::ScalarReal(
                                match word.to_ascii_lowercase().as_str() {
                                    "rising" => 1.,
                                    "falling" => -1.,
                                    "either" => 0.,
                                    _ => return Err(invalid("unknown crossing edge")),
                                },
                            ));
                        }
                        _ => return Err(invalid("unexpected string argument")),
                    }
                } else {
                    args.push(self.parse(0, depth + 1)?);
                }
                if self.eat(b')') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(invalid("expected comma or closing parenthesis"));
                }
            }
        }
        let args = args.as_slice();
        self.charge(1 + args.iter().map(Value::len).max().unwrap_or(0) / 4096)?;
        match (id, args) {
            ("sample", [signal, events]) => {
                let (axis, _) = signal.real_trace()?;
                increasing(axis)?;
                let times = match events {
                    Value::ScalarReal(t) => vec![*t],
                    Value::VecReal { y, .. } => y.clone(),
                    _ => return Err(invalid("sample expects real event times")),
                };
                let y = times
                    .iter()
                    .map(|t| interpolate(signal, axis, *t).map(|z| z.re))
                    .collect::<SchemResult<_>>()?;
                Ok(Value::VecReal { x: times, y })
            }
            ("pow", [_, _]) => arithmetic(b'^', args),
            ("atan2", [a, b]) if !a.complex() && !b.complex() => {
                elementwise(args, false, |z| z[0].re.atan2(z[1].re).into())
            }
            ("unwrap", [v]) => {
                let x = v.axis().ok_or_else(|| invalid("unwrap requires a trace"))?;
                let mut y: Vec<_> = (0..x.len())
                    .map(|i| {
                        if v.complex() {
                            v.sample(i).arg()
                        } else {
                            v.sample(i).re
                        }
                    })
                    .collect();
                unwrap(&mut y);
                Ok(Value::VecReal { x: x.to_vec(), y })
            }
            ("deriv" | "integ" | "rms" | "avg" | "mean" | "min" | "max" | "at_x", _) => {
                calculus(id, args)
            }
            ("pp", [v]) => {
                let (lo, hi) = match v {
                    Value::VecReal { y, .. } => levels(y),
                    Value::VecComplex { y, .. } => y
                        .iter()
                        .map(|z| z.norm())
                        .fold((f64::INFINITY, 0.0_f64), |(lo, hi), m| {
                            (lo.min(m), hi.max(m))
                        }),
                    _ => return Err(invalid("pp requires a trace")),
                };
                Ok(Value::ScalarReal(hi - lo))
            }
            ("freq" | "period", [v]) => {
                let (x, y) = v.real_trace()?;
                let period = oscillation_period(x, y)?;
                Ok(Value::ScalarReal(if id == "freq" {
                    period.recip()
                } else {
                    period
                }))
            }
            ("cross" | "rise_time" | "fall_time" | "delay", _) => timing(id, args),
            ("bw3db" | "ugbw" | "pm" | "gm_margin", [h]) => frequency_measurement(id, h),
            ("fft", [v]) => fft(v, window, self.limits.max_vec_len),
            ("thd_db" | "snr_db" | "sfdr_db" | "enob", [v]) => {
                spectral_metric(id, v, 5, self.limits.max_vec_len)
            }
            ("thd_db", [v, h]) => spectral_metric(id, v, integer(h, 2)?, self.limits.max_vec_len),
            ("rollett_k" | "mu_stability" | "mu_2" | "mag_db" | "msg_db" | "gmax_db", []) => {
                let s = [
                    self.port("s", 1, 1)?,
                    self.port("s", 1, 2)?,
                    self.port("s", 2, 1)?,
                    self.port("s", 2, 2)?,
                ];
                self.nan_ok |= id == "mag_db";
                stability(id, &s)
            }
            (
                "rollett_k" | "mu_stability" | "mu_2" | "mag_db" | "msg_db" | "gmax_db",
                [_, _, _, _],
            ) => {
                self.nan_ok |= id == "mag_db";
                stability(id, args)
            }
            ("z_in" | "y_in", []) => {
                impedance(id, &[self.port("s", 1, 1)?, Value::ScalarReal(self.z0())])
            }
            ("z_in" | "y_in", [_]) => {
                elementwise(args, true, |z| input_impedance(id, z[0], self.z0().into()))
            }
            ("z_in" | "y_in", [_, _]) => impedance(id, args),
            ("z_diff" | "z_cm", []) => self.network(true, |n, s, z0| {
                if n < 2 {
                    return Err(invalid("expected at least a two-port network"));
                }
                let z = s_to_z(s, n, z0)?;
                Ok(if id == "z_diff" {
                    z[0] + z[n + 1] - z[1] - z[n]
                } else {
                    0.25 * (z[0] + z[n + 1] + z[1] + z[n])
                })
            }),
            ("l_eff_nh" | "c_eff_ff" | "r_eff_ohm" | "q_factor" | "srf_ghz", []) => {
                let z = self.network(true, |n, s, z0| {
                    if n > 2 {
                        return Err(invalid("expected a one- or two-port network"));
                    }
                    let z = s_to_z(s, n, z0)?;
                    Ok(if n == 1 {
                        z[0]
                    } else {
                        z[0] + z[3] - z[1] - z[2]
                    })
                })?;
                if id == "srf_ghz" {
                    srf_ghz_from_z(&z)
                } else {
                    passive_metric(id, &z)
                }
            }
            ("l_eff_nh" | "c_eff_ff" | "r_eff_ohm" | "q_factor", [z]) => passive_metric(id, z),
            ("srf_ghz", [z]) => srf_ghz_from_z(z),
            ("sdd" | "scc" | "sdc" | "scd", [r, c]) => {
                let ri = integer(r, 1)?;
                let ci = integer(c, 1)?;
                if ri > 2 || ci > 2 {
                    return Err(invalid("mixed-mode pair index must be 1 or 2"));
                }
                self.network(false, |n, s, _| mixed_mode_entry(id, n, s, ri, ci))
            }
            ("cmrr_db" | "imb_amp_db" | "imb_phase_deg", []) => {
                let res = self.network(false, |n, s, _| {
                    if n < 3 {
                        return Err(invalid("balun metric requires at least 3 ports"));
                    }
                    let (sa, sb) = if n >= 4 {
                        (s[2 * n], s[3 * n])
                    } else {
                        (s[n], s[2 * n])
                    };
                    let v = match id {
                        "cmrr_db" => {
                            let sd = (sa - sb).norm();
                            let sc = (sa + sb).norm().max(1e-18);
                            20. * (sd.max(1e-18) / sc).log10()
                        }
                        "imb_amp_db" => 20. * (sa.norm().max(1e-18) / sb.norm().max(1e-18)).log10(),
                        _ => {
                            let mut d = (sa.arg() - sb.arg()).to_degrees() - 180.0;
                            while d > 180.0 {
                                d -= 360.0;
                            }
                            while d < -180.0 {
                                d += 360.0;
                            }
                            d
                        }
                    };
                    Ok(C::from(v))
                })?;
                real_part_only(res)
            }
            ("lp_nh" | "ls_nh" | "qp" | "qs" | "k_coupling", []) => {
                let res = self.network(true, |n, s, z0| {
                    if n < 4 {
                        return Err(invalid("transformer metric requires at least 4 ports"));
                    }
                    let z = s_to_z(s, n, z0)?;
                    let zd11 = z[0] + z[n + 1] - z[1] - z[n];
                    let zd22 = z[2 * n + 2] + z[3 * n + 3] - z[2 * n + 3] - z[3 * n + 2];
                    let zd12 = z[2] - z[3] - z[n + 2] + z[n + 3];
                    Ok(match id {
                        "lp_nh" | "qp" => zd11,
                        "ls_nh" | "qs" => zd22,
                        _ => C::from(
                            zd12.im.abs() / (zd11.im.abs() * zd22.im.abs()).max(1e-30).sqrt(),
                        ),
                    })
                })?;
                match id {
                    "lp_nh" | "ls_nh" => passive_metric("l_eff_nh", &res),
                    "qp" | "qs" => passive_metric("q_factor", &res),
                    _ => real_part_only(res),
                }
            }
            ("dbm", [p]) => elementwise(std::slice::from_ref(p), false, |v| {
                C::from(10. * (v[0].re.max(1e-30) * 1e3).log10())
            }),
            ("drain_eff", [pout, pdc]) => elementwise(&[pout.clone(), pdc.clone()], false, |v| {
                C::from(100. * v[0].re / v[1].re.max(1e-30))
            }),
            ("pae", [pout, pin, pdc]) => {
                elementwise(&[pout.clone(), pin.clone(), pdc.clone()], false, |v| {
                    C::from(100. * (v[0].re - v[1].re) / v[2].re.max(1e-30))
                })
            }
            ("psat", [pout]) => {
                let (_, y) = pout.real_trace()?;
                let peak = y.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                Ok(Value::ScalarReal(peak))
            }
            ("p1db" | "ip1db" | "op1db", [pin, pout]) => compression_1db(pin, pout, id == "ip1db"),
            ("imd3_dbc", [pfund, pim3]) => {
                elementwise(&[pfund.clone(), pim3.clone()], false, |v| {
                    C::from(v[1].re - v[0].re)
                })
            }
            ("iip3_dbm", [pin, imd3]) => elementwise(&[pin.clone(), imd3.clone()], false, |v| {
                C::from(v[0].re + 0.5 * v[1].re.abs())
            }),
            ("oip3_dbm", [pout, imd3]) => elementwise(&[pout.clone(), imd3.clone()], false, |v| {
                C::from(v[0].re + 0.5 * v[1].re.abs())
            }),
            ("nf_db", []) => self
                .lookup("nf_db")?
                .ok_or_else(|| invalid("missing noise figure")),
            ("nf_db", [_, _, _]) if !args.iter().any(Value::complex) => {
                elementwise(args, false, |z| {
                    let power = |d: f64| 10f64.powf(d / 10.);
                    C::from(10. * (power(z[0].re) + (power(z[2].re) - 1.) / power(z[1].re)).log10())
                })
            }
            (_, [_]) => unary(id, args),
            _ => Err(invalid("unknown function or invalid arguments")),
        }
    }
}

fn integer(v: &Value, min: usize) -> SchemResult<usize> {
    let n = v.as_scalar_real()?;
    if n.fract() != 0. || n < min as f64 || n >= usize::MAX as f64 {
        return Err(invalid("integer argument out of range"));
    }
    Ok(n as usize)
}

fn unary(id: &str, args: &[Value]) -> ResultValue {
    let complex = args[0].complex();
    let (preserve, op): (bool, fn(C) -> C) = match id {
        "re" => (false, |z| z.re.into()),
        "im" => (false, |z| z.im.into()),
        "mag" | "abs" => (false, |z| z.norm().into()),
        "phase" => (false, |z| z.arg().into()),
        "phase_deg" => (false, |z| z.arg().to_degrees().into()),
        // `db` is the conventional voltage-ratio spelling used in SPICE
        // `.meas` decks and is an exact alias of `db20`.
        "db" | "db20" => (false, |z| (20. * z.norm().log10()).into()),
        "db10" => (false, |z| (10. * z.norm().log10()).into()),
        "conj" => (true, |z| z.conj()),
        "sqrt" => (true, C::sqrt),
        "ln" => (true, C::ln),
        "log10" => (true, |z| z.ln() / std::f64::consts::LN_10),
        "exp" => (true, C::exp),
        "sin" => (true, C::sin),
        "cos" => (true, C::cos),
        "tan" => (true, C::tan),
        "vswr" => (false, |z| ((1. + z.norm()) / (1. - z.norm())).into()),
        _ => return Err(invalid("unknown unary function or invalid arity")),
    };
    elementwise(args, preserve && complex, |z| op(z[0]))
}

// Phase in radians. A constant-time correction handles arbitrary finite jumps.
fn unwrap(phase: &mut [f64]) {
    for i in 1..phase.len() {
        let delta = phase[i] - phase[i - 1];
        if delta.abs() > PI {
            phase[i] -= TAU * (delta / TAU).round();
        }
    }
}

fn increasing(x: &[f64]) -> SchemResult<()> {
    if x.len() < 2 || x.windows(2).any(|p| p[0] >= p[1]) {
        return Err(invalid("requires a strictly increasing sweep"));
    }
    Ok(())
}

fn interpolate(v: &Value, x: &[f64], target: f64) -> SchemResult<C> {
    let i = x.partition_point(|&xi| xi < target);
    if x.get(i) == Some(&target) {
        return Ok(v.sample(i));
    }
    if i == 0 || i == x.len() {
        return Err(invalid("target outside sweep"));
    }
    let t = (target - x[i - 1]) / (x[i] - x[i - 1]);
    Ok(v.sample(i - 1) * (1. - t) + v.sample(i) * t)
}

fn calculus(id: &str, args: &[Value]) -> ResultValue {
    let Some(y) = args.first() else {
        return Err(invalid("expected a trace"));
    };
    let axis = y.axis().ok_or_else(|| invalid("expected a trace"))?;
    let n = axis.len();
    let x = match (id, args) {
        ("deriv" | "integ", [_, other]) => {
            let (_, x) = other.real_trace()?;
            if x.len() != n {
                return Err(invalid("inconsistent independent variable length"));
            }
            x
        }
        ("avg" | "mean", [_]) => {
            let sum: C = (0..n).map(|i| y.sample(i)).sum();
            return Ok(scalar(sum / n as f64, y.complex()));
        }
        ("min" | "max", [_]) => {
            let (_, v) = y.real_trace()?;
            let op = if id == "min" { f64::min } else { f64::max };
            return Ok(Value::ScalarReal(v.iter().copied().fold(v[0], op)));
        }
        ("rms" | "deriv" | "integ", [_]) | ("integ", [_, _, _]) | ("at_x", [_, _]) => axis,
        _ => return Err(invalid("invalid calculus arguments")),
    };
    if id == "at_x" && n == 1 {
        return Ok(scalar(
            interpolate(y, x, args[1].as_scalar_real()?)?,
            y.complex(),
        ));
    }
    increasing(x)?;
    match id {
        "deriv" => {
            let values = (0..n)
                .map(|i| {
                    let a = i.saturating_sub(1);
                    let b = (i + 1).min(n - 1);
                    (y.sample(b) - y.sample(a)) / (x[b] - x[a])
                })
                .collect();
            Ok(trace(x, values, y.complex()))
        }
        "integ" if args.len() == 3 => {
            let a = args[1].as_scalar_real()?;
            let b = args[2].as_scalar_real()?;
            let (lo, hi) = (a.min(b), a.max(b));
            let (mut prev, mut left) = (interpolate(y, x, lo)?, lo);
            let mut sum = C::ZERO;
            for i in x.partition_point(|&t| t <= lo)..x.partition_point(|&t| t < hi) {
                let next = y.sample(i);
                sum += (prev + next) * (0.5 * (x[i] - left));
                (prev, left) = (next, x[i]);
            }
            sum += (prev + interpolate(y, x, hi)?) * (0.5 * (hi - left));
            Ok(scalar(if a > b { -sum } else { sum }, y.complex()))
        }
        "integ" => {
            let mut sum = C::ZERO;
            let values = (0..n)
                .map(|i| {
                    if i > 0 {
                        sum += (y.sample(i - 1) + y.sample(i)) * (0.5 * (x[i] - x[i - 1]));
                    }
                    sum
                })
                .collect();
            Ok(trace(x, values, y.complex()))
        }
        "rms" => {
            let sum: f64 = (1..n)
                .map(|i| {
                    (y.sample(i - 1).norm_sqr() + y.sample(i).norm_sqr()) * 0.5 * (x[i] - x[i - 1])
                })
                .sum();
            Ok(Value::ScalarReal((sum / (x[n - 1] - x[0])).sqrt()))
        }
        _ => Ok(scalar(
            interpolate(y, x, args[1].as_scalar_real()?)?,
            y.complex(),
        )),
    }
}

// Return the upper index and fractional position in the crossing segment.
// Count a plateau at the threshold once, on entry.
fn crossing(
    y: &[f64],
    threshold: f64,
    edge: i8,
    mut occurrence: usize,
    from: usize,
) -> SchemResult<(usize, f64)> {
    for i in from.max(1)..y.len() {
        let (a, b) = (y[i - 1], y[i]);
        if (edge >= 0 && a < threshold && b >= threshold)
            || (edge <= 0 && a > threshold && b <= threshold)
        {
            occurrence -= 1;
            if occurrence == 0 {
                return Ok((i, (threshold - a) / (b - a)));
            }
        }
    }
    Err(invalid("requested crossing not found"))
}

fn lerp(v: &[f64], (i, t): (usize, f64)) -> f64 {
    v[i - 1] + t * (v[i] - v[i - 1])
}

fn levels(y: &[f64]) -> (f64, f64) {
    y.iter()
        .fold((y[0], y[0]), |(lo, hi), &v| (lo.min(v), hi.max(v)))
}

// Skip startup by elapsed time, not sample count: adaptive transient sweeps
// can have many more samples near an initial condition than in steady state.
fn oscillation_period(x: &[f64], y: &[f64]) -> SchemResult<f64> {
    increasing(x)?;
    let start = 0.6 * x[0] + 0.4 * x[x.len() - 1];
    let first = x.partition_point(|&t| t < start).min(y.len() - 1);
    let (lo, hi) = levels(&y[first..]);
    let midpoint = lo.midpoint(hi);
    let mut from = first.max(1);
    let mut first_time = None;
    let mut last_time = 0.;
    let mut count = 0;
    while let Ok(pos) = crossing(y, midpoint, 1, 1, from) {
        from = pos.0 + 1;
        let time = lerp(x, pos);
        if time >= start {
            first_time.get_or_insert(time);
            last_time = time;
            count += 1;
        }
    }
    if count < 2 {
        return Err(invalid(
            "freq/period requires at least two rising crossings in steady state",
        ));
    }
    Ok((last_time - first_time.unwrap()) / f64::from(count - 1))
}

fn timing(id: &str, args: &[Value]) -> ResultValue {
    let (x, y) = args
        .first()
        .ok_or_else(|| invalid("missing timing trace"))?
        .real_trace()?;
    increasing(x)?;
    let (lo, hi) = levels(y);
    let time = match (id, args) {
        ("cross", [_, thr, ..]) => {
            let edge = args.get(2).map_or(Ok(0.), Value::as_scalar_real)?;
            if !matches!(edge, -1.0 | 0.0 | 1.0) {
                return Err(invalid("bad edge"));
            }
            let occurrence = args.get(3).map_or(Ok(1), |v| integer(v, 1))?;
            lerp(
                x,
                crossing(y, thr.as_scalar_real()?, edge as i8, occurrence, 1)?,
            )
        }
        ("rise_time" | "fall_time", [_] | [_, _, _]) => {
            let rising = id == "rise_time";
            let (start, end) = if args.len() == 3 {
                (args[1].as_scalar_real()?, args[2].as_scalar_real()?)
            } else if rising {
                (0.1, 0.9)
            } else {
                (0.9, 0.1)
            };
            if !(0.0..=1.0).contains(&start)
                || !(0.0..=1.0).contains(&end)
                || (if rising { start >= end } else { start <= end })
            {
                return Err(invalid("invalid transition fractions"));
            }
            let edge = if rising { 1 } else { -1 };
            // A 0% or 100% start leaves an extremum, possibly after a
            // plateau. Use the last sample on that plateau as its time.
            let first = if start == 0. || start == 1. {
                let level = if rising { lo } else { hi };
                let i = y
                    .windows(2)
                    .position(|p| p[0] == level && p[1] != level)
                    .ok_or_else(|| invalid("no transition from extremum"))?;
                (i + 1, 0.)
            } else {
                crossing(y, lo + start * (hi - lo), edge, 1, 1)?
            };
            let target = match end {
                0. => lo,
                1. => hi,
                _ => lo + end * (hi - lo),
            };
            let last = crossing(y, target, edge, 1, first.0)?;
            lerp(x, last) - lerp(x, first)
        }
        ("delay", [_, v] | [_, v, _, _]) => {
            let (t, z) = v.real_trace()?;
            increasing(t)?;
            let (low, high) = levels(z);
            let a = args
                .get(2)
                .map_or(Ok((lo + hi) * 0.5), Value::as_scalar_real)?;
            let b = args
                .get(3)
                .map_or(Ok((low + high) * 0.5), Value::as_scalar_real)?;
            lerp(t, crossing(z, b, 0, 1, 1)?) - lerp(x, crossing(y, a, 0, 1, 1)?)
        }
        _ => return Err(invalid("invalid timing arguments")),
    };
    Ok(Value::ScalarReal(time))
}

fn frequency_measurement(id: &str, h: &Value) -> ResultValue {
    let x = h
        .axis()
        .ok_or_else(|| invalid("expected frequency response"))?;
    increasing(x)?;
    let db: Vec<_> = (0..x.len())
        .map(|i| 20. * h.sample(i).norm().log10())
        .collect();
    let phase = || {
        let mut p: Vec<_> = (0..x.len()).map(|i| h.sample(i).arg()).collect();
        unwrap(&mut p);
        p
    };
    if id == "gm_margin" {
        let phase = phase();
        let pos = if phase[0] == -PI {
            (1, 0.)
        } else {
            crossing(&phase, -PI, 0, 1, 1)?
        };
        return Ok(Value::ScalarReal(-lerp(&db, pos)));
    }
    // The "-3 dB" bandwidth is the exact half-power point, |H(0)| / sqrt(2),
    // i.e. -10 log10(2) = -3.0103 dB, matching `plot --kind bode`.
    let (threshold, edge) = if id == "bw3db" {
        (db[0] - 10. * LOG10_2, -1)
    } else {
        (0., 0)
    };
    if !threshold.is_finite() {
        return Err(invalid("undefined reference gain"));
    }
    let pos = if db[0] == threshold {
        (1, 0.)
    } else {
        let (i, t) = crossing(&db, threshold, edge, 1, 1)?;
        // A transmission zero cannot be interpolated in dB. Fall back
        // to linear amplitude only for the affected segment.
        if db[i - 1].is_finite() && db[i].is_finite() {
            (i, t)
        } else {
            let a = h.sample(i - 1).norm();
            let b = h.sample(i).norm();
            (i, (10f64.powf(threshold / 20.) - a) / (b - a))
        }
    };
    Ok(Value::ScalarReal(if id == "pm" {
        180. + lerp(&phase(), pos).to_degrees()
    } else {
        log_frequency(x, pos)
    }))
}

// Interpolate a crossing frequency geometrically between positive samples,
// exactly as the Bode plot metrics do, so `measure` and `plot` agree.
fn log_frequency(x: &[f64], (i, t): (usize, f64)) -> f64 {
    let (lo, hi) = (x[i - 1], x[i]);
    if t == 0. {
        lo
    } else if lo > 0. && hi > 0. {
        (lo.ln() + (hi.ln() - lo.ln()) * t).exp()
    } else {
        lerp(x, (i, t))
    }
}

// Symmetric windows on the original samples, before zero padding. Normalize
// by sum(w) so an on-bin real cosine has its peak amplitude in the spectrum.
fn fft(v: &Value, window: WindowKind, max_len: usize) -> ResultValue {
    let x = v.axis().ok_or_else(|| invalid("fft requires a trace"))?;
    increasing(x)?;
    let len = x.len();
    let n = len
        .checked_next_power_of_two()
        .ok_or_else(|| invalid("FFT length overflow"))?;
    limit("FFT length", n, max_len)?;
    let dt = (x[len - 1] - x[0]) / (len - 1) as f64;
    if !dt.is_finite() || x.windows(2).any(|p| ((p[1] - p[0]) - dt).abs() > 1e-7 * dt) {
        return Err(invalid("fft requires uniformly spaced samples"));
    }
    let mut bins = vec![C::ZERO; n];
    let mut gain = 0.;
    let shift = usize::BITS - n.ilog2();
    for i in 0..len {
        let a = TAU * i as f64 / (len - 1) as f64;
        let w = match window {
            WindowKind::Rect => 1.,
            WindowKind::Hann => 0.5 - 0.5 * a.cos(),
            WindowKind::BlackmanHarris => {
                0.35875 - 0.48829 * a.cos() + 0.14128 * (2. * a).cos() - 0.01168 * (3. * a).cos()
            }
        };
        gain += w;
        bins[i.reverse_bits() >> shift] = v.sample(i) * w;
    }
    if gain <= 0. {
        return Err(invalid("zero window gain"));
    }
    for stage in 1..=n.ilog2() {
        let size = 1usize << stage;
        let step = C::from_polar(1., -TAU / size as f64);
        for block in bins.chunks_exact_mut(size) {
            let mut rotation = C::ONE;
            let (left, right) = block.split_at_mut(size / 2);
            for (a, b) in left.iter_mut().zip(right) {
                let t = *b * rotation;
                *b = *a - t;
                *a += t;
                rotation *= step;
            }
        }
    }
    bins.truncate(n / 2 + 1);
    for (i, z) in bins.iter_mut().enumerate() {
        let scale = if i == 0 || i == n / 2 || v.complex() {
            1.
        } else {
            2.
        };
        *z *= scale / gain;
    }
    let freq = (0..bins.len())
        .map(|i| i as f64 / (dt * n as f64))
        .collect();
    Value::VecComplex { x: freq, y: bins }.checked()
}

fn spectral_metric(id: &str, v: &Value, harmonics: usize, max_len: usize) -> ResultValue {
    let Value::VecComplex { y, .. } = fft(v, WindowKind::Rect, max_len)? else {
        return Err(invalid("missing spectrum"));
    };
    let n = 2 * (y.len() - 1);
    let mut power: Vec<_> = y.iter().map(|z| z.norm_sqr()).collect();
    // The one-sided spectrum uses peak amplitudes. Interior real tones
    // have half the mean-square power of a Nyquist tone of equal peak.
    if !v.complex() {
        power[n / 2] *= 2.;
    }
    let fundamental = (1..power.len())
        .max_by(|&a, &b| power[a].total_cmp(&power[b]))
        .ok_or_else(|| invalid("no fundamental"))?;
    let signal = power[fundamental];
    if signal == 0. {
        return Err(invalid("no AC power"));
    }
    let mut harmonic = vec![false; y.len()];
    // Fold harmonics at Nyquist, counting aliased bins only once.
    for h in 2..=harmonics.min(n) {
        let k = h * fundamental % n;
        harmonic[k.min(n - k)] = true;
    }
    let (mut noise, mut distortion, mut spur) = (0., 0., 0f64);
    for (i, &p) in power.iter().enumerate().skip(1) {
        if i == fundamental {
            continue;
        }
        spur = spur.max(p);
        if harmonic[i] {
            distortion += p;
        } else {
            noise += p;
        }
    }
    let db = |p: f64| 10. * (signal / p).log10();
    Ok(Value::ScalarReal(match id {
        "thd_db" => -db(distortion),
        "snr_db" => db(noise),
        "sfdr_db" => db(spur),
        _ => (db(noise + distortion) - 1.76) / 6.02,
    }))
}

fn stability(id: &str, args: &[Value]) -> ResultValue {
    elementwise(args, false, |z| {
        let (a, b, c, d) = (z[0], z[1], z[2], z[3]);
        let delta = a * d - b * c;
        let coupling = (b * c).norm();
        let k = (1. - a.norm_sqr() - d.norm_sqr() + delta.norm_sqr()) / (2. * coupling);
        let value = match id {
            "rollett_k" => k,
            "mu_stability" => (1. - a.norm_sqr()) / ((d - delta * a.conj()).norm() + coupling),
            "mu_2" => (1. - d.norm_sqr()) / ((a - delta * d.conj()).norm() + coupling),
            // Reciprocal form avoids cancellation at large K. MAG is undefined (`NaN`) where
            // the two-port is potentially unstable (`K < 1`).
            "mag_db" if k >= 1. => {
                10. * (c.norm() / b.norm() / (k + ((k - 1.) * (k + 1.)).sqrt())).log10()
            }
            "msg_db" => 10. * (c.norm() / b.norm()).log10(),
            // G_max: MAG where K >= 1, else MSG (RustSpice `mag_msg_db`, including its
            // unilateral |S21|^2 limit and 1e-30 floor).
            "gmax_db" => {
                let gain = if b.norm() > 1e-30 {
                    let msg = c.norm() / b.norm();
                    if k >= 1. && k.is_finite() {
                        msg / (k + ((k - 1.) * (k + 1.)).max(0.).sqrt())
                    } else {
                        msg
                    }
                } else {
                    c.norm_sqr()
                };
                10. * gain.max(1e-30).log10()
            }
            _ => f64::NAN,
        };
        C::from(value)
    })
}

fn input_impedance(id: &str, gamma: C, z0: C) -> C {
    if id == "z_in" {
        z0 * (1. + gamma) / (1. - gamma)
    } else {
        (1. - gamma) / (z0 * (1. + gamma))
    }
}

fn impedance(id: &str, args: &[Value]) -> ResultValue {
    elementwise(args, true, |z| input_impedance(id, z[0], z[1]))
}

fn passive_metric(id: &str, z: &Value) -> ResultValue {
    match id {
        "q_factor" => elementwise(std::slice::from_ref(z), false, |v| {
            C::from(v[0].im / v[0].re)
        }),
        "r_eff_ohm" => elementwise(std::slice::from_ref(z), false, |v| C::from(v[0].re)),
        "l_eff_nh" | "c_eff_ff" => {
            let x = z
                .axis()
                .ok_or_else(|| invalid("reactive extraction requires a frequency sweep"))?;
            let y = x
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let im = z.sample(i).im;
                    let w = TAU * f.max(1.0);
                    if id == "l_eff_nh" {
                        im / w * 1e9
                    } else if im.abs() < 1e-18 {
                        f64::NAN
                    } else {
                        -1.0 / (w * im) * 1e15
                    }
                })
                .collect();
            Ok(Value::VecReal { x: x.to_vec(), y })
        }
        _ => Err(invalid("unknown passive metric")),
    }
}

fn srf_ghz_from_z(z: &Value) -> ResultValue {
    let x = z
        .axis()
        .ok_or_else(|| invalid("srf_ghz requires a frequency sweep"))?;
    for i in 1..x.len() {
        let im0 = z.sample(i - 1).im;
        let im1 = z.sample(i).im;
        if im0 > 0.0 && im1 <= 0.0 {
            let frac = im0 / (im0 - im1);
            return Ok(Value::ScalarReal(
                (x[i - 1] + frac * (x[i] - x[i - 1])) * 1e-9,
            ));
        }
    }
    Err(invalid("no inductive-to-capacitive SRF crossing in sweep"))
}

fn real_part_only(v: Value) -> ResultValue {
    match v {
        Value::VecComplex { x, y } => Ok(Value::VecReal {
            x,
            y: y.into_iter().map(|c| c.re).collect(),
        }),
        Value::ScalarComplex(c) => Ok(Value::ScalarReal(c.re)),
        other => Ok(other),
    }
}

fn mixed_mode_entry(id: &str, n: usize, s: &[C], ri: usize, ci: usize) -> SchemResult<C> {
    if n < 4 {
        return Err(invalid("mixed-mode S-parameters require at least 4 ports"));
    }
    let at = |r: usize, c: usize| s[r * n + c];
    let (rp, rn) = if ri == 1 { (0, 1) } else { (2, 3) };
    let (cp, cn) = if ci == 1 { (0, 1) } else { (2, 3) };
    let val = match id {
        "sdd" => 0.5 * (at(rp, cp) - at(rp, cn) - at(rn, cp) + at(rn, cn)),
        "scc" => 0.5 * (at(rp, cp) + at(rp, cn) + at(rn, cp) + at(rn, cn)),
        "sdc" => 0.5 * (at(rp, cp) + at(rp, cn) - at(rn, cp) - at(rn, cn)),
        _ => 0.5 * (at(rp, cp) - at(rp, cn) + at(rn, cp) - at(rn, cn)),
    };
    Ok(val)
}

fn compression_1db(pin: &Value, pout: &Value, return_input: bool) -> ResultValue {
    let (_, xi) = pin.real_trace()?;
    let (_, xo) = pout.real_trace()?;
    if xi.len() != xo.len() || xi.len() < 2 {
        return Err(invalid(
            "p1db requires matched pin/pout traces of length >= 2",
        ));
    }
    let g_lin = xo[0] - xi[0];
    let target = g_lin - 1.0;
    for i in 1..xi.len() {
        let g0 = xo[i - 1] - xi[i - 1];
        let g1 = xo[i] - xi[i];
        if g0 >= target && g1 <= target {
            let t = if (g0 - g1).abs() < 1e-18 {
                0.0
            } else {
                (g0 - target) / (g0 - g1)
            };
            let v = if return_input {
                xi[i - 1] + t * (xi[i] - xi[i - 1])
            } else {
                xo[i - 1] + t * (xo[i] - xo[i - 1])
            };
            return Ok(Value::ScalarReal(v));
        }
    }
    Err(invalid("trace does not reach 1 dB gain compression"))
}
