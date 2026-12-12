// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Core integer-grid schematic IR, generational arena DB, D4 transforms, SI expressions,
//! and atomic transaction engine for `RustSchem`.

#![deny(unsafe_code)]

pub mod arena;
pub mod bits;
pub mod connectivity;
pub mod db;
pub mod erc;
pub mod error;
pub mod geom;
pub mod limits;
pub mod logic;
pub mod param_expr;
pub mod schema;
pub mod tx;
pub mod v2;

pub use arena::{
    AnnotationId, Arena, EmBlockId, InstId, JunctionId, LabelId, NetId, PinId, PortId, SheetId,
    SimConfigId, SlotId, SymbolId, WireId,
};
pub use connectivity::{
    ConnectivityGraph, ExtractedNet, PinRef, ResolvedPin, extract_connectivity,
};
pub use db::{ELEC_REV_SCHEMA_V1, PinNetMap, PinResolver, SchematicDb};
pub use erc::{
    ERC_BUS_WIDTH_MISMATCH, ERC_CONFLICTING_NET_NAMES, ERC_CYCLIC_HIERARCHY, ERC_DANGLING_WIRE,
    ERC_DUPLICATE_REFDES, ERC_EM_PORT_MISMATCH, ERC_FLOATING_INPUT, ERC_FLOATING_NET,
    ERC_MISSING_BULK, ERC_NO_GROUND, ERC_SUPPLY_SHORT, ERC_UNCONNECTED_PIN, ERC_UNKNOWN_MODEL,
    ERC_UNRESOLVED_PARAM, ErcInstanceInfo, ErcReport, check_erc, is_reference_net_name,
};
pub use error::{Diagnostic, SchemError, SchemResult, Severity};
pub use geom::{CoordMgu, GRID_STEP_MGU, PointI64, RectI64, SUBGRID_MGU, TransformD4};
pub use limits::ResourceLimits;
pub use param_expr::{eval_param_expr, parse_si_number, resolve_all_params};
pub use schema::{
    AnalysisKind, AnalysisRec, AnnotationRec, AttributionMeta, EDIT_SCHEMA_V1, EmBlockSpec,
    InstanceRec, JunctionRec, LabelKind, NetLabelRec, ParamSchema, PinDirection, PortRec,
    SHEET_SCHEMA_V1, SIMULATOR_SCHEMA_V1, SYMBOL_SCHEMA_V1, SheetDoc, StrokeRole, SymbolDoc,
    SymbolPinDef, SymbolPrimitive, SymbolVariant, WireRec,
};
pub use tx::{CommitReceipt, EditBatch, EditOp, TransactionLog, apply_single_op};
