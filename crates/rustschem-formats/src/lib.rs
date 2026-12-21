// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Canonical `.rschem` / `.rsym` JSON codecs, clean-room `xschem` / `Qucs-S` / SPICE / CDL
//! importers, 3-PDK corner management, and multi-dialect hierarchical netlister.

pub mod abstract_view;
pub mod hdl;
pub mod netlist;
pub mod partition;
pub mod pdk;
pub mod qucs;
pub mod rf_models;
pub mod spice_import;
pub mod xschem;

use std::fs;
use std::path::Path;

use rustschem_core::{
    ResourceLimits, SYMBOL_SCHEMA_V1, SchemError, SchemResult, SchematicDb, SymbolDoc,
};

pub use netlist::{NetlistDialect, NetlistOptions, NetlistOutput, generate_netlist};
pub use pdk::{PdkKind, ProcessCorner, ResolvedPdkContext, resolve_pdk_context};
pub use qucs::import_qucs_str;
pub use spice_import::import_spice_str;
pub use xschem::{ImportResult, export_xschem_str, import_xschem_str};

/// Read and validate a canonical `.rschem` schematic file from disk.
pub fn read_rschem_file(path: &Path, limits: &ResourceLimits) -> SchemResult<SchematicDb> {
    let meta =
        fs::metadata(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    limits.check_usize("file_bytes", size, limits.max_file_bytes)?;
    let text =
        fs::read_to_string(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
    SchematicDb::from_json_str(&text, limits)
}

/// Write a `SchematicDb` to disk as deterministic canonical `.rschem` JSON.
pub fn write_rschem_file(path: &Path, db: &SchematicDb) -> SchemResult<()> {
    let json = db.to_canonical_json()?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| SchemError::Io(format!("{}: {e}", parent.display())))?;
        }
    }
    fs::write(path, json).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))
}

/// Parse and validate a canonical `.rsym` symbol file from JSON string.
pub fn parse_rsym_str(
    json: &str,
    limits: &ResourceLimits,
    is_external: bool,
) -> SchemResult<SymbolDoc> {
    limits.check_usize("file_bytes", json.len(), limits.max_file_bytes)?;
    let doc: SymbolDoc =
        serde_json::from_str(json).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    if doc.schema != SYMBOL_SCHEMA_V1 {
        return Err(SchemError::UnsupportedSchema {
            expected: SYMBOL_SCHEMA_V1.to_owned(),
            found: doc.schema,
        });
    }
    doc.validate_attribution(is_external)?;
    Ok(doc)
}

/// Serialize a `SymbolDoc` to deterministic canonical JSON with trailing newline.
pub fn to_canonical_rsym_json(doc: &SymbolDoc) -> SchemResult<String> {
    let mut out =
        serde_json::to_string_pretty(doc).map_err(|e| SchemError::InvalidJson(e.to_string()))?;
    out.push('\n');
    Ok(out)
}

/// Read and validate a canonical `.rsym` symbol file from disk.
pub fn read_rsym_file(
    path: &Path,
    limits: &ResourceLimits,
    is_external: bool,
) -> SchemResult<SymbolDoc> {
    let meta =
        fs::metadata(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    limits.check_usize("file_bytes", size, limits.max_file_bytes)?;
    let text =
        fs::read_to_string(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
    parse_rsym_str(&text, limits, is_external)
}
