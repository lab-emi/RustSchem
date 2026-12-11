// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Phase 0 integration tests for canonical `.rschem`/`.rsym` round-trip determinism,
//! hostile fixture rejection, and attribution enforcement.

use std::path::PathBuf;

use rustschem_core::{ResourceLimits, SchemError};
use rustschem_formats::{parse_rsym_str, read_rschem_file, read_rsym_file, to_canonical_rsym_json};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn canonical_fixtures_roundtrip_byte_identical() {
    let root = workspace_root();
    let limits = ResourceLimits::default();
    let names = [
        "diff_amp.rschem",
        "folded_cascode_ota.rschem",
        "bandgap.rschem",
        "ring_osc.rschem",
        "lna_28ghz_em.rschem",
    ];
    for name in names {
        let path = root.join("fixtures/canonical").join(name);
        let db1 = read_rschem_file(&path, &limits)
            .unwrap_or_else(|e| panic!("failed to read {name}: {e}"));
        let json1 = db1.to_canonical_json().expect("serialize 1");
        let rev1 = db1.revision_sha256().expect("rev 1");

        let db2 = rustschem_core::SchematicDb::from_json_str(&json1, &limits)
            .unwrap_or_else(|e| panic!("failed to re-parse {name}: {e}"));
        let json2 = db2.to_canonical_json().expect("serialize 2");
        let rev2 = db2.revision_sha256().expect("rev 2");

        assert_eq!(json1, json2, "byte-identical round-trip failed for {name}");
        assert_eq!(rev1, rev2, "SHA-256 revision mismatch for {name}");
        assert!(
            !db1.instances.is_empty(),
            "canonical fixture {name} must contain instances"
        );
    }
}

#[test]
fn hostile_fixtures_rejected_with_coded_errors() {
    let root = workspace_root();
    let limits = ResourceLimits::default();

    let err = read_rschem_file(&root.join("fixtures/hostile/malformed.rschem"), &limits)
        .expect_err("malformed must fail");
    assert_eq!(err.code(), "RSCHEM_INVALID_JSON");

    let err = read_rschem_file(
        &root.join("fixtures/hostile/unknown_schema.rschem"),
        &limits,
    )
    .expect_err("unknown_schema must fail");
    assert_eq!(err.code(), "RSCHEM_UNSUPPORTED_SCHEMA");

    let err = read_rschem_file(
        &root.join("fixtures/hostile/coord_overflow.rschem"),
        &limits,
    )
    .expect_err("coord_overflow must fail");
    assert_eq!(err.code(), "RSCHEM_COORD_OVERFLOW");

    let err = read_rschem_file(
        &root.join("fixtures/hostile/cyclic_hierarchy.rschem"),
        &limits,
    )
    .expect_err("cyclic_hierarchy must fail");
    assert_eq!(err.code(), "RSCHEM_CYCLIC_HIERARCHY");

    let cyclic_db = read_rschem_file(&root.join("fixtures/hostile/cyclic_params.rschem"), &limits)
        .expect("cyclic_params JSON itself parses");
    let err = rustschem_core::resolve_all_params(&cyclic_db.params, &limits)
        .expect_err("cyclic_params evaluation must fail");
    assert_eq!(err.code(), "RSCHEM_PARAM_CYCLE");
}

#[test]
fn external_symbol_without_attribution_is_rejected() {
    let root = workspace_root();
    let limits = ResourceLimits::default();
    let path = root.join("fixtures/hostile/missing_attribution.rsym");

    // External load MUST reject with RSCHEM_MISSING_ATTRIBUTION.
    let err = read_rsym_file(&path, &limits, true).expect_err("external load must fail");
    assert!(matches!(err, SchemError::MissingAttribution(_)));
    assert_eq!(err.code(), "RSCHEM_MISSING_ATTRIBUTION");

    // Internal/builtin load succeeds and round-trips byte-identically.
    let sym = read_rsym_file(&path, &limits, false).expect("builtin parse ok");
    let j1 = to_canonical_rsym_json(&sym).expect("serialize 1");
    let sym2 = parse_rsym_str(&j1, &limits, false).expect("reparse");
    let j2 = to_canonical_rsym_json(&sym2).expect("serialize 2");
    assert_eq!(j1, j2);
}

#[test]
fn unknown_fields_and_mismatched_subsheet_keys_are_rejected() {
    let limits = ResourceLimits::default();
    let bad_field = r#"{
        "schema": "rustschem.sheet.v1",
        "name": "typo_test",
        "instances": [{
            "refdes": "M1",
            "symbol": "analog_basic:nmos_4t",
            "pin_net": {"G": "vin"}
        }]
    }"#;
    let err = rustschem_core::SchematicDb::from_json_str(bad_field, &limits)
        .expect_err("misspelled pin_net must not be silently dropped");
    assert_eq!(err.code(), "RSCHEM_INVALID_JSON");

    let bad_subsheet = r#"{
        "schema": "rustschem.sheet.v1",
        "name": "top",
        "subsheets": {
            "foo": {
                "schema": "rustschem.sheet.v1",
                "name": "bar"
            }
        }
    }"#;
    let err = rustschem_core::SchematicDb::from_json_str(bad_subsheet, &limits)
        .expect_err("mismatched subsheet key/name must be rejected");
    assert_eq!(err.code(), "RSCHEM_INVALID_OP");
}
