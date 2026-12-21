// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! RF-PA flow Phase 0 (Wave 0, B12) expression regressions: `mag_db()` is `NaN` (not an error)
//! where the two-port is potentially unstable, and `gmax_db()` falls back to MSG there.

#![deny(unsafe_code)]

use num_complex::Complex64 as C;
use rustschem_sim::{
    ExprContext, ExprEvalLimits, ExprValue, TouchstoneNetwork, builtin_function_names,
    evaluate_expr,
};

/// Two frequency points: the first unconditionally stable (`K > 1`), the second potentially
/// unstable (`K < 1`, large reverse isolation loss but high gain).
fn network() -> ExprContext {
    let stable = vec![
        C::new(0.3, -0.2),
        C::new(0.02, 0.01),
        C::new(2.0, 0.5),
        C::new(0.25, 0.1),
    ];
    let unstable = vec![
        C::new(0.8, 0.1),
        C::new(0.1, 0.05),
        C::new(4.0, -1.0),
        C::new(0.7, -0.2),
    ];
    ExprContext::from_touchstone(TouchstoneNetwork {
        num_ports: 2,
        z0_ohm: 50.,
        frequencies_hz: vec![1e9, 2e9],
        s_matrices: vec![stable, unstable],
        comments: vec![],
    })
}

fn reals(ctx: &ExprContext, expr: &str) -> Vec<f64> {
    match evaluate_expr(expr, ctx, &ExprEvalLimits::default())
        .unwrap_or_else(|e| panic!("{expr}: {e}"))
    {
        ExprValue::VecReal { y, .. } => y,
        ExprValue::VecComplex { y, .. } => y.into_iter().map(|z| z.re).collect(),
        other => panic!("{expr}: {other:?}"),
    }
}

#[test]
fn mag_db_is_nan_where_k_below_one_and_gmax_db_falls_back_to_msg() {
    assert!(builtin_function_names().contains(&"gmax_db"));
    let ctx = network();
    let k = reals(&ctx, "rollett_k()");
    assert!(k[0] > 1. && k[1] < 1., "{k:?}");
    let mag = reals(&ctx, "mag_db()");
    let msg = reals(&ctx, "msg_db()");
    let gmax = reals(&ctx, "gmax_db()");
    assert!(mag[0].is_finite() && mag[1].is_nan(), "{mag:?}");
    // Where stable, G_max is MAG (always below MSG); where unstable, MSG.
    assert!((gmax[0] - mag[0]).abs() < 1e-9 && mag[0] < msg[0]);
    assert!((gmax[1] - msg[1]).abs() < 1e-9);
    // Arithmetic over `mag_db()` propagates NaN instead of rejecting the whole trace.
    let shifted = reals(&ctx, "mag_db() + 3");
    assert!((shifted[0] - mag[0] - 3.).abs() < 1e-9 && shifted[1].is_nan());
    // Explicit S-parameter arguments take the same path.
    let explicit = reals(&ctx, "gmax_db(s11, s12, s21, s22)");
    assert_eq!(explicit, gmax);
}

#[test]
fn nan_remains_an_error_outside_mag_db() {
    let ctx = network();
    for expr in ["1/0", "log10(0)", "msg_db() * (0/0)", "rollett_k() / 0"] {
        assert!(
            evaluate_expr(expr, &ctx, &ExprEvalLimits::default()).is_err(),
            "{expr} must not yield NaN silently"
        );
    }
}
