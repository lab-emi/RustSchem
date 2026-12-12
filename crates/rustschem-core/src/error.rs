// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Coded error types and structured diagnostics for `RustSchem`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::geom::PointI64;

/// Severity level for structured schematic diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// Structured machine-readable diagnostic entry emitted in `rusteda.v1` JSON outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub severity: Severity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refdes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<PointI64>,
}

impl Diagnostic {
    /// Construct an error-level diagnostic with a coded `RSCHEM_*` / `ERC_*` identifier.
    #[must_use]
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: Severity::Error,
            message: message.into(),
            sheet: None,
            refdes: None,
            pin: None,
            net: None,
            location: None,
        }
    }

    /// Construct a warning-level diagnostic.
    #[must_use]
    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: Severity::Warning,
            message: message.into(),
            sheet: None,
            refdes: None,
            pin: None,
            net: None,
            location: None,
        }
    }
}

/// Canonical error type across `RustSchem` crates.
#[derive(Debug, Error)]
pub enum SchemError {
    #[error("RSCHEM_INVALID_JSON: {0}")]
    InvalidJson(String),

    #[error("RSCHEM_UNSUPPORTED_SCHEMA: expected `{expected}`, found `{found}`")]
    UnsupportedSchema { expected: String, found: String },

    #[error("RSCHEM_RESOURCE_LIMIT: {resource} limit exceeded ({actual} > {limit})")]
    ResourceLimit {
        resource: &'static str,
        actual: usize,
        limit: usize,
    },

    #[error("RSCHEM_COORD_OVERFLOW: integer coordinate overflow in {context}")]
    CoordOverflow { context: &'static str },

    #[error("RSCHEM_REVISION_CONFLICT: expected base_rev `{expected}`, current rev is `{actual}`")]
    RevisionConflict { expected: String, actual: String },

    #[error("RSCHEM_INVALID_OP: {0}")]
    InvalidOp(String),

    #[error("RSCHEM_DUPLICATE_REFDES: duplicate instance refdes `{0}`")]
    DuplicateRefdes(String),

    #[error("RSCHEM_NOT_FOUND: {kind} `{name}` not found")]
    NotFound { kind: &'static str, name: String },

    #[error("RSCHEM_PARAM_SYNTAX: failed to parse parameter `{param}`: {detail}")]
    ParamSyntax { param: String, detail: String },

    #[error("RSCHEM_PARAM_CYCLE: cyclic parameter dependency involving `{0}`")]
    ParamCycle(String),

    #[error("RSCHEM_UNRESOLVED_PARAM: unresolved parameter `{0}`")]
    UnresolvedParam(String),

    #[error(
        "RSCHEM_MISSING_ATTRIBUTION: external symbol/pack `{0}` lacks required attribution metadata"
    )]
    MissingAttribution(String),

    #[error("RSCHEM_CYCLIC_HIERARCHY: cyclic subsheet hierarchy involving `{0}`")]
    CyclicHierarchy(String),

    #[error("RSCHEM_UNSUPPORTED_XSCHEM_TCL: unsupported embedded Tcl expression in `{0}`")]
    UnsupportedXschemTcl(String),

    #[error("RSCHEM_SIM_UNAVAILABLE: simulator `{0}` is not available")]
    SimUnavailable(String),

    #[error("RSCHEM_EXTRACTED_LOCKED: {0}")]
    ExtractedLocked(String),

    #[error("RSCHEM_SIM_FAILED: {0}")]
    SimFailed(String),

    #[error("RSCHEM_ERC_FAILED: {0}")]
    ErcFailed(String),

    #[error("RSCHEM_IO: {0}")]
    Io(String),
}

impl SchemError {
    /// Return the stable machine-readable error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidJson(_) => "RSCHEM_INVALID_JSON",
            Self::UnsupportedSchema { .. } => "RSCHEM_UNSUPPORTED_SCHEMA",
            Self::ResourceLimit { .. } => "RSCHEM_RESOURCE_LIMIT",
            Self::CoordOverflow { .. } => "RSCHEM_COORD_OVERFLOW",
            Self::RevisionConflict { .. } => "RSCHEM_REVISION_CONFLICT",
            Self::InvalidOp(_) => "RSCHEM_INVALID_OP",
            Self::DuplicateRefdes(_) => "RSCHEM_DUPLICATE_REFDES",
            Self::NotFound { .. } => "RSCHEM_NOT_FOUND",
            Self::ParamSyntax { .. } => "RSCHEM_PARAM_SYNTAX",
            Self::ParamCycle(_) => "RSCHEM_PARAM_CYCLE",
            Self::UnresolvedParam(_) => "RSCHEM_UNRESOLVED_PARAM",
            Self::MissingAttribution(_) => "RSCHEM_MISSING_ATTRIBUTION",
            Self::CyclicHierarchy(_) => "RSCHEM_CYCLIC_HIERARCHY",
            Self::UnsupportedXschemTcl(_) => "RSCHEM_UNSUPPORTED_XSCHEM_TCL",
            Self::SimUnavailable(_) => "RSCHEM_SIM_UNAVAILABLE",
            Self::ExtractedLocked(_) => "RSCHEM_EXTRACTED_LOCKED",
            Self::SimFailed(_) => "RSCHEM_SIM_FAILED",
            Self::ErcFailed(_) => "RSCHEM_ERC_FAILED",
            Self::Io(_) => "RSCHEM_IO",
        }
    }

    /// Map error to RustSchem CLI exit code (`1` = electrical/sim/check failure, `2` = invalid/limit/conflict/unavailable).
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::ErcFailed(_) | Self::SimFailed(_) | Self::UnresolvedParam(_) => 1,
            _ => 2,
        }
    }

    /// Convert to a structured `Diagnostic` without repeating the error code prefix.
    #[must_use]
    pub fn to_diagnostic(&self) -> Diagnostic {
        let code = self.code();
        let full = self.to_string();
        let prefix = format!("{code}: ");
        let msg = full.strip_prefix(&prefix).unwrap_or(&full).to_owned();
        Diagnostic::error(code, msg)
    }
}

/// Convenient result alias for `RustSchem`.
pub type SchemResult<T> = Result<T, SchemError>;
