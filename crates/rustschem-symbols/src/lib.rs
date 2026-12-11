// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room Razavi-style analog, RF, EM-backed, and 3-PDK vector symbol library.

use rustschem_core::{SchemResult, SymbolDoc};

/// Validate a parsed symbol document (including external attribution enforcement).
pub fn validate_symbol(doc: &SymbolDoc, is_external: bool) -> SchemResult<()> {
    if doc.schema != rustschem_core::SYMBOL_SCHEMA_V1 {
        return Err(rustschem_core::SchemError::UnsupportedSchema {
            expected: rustschem_core::SYMBOL_SCHEMA_V1.to_owned(),
            found: doc.schema.clone(),
        });
    }
    doc.validate_attribution(is_external)
}
