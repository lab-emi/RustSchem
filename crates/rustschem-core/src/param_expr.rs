// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Engineering literals and bounded scalar parameter expressions.

#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::f64::consts::{E, PI};

use crate::{ResourceLimits, SchemError, SchemResult};

fn syntax(param: &str, detail: &str) -> SchemError {
    SchemError::ParamSyntax {
        param: param.to_owned(),
        detail: detail.to_owned(),
    }
}

fn finite(param: &str, value: f64) -> SchemResult<f64> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(syntax(param, "non-finite number or result"))
    }
}

/// Parse a signed decimal or scientific literal with an optional scale and unit.
/// Bare `a` and `f` are atto and femto, while `A` and `F` are unit labels.
/// SPICE uses both `m` and `M` for milli and `meg` for mega.
pub fn parse_si_number(input: &str) -> SchemResult<f64> {
    let (value, rest) = literal(input.trim())?;
    if !rest.is_empty() {
        return Err(syntax(input, "unexpected text after number"));
    }
    Ok(value)
}

fn scale(suffix: &str) -> Option<i32> {
    let (power, unit) = if let Some((prefix, unit)) = suffix.split_at_checked(3)
        && prefix.eq_ignore_ascii_case("meg")
    {
        (6, unit)
    } else {
        let mut chars = suffix.chars();
        let power = match chars.next() {
            Some('a') => -18,
            Some('f') => -15,
            Some('p') => -12,
            Some('n') => -9,
            Some('u' | 'µ' | 'μ') => -6,
            Some('m' | 'M') => -3,
            Some('k' | 'K') => 3,
            Some('g' | 'G') => 9,
            Some('t' | 'T') => 12,
            _ => 0,
        };
        (power, if power == 0 { suffix } else { chars.as_str() })
    };
    ["", "ohm", "Ω", "hz", "v", "a", "f", "h", "s", "m"]
        .iter()
        .any(|label| unit.eq_ignore_ascii_case(label))
        .then_some(power)
}

// Consume exactly one literal, leaving any expression operator for the parser.
fn literal(input: &str) -> SchemResult<(f64, &str)> {
    let digit = |c: char| c.is_ascii_digit();
    let unsigned = input.strip_prefix(['+', '-']).unwrap_or(input);
    let mut rest = unsigned.trim_start_matches(digit);
    if let Some(fraction) = rest.strip_prefix('.') {
        rest = fraction.trim_start_matches(digit);
    }
    let mantissa = &input[..input.len() - rest.len()];
    let mut exponent = 0i32;
    if let Some(exp) = rest.strip_prefix(['e', 'E']) {
        rest = exp
            .strip_prefix(['+', '-'])
            .unwrap_or(exp)
            .trim_start_matches(digit);
        exponent = exp[..exp.len() - rest.len()]
            .parse()
            .map_err(|_| syntax(input, "invalid exponent"))?;
    }
    let suffix = rest;
    rest =
        rest.trim_start_matches(|c: char| c.is_ascii_alphabetic() || matches!(c, 'µ' | 'μ' | 'Ω'));
    let power = scale(&suffix[..suffix.len() - rest.len()])
        .ok_or_else(|| syntax(input, "unknown scale or unit"))?;

    // Adjust the decimal exponent before converting to binary, so e.g. 10u
    // and 1e-5 round identically, even near the limits of the f64 range.
    let number = if power == 0 {
        input[..input.len() - suffix.len()].parse()
    } else {
        format!("{mantissa}e{}", exponent.saturating_add(power)).parse()
    };
    let number = number.map_err(|_| syntax(input, "invalid decimal number"))?;
    Ok((finite(input, number)?, rest))
}

/// Evaluate an expression using case-sensitive parameter names. Explicit bindings
/// shadow `pi` and `e`. Both `ln` and `log` denote natural logarithms.
/// Power binds more tightly than unary signs and associates to the right.
pub fn eval_param_expr(
    expr: &str,
    env: &BTreeMap<String, String>,
    limits: &ResourceLimits,
) -> SchemResult<f64> {
    Ok(Evaluator::new(env, limits).expression(expr)?.value)
}

/// Resolve all bindings in key order with a shared step budget and memo table.
/// A literal, identifier, operator, parenthesized group or function costs one
/// step. Cached references still count toward the expression depth.
pub fn resolve_all_params(
    params: &BTreeMap<String, String>,
    limits: &ResourceLimits,
) -> SchemResult<BTreeMap<String, f64>> {
    let mut eval = Evaluator::new(params, limits);
    for (name, expr) in params {
        if !eval.memo.contains_key(name.as_str()) {
            eval.active.insert(name);
            let result = eval.expression(expr)?;
            eval.active.remove(name.as_str());
            eval.memo.insert(name, result);
        }
    }
    Ok(eval
        .memo
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.value))
        .collect())
}

#[derive(Clone, Copy)]
struct Value {
    value: f64,
    // Maximum additional descent from this expression, independent of memo order.
    depth: usize,
}

#[derive(Clone, Copy)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
}

impl Op {
    fn lex(input: &str) -> Option<(Self, &str)> {
        let (op, len) = match input.as_bytes() {
            [b'+', ..] => (Self::Add, 1),
            [b'-', ..] => (Self::Sub, 1),
            [b'*', b'*', ..] => (Self::Pow, 2),
            [b'*', ..] => (Self::Mul, 1),
            [b'/', ..] => (Self::Div, 1),
            [b'^', ..] => (Self::Pow, 1),
            _ => return None,
        };
        Some((op, &input[len..]))
    }

    fn precedence(self) -> u8 {
        match self {
            Self::Add | Self::Sub => 1,
            Self::Mul | Self::Div => 2,
            Self::Pow => 3,
        }
    }

    fn apply(self, expr: &str, a: f64, b: f64) -> SchemResult<f64> {
        let result = match self {
            Self::Add => a + b,
            Self::Sub => a - b,
            Self::Mul => a * b,
            Self::Div if b == 0.0 => return Err(syntax(expr, "division by zero")),
            Self::Div => a / b,
            Self::Pow => a.powf(b),
        };
        finite(expr, result)
    }
}

fn function(name: &str, args: &[f64]) -> SchemResult<f64> {
    let result = match (name, args) {
        ("min", [x, y, rest @ ..]) => rest.iter().copied().fold(x.min(*y), f64::min),
        ("max", [x, y, rest @ ..]) => rest.iter().copied().fold(x.max(*y), f64::max),
        ("abs", [x]) => x.abs(),
        ("sqrt", [x]) => x.sqrt(),
        ("pow", [x, y]) => x.powf(*y),
        ("ln" | "log", [x]) => x.ln(),
        ("log10", [x]) => x.log10(),
        ("exp", [x]) => x.exp(),
        ("sin", [x]) => x.sin(),
        ("cos", [x]) => x.cos(),
        ("tan", [x]) => x.tan(),
        ("floor", [x]) => x.floor(),
        ("ceil", [x]) => x.ceil(),
        ("round", [x]) => x.round(),
        ("clamp", [x, lo, hi]) if lo <= hi => x.clamp(*lo, *hi),
        ("clamp", [_, _, _]) => return Err(syntax(name, "reversed clamp bounds")),
        _ => return Err(syntax(name, "unknown function or invalid argument count")),
    };
    finite(name, result)
}

// Return points for recursive descent. Keep these on the heap so raising a
// caller's depth limit cannot turn a hostile input into a thread stack overflow.
enum Frame<'a> {
    Unary {
        negative: bool,
    },
    Binary {
        lhs: Value,
        op: Op,
    },
    Group,
    Call {
        name: &'a str,
        args: Vec<f64>,
        depth: usize,
    },
    Binding {
        name: &'a str,
        resume: &'a str,
    },
}

impl Frame<'_> {
    fn min_precedence(&self) -> u8 {
        match self {
            Self::Unary { .. } => Op::Pow.precedence(),
            Self::Binary { op, .. } => op.precedence() + u8::from(!matches!(op, Op::Pow)),
            _ => 0,
        }
    }
}

struct Evaluator<'a> {
    env: &'a BTreeMap<String, String>,
    limits: &'a ResourceLimits,
    steps: usize,
    memo: BTreeMap<&'a str, Value>,
    active: BTreeSet<&'a str>,
    stack: Vec<Frame<'a>>,
}

impl<'a> Evaluator<'a> {
    fn new(env: &'a BTreeMap<String, String>, limits: &'a ResourceLimits) -> Self {
        Self {
            env,
            limits,
            steps: 0,
            memo: BTreeMap::new(),
            active: BTreeSet::new(),
            stack: Vec::new(),
        }
    }

    fn step(&mut self) -> SchemResult<()> {
        self.steps += 1;
        self.limits.check_usize(
            "param_eval_steps",
            self.steps,
            self.limits.max_param_eval_steps,
        )
    }

    fn check_depth(&self, additional: usize) -> SchemResult<()> {
        self.limits.check_usize(
            "param_depth",
            self.stack.len() + additional,
            self.limits.max_param_depth,
        )
    }

    fn descend(&mut self, frame: Frame<'a>) -> SchemResult<()> {
        self.check_depth(1)?;
        self.stack.push(frame);
        Ok(())
    }

    // Consume prefixes until we reach an atom. A binding temporarily switches
    // the input to the referenced expression, sharing both budgets.
    fn operand(&mut self, input: &mut &'a str) -> SchemResult<Value> {
        loop {
            self.step()?;
            *input = input.trim_start();
            let value = match input.as_bytes().first() {
                Some(b'+' | b'-') => {
                    self.descend(Frame::Unary {
                        negative: input.starts_with('-'),
                    })?;
                    *input = &input[1..];
                    continue;
                }
                Some(b'(') => {
                    self.descend(Frame::Group)?;
                    *input = &input[1..];
                    continue;
                }
                Some(b'0'..=b'9' | b'.') => {
                    let (number, rest) = literal(input)?;
                    *input = rest;
                    number
                }
                Some(b'a'..=b'z' | b'A'..=b'Z' | b'_') => {
                    let rest = input.trim_start_matches(|c: char| {
                        c.is_ascii_alphanumeric() || matches!(c, '_' | '.')
                    });
                    let name = &input[..input.len() - rest.len()];
                    *input = rest.trim_start();
                    if let Some(args) = input.strip_prefix('(') {
                        self.descend(Frame::Call {
                            name,
                            args: Vec::new(),
                            depth: 0,
                        })?;
                        *input = args;
                        continue;
                    }
                    if let Some(v) = self.memo.get(name) {
                        self.check_depth(1 + v.depth)?;
                        return Ok(Value {
                            value: v.value,
                            depth: 1 + v.depth,
                        });
                    }
                    if let Some(expr) = self.env.get(name) {
                        if !self.active.insert(name) {
                            return Err(SchemError::ParamCycle(name.to_owned()));
                        }
                        self.descend(Frame::Binding {
                            name,
                            resume: input,
                        })?;
                        *input = expr;
                        continue;
                    }
                    match name {
                        "pi" => PI,
                        "e" => E,
                        s if ["nan", "inf", "infinity"]
                            .iter()
                            .any(|v| s.eq_ignore_ascii_case(v)) =>
                        {
                            return Err(syntax(name, "non-finite literal"));
                        }
                        _ => return Err(SchemError::UnresolvedParam(name.to_owned())),
                    }
                }
                _ => return Err(syntax(input, "expected an operand")),
            };
            return Ok(Value { value, depth: 0 });
        }
    }

    fn expression(&mut self, expr: &'a str) -> SchemResult<Value> {
        let mut input = expr;
        'descend: loop {
            let mut result = self.operand(&mut input)?;
            loop {
                input = input.trim_start();
                let min_prec = self.stack.last().map_or(0, Frame::min_precedence);
                if let Some((op, rhs)) = Op::lex(input)
                    && op.precedence() >= min_prec
                {
                    self.step()?;
                    self.descend(Frame::Binary { lhs: result, op })?;
                    input = rhs;
                    continue 'descend;
                }

                // Return the completed subexpression to its parent production.
                let Some(frame) = self.stack.pop() else {
                    if !input.is_empty() {
                        return Err(syntax(expr, "unexpected trailing input"));
                    }
                    return Ok(result);
                };
                match frame {
                    Frame::Unary { negative } => {
                        if negative {
                            result.value = -result.value;
                        }
                    }
                    Frame::Binary { lhs, op } => {
                        result.value = op.apply(expr, lhs.value, result.value)?;
                        result.depth = lhs.depth.max(1 + result.depth);
                        continue;
                    }
                    Frame::Group => {
                        input = input
                            .strip_prefix(')')
                            .ok_or_else(|| syntax(expr, "expected ')'"))?;
                    }
                    Frame::Call {
                        name,
                        mut args,
                        depth,
                    } => {
                        args.push(result.value);
                        result.depth = result.depth.max(depth);
                        if let Some(rest) = input.strip_prefix(',') {
                            self.stack.push(Frame::Call {
                                name,
                                args,
                                depth: result.depth,
                            });
                            input = rest;
                            continue 'descend;
                        }
                        input = input
                            .strip_prefix(')')
                            .ok_or_else(|| syntax(name, "expected ',' or ')'"))?;
                        result.value = function(name, &args)?;
                    }
                    Frame::Binding { name, resume } => {
                        if !input.is_empty() {
                            return Err(syntax(name, "unexpected trailing input"));
                        }
                        self.active.remove(name);
                        self.memo.insert(name, result);
                        input = resume;
                    }
                }
                result.depth += 1;
            }
        }
    }
}
