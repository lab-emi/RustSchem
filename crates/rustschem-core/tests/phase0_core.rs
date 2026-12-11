// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

use rustschem_core::*;
use serde_json::json;
use sha2::{Digest, Sha256};

fn params(bindings: &[(&str, &str)]) -> BTreeMap<String, String> {
    bindings
        .iter()
        .map(|&(k, v)| (k.into(), v.into()))
        .collect()
}

fn eval(expr: &str) -> SchemResult<f64> {
    eval_param_expr(expr, &BTreeMap::new(), &ResourceLimits::default())
}

#[test]
fn si_literals_share_the_expression_lexer() {
    for (input, expected) in [
        ("+1", 1.0),
        (" -1.5e-6 ", -1.5e-6),
        (".25E+2", 25.0),
        ("2.", 2.0),
        ("1a", 1e-18),
        ("1f", 1e-15),
        ("1p", 1e-12),
        ("1n", 1e-9),
        ("0.13u", 1.3e-7),
        ("1µ", 1e-6),
        ("1μ", 1e-6),
        ("1m", 1e-3),
        ("1M", 1e-3),
        ("10k", 1e4),
        ("1K", 1e3),
        ("1meg", 1e6),
        ("1MEG", 1e6),
        ("1g", 1e9),
        ("1G", 1e9),
        ("1t", 1e12),
        ("1T", 1e12),
        ("10kohm", 1e4),
        ("10kΩ", 1e4),
        ("10Ω", 10.0),
        ("10OHM", 10.0),
        ("1Hz", 1.0),
        ("2.4GHz", 2.4e9),
        ("1.8V", 1.8),
        ("1A", 1.0),
        ("1F", 1.0),
        ("1H", 1.0),
        ("1s", 1.0),
        ("1.5mA", 1.5e-3),
        ("1.5ma", 1.5e-3),
        ("0.13um", 1.3e-7),
        ("7µs", 7e-6),
        ("7μV", 7e-6),
        ("100fF", 1e-13),
        ("10pF", 1e-11),
        ("3nf", 3e-9),
        ("4.2MeGohm", 4.2e6),
        ("-.5E+3mV", -0.5),
        ("1e309m", 1e306),
        ("1e-325G", 1e-316),
    ] {
        assert_eq!(parse_si_number(input).unwrap(), expected, "{input}");
        assert_eq!(eval(input).unwrap(), expected, "{input}");
    }
}

#[test]
fn malformed_literals_never_accept_a_valid_prefix() {
    for input in [
        "",
        " ",
        ".",
        "e2",
        ".e1",
        "+",
        "--1",
        "+ 1",
        "1.2.3",
        "1e",
        "1e+",
        "1e--1",
        "0x10",
        "1_000",
        "1kHz!",
        "1μΩΩ",
        "1мі",
        "1x",
        "1kk",
        "1kkΩ",
        "1kOhms",
        "1k2",
        "1 MHz",
        "100fFjunk",
        "1/2",
        "NaN",
        "nan",
        "-inf",
        "+Infinity",
        "1e309",
        "-1e308T",
        "1e99999999999999",
        "2\0",
        "💡",
    ] {
        assert!(
            matches!(parse_si_number(input), Err(SchemError::ParamSyntax { .. })),
            "{input:?}"
        );
    }
}

#[test]
fn precedence_associativity_and_functions() {
    for (expr, expected) in [
        ("2+3*4-8/2", 10.0),
        ("10-3-2", 5.0),
        ("24/4/2", 3.0),
        ("(2+3)*(4-1)", 15.0),
        ("-2^2", -4.0),
        ("(-2)**2", 4.0),
        ("+---2", -2.0),
        ("5--2", 7.0),
        ("2^-2", 0.25),
        ("2^-2^2", 0.0625),
        ("2^3^2", 512.0),
        ("2**3**2", 512.0),
        ("2^3**2", 512.0),
        ("3*2**3+1", 25.0),
        ("3/2*4", 6.0),
        ("10kΩ * 2mA", 20.0),
        ("min(3, -1, 5)", -1.0),
        ("max(1, 4, 2)", 4.0),
        ("abs(-2)", 2.0),
        ("sqrt(64)", 8.0),
        ("pow(2, 3)", 8.0),
        ("ln(e)", 1.0),
        ("log(exp(2))", 2.0),
        ("log10(1k)", 3.0),
        ("sin(pi/2)", 1.0),
        ("cos(pi)", -1.0),
        ("tan(pi/4)", 1.0),
        ("floor(-1.9)", -2.0),
        ("ceil(-1.9)", -1.0),
        ("round(-2.5)", -3.0),
        ("clamp (4, min(1,2), max(1,3))", 3.0),
        ("clamp(-1,0,1)", 0.0),
        ("clamp(0,0,0)", 0.0),
    ] {
        let value = eval(expr).unwrap();
        assert!((value - expected).abs() < 1e-12, "{expr} gave {value}");
    }
}

#[test]
fn invalid_expressions_and_nonfinite_intermediates_are_errors() {
    for expr in [
        "",
        " \n ",
        "(",
        "(1",
        "()",
        "1)",
        "1+",
        "2 3",
        "2pi",
        "1(2)",
        "2***3",
        "2^^3",
        "**2",
        "2 % 3",
        "1e+",
        "1.2.3",
        "1 , 2",
        "💡",
        "1μΩΩ",
        "sin()",
        "sin(0,1)",
        "min(1)",
        "max(,2)",
        "abs(1,)",
        "sqrt(1",
        "pow(1)",
        "clamp(1,2,0)",
        "clamp(0,1)",
        "unknown_fn(2)",
        "NaN",
        "Inf",
        "-Infinity",
        "1/0",
        "1/-0.0",
        "1/(2-2)",
        "sqrt(-1)",
        "ln(0)",
        "log10(-1)",
        "0^-1",
        "pow(-1,0.5)",
        "exp(1000)",
        "1e308*10/10",
        "1e308+1e308",
        "max(0,sqrt(-1))",
        "min(1,1e308^2)",
        "1e999^0",
    ] {
        assert!(
            matches!(eval(expr), Err(SchemError::ParamSyntax { .. })),
            "{expr:?}"
        );
    }
}

#[test]
fn references_resolve_transitively_and_deterministically() {
    let limits = ResourceLimits::default();
    let env = params(&[
        ("a", "b+c"),
        ("b", "_w.2*2"),
        ("c", "_w.2/2"),
        ("_w.2", "1k"),
        ("f0", "2.4GHz"),
    ]);
    let resolved = resolve_all_params(&env, &limits).unwrap();
    assert_eq!(
        resolved.keys().map(String::as_str).collect::<Vec<_>>(),
        ["_w.2", "a", "b", "c", "f0"]
    );
    assert_eq!(resolved["a"], 2500.0);
    assert_eq!(
        eval_param_expr("a*2-f0/1meg", &env, &limits).unwrap(),
        2600.0
    );
    assert_eq!(eval_param_expr("f0/2", &env, &limits).unwrap(), 1.2e9);
    assert_eq!(resolved, resolve_all_params(&env, &limits).unwrap());
    assert_eq!(
        eval_param_expr("a^2", &params(&[("a", "1+2")]), &limits).unwrap(),
        9.0
    );
    assert_eq!(
        eval_param_expr("pi+e", &params(&[("pi", "2"), ("e", "4")]), &limits).unwrap(),
        6.0
    );
    assert!(matches!(
        resolve_all_params(&params(&[("x", "2)")]), &limits),
        Err(SchemError::ParamSyntax { .. })
    ));
}

#[test]
fn cycles_and_missing_references_have_distinct_codes() {
    let limits = ResourceLimits::default();
    for env in [
        params(&[("A", "A")]),
        params(&[("A", "B"), ("B", "A")]),
        params(&[("A", "2*B"), ("B", "max(C,3)"), ("C", "B+1")]),
    ] {
        for error in [
            eval_param_expr("A", &env, &limits).unwrap_err(),
            resolve_all_params(&env, &limits).unwrap_err(),
        ] {
            assert_eq!(error.code(), "RSCHEM_PARAM_CYCLE");
            assert!(matches!(error, SchemError::ParamCycle(_)));
        }
    }
    let missing = params(&[("a", "b+1"), ("b", "Missing.Pin"), ("z", "other")]);
    let error = resolve_all_params(&missing, &limits).unwrap_err();
    assert_eq!(error.code(), "RSCHEM_UNRESOLVED_PARAM");
    assert!(matches!(error, SchemError::UnresolvedParam(name) if name=="Missing.Pin"));
    assert!(
        matches!(eval_param_expr("A", &missing, &limits), Err(SchemError::UnresolvedParam(name)) if name=="A")
    );
}

#[test]
fn step_budget_is_shared_across_bindings_and_memoizes_diamonds() {
    // One literal and three nodes per additional expression. Without
    // memoization each level would evaluate the preceding one twice.
    let mut env = params(&[("x0", "1")]);
    for i in 1..=16 {
        let prev = format!("x{}", i - 1);
        env.insert(format!("x{i}"), format!("{prev}+{prev}"));
    }
    let mut limits = ResourceLimits {
        max_param_eval_steps: 49,
        ..Default::default()
    };
    assert_eq!(resolve_all_params(&env, &limits).unwrap()["x16"], 65536.0);
    limits.max_param_eval_steps -= 1;
    assert!(matches!(
        resolve_all_params(&env, &limits),
        Err(SchemError::ResourceLimit {
            resource: "param_eval_steps",
            actual: 49,
            limit: 48
        })
    ));
    limits.max_param_eval_steps = 3;
    assert_eq!(eval_param_expr("1+2", &env, &limits).unwrap(), 3.0);
    assert!(matches!(
        eval_param_expr("1+2+3", &env, &limits),
        Err(SchemError::ResourceLimit {
            resource: "param_eval_steps",
            ..
        })
    ));
    limits.max_param_eval_steps = 0;
    assert!(matches!(
        eval_param_expr("1", &env, &limits),
        Err(SchemError::ResourceLimit { .. })
    ));
    assert!(
        resolve_all_params(&BTreeMap::new(), &limits)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn nesting_limit_covers_syntax_and_cached_dependencies() {
    let limits = ResourceLimits {
        max_param_depth: 2,
        ..Default::default()
    };
    assert_eq!(
        eval_param_expr("((3))", &BTreeMap::new(), &limits).unwrap(),
        3.0
    );
    for expr in [
        "(((3)))",
        "---1",
        "abs(abs(abs(1)))",
        "2^2^2^1",
        "1**1**1**1",
    ] {
        assert!(
            matches!(
                eval_param_expr(expr, &BTreeMap::new(), &limits),
                Err(SchemError::ResourceLimit {
                    resource: "param_depth",
                    actual: 3,
                    limit: 2
                })
            ),
            "{expr}"
        );
    }
    for env in [
        params(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "1")]),
        params(&[("d", "c"), ("c", "b"), ("b", "a"), ("a", "1")]),
    ] {
        assert!(matches!(
            resolve_all_params(&env, &limits),
            Err(SchemError::ResourceLimit {
                resource: "param_depth",
                ..
            })
        ));
    }
    let n = 20_000;
    let deep = format!("{}1{}", "(".repeat(n), ")".repeat(n));
    assert!(matches!(
        eval(&deep),
        Err(SchemError::ResourceLimit {
            resource: "param_depth",
            ..
        })
    ));
    let raised = ResourceLimits {
        max_param_depth: n,
        max_param_eval_steps: n + 1,
        ..limits
    };
    assert_eq!(
        eval_param_expr(&deep, &BTreeMap::new(), &raised).unwrap(),
        1.0
    );
}

#[test]
fn d4_group_laws_and_action_on_points() -> SchemResult<()> {
    use TransformD4::*;
    let all = TransformD4::ALL;
    assert_eq!(all.into_iter().collect::<BTreeSet<_>>().len(), 8);
    assert_eq!(TransformD4::from_matrix([[1, 1], [0, 1]]), None);
    let sample = PointI64::new(-7, 11);
    for (a, (x, y)) in all.into_iter().zip([
        (-7, 11),
        (-11, -7),
        (7, -11),
        (11, 7),
        (-7, -11),
        (11, -7),
        (7, 11),
        (-11, 7),
    ]) {
        assert_eq!(a.apply_point(sample)?, PointI64::new(x, y));
        assert_eq!(TransformD4::from_matrix(a.matrix()), Some(a));
        assert_eq!(a.compose(R0), a);
        assert_eq!(R0.compose(a), a);
        assert_eq!(a.compose(a.inverse()), R0);
        assert_eq!(a.inverse().compose(a), R0);
        assert_eq!(a.rotate_ccw_90(), R90.compose(a));
        assert_eq!(a.mirror_x(), Mx.compose(a));
        assert_eq!(a.mirror_y(), My.compose(a));
        assert_eq!(a.upright_text_angle_deg(), 0);
        let mut row = BTreeSet::new();
        for b in all {
            let ab = a.compose(b);
            assert!(row.insert(ab));
            assert_eq!(ab.is_mirrored(), a.is_mirrored() ^ b.is_mirrored());
            assert_eq!(ab.inverse(), b.inverse().compose(a.inverse()));
            for p in [
                PointI64::ZERO,
                sample,
                PointI64::new(i64::MAX, 1),
                PointI64::new(0, -31),
            ] {
                assert_eq!(ab.apply_point(p)?, a.apply_point(b.apply_point(p)?)?);
            }
            for c in all {
                assert_eq!(ab.compose(c), a.compose(b.compose(c)));
            }
        }
        assert_eq!(row.len(), 8);
    }
    Ok(())
}

#[test]
fn transformed_rectangles_enclose_exactly_the_four_world_corners() -> SchemResult<()> {
    let origin = PointI64::new(-41, 12);
    for t in TransformD4::ALL {
        let local = RectI64::from_corners(PointI64::new(-3, 5), PointI64::new(8, -2));
        let world = t.apply_rect_to_world(local, origin)?;
        let mut expected =
            RectI64::from_point(t.apply_point(PointI64::new(-3, 5))?.checked_add(origin)?);
        for x in [-3, 8] {
            for y in [-2, 5] {
                let p = t.apply_point(PointI64::new(x, y))?.checked_add(origin)?;
                assert!(world.contains_point(p));
                expected = expected.union(RectI64::from_point(p));
            }
        }
        assert_eq!(world, expected);
        let p = PointI64::new(5, 6);
        assert_eq!(
            t.apply_rect_to_world(RectI64::from_point(p), origin)?,
            RectI64::from_point(t.apply_to_world(p, origin)?)
        );
    }
    Ok(())
}

#[test]
fn d4_rejects_only_unrepresentable_extreme_coordinates() {
    for t in TransformD4::ALL {
        for p in [
            PointI64::new(i64::MIN, 0),
            PointI64::new(0, i64::MIN),
            PointI64::new(i64::MIN, i64::MIN),
        ] {
            let [x, y] = t
                .matrix()
                .map(|[a, b]| i128::from(a) * i128::from(p.x) + i128::from(b) * i128::from(p.y));
            match (i64::try_from(x), i64::try_from(y)) {
                (Ok(x), Ok(y)) => assert_eq!(t.apply_point(p).unwrap(), PointI64::new(x, y)),
                _ => {
                    assert!(matches!(
                        t.apply_point(p),
                        Err(SchemError::CoordOverflow { .. })
                    ));
                    assert!(matches!(
                        t.apply_rect_to_world(RectI64::from_point(p), PointI64::ZERO),
                        Err(SchemError::CoordOverflow { .. })
                    ));
                }
            }
        }
    }
    assert!(matches!(
        TransformD4::R0.apply_to_world(PointI64::new(i64::MAX, 0), PointI64::new(1, 0)),
        Err(SchemError::CoordOverflow { .. })
    ));
}

#[test]
fn coordinate_arithmetic_handles_full_range_and_ties() -> SchemResult<()> {
    let min = PointI64::new(i64::MIN, i64::MIN);
    let max = PointI64::new(i64::MAX, i64::MAX);
    assert_eq!(min.manhattan_dist(max), u128::from(u64::MAX) * 2);
    assert_eq!(
        RectI64::from_corners(min, max).center(),
        PointI64::new(-1, -1)
    );
    assert!(RectI64::from_corners(min, max).expanded(1).is_err());
    assert!(CoordMgu::from_grid(i64::MAX).is_err());
    assert!(CoordMgu(i64::MIN).checked_sub(CoordMgu(1)).is_err());
    assert!(CoordMgu(i64::MAX).checked_add(CoordMgu(1)).is_err());
    assert_eq!(
        PointI64::from_grid(-1, 2)?,
        PointI64::new(-GRID_STEP_MGU, 2 * GRID_STEP_MGU)
    );
    assert!(CoordMgu(1).snap(0).is_err());
    assert_eq!(PointI64::new(-5, 5).snap(10)?, PointI64::new(-10, 10));
    assert_eq!(CoordMgu(i64::MIN).snap(2)?, CoordMgu(i64::MIN));
    assert_eq!(CoordMgu(i64::MAX).snap(i64::MAX)?, CoordMgu(i64::MAX));
    assert!(matches!(
        CoordMgu(i64::MAX).snap(2),
        Err(SchemError::CoordOverflow { .. })
    ));
    for step in 1..=15 {
        for v in -100..=100 {
            let snapped = CoordMgu(v).snap(step)?;
            assert_eq!(snapped.0 % step, 0);
            assert!((snapped.0 - v).abs() * 2 <= step);
            assert_eq!(snapped.snap(step)?, snapped);
            assert_eq!(CoordMgu(-v).snap(step)?.0, -snapped.0);
        }
    }
    Ok(())
}

#[test]
fn arena_reuse_and_clear_never_resurrect_stale_handles() {
    let mut arena = Arena::<(), i32>::new();
    assert!(arena.is_empty());
    let a = arena.insert(10);
    let b = arena.insert(20);
    let c = arena.insert(30);
    assert_eq!(arena.remove(b), Some(20));
    assert_eq!(arena.remove(b), None);
    let d = arena.insert(40);
    assert_eq!(b.index(), d.index());
    assert_eq!(b.generation() + 1, d.generation());
    assert_eq!(arena.get(b), None);
    assert_eq!(arena.get_mut(b), None);
    assert_eq!(arena.remove(b), None);
    assert_eq!(arena.len(), 3);
    for (_, value) in arena.iter_mut() {
        *value += 1;
    }
    assert_eq!(
        arena.iter().map(|(id, v)| (id, *v)).collect::<Vec<_>>(),
        [(a, 11), (d, 41), (c, 31)]
    );
    arena.remove(a);
    arena.clear();
    assert!(arena.is_empty());
    for i in 0..3 {
        arena.insert(i);
    }
    for stale in [a, b, c, d] {
        assert!(!arena.contains(stale), "stale handle {stale:?} after clear");
        assert_eq!(arena.remove(stale), None);
    }
    assert_eq!(arena.len(), 3);
}

fn sample_sheet() -> SheetDoc {
    serde_json::from_value(json!({
        "schema":SHEET_SCHEMA_V1, "name":"main", "params":{"z":"x+1","x":"1k"},
        "instances":[
            {"refdes":"R2","symbol":"res","params":{"R":"z"}},
            {"refdes":"R1","symbol":"res","origin":{"x":-4,"y":1},"transform":"MXR90",
             "em_block":{"source":"geometry","stackup":"substrate","params":{"w":0.12345678901234567}}}
        ],
        "wires":[
            {"p0":{"x":5,"y":2},"p1":{"x":0,"y":2},"net_hint":"z"},
            {"p0":{"x":0,"y":2},"p1":{"x":0,"y":1}}
        ],
        "junctions":[{"pos":{"x":5,"y":2}},{"pos":{"x":0,"y":2}},{"pos":{"x":5,"y":2}}],
        "labels":[{"name":"out","pos":{"x":1,"y":0}},{"name":"in","pos":{"x":0,"y":2}}],
        "ports":[{"name":"out","pos":{"x":1,"y":0}},{"name":"in","pos":{"x":0,"y":2}}],
        "annotations":[{"id":"b","text":"Ω","pos":{"x":1,"y":2}},{"id":"a","text":"µ","pos":{"x":3,"y":4}}],
        "analyses":[{"id":"op","kind":"op"},{"id":"ac","kind":"ac","config":{"sweep":{"b":1,"a":2}}}],
        "subsheets":{"child":{"schema":SHEET_SCHEMA_V1,"name":"child",
            "instances":[{"refdes":"C2","symbol":"cap"},{"refdes":"C1","symbol":"cap"}]}}
    })).unwrap()
}

#[test]
fn canonical_json_and_revision_are_independent_of_insertion_order() -> SchemResult<()> {
    let mut doc = sample_sheet();
    let limits = ResourceLimits::default();
    let db = SchematicDb::from_doc(&doc, &limits)?;
    doc.instances.reverse();
    doc.wires.reverse();
    for wire in &mut doc.wires {
        std::mem::swap(&mut wire.p0, &mut wire.p1);
    }
    doc.junctions.reverse();
    doc.labels.reverse();
    doc.ports.reverse();
    doc.annotations.reverse();
    doc.analyses.reverse();
    doc.subsheets.get_mut("child").unwrap().instances.reverse();
    let permuted = SchematicDb::from_doc(&doc, &limits)?;
    let json = db.to_canonical_json()?;
    assert!(json.ends_with("}\n"));
    let revision = format!("sha256:{:x}", Sha256::digest(json.as_bytes()));
    let round_trip = SchematicDb::from_json_str(&json, &limits)?;
    for equivalent in [&db, &permuted, &round_trip] {
        assert_eq!(equivalent.to_canonical_json()?.as_bytes(), json.as_bytes());
        assert_eq!(equivalent.revision_sha256()?, revision);
        assert_eq!(equivalent.to_canonical_doc().junctions.len(), 2);
    }
    assert!(db.wires.iter().all(|(_, w)| w.p0 <= w.p1));
    Ok(())
}

fn batch(ops: Vec<EditOp>) -> EditBatch {
    EditBatch {
        schema: EDIT_SCHEMA_V1.into(),
        base_rev: None,
        auto_layout: None,
        ops,
    }
}

fn set_sheet(value: usize) -> EditOp {
    EditOp::SetSheetParam {
        key: "n".into(),
        value: value.to_string(),
    }
}

#[test]
fn failed_third_op_and_revision_conflict_preserve_database_and_history() -> SchemResult<()> {
    let limits = ResourceLimits::default();
    let mut db = SchematicDb::from_doc(&sample_sheet(), &limits)?;
    let mut log = TransactionLog::new(5);
    let first = log.apply_batch(&mut db, &batch(vec![set_sheet(1)]), &limits)?;
    log.apply_batch(&mut db, &batch(vec![set_sheet(2)]), &limits)?;
    assert!(log.undo(&mut db));
    let before = db.to_canonical_json()?;
    let id = db.find_instance("R1");
    let mut edits = batch(vec![
        EditOp::RemoveInstance {
            refdes: "R1".into(),
        },
        set_sheet(3),
        EditOp::RemoveInstance {
            refdes: "missing".into(),
        },
    ]);
    edits.base_rev = Some(first.new_rev.clone());
    assert!(
        matches!(log.apply_batch(&mut db, &edits, &limits), Err(SchemError::NotFound {name,..}) if name=="missing")
    );
    assert_eq!(db.to_canonical_json()?, before);
    assert_eq!(db.find_instance("R1"), id);
    edits.base_rev = Some(first.prev_rev.clone());
    let conflict = log.apply_batch(&mut db, &edits, &limits).unwrap_err();
    assert_eq!(conflict.code(), "RSCHEM_REVISION_CONFLICT");
    assert!(
        matches!(conflict, SchemError::RevisionConflict{expected,actual} if expected==first.prev_rev && actual==first.new_rev)
    );
    assert_eq!(db.to_canonical_json()?, before);
    assert_eq!((log.undo_depth(), log.redo_depth()), (1, 1));
    assert!(log.redo(&mut db));
    assert_eq!(db.params["n"], "2");
    Ok(())
}

#[test]
fn hundred_undo_redo_steps_recover_every_revision() -> SchemResult<()> {
    let mut db = SchematicDb::new("main", None);
    let mut log = TransactionLog::new(100);
    let limits = ResourceLimits::default();
    let mut revisions = vec![db.revision_sha256()?];
    for i in 1..=100 {
        let mut edits = batch(vec![set_sheet(i)]);
        edits.base_rev = Some(revisions[i - 1].clone());
        let receipt = log.apply_batch(&mut db, &edits, &limits)?;
        assert_eq!(receipt.ops_applied, 1);
        assert_eq!(receipt.prev_rev, revisions[i - 1]);
        assert_eq!(receipt.new_rev, db.revision_sha256()?);
        assert_ne!(receipt.new_rev, receipt.prev_rev);
        revisions.push(receipt.new_rev);
    }
    for expected in revisions[..100].iter().rev() {
        assert!(log.undo(&mut db));
        assert_eq!(db.revision_sha256()?, *expected);
    }
    assert!(!log.can_undo() && !log.undo(&mut db));
    for expected in &revisions[1..] {
        assert!(log.redo(&mut db));
        assert_eq!(db.revision_sha256()?, *expected);
    }
    assert!(!log.can_redo() && !log.redo(&mut db));
    assert!(log.undo(&mut db));
    log.apply_batch(&mut db, &batch(vec![set_sheet(101)]), &limits)?;
    assert!(!log.can_redo());
    Ok(())
}

#[test]
fn hostile_sheet_limits_are_inclusive() -> SchemResult<()> {
    let doc = sample_sheet();
    let json = serde_json::to_string(&doc).unwrap();
    let limits = ResourceLimits {
        max_file_bytes: json.len(),
        max_instances: 2,
        max_wires: 2,
        max_junctions: 3,
        max_labels: 2,
        max_ports: 2,
        max_annotations: 2,
        max_analyses: 2,
        max_sheets: 2,
        max_hierarchy_depth: 1,
        max_coord_abs_mgu: 5,
        ..Default::default()
    };
    SchematicDb::from_json_str(&json, &limits)?;
    let caps: [(&str, fn(&mut ResourceLimits) -> &mut usize); 10] = [
        ("file_bytes", |r| &mut r.max_file_bytes),
        ("instances", |r| &mut r.max_instances),
        ("wires", |r| &mut r.max_wires),
        ("junctions", |r| &mut r.max_junctions),
        ("labels", |r| &mut r.max_labels),
        ("ports", |r| &mut r.max_ports),
        ("annotations", |r| &mut r.max_annotations),
        ("analyses", |r| &mut r.max_analyses),
        ("sheets", |r| &mut r.max_sheets),
        ("hierarchy_depth", |r| &mut r.max_hierarchy_depth),
    ];
    for (resource, cap) in caps {
        let mut lower = limits.clone();
        *cap(&mut lower) -= 1;
        let err = SchematicDb::from_json_str(&json, &lower).unwrap_err();
        assert_eq!(err.code(), "RSCHEM_RESOURCE_LIMIT");
        assert!(
            matches!(err, SchemError::ResourceLimit {resource:r,actual,limit} if resource==r && actual==limit+1),
            "{err}"
        );
    }
    for bad in [i64::MIN, -6, 6, i64::MAX] {
        let mut hostile = doc.clone();
        hostile.instances[0].label_offset = Some(PointI64::new(0, bad));
        assert!(matches!(
            SchematicDb::from_doc(&hostile, &limits),
            Err(SchemError::CoordOverflow { .. })
        ));
    }
    Ok(())
}

#[test]
fn sheet_schema_hierarchy_and_identity_validation() {
    let limits = ResourceLimits::default();
    let mut doc = SheetDoc::new("root", None);
    assert!(matches!(
        SchematicDb::from_json_str("{", &limits),
        Err(SchemError::InvalidJson(_))
    ));
    let mut left = SheetDoc::new("left", None);
    left.subsheets
        .insert("leaf".into(), SheetDoc::new("leaf", None));
    let mut right = SheetDoc::new("right", None);
    right
        .subsheets
        .insert("leaf".into(), SheetDoc::new("leaf", None));
    doc.subsheets.insert("left".into(), left);
    doc.subsheets.insert("right".into(), right);
    SchematicDb::from_doc(&doc, &limits).unwrap();
    doc.subsheets
        .get_mut("left")
        .unwrap()
        .subsheets
        .insert("root".into(), SheetDoc::new("root", None));
    assert!(
        matches!(SchematicDb::from_doc(&doc,&limits), Err(SchemError::CyclicHierarchy(name)) if name=="root")
    );
    doc.subsheets.get_mut("left").unwrap().schema = "rustschem.sheet.v999".into();
    assert!(
        matches!(SchematicDb::from_doc(&doc,&limits), Err(SchemError::UnsupportedSchema { expected, found }) if expected==SHEET_SCHEMA_V1 && found=="rustschem.sheet.v999")
    );
    let mut doc = sample_sheet();
    doc.instances[1].refdes = "R2".into();
    assert!(matches!(
        SchematicDb::from_doc(&doc, &limits),
        Err(SchemError::DuplicateRefdes(_))
    ));
    let mut doc = sample_sheet();
    doc.analyses[1].id = "op".into();
    assert!(matches!(
        SchematicDb::from_doc(&doc, &limits),
        Err(SchemError::InvalidOp(_))
    ));
}

#[test]
fn external_symbol_requires_all_attribution_fields_and_round_trips() {
    let mut symbol: SymbolDoc = serde_json::from_value(json!({
        "schema":SYMBOL_SCHEMA_V1, "id":"s", "category":"test",
        "display_name":"Symbol", "refdes_prefix":"R", "default_variant":"main", "pins":[],
        "variants":{"main":{"body_bbox":{"min_x":-2,"min_y":-2,"max_x":2,"max_y":2},
            "primitives":[{"kind":"circle","center":{"x":0,"y":0},"radius_mgu":2}]}}
    }))
    .unwrap();
    assert!(symbol.validate_attribution(false).is_ok());
    assert!(
        matches!(symbol.validate_attribution(true), Err(SchemError::MissingAttribution(id)) if id=="s")
    );
    symbol.attribution = Some(AttributionMeta {
        source_repo: "synthetic".into(),
        license_spdx: "Apache-2.0".into(),
        copyright: "2026 RustEDA contributors".into(),
        attribution_text: "Synthetic test symbol".into(),
        is_builtin_clean_room: false,
    });
    symbol.validate_attribution(true).unwrap();
    let bytes = serde_json::to_vec_pretty(&symbol).unwrap();
    let restored: SymbolDoc = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(bytes, serde_json::to_vec_pretty(&restored).unwrap());
    for key in [
        "source_repo",
        "license_spdx",
        "copyright",
        "attribution_text",
    ] {
        let mut value = serde_json::to_value(&symbol).unwrap();
        value["attribution"][key] = json!(" \t ");
        value["attribution"]["is_builtin_clean_room"] = json!(true);
        let invalid: SymbolDoc = serde_json::from_value(value).unwrap();
        assert_eq!(
            invalid.validate_attribution(true).unwrap_err().code(),
            "RSCHEM_MISSING_ATTRIBUTION"
        );
    }
}

#[test]
fn single_op_rejects_oversize_and_partial_edits_without_mutation() -> SchemResult<()> {
    let limits = ResourceLimits {
        max_instances: 2,
        max_analyses: 2,
        max_edit_ops: 1,
        ..Default::default()
    };
    let mut db = SchematicDb::from_doc(&sample_sheet(), &limits)?;
    let before = db.to_canonical_json()?;
    let connect = EditOp::Connect {
        net: "vdd".into(),
        pins: vec!["R1.a".into(), "missing.b".into()],
    };
    assert!(matches!(
        apply_single_op(&mut db, &connect, &limits),
        Err(SchemError::NotFound { .. })
    ));
    assert_eq!(db.to_canonical_json()?, before);
    let place: EditOp =
        serde_json::from_value(json!({"op":"place","refdes":"R3","symbol":"res"})).unwrap();
    assert!(matches!(
        apply_single_op(&mut db, &place, &limits),
        Err(SchemError::ResourceLimit {
            resource: "instances",
            ..
        })
    ));
    let mut log = TransactionLog::default();
    assert!(matches!(
        log.apply_batch(&mut db, &batch(vec![place]), &limits),
        Err(SchemError::ResourceLimit {
            resource: "instances",
            ..
        })
    ));
    assert!(matches!(
        log.apply_batch(&mut db, &batch(vec![set_sheet(1), set_sheet(2)]), &limits),
        Err(SchemError::ResourceLimit {
            resource: "edit_ops",
            ..
        })
    ));
    assert_eq!(db.to_canonical_json()?, before);
    assert!(!log.can_undo());
    let upsert = |id: &str| EditOp::UpsertAnalysis {
        id: id.into(),
        kind: AnalysisKind::Op,
        enabled: false,
        config: BTreeMap::new(),
    };
    assert!(matches!(
        apply_single_op(&mut db, &upsert("other"), &limits),
        Err(SchemError::ResourceLimit {
            resource: "analyses",
            ..
        })
    ));
    log.apply_batch(&mut db, &batch(vec![upsert("op")]), &limits)?;
    assert!(log.undo(&mut db));
    assert_eq!(db.to_canonical_json()?, before);
    Ok(())
}

#[test]
fn removing_a_wire_with_coincident_endpoints_is_deterministic() -> SchemResult<()> {
    let mut doc = sample_sheet();
    doc.wires[1] = doc.wires[0].clone();
    doc.wires[1].net_hint = Some("a".into());
    let limits = ResourceLimits::default();
    let mut a = SchematicDb::from_doc(&doc, &limits)?;
    doc.wires.reverse();
    let mut b = SchematicDb::from_doc(&doc, &limits)?;
    assert_eq!(a.revision_sha256()?, b.revision_sha256()?);
    let remove = EditOp::RemoveWire {
        p0: doc.wires[0].p0,
        p1: doc.wires[0].p1,
    };
    apply_single_op(&mut a, &remove, &limits)?;
    apply_single_op(&mut b, &remove, &limits)?;
    assert_eq!(a.wires.len(), 1);
    assert_eq!(a.revision_sha256()?, b.revision_sha256()?);
    Ok(())
}

#[test]
fn stale_instance_index_is_never_used_for_an_edit() -> SchemResult<()> {
    let limits = ResourceLimits::default();
    let mut db = SchematicDb::from_doc(&sample_sheet(), &limits)?;
    let id = db.find_instance("R1").unwrap();
    let mut inst = db.instances.remove(id).unwrap();
    assert_eq!(db.find_instance("R1"), None);
    let op = EditOp::MoveInstance {
        refdes: "R1".into(),
        origin: PointI64::ZERO,
        transform: None,
    };
    assert!(matches!(
        apply_single_op(&mut db, &op, &limits),
        Err(SchemError::NotFound { .. })
    ));
    let replacement = db.add_instance(inst.clone())?;
    assert_eq!(db.find_instance("R1"), Some(replacement));
    assert_ne!(replacement, id);
    inst.refdes = "R3".into();
    inst.symbol = " ".into();
    assert!(matches!(
        db.add_instance(inst),
        Err(SchemError::InvalidOp(_))
    ));
    Ok(())
}

#[test]
fn nonfinite_em_data_cannot_be_committed_or_hashed_as_json_null() -> SchemResult<()> {
    let limits = ResourceLimits::default();
    let mut doc = sample_sheet();
    let mut db = SchematicDb::from_doc(&doc, &limits)?;
    let mut log = TransactionLog::default();
    let before = db.revision_sha256()?;
    let em = doc.instances[1].em_block.as_mut().unwrap();
    em.f_stop_ghz = Some(f64::INFINITY);
    let op = EditOp::SetEmBlock {
        refdes: "R1".into(),
        em_block: Some(em.clone()),
    };
    assert!(log.apply_batch(&mut db, &batch(vec![op]), &limits).is_err());
    assert_eq!(db.revision_sha256()?, before);
    em.f_stop_ghz = None;
    em.params.insert("w".into(), f64::NAN);
    let id = db.find_instance("R1").unwrap();
    db.instances.get_mut(id).unwrap().em_block = Some(em.clone());
    assert!(db.to_canonical_json().is_err());
    assert!(SchematicDb::from_doc(&doc, &limits).is_err());
    Ok(())
}
