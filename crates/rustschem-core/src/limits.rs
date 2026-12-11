// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Explicit resource budgets enforcing bounded work across all `RustSchem` operations.

use serde::{Deserialize, Serialize};

use crate::error::{SchemError, SchemResult};

/// Hard resource caps protecting parsers, evaluators, routers, and simulator subprocesses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLimits {
    /// Maximum input file size in bytes (default: 64 MiB).
    pub max_file_bytes: usize,
    /// Maximum subsheets in a single schematic document (default: 256).
    pub max_sheets: usize,
    /// Maximum hierarchical nesting depth (default: 32).
    pub max_hierarchy_depth: usize,
    /// Maximum device instances per sheet (default: 100_000).
    pub max_instances: usize,
    /// Maximum wire segments per sheet (default: 500_000).
    pub max_wires: usize,
    /// Maximum junctions per sheet (default: 250_000).
    pub max_junctions: usize,
    /// Maximum net labels per sheet (default: 100_000).
    pub max_labels: usize,
    /// Maximum ports per sheet (default: 16_384).
    pub max_ports: usize,
    /// Maximum annotations per sheet (default: 50_000).
    pub max_annotations: usize,
    /// Maximum analyses per sheet (default: 256).
    pub max_analyses: usize,
    /// Maximum edit operations per atomic batch (default: 50_000).
    pub max_edit_ops: usize,
    /// Maximum parameter evaluation AST/step count (default: 4_096).
    pub max_param_eval_steps: usize,
    /// Maximum parameter recursion depth (default: 64).
    pub max_param_depth: usize,
    /// Maximum absolute world coordinate magnitude in `mgu` (default: 10^12 mgu = 10^8 grid steps).
    pub max_coord_abs_mgu: i64,
    /// Maximum diagnostics returned before marking `truncated = true` (default: 4_096).
    pub max_diagnostics: usize,
    /// Maximum simulation waveform points per trace (default: 50_000_000).
    pub max_sim_points: usize,
    /// Default subprocess wall-clock timeout in seconds (default: 300).
    pub max_subprocess_timeout_secs: u64,
    /// Maximum captured subprocess output in MiB (default: 512).
    pub max_subprocess_output_mib: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 64 * 1024 * 1024,
            max_sheets: 256,
            max_hierarchy_depth: 32,
            max_instances: 100_000,
            max_wires: 500_000,
            max_junctions: 250_000,
            max_labels: 100_000,
            max_ports: 16_384,
            max_annotations: 50_000,
            max_analyses: 256,
            max_edit_ops: 50_000,
            max_param_eval_steps: 4_096,
            max_param_depth: 64,
            max_coord_abs_mgu: 1_000_000_000_000,
            max_diagnostics: 4_096,
            max_sim_points: 50_000_000,
            max_subprocess_timeout_secs: 300,
            max_subprocess_output_mib: 512,
        }
    }
}

impl ResourceLimits {
    /// Enforce that `actual <= limit`, returning `RSCHEM_RESOURCE_LIMIT` on violation.
    pub fn check_usize(
        &self,
        resource: &'static str,
        actual: usize,
        limit: usize,
    ) -> SchemResult<()> {
        if actual > limit {
            return Err(SchemError::ResourceLimit {
                resource,
                actual,
                limit,
            });
        }
        Ok(())
    }

    /// Enforce that a coordinate `v` lies within `[-max_coord_abs_mgu, +max_coord_abs_mgu]`.
    pub fn check_coord(&self, v: i64) -> SchemResult<()> {
        if v == i64::MIN || v.abs() > self.max_coord_abs_mgu {
            return Err(SchemError::CoordOverflow {
                context: "coordinate_bound_check",
            });
        }
        Ok(())
    }
}
