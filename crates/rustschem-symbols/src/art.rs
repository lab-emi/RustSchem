// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Clean-room vector drawing helpers and a compact `SymbolDoc` builder.
//!
//! Artwork coordinates are written in centi-grid units (`cG`, `1 cG = 0.01G = 100 mgu`) so the
//! Razavi proportions in `docs/visual-style.md` §5 read directly from the source (for example the
//! 0.35G gate-channel gap is `-60 → -25`). Pins are always placed on the integer major grid.

use std::collections::BTreeMap;

use rustschem_core::{
    GRID_STEP_MGU, ParamSchema, PinDirection, PointI64, RectI64, SYMBOL_SCHEMA_V1, StrokeRole,
    SymbolDoc, SymbolPinDef, SymbolPrimitive, SymbolVariant,
};

/// One centi-grid step (`0.01G`) in `mgu`.
pub(crate) const CG: i64 = GRID_STEP_MGU / 100;

/// A local artwork coordinate in centi-grid units.
pub(crate) type Cg = (i64, i64);

/// Badge / port-index text size (pt).
pub(crate) const BADGE_PT: f64 = 6.0;
/// Parameter-class text size (pt).
pub(crate) const PARAM_PT: f64 = 6.5;
/// Primary (refdes-class) text size (pt).
pub(crate) const PRIMARY_PT: f64 = 7.5;

/// Convert a centi-grid coordinate into an exact `mgu` point.
#[must_use]
pub(crate) const fn pt(c: Cg) -> PointI64 {
    PointI64::new(c.0 * CG, c.1 * CG)
}

/// Body bounding box from two centi-grid corners.
#[must_use]
pub(crate) const fn bbox(a: Cg, b: Cg) -> RectI64 {
    RectI64::from_corners(pt(a), pt(b))
}

/// Solid straight segment.
#[must_use]
pub(crate) const fn line(a: Cg, b: Cg, role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Line {
        p0: pt(a),
        p1: pt(b),
        role,
        dashed: false,
    }
}

/// Dashed straight segment (coupling cores, substrate stubs, under-passes).
#[must_use]
pub(crate) const fn dashed(a: Cg, b: Cg, role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Line {
        p0: pt(a),
        p1: pt(b),
        role,
        dashed: true,
    }
}

/// Open polyline with round joins.
#[must_use]
pub(crate) fn polyline(points: &[Cg], role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Polyline {
        points: points.iter().copied().map(pt).collect(),
        closed: false,
        filled: false,
        role,
        dashed: false,
    }
}

/// Closed polygon, optionally filled.
#[must_use]
pub(crate) fn polygon(points: &[Cg], filled: bool, role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Polyline {
        points: points.iter().copied().map(pt).collect(),
        closed: true,
        filled,
        role,
        dashed: false,
    }
}

/// Circle of radius `r` (cG).
#[must_use]
pub(crate) const fn circle(c: Cg, r: i64, filled: bool, role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Circle {
        center: pt(c),
        radius_mgu: r * CG,
        filled,
        role,
    }
}

/// Circular arc of radius `r` (cG); angles are CCW degrees in the `+y`-up local frame.
#[must_use]
pub(crate) const fn arc(
    c: Cg,
    r: i64,
    start_deg: f64,
    sweep_deg: f64,
    role: StrokeRole,
) -> SymbolPrimitive {
    SymbolPrimitive::Arc {
        center: pt(c),
        radius_mgu: r * CG,
        start_deg,
        sweep_deg,
        role,
    }
}

/// Axis-aligned rectangle between two corners.
#[must_use]
pub(crate) const fn rect(a: Cg, b: Cg, filled: bool, role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Rect {
        rect: bbox(a, b),
        filled,
        role,
        dashed: false,
    }
}

/// Upright text glyph run anchored (centered) at `pos`.
#[must_use]
pub(crate) fn text(pos: Cg, s: &str, size_pt: f64, role: StrokeRole) -> SymbolPrimitive {
    SymbolPrimitive::Text {
        pos: pt(pos),
        text: s.to_owned(),
        size_pt,
        role,
    }
}

/// Filled isoceles arrowhead with its tip at `tip`, pointing along `from → tip`.
///
/// `len` and `half_w` are in cG. Geometry is evaluated in `f64` and rounded once to exact `mgu`
/// integers, so the stored artwork is deterministic and drift-free.
#[must_use]
pub(crate) fn arrow(from: Cg, tip: Cg, len: i64, half_w: i64, role: StrokeRole) -> SymbolPrimitive {
    let (fx, fy) = (from.0 as f64, from.1 as f64);
    let (tx, ty) = (tip.0 as f64, tip.1 as f64);
    let (dx, dy) = (tx - fx, ty - fy);
    let norm = dx.hypot(dy).max(f64::EPSILON);
    let (ux, uy) = (dx / norm, dy / norm);
    let (bx, by) = (tx - ux * len as f64, ty - uy * len as f64);
    let (nx, ny) = (-uy * half_w as f64, ux * half_w as f64);
    let to_mgu = |x: f64, y: f64| {
        PointI64::new(
            (x * CG as f64).round() as i64,
            (y * CG as f64).round() as i64,
        )
    };
    SymbolPrimitive::Polyline {
        points: vec![
            to_mgu(tx, ty),
            to_mgu(bx + nx, by + ny),
            to_mgu(bx - nx, by - ny),
        ],
        closed: true,
        filled: true,
        role,
        dashed: false,
    }
}

/// Vector `+` mark (half-size `h` cG), drawn at the auxiliary weight.
#[must_use]
pub(crate) fn plus(c: Cg, h: i64) -> [SymbolPrimitive; 2] {
    [
        line((c.0 - h, c.1), (c.0 + h, c.1), StrokeRole::Auxiliary),
        line((c.0, c.1 - h), (c.0, c.1 + h), StrokeRole::Auxiliary),
    ]
}

/// Vector `−` mark (half-size `h` cG), drawn at the auxiliary weight.
#[must_use]
pub(crate) const fn minus(c: Cg, h: i64) -> SymbolPrimitive {
    line((c.0 - h, c.1), (c.0 + h, c.1), StrokeRole::Auxiliary)
}

/// Vector `~` glyph made of two tangent half-circles of radius `r` centered at `c`.
#[must_use]
pub(crate) fn tilde(c: Cg, r: i64) -> [SymbolPrimitive; 2] {
    [
        arc((c.0 - r, c.1), r, 180.0, -180.0, StrokeRole::Auxiliary),
        arc((c.0 + r, c.1), r, 180.0, 180.0, StrokeRole::Auxiliary),
    ]
}

/// CDL comment emitted for ideal / testbench-only elements that have no layout counterpart.
pub(crate) const CDL_IDEAL: &str = "* {refdes}: ideal testbench element omitted from CDL";

/// Fluent builder for built-in [`SymbolDoc`]s. `netlist_order` follows pin insertion order.
#[derive(Debug)]
pub(crate) struct SymbolBuilder {
    doc: SymbolDoc,
}

impl SymbolBuilder {
    pub(crate) fn new(id: &str, category: &str, display_name: &str, refdes_prefix: &str) -> Self {
        Self {
            doc: SymbolDoc {
                schema: SYMBOL_SCHEMA_V1.to_owned(),
                id: id.to_owned(),
                category: category.to_owned(),
                display_name: display_name.to_owned(),
                refdes_prefix: refdes_prefix.to_owned(),
                pdk: None,
                default_variant: String::new(),
                variants: BTreeMap::new(),
                pins: Vec::new(),
                params: Vec::new(),
                netlist_templates: BTreeMap::new(),
                attribution: None,
            },
        }
    }

    pub(crate) fn pdk(mut self, pdk: &str) -> Self {
        self.doc.pdk = Some(pdk.to_owned());
        self
    }

    /// Add a variant; the first variant added becomes the default.
    pub(crate) fn variant(
        mut self,
        name: &str,
        body_bbox: RectI64,
        primitives: Vec<SymbolPrimitive>,
    ) -> Self {
        if self.doc.default_variant.is_empty() {
            self.doc.default_variant = name.to_owned();
        }
        self.doc.variants.insert(
            name.to_owned(),
            SymbolVariant {
                body_bbox,
                primitives,
                extra_pins: Vec::new(),
            },
        );
        self
    }

    /// Add a pin at integer major-grid coordinates `(gx, gy)`.
    pub(crate) fn pin(self, name: &str, gx: i64, gy: i64, direction: PinDirection) -> Self {
        self.pin_ext(name, gx, gy, direction, false)
    }

    /// Add an optional bulk/substrate pin (may be tied implicitly to its rail).
    pub(crate) fn bulk_pin(self, name: &str, gx: i64, gy: i64) -> Self {
        self.pin_ext(name, gx, gy, PinDirection::Passive, true)
    }

    fn pin_ext(
        mut self,
        name: &str,
        gx: i64,
        gy: i64,
        direction: PinDirection,
        optional_bulk: bool,
    ) -> Self {
        let netlist_order = u16::try_from(self.doc.pins.len()).unwrap_or(u16::MAX);
        self.doc.pins.push(SymbolPinDef {
            name: name.to_owned(),
            pos: PointI64::new(gx * GRID_STEP_MGU, gy * GRID_STEP_MGU),
            direction,
            netlist_order,
            optional_bulk,
        });
        self
    }

    /// Add a parameter shown on the schematic.
    pub(crate) fn param(self, key: &str, default: &str, unit: Option<&str>, desc: &str) -> Self {
        self.param_ext(key, default, unit, desc, true)
    }

    /// Add a parameter hidden from the schematic (model names, rarely edited knobs).
    pub(crate) fn hidden(self, key: &str, default: &str, unit: Option<&str>, desc: &str) -> Self {
        self.param_ext(key, default, unit, desc, false)
    }

    fn param_ext(
        mut self,
        key: &str,
        default: &str,
        unit: Option<&str>,
        desc: &str,
        show_on_schematic: bool,
    ) -> Self {
        self.doc.params.push(ParamSchema {
            key: key.to_owned(),
            default_value: default.to_owned(),
            unit: unit.map(str::to_owned),
            description: Some(desc.to_owned()),
            show_on_schematic,
        });
        self
    }

    /// Set all four dialect templates; `spice` is shared by `rustspice` and `ngspice`.
    pub(crate) fn netlist(mut self, spice: &str, spectre: &str, cdl: &str) -> Self {
        for (dialect, tpl) in [
            ("rustspice", spice),
            ("ngspice", spice),
            ("spectre", spectre),
            ("cdl", cdl),
        ] {
            self.doc
                .netlist_templates
                .insert(dialect.to_owned(), tpl.to_owned());
        }
        self
    }

    /// Add an extra pin present only in `variant` (after every base pin has been added, so its
    /// `netlist_order` follows the base pins).
    pub(crate) fn variant_pin(
        mut self,
        variant: &str,
        name: &str,
        gx: i64,
        gy: i64,
        direction: PinDirection,
    ) -> Self {
        let Some(var) = self.doc.variants.get_mut(variant) else {
            return self;
        };
        let netlist_order =
            u16::try_from(self.doc.pins.len() + var.extra_pins.len()).unwrap_or(u16::MAX);
        var.extra_pins.push(SymbolPinDef {
            name: name.to_owned(),
            pos: PointI64::new(gx * GRID_STEP_MGU, gy * GRID_STEP_MGU),
            direction,
            netlist_order,
            optional_bulk: false,
        });
        self
    }

    /// Set variant-qualified templates (`<dialect>@<variant>`), which the netlister prefers over
    /// the plain dialect template for instances drawn with that variant.
    pub(crate) fn variant_netlist(
        mut self,
        variant: &str,
        spice: &str,
        spectre: &str,
        cdl: &str,
    ) -> Self {
        for (dialect, tpl) in [
            ("rustspice", spice),
            ("ngspice", spice),
            ("spectre", spectre),
            ("cdl", cdl),
        ] {
            self.doc
                .netlist_templates
                .insert(format!("{dialect}@{variant}"), tpl.to_owned());
        }
        self
    }

    pub(crate) fn build(self) -> SymbolDoc {
        self.doc
    }
}
