// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! External symbol-pack loader with mandatory provenance enforcement.
//!
//! A pack is a directory holding a `pack.toml` manifest and any number of `*.rsym` symbols:
//!
//! ```toml
//! schema = "rustschem.symbolpack.v1"
//! name = "my_pack"
//! version = "0.1.0"            # optional
//! description = "..."          # optional
//!
//! [attribution]                # mandatory, every field non-empty
//! source_repo = "https://example.org/my_pack"
//! license_spdx = "MIT"
//! copyright = "2026 Example Authors"
//! attribution_text = "Symbols from my_pack, MIT licensed."
//! ```
//!
//! A `.rsym` whose `attribution` is `null` inherits the pack attribution; a `.rsym` carrying its
//! own attribution must be complete. Missing, partial, or blank attribution is rejected with
//! `RSCHEM_MISSING_ATTRIBUTION`. Loading is all-or-nothing.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rustschem_core::{
    AttributionMeta, PointI64, RectI64, ResourceLimits, SchemError, SchemResult, SymbolDoc,
    SymbolPrimitive,
};
use serde::{Deserialize, Serialize};

use crate::validate_symbol;

/// Schema identifier required in `pack.toml`.
pub const SYMBOL_PACK_SCHEMA_V1: &str = "rustschem.symbolpack.v1";
/// Manifest file name inside a symbol-pack directory.
pub const PACK_MANIFEST_FILE: &str = "pack.toml";
/// Hard cap on `.rsym` files per pack.
pub const MAX_PACK_SYMBOLS: usize = 16_384;

/// Parsed `pack.toml` manifest (`rustschem.symbolpack.v1`). Unknown keys are rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    pub schema: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Kept optional at parse time so an absent table maps to `RSCHEM_MISSING_ATTRIBUTION`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<PackAttribution>,
}

/// Raw `[attribution]` table. Every field is optional at parse time so that partial tables
/// map to `RSCHEM_MISSING_ATTRIBUTION` instead of a generic parse error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackAttribution {
    #[serde(default)]
    pub source_repo: Option<String>,
    #[serde(default)]
    pub license_spdx: Option<String>,
    #[serde(default)]
    pub copyright: Option<String>,
    #[serde(default)]
    pub attribution_text: Option<String>,
}

impl PackAttribution {
    /// Convert into validated [`AttributionMeta`]; any missing or blank field is an error.
    pub fn to_meta(&self, pack: &str) -> SchemResult<AttributionMeta> {
        let field = |v: &Option<String>| -> SchemResult<String> {
            match v.as_deref().map(str::trim) {
                Some(s) if !s.is_empty() => Ok(s.to_owned()),
                _ => Err(SchemError::MissingAttribution(pack.to_owned())),
            }
        };
        Ok(AttributionMeta {
            source_repo: field(&self.source_repo)?,
            license_spdx: field(&self.license_spdx)?,
            copyright: field(&self.copyright)?,
            attribution_text: field(&self.attribution_text)?,
            is_builtin_clean_room: false,
        })
    }
}

/// A fully validated external symbol pack, ready to register.
#[derive(Debug, Clone)]
pub struct ExternalPack {
    pub manifest: PackManifest,
    /// Validated pack-level attribution.
    pub attribution: AttributionMeta,
    /// Symbols in deterministic file-name order, each carrying complete attribution.
    pub symbols: Vec<SymbolDoc>,
}

fn read_bounded(path: &Path, limits: &ResourceLimits) -> SchemResult<String> {
    let io = |e: std::io::Error| SchemError::Io(format!("{}: {e}", path.display()));
    let size = usize::try_from(fs::metadata(path).map_err(io)?.len()).unwrap_or(usize::MAX);
    limits.check_usize("file_bytes", size, limits.max_file_bytes)?;
    fs::read_to_string(path).map_err(io)
}

fn check_point(p: PointI64, limits: &ResourceLimits) -> SchemResult<()> {
    limits.check_coord(p.x)?;
    limits.check_coord(p.y)
}

fn check_rect(r: RectI64, limits: &ResourceLimits) -> SchemResult<()> {
    check_point(PointI64::new(r.min_x, r.min_y), limits)?;
    check_point(PointI64::new(r.max_x, r.max_y), limits)
}

/// Bound every coordinate of an external symbol so later transforms cannot overflow.
fn check_symbol_coords(doc: &SymbolDoc, limits: &ResourceLimits) -> SchemResult<()> {
    for pin in &doc.pins {
        check_point(pin.pos, limits)?;
    }
    for var in doc.variants.values() {
        check_rect(var.body_bbox, limits)?;
        for pin in &var.extra_pins {
            check_point(pin.pos, limits)?;
        }
        for prim in &var.primitives {
            match prim {
                SymbolPrimitive::Line { p0, p1, .. } => {
                    check_point(*p0, limits)?;
                    check_point(*p1, limits)?;
                }
                SymbolPrimitive::Polyline { points, .. } => {
                    for p in points {
                        check_point(*p, limits)?;
                    }
                }
                SymbolPrimitive::Circle {
                    center, radius_mgu, ..
                }
                | SymbolPrimitive::Arc {
                    center, radius_mgu, ..
                } => {
                    check_point(*center, limits)?;
                    limits.check_coord(*radius_mgu)?;
                    if let SymbolPrimitive::Arc {
                        start_deg,
                        sweep_deg,
                        ..
                    } = prim
                    {
                        if !start_deg.is_finite() || !sweep_deg.is_finite() {
                            return Err(SchemError::InvalidOp(format!(
                                "symbol `{}` has a non-finite arc angle",
                                doc.id
                            )));
                        }
                    }
                }
                SymbolPrimitive::Rect { rect, .. } => check_rect(*rect, limits)?,
                SymbolPrimitive::Text { pos, size_pt, .. } => {
                    check_point(*pos, limits)?;
                    if !size_pt.is_finite() || *size_pt <= 0.0 {
                        return Err(SchemError::InvalidOp(format!(
                            "symbol `{}` has an invalid text size",
                            doc.id
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn rsym_files(dir: &Path) -> SchemResult<Vec<PathBuf>> {
    let io = |e: std::io::Error| SchemError::Io(format!("{}: {e}", dir.display()));
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(io)? {
        let path = entry.map_err(io)?.path();
        if path.extension().is_some_and(|e| e == "rsym") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Parse and validate an external symbol pack directory (`pack.toml` + `*.rsym`).
///
/// # Errors
/// `RSCHEM_MISSING_ATTRIBUTION` when `pack.toml` is absent or its attribution is missing,
/// partial, or blank (or a `.rsym` carries incomplete attribution); `RSCHEM_UNSUPPORTED_SCHEMA`,
/// `RSCHEM_INVALID_JSON`, `RSCHEM_INVALID_OP`, `RSCHEM_RESOURCE_LIMIT`, `RSCHEM_COORD_OVERFLOW`,
/// or `RSCHEM_IO` for malformed or oversized content.
pub fn read_external_pack(dir: &Path, limits: &ResourceLimits) -> SchemResult<ExternalPack> {
    let manifest_path = dir.join(PACK_MANIFEST_FILE);
    if !manifest_path.is_file() {
        return Err(SchemError::MissingAttribution(dir.display().to_string()));
    }
    let manifest: PackManifest =
        toml::from_str(&read_bounded(&manifest_path, limits)?).map_err(|e| {
            SchemError::InvalidOp(format!(
                "{}: invalid pack manifest: {e}",
                manifest_path.display()
            ))
        })?;
    if manifest.schema != SYMBOL_PACK_SCHEMA_V1 {
        return Err(SchemError::UnsupportedSchema {
            expected: SYMBOL_PACK_SCHEMA_V1.to_owned(),
            found: manifest.schema,
        });
    }
    if manifest.name.trim().is_empty() {
        return Err(SchemError::InvalidOp(
            "symbol pack name must not be empty".to_owned(),
        ));
    }
    let attribution = manifest
        .attribution
        .as_ref()
        .ok_or_else(|| SchemError::MissingAttribution(manifest.name.clone()))?
        .to_meta(&manifest.name)?;

    let files = rsym_files(dir)?;
    limits.check_usize("pack_symbols", files.len(), MAX_PACK_SYMBOLS)?;
    let mut ids = BTreeSet::new();
    let mut symbols = Vec::with_capacity(files.len());
    for path in files {
        let mut doc: SymbolDoc = serde_json::from_str(&read_bounded(&path, limits)?)
            .map_err(|e| SchemError::InvalidJson(format!("{}: {e}", path.display())))?;
        if doc.attribution.is_none() {
            doc.attribution = Some(attribution.clone());
        }
        validate_symbol(&doc, true)?;
        if doc
            .attribution
            .as_ref()
            .is_some_and(|a| a.is_builtin_clean_room)
        {
            return Err(SchemError::InvalidOp(format!(
                "external symbol `{}` must not claim is_builtin_clean_room",
                doc.id
            )));
        }
        check_symbol_coords(&doc, limits)?;
        if !ids.insert(doc.id.clone()) {
            return Err(SchemError::InvalidOp(format!(
                "duplicate symbol id `{}` in pack `{}`",
                doc.id, manifest.name
            )));
        }
        symbols.push(doc);
    }
    Ok(ExternalPack {
        manifest,
        attribution,
        symbols,
    })
}
