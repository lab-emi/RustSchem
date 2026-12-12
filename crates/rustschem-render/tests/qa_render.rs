// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Regression gates for the UX/QA report's rendering items: complete printable-ASCII
//! coverage of the vector font, no designators on virtual connectivity symbols, and EM
//! badges that stay clear of the spiral port indices in every orientation.

use std::path::Path;

use rustschem_core::{ResourceLimits, SchematicDb};
use rustschem_formats::read_rschem_file;
use rustschem_render::{
    DisplayList, RenderOptions, TextPrim, ThemePalette, build_display_list, glyph_strokes,
    layout_math_run_strokes,
};
use rustschem_symbols::SymbolLibrary;

fn canonical(name: &str) -> SchematicDb {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/canonical")
        .join(format!("{name}.rschem"));
    read_rschem_file(&path, &ResourceLimits::default()).unwrap()
}

fn compile(db: &SchematicDb) -> DisplayList {
    build_display_list(
        db,
        &SymbolLibrary::builtin(),
        &ThemePalette::paper_light(),
        &RenderOptions::default(),
    )
    .unwrap()
}

/// Ink bounds `[min_x, min_y, max_x, max_y]` of a text primitive in MGU.
fn ink(text: &TextPrim) -> [f64; 4] {
    let strokes = layout_math_run_strokes(
        &text.run,
        text.anchor,
        text.size_pt,
        text.h_align,
        text.v_align,
    );
    strokes.iter().fold(
        [f64::MAX, f64::MAX, f64::MIN, f64::MIN],
        |[x0, y0, x1, y1], s| {
            [
                x0.min(s.p0[0]).min(s.p1[0]),
                y0.min(s.p0[1]).min(s.p1[1]),
                x1.max(s.p0[0]).max(s.p1[0]),
                y1.max(s.p0[1]).max(s.p1[1]),
            ]
        },
    )
}

fn overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

#[test]
fn every_printable_ascii_character_and_angle_sign_has_a_glyph() {
    let fallback = glyph_strokes(char::REPLACEMENT_CHARACTER);
    for ch in (' '..='~').chain(['∠']) {
        let (advance, segments) = glyph_strokes(ch);
        assert_ne!(
            (advance, segments.clone()),
            fallback,
            "{ch:?} uses the fallback box"
        );
        assert!(advance > 0.0, "{ch:?}");
        assert_eq!(segments.is_empty(), ch == ' ', "{ch:?} strokes");
        for [x, y] in segments.into_iter().flat_map(|(p0, p1)| [p0, p1]) {
            assert!(
                (0.0..=advance).contains(&x),
                "{ch:?} x {x} outside advance {advance}"
            );
            assert!((-0.3..=1.1).contains(&y), "{ch:?} y {y}");
        }
    }
    assert_eq!((' '..='~').count(), 95);
}

#[test]
fn virtual_connectivity_symbols_draw_no_designator() {
    for name in ["diff_amp", "bandgap", "lna_28ghz_em"] {
        let list = compile(&canonical(name));
        let texts: Vec<String> = list.texts.iter().map(|t| t.run.plain_text()).collect();
        assert!(
            !texts.iter().any(|t| t.contains("GND1")),
            "{name}: {texts:?}"
        );
        // Real parts, including the reference source itself, keep their designators.
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with('V') && t.ends_with("SS")),
            "{name}: {texts:?}"
        );
    }
}

#[test]
fn em_badges_avoid_port_indices_for_rotated_and_upright_spirals() {
    let list = compile(&canonical("lna_28ghz_em"));
    let badges: Vec<[f64; 4]> = list
        .texts
        .iter()
        .filter(|t| t.run.plain_text() == "EM")
        .map(|t| {
            // Include the pill padding and the status dot left of the text.
            let [x0, y0, x1, y1] = ink(t);
            [x0 - 5_000.0, y0 - 1_500.0, x1 + 2_400.0, y1 + 1_500.0]
        })
        .collect();
    assert_eq!(badges.len(), 3, "L_g (R90), L_s and L_d (R0)");
    let indices: Vec<[f64; 4]> = list
        .texts
        .iter()
        // Port indices are EM-accent art text; the RF port designators P1/P2 are not.
        .filter(|t| {
            t.color == ThemePalette::paper_light().accent_em_indigo
                && matches!(t.run.plain_text().as_str(), "P1" | "P2")
        })
        .map(ink)
        .collect();
    assert_eq!(indices.len(), 6);
    for badge in &badges {
        for index in &indices {
            assert!(!overlaps(*badge, *index), "{badge:?} overlaps {index:?}");
        }
    }
}
