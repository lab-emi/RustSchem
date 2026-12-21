// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room Apache-2.0 Razavi-style analog, RF, EM-backed, and 3-PDK vector symbol library.
//!
//! - [`analog_basic`]: Razavi MOS/BJT/JFET, diodes, R/C/L/transformer, op-amp/OTA/comparator,
//!   independent/controlled/behavioral sources, and net-only connectivity symbols.
//! - [`rf_ems`]: RF port, transmission line, balun, coupler, `RustEMS` EM-backed devices, and the
//!   dynamic N-port Touchstone block ([`build_snp_nport`]).
//! - [`pdks`]: IHP SG13G2, SKY130A, and GF180MCU D device presets.
//! - [`loader`]: attribution-enforcing external symbol-pack loader.
//!
//! Pin geometry follows `docs/visual-style.md` §5 exactly. Artwork is original work derived only
//! from public drafting conventions (Razavi, Allen & Holberg, Gray-Meyer, IEEE Std 315).
//!
//! # Netlist templates
//! Every netlistable symbol carries the dialects in [`NETLIST_DIALECTS`]. Placeholders are
//! `{refdes}` (instance name), `{<PIN>}` (net on that pin), `{pins}` (all pin nets in
//! `netlist_order`, for dynamic blocks), and `{<param>}` (resolved parameter value). Templates
//! may span several lines. Net-only symbols (`*/connectivity`) carry no templates.

#![deny(unsafe_code)]

pub mod analog_basic;
mod art;
pub mod loader;
pub mod mixed;
pub mod pdks;
pub mod rf_ems;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rustschem_core::{
    AttributionMeta, GRID_STEP_MGU, InstanceRec, PinDirection, PointI64, RectI64, ResourceLimits,
    SYMBOL_SCHEMA_V1, SchemError, SchemResult, SchematicDb, StrokeRole, SymbolDoc, SymbolPinDef,
    SymbolPrimitive, SymbolVariant,
};

pub use loader::{ExternalPack, PackManifest, read_external_pack};
pub use rf_ems::{build_em_nport, build_snp_nport};

/// Netlist dialects provided by every netlistable built-in symbol.
pub const NETLIST_DIALECTS: [&str; 4] = ["cdl", "ngspice", "rustspice", "spectre"];

/// Validate a parsed symbol document (including external attribution enforcement).
///
/// Checks the schema version, attribution (for external symbols), the `<pack>:<name>` id form,
/// variant integrity, and that pin names and `netlist_order` values are unique per variant.
pub fn validate_symbol(doc: &SymbolDoc, is_external: bool) -> SchemResult<()> {
    if doc.schema != SYMBOL_SCHEMA_V1 {
        return Err(SchemError::UnsupportedSchema {
            expected: SYMBOL_SCHEMA_V1.to_owned(),
            found: doc.schema.clone(),
        });
    }
    doc.validate_attribution(is_external)?;
    let invalid = |msg: String| Err(SchemError::InvalidOp(format!("symbol `{}`: {msg}", doc.id)));
    match doc.id.split_once(':') {
        Some((pack, name)) if !pack.trim().is_empty() && !name.trim().is_empty() => {}
        _ => return invalid("id must have the form `<pack>:<name>`".to_owned()),
    }
    if !doc.variants.contains_key(&doc.default_variant) {
        return invalid(format!(
            "default variant `{}` is not defined",
            doc.default_variant
        ));
    }
    for (vname, var) in &doc.variants {
        let mut names = BTreeSet::new();
        let mut orders = BTreeSet::new();
        for pin in doc.pins.iter().chain(&var.extra_pins) {
            if pin.name.trim().is_empty() || !names.insert(pin.name.as_str()) {
                return invalid(format!(
                    "empty or duplicate pin `{}` in `{vname}`",
                    pin.name
                ));
            }
            if !orders.insert(pin.netlist_order) {
                return invalid(format!(
                    "duplicate netlist_order {} in `{vname}`",
                    pin.netlist_order
                ));
            }
        }
    }
    Ok(())
}

/// Registry of built-in clean-room symbols plus dynamically loaded external symbol packs.
#[derive(Debug, Clone, Default)]
pub struct SymbolLibrary {
    symbols: BTreeMap<String, SymbolDoc>,
    attributions: Vec<AttributionMeta>,
}

impl SymbolLibrary {
    /// Load the complete built-in clean-room Razavi/RF/EM/3-PDK symbol library.
    #[must_use]
    pub fn builtin() -> Self {
        let symbols = analog_basic::symbols()
            .into_iter()
            .chain(rf_ems::symbols())
            .chain(pdks::symbols())
            .map(|doc| (doc.id.clone(), doc))
            .collect();
        Self {
            symbols,
            attributions: Vec::new(),
        }
    }

    /// Look up a symbol by canonical `<pack>:<name>` ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&SymbolDoc> {
        self.symbols.get(id)
    }

    /// Return all registered symbol IDs in deterministic sorted order.
    #[must_use]
    pub fn list_ids(&self) -> Vec<&str> {
        self.symbols.keys().map(String::as_str).collect()
    }

    /// Number of statically registered symbols.
    #[must_use]
    pub fn len(&self) -> usize {
        self.symbols.len()
    }

    /// True if no symbols are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// Resolve a `SymbolDoc` for an instance, supporting static symbols, `sheet:<name>`
    /// hierarchical subsheet blocks, and dynamic `rf_ems:snp_nport`.
    #[must_use]
    pub fn resolve_instance(&self, db: &SchematicDb, inst: &InstanceRec) -> Option<SymbolDoc> {
        if let Some(sub_name) = inst
            .subsheet
            .as_deref()
            .or_else(|| inst.symbol.strip_prefix("sheet:"))
        {
            if let Some(sub) = db.subsheets.get(sub_name) {
                return Some(build_subsheet_symbol(sub_name, sub));
            }
        }
        if matches!(inst.symbol.as_str(), "rf_ems:snp_nport" | "rf_ems:em_nport") {
            let inferred = inst.params.get("file").and_then(|f| infer_snp_ports(f));
            let n_ports = inst
                .params
                .get("ports")
                .and_then(|s| s.trim().parse::<usize>().ok())
                .or(inferred)
                .unwrap_or(2)
                .clamp(1, 32);
            return Some(if inst.symbol == "rf_ems:em_nport" {
                build_em_nport(n_ports)
            } else {
                build_snp_nport(n_ports)
            });
        }
        self.symbols.get(&inst.symbol).cloned()
    }

    /// Resolve the active [`SymbolVariant`] of a symbol document.
    #[must_use]
    pub fn resolve_variant<'a>(
        doc: &'a SymbolDoc,
        variant: Option<&str>,
    ) -> Option<&'a SymbolVariant> {
        let key = variant.unwrap_or(doc.default_variant.as_str());
        doc.variants
            .get(key)
            .or_else(|| doc.variants.get(&doc.default_variant))
            .or_else(|| doc.variants.values().next())
    }

    /// Return all world-space pin positions `(name, world_pos, direction)` for an instance.
    pub fn instance_pins_world(
        &self,
        db: &SchematicDb,
        inst: &InstanceRec,
    ) -> SchemResult<Vec<(String, PointI64, PinDirection)>> {
        let Some(doc) = self.resolve_instance(db, inst) else {
            return Ok(Vec::new());
        };
        let mut all_pins = doc.pins.clone();
        if let Some(var) = Self::resolve_variant(&doc, inst.variant.as_deref()) {
            all_pins.extend(var.extra_pins.iter().cloned());
        }
        let mut out = Vec::with_capacity(all_pins.len());
        for pin in all_pins {
            let world = inst.transform.apply_to_world(pin.pos, inst.origin)?;
            out.push((pin.name, world, pin.direction));
        }
        Ok(out)
    }

    /// Return the transformed world-space body bounding box of an instance, if resolved.
    pub fn instance_body_bbox_world(
        &self,
        db: &SchematicDb,
        inst: &InstanceRec,
    ) -> SchemResult<Option<RectI64>> {
        let Some(doc) = self.resolve_instance(db, inst) else {
            return Ok(None);
        };
        let Some(var) = Self::resolve_variant(&doc, inst.variant.as_deref()) else {
            return Ok(None);
        };
        Ok(Some(
            inst.transform
                .apply_rect_to_world(var.body_bbox, inst.origin)?,
        ))
    }

    /// Register an external `.rsym` symbol, enforcing mandatory attribution metadata.
    pub fn register_external_symbol(&mut self, doc: SymbolDoc) -> SchemResult<()> {
        validate_symbol(&doc, true)?;
        if let Some(meta) = &doc.attribution {
            if !self.attributions.contains(meta) {
                self.attributions.push(meta.clone());
            }
        }
        self.symbols.insert(doc.id.clone(), doc);
        Ok(())
    }

    /// Load an external symbol pack directory containing `pack.toml` and `*.rsym` files.
    ///
    /// All-or-nothing: on any error (including `RSCHEM_MISSING_ATTRIBUTION`) the library is left
    /// unchanged. Ids that collide with already-registered symbols or the reserved `sheet:` /
    /// `rf_ems:snp_nport` namespaces are rejected. Returns the number of symbols added.
    pub fn load_external_pack(
        &mut self,
        dir: &Path,
        limits: &ResourceLimits,
    ) -> SchemResult<usize> {
        let pack = read_external_pack(dir, limits)?;
        for doc in &pack.symbols {
            if self.symbols.contains_key(&doc.id)
                || doc.id.starts_with("sheet:")
                || matches!(doc.id.as_str(), "rf_ems:snp_nport" | "rf_ems:em_nport")
            {
                return Err(SchemError::InvalidOp(format!(
                    "external symbol `{}` collides with a registered or reserved id",
                    doc.id
                )));
            }
        }
        let added = pack.symbols.len();
        let metas = std::iter::once(pack.attribution)
            .chain(pack.symbols.iter().filter_map(|d| d.attribution.clone()));
        for meta in metas {
            if !self.attributions.contains(&meta) {
                self.attributions.push(meta);
            }
        }
        for doc in pack.symbols {
            self.symbols.insert(doc.id.clone(), doc);
        }
        Ok(added)
    }

    /// Attribution metadata collected from all loaded external symbol packs.
    #[must_use]
    pub fn attributions(&self) -> &[AttributionMeta] {
        &self.attributions
    }
}

/// Synthesize a clean-room Razavi block symbol for a hierarchical subsheet (`sheet:<name>`).
#[must_use]
pub fn build_subsheet_symbol(name: &str, sub: &SchematicDb) -> SymbolDoc {
    let g = GRID_STEP_MGU;
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    let mut powers = Vec::new();
    let mut grounds = Vec::new();

    let mut ports: Vec<_> = sub.ports.iter().map(|(_, p)| p.clone()).collect();
    ports.sort_by(|a, b| a.name.cmp(&b.name));
    for p in ports {
        let lower = p.name.to_ascii_lowercase();
        if p.direction == PinDirection::Power || lower == "vdd" || lower == "vcc" {
            if lower == "vss" || lower == "gnd" || lower == "0" {
                grounds.push(p);
            } else {
                powers.push(p);
            }
        } else if lower == "vss" || lower == "gnd" || lower == "0" {
            grounds.push(p);
        } else if p.direction == PinDirection::Output {
            outputs.push(p);
        } else {
            inputs.push(p);
        }
    }

    let side_max = inputs.len().max(outputs.len()).max(1) as i64;
    let half_h = (side_max * g).max(2 * g);
    let body_bbox = RectI64 {
        min_x: -2 * g,
        min_y: -half_h,
        max_x: 2 * g,
        max_y: half_h,
    };

    let mut primitives = vec![
        SymbolPrimitive::Rect {
            rect: body_bbox,
            filled: false,
            role: StrokeRole::Device,
            dashed: false,
        },
        SymbolPrimitive::Text {
            pos: PointI64::new(0, 0),
            text: name.to_owned(),
            size_pt: 7.5,
            role: StrokeRole::TextPrimary,
        },
    ];
    let mut pins = Vec::new();
    let mut order = 0u16;

    for (i, p) in inputs.iter().enumerate() {
        let y = (inputs.len() as i64 - 1 - 2 * i as i64) * g;
        let pos = PointI64::new(-3 * g, y);
        primitives.push(SymbolPrimitive::Line {
            p0: pos,
            p1: PointI64::new(-2 * g, y),
            role: StrokeRole::Device,
            dashed: false,
        });
        pins.push(SymbolPinDef {
            name: p.name.clone(),
            pos,
            direction: p.direction,
            netlist_order: order,
            optional_bulk: false,
        });
        order += 1;
    }

    for (i, p) in outputs.iter().enumerate() {
        let y = (outputs.len() as i64 - 1 - 2 * i as i64) * g;
        let pos = PointI64::new(3 * g, y);
        primitives.push(SymbolPrimitive::Line {
            p0: PointI64::new(2 * g, y),
            p1: pos,
            role: StrokeRole::Device,
            dashed: false,
        });
        pins.push(SymbolPinDef {
            name: p.name.clone(),
            pos,
            direction: p.direction,
            netlist_order: order,
            optional_bulk: false,
        });
        order += 1;
    }

    for (i, p) in powers.iter().enumerate() {
        let x = (2 * i as i64 - (powers.len() as i64 - 1)) * g;
        let pos = PointI64::new(x, half_h + g);
        primitives.push(SymbolPrimitive::Line {
            p0: PointI64::new(x, half_h),
            p1: pos,
            role: StrokeRole::Device,
            dashed: false,
        });
        pins.push(SymbolPinDef {
            name: p.name.clone(),
            pos,
            direction: PinDirection::Power,
            netlist_order: order,
            optional_bulk: false,
        });
        order += 1;
    }

    for (i, p) in grounds.iter().enumerate() {
        let x = (2 * i as i64 - (grounds.len() as i64 - 1)) * g;
        let pos = PointI64::new(x, -(half_h + g));
        primitives.push(SymbolPrimitive::Line {
            p0: PointI64::new(x, -half_h),
            p1: pos,
            role: StrokeRole::Device,
            dashed: false,
        });
        pins.push(SymbolPinDef {
            name: p.name.clone(),
            pos,
            direction: PinDirection::Power,
            netlist_order: order,
            optional_bulk: false,
        });
        order += 1;
    }

    let mut variants = BTreeMap::new();
    variants.insert(
        "default".to_owned(),
        SymbolVariant {
            body_bbox,
            primitives,
            extra_pins: Vec::new(),
        },
    );

    SymbolDoc {
        schema: SYMBOL_SCHEMA_V1.to_owned(),
        id: format!("sheet:{name}"),
        category: "hierarchy".to_owned(),
        display_name: name.to_owned(),
        refdes_prefix: "X".to_owned(),
        pdk: sub.pdk.clone(),
        default_variant: "default".to_owned(),
        variants,
        pins,
        params: Vec::new(),
        netlist_templates: NETLIST_DIALECTS
            .iter()
            .map(|d| {
                let tpl = if *d == "spectre" {
                    format!("{{refdes}} ({{pins}}) {name}")
                } else {
                    format!("X{{refdes}} {{pins}} {name}")
                };
                ((*d).to_owned(), tpl)
            })
            .collect(),
        attribution: None,
    }
}

/// Infer Touchstone port count from a filename extension like `.s4p` or `.s16p`.
fn infer_snp_ports(path: &str) -> Option<usize> {
    let ext = Path::new(path.trim()).extension()?.to_str()?;
    let lower = ext.to_ascii_lowercase();
    let mid = lower.strip_prefix('s')?.strip_suffix('p')?;
    if mid.is_empty() || !mid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    mid.parse::<usize>().ok().filter(|&n| (1..=32).contains(&n))
}
