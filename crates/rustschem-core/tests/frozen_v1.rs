// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
use rustschem_core::{ResourceLimits, SchematicDb, v2::digest};
#[test]
fn canonical_fixture_bytes_stay_frozen() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/canonical");
    let mut n = 0;
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|s| s != "rschem") {
            continue;
        }
        let input = std::fs::read_to_string(&path).unwrap();
        let db = SchematicDb::from_json_str(&input, &ResourceLimits::default()).unwrap();
        let output = db.to_canonical_json().unwrap();
        assert_eq!(digest(&input), digest(&output), "{}", path.display());
        assert_eq!(input, output);
        n += 1
    }
    assert!(n >= 5);
}
#[test]
fn v2_fields_do_not_bleed_into_v1() {
    assert!(
        serde_json::from_str::<rustschem_core::SheetDoc>(
            r#"{"schema":"rustschem.sheet.v1","name":"wrong","cells":{}}"#
        )
        .is_err()
    );
    let mut v = serde_json::to_value(rustschem_core::v2::SheetDoc::new("x")).unwrap();
    v["foreign"] = true.into();
    assert!(serde_json::from_value::<rustschem_core::v2::SheetDoc>(v).is_err());
}
