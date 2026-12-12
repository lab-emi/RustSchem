// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Backend-agnostic schematic `DisplayList` IR compiled from `SchematicDb` + `SymbolLibrary`
//! + `ThemePalette` + optional OP/ERC/Adjoint annotation overlays.

use std::collections::BTreeMap;

use rustschem_core::{
    GRID_STEP_MGU, InstanceRec, LabelKind, PinDirection, PointI64, RectI64, SchemError,
    SchemResult, SchematicDb, SymbolPrimitive, TransformD4,
};
use rustschem_symbols::SymbolLibrary;
use serde::{Deserialize, Serialize};

use crate::math_text::{MathTextRun, format_si_display};
use crate::theme::{CrossingStyle, Rgba8, ThemePalette};
use crate::vector_font::{TextAlign, TextVAlign, for_each_math_stroke, measure_math_run_mgu};

/// Semantic layer grouping used by SVG `<g id="...">` and painter ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LayerGroup {
    Grid,
    Wires,
    Symbols,
    Junctions,
    Labels,
    Annotations,
}

impl LayerGroup {
    pub(crate) const ORDER: [Self; 6] = [
        Self::Grid,
        Self::Wires,
        Self::Symbols,
        Self::Junctions,
        Self::Labels,
        Self::Annotations,
    ];
}

pub(crate) const DASH_MGU: f64 = 3_000.0;
pub(crate) const GAP_MGU: f64 = 2_000.0;

/// Round-capped capsule line segment primitive in world `mgu` coordinates (`+y` up).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CapsulePrim {
    pub p0: [f64; 2],
    pub p1: [f64; 2],
    pub width_mgu: f64,
    pub color: Rgba8,
    pub dashed: bool,
    pub layer: LayerGroup,
}

/// Circle primitive (filled disc or stroked ring) in world `mgu` coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CirclePrim {
    pub center: [f64; 2],
    pub radius_mgu: f64,
    pub stroke_width_mgu: f64,
    pub color: Rgba8,
    pub filled: bool,
    pub layer: LayerGroup,
}

/// Filled triangle primitive in world `mgu` coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TriPrim {
    pub a: [f64; 2],
    pub b: [f64; 2],
    pub c: [f64; 2],
    pub color: Rgba8,
    pub layer: LayerGroup,
}

/// Upright mathematical text label in world `mgu` coordinates (never inverted under any D4 transform).
#[derive(Debug, Clone, PartialEq)]
pub struct TextPrim {
    pub anchor: [f64; 2],
    pub run: MathTextRun,
    pub size_pt: f64,
    pub color: Rgba8,
    pub h_align: TextAlign,
    pub v_align: TextVAlign,
    pub layer: LayerGroup,
}

/// Background dot-grid configuration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSpec {
    pub show: bool,
    pub minor_step_mgu: i64,
    pub major_every: i64,
    pub minor_color: Rgba8,
    pub major_color: Rgba8,
    pub minor_dot_mgu: f64,
    pub major_dot_mgu: f64,
    pub fade_below_px: f64,
}

/// Grid coordinates measured from the nearest dot, so the GPU never has to
/// compute a remainder on a large, imprecisely represented world coordinate.
#[derive(Clone, Copy)]
pub(crate) struct ProjectedGrid {
    pub origin: [f64; 2],
    pub phase: [i64; 2],
    pub step: f64,
    pub radii: [f64; 2],
    pub spec: GridSpec,
}

impl GridSpec {
    pub(crate) fn project(self, vp: &Viewport) -> Option<ProjectedGrid> {
        let mgu = self.minor_step_mgu as f64;
        let step = mgu / vp.mgu_per_px;
        if !self.show
            || self.major_every < 1
            || !step.is_finite()
            || step < self.fade_below_px.max(1.0)
        {
            return None;
        }
        let index = vp.center_mgu.map(|x| (x / mgu).round());
        let origin = vp.world_to_px(index.map(|x| x * mgu));
        let phase =
            [index[0], -index[1]].map(|x| (x as i128).rem_euclid(self.major_every as i128) as i64);
        Some(ProjectedGrid {
            origin,
            step,
            phase,
            spec: self,
            radii: [
                (0.5 * self.minor_dot_mgu / vp.mgu_per_px).max(0.6),
                (0.5 * self.major_dot_mgu / vp.mgu_per_px).max(0.9),
            ],
        })
    }
}

impl ProjectedGrid {
    /// Enumerate dots intersecting a horizontal band, including partial dots at the edges.
    pub(crate) fn for_band(
        self,
        width: u32,
        top: usize,
        bottom: usize,
        mut dot: impl FnMut([f64; 2], f64, Rgba8),
    ) {
        let pad = self.radii[0].max(self.radii[1]) + 0.5;
        let range = |start: f64, end: f64, axis: usize| {
            let lo = ((start - pad - self.origin[axis]) / self.step).ceil() as i64;
            let hi = ((end + pad - self.origin[axis]) / self.step).floor() as i64;
            lo..=hi
        };
        let xs = range(0.0, width as f64, 0);
        let major = |n: i64, axis: usize| {
            n.rem_euclid(self.spec.major_every)
                == (-self.phase[axis]).rem_euclid(self.spec.major_every)
        };
        for iy in range(top as f64, bottom as f64, 1) {
            let y = self.origin[1] + iy as f64 * self.step;
            let major_y = major(iy, 1);
            for ix in xs.clone() {
                let x = self.origin[0] + ix as f64 * self.step;
                let is_major = major_y && major(ix, 0);
                let color = if is_major {
                    self.spec.major_color
                } else {
                    self.spec.minor_color
                };
                dot([x, y], self.radii[usize::from(is_major)], color);
            }
        }
    }
}

/// Device operating point annotation payload (`--annotate op`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceOpBadge {
    pub summary: String,
    #[serde(default)]
    pub warning: bool,
}

/// ERC marker overlay payload (`--annotate erc`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErcOverlayMarker {
    pub pos: PointI64,
    pub code: String,
    pub is_error: bool,
}

/// Optional live simulation / ERC / adjoint annotation overlays.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OverlayData {
    #[serde(default)]
    pub node_voltages: BTreeMap<String, String>,
    #[serde(default)]
    pub device_ops: BTreeMap<String, DeviceOpBadge>,
    #[serde(default)]
    pub erc_markers: Vec<ErcOverlayMarker>,
    #[serde(default)]
    pub adjoint_badges: BTreeMap<String, String>,
    #[serde(default)]
    pub em_cache_hits: BTreeMap<String, bool>,
}

/// Options controlling how a [`DisplayList`] is compiled.
#[derive(Debug, Clone)]
pub struct RenderOptions {
    pub show_grid: Option<bool>,
    pub pub_white_bg: bool,
    pub show_pin_dots: bool,
    pub show_params: bool,
    pub crossing_override: Option<CrossingStyle>,
    pub overlays: OverlayData,
    pub selected_refdes: Vec<String>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            show_grid: None,
            pub_white_bg: false,
            show_pin_dots: false,
            show_params: true,
            crossing_override: None,
            overlays: OverlayData::default(),
            selected_refdes: Vec::new(),
        }
    }
}

/// Camera viewport mapping world `mgu` (`+y` up) to pixel coordinates (`+y` down).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub width_px: u32,
    pub height_px: u32,
    pub center_mgu: [f64; 2],
    pub mgu_per_px: f64,
}

impl Viewport {
    pub(crate) fn validate(&self) -> SchemResult<()> {
        if self.width_px == 0
            || self.height_px == 0
            || self.mgu_per_px <= 0.0
            || !self.mgu_per_px.is_finite()
            || self.mgu_per_px * self.width_px.max(self.height_px) as f64 > f32::MAX as f64
            || u64::MAX as f64 / self.mgu_per_px > f32::MAX as f64
            || !self.center_mgu.iter().all(|v| v.abs() <= i64::MAX as f64)
        {
            return Err(SchemError::InvalidOp(
                "invalid viewport dimensions, center or scale".into(),
            ));
        }
        Ok(())
    }

    /// Fit a world bounding box into `width_px × height_px` with fractional padding (e.g. `0.08`).
    #[must_use]
    pub fn fit_bounds(bounds: RectI64, width_px: u32, height_px: u32, pad_frac: f64) -> Self {
        let w = width_px.max(1) as f64;
        let h = height_px.max(1) as f64;
        let span_x = bounds.width_u128().max((GRID_STEP_MGU * 4) as u128) as f64;
        let span_y = bounds.height_u128().max((GRID_STEP_MGU * 4) as u128) as f64;
        let pad = 1.0 + 2.0 * pad_frac.clamp(0.0, 0.45);
        let mgu_per_px = (span_x * pad / w).max(span_y * pad / h).max(1.0);
        let cx = 0.5 * (bounds.min_x as f64 + bounds.max_x as f64);
        let cy = 0.5 * (bounds.min_y as f64 + bounds.max_y as f64);
        Self {
            width_px: width_px.max(1),
            height_px: height_px.max(1),
            center_mgu: [cx, cy],
            mgu_per_px,
        }
    }

    /// World point (`mgu`) to pixel coordinate (`x` right, `y` down, origin at top-left pixel corner).
    #[must_use]
    pub fn world_to_px(&self, p: [f64; 2]) -> [f64; 2] {
        let hw = 0.5 * self.width_px as f64;
        let hh = 0.5 * self.height_px as f64;
        [
            hw + (p[0] - self.center_mgu[0]) / self.mgu_per_px,
            hh - (p[1] - self.center_mgu[1]) / self.mgu_per_px,
        ]
    }

    /// Pixel coordinate (`x` right, `y` down) to world `mgu` (`+y` up).
    #[must_use]
    pub fn px_to_world(&self, px: [f64; 2]) -> [f64; 2] {
        let hw = 0.5 * self.width_px as f64;
        let hh = 0.5 * self.height_px as f64;
        [
            self.center_mgu[0] + (px[0] - hw) * self.mgu_per_px,
            self.center_mgu[1] - (px[1] - hh) * self.mgu_per_px,
        ]
    }

    /// Visible world bounding box in `mgu`.
    #[must_use]
    pub fn visible_world_rect(&self) -> [f64; 4] {
        let hw = 0.5 * self.width_px as f64 * self.mgu_per_px;
        let hh = 0.5 * self.height_px as f64 * self.mgu_per_px;
        [
            self.center_mgu[0] - hw,
            self.center_mgu[1] - hh,
            self.center_mgu[0] + hw,
            self.center_mgu[1] + hh,
        ]
    }
}

/// Complete compiled schematic geometry list shared by GPU, CPU, SVG, and PDF backends.
#[derive(Debug, Clone)]
pub struct DisplayList {
    pub bounds_mgu: RectI64,
    pub background: Rgba8,
    pub grid: GridSpec,
    pub capsules: Vec<CapsulePrim>,
    pub circles: Vec<CirclePrim>,
    pub triangles: Vec<TriPrim>,
    pub texts: Vec<TextPrim>,
    pub unknown_symbols: Vec<String>,
}

impl DisplayList {
    /// Validate public IR before projecting to finite GPU or PDF coordinates.
    pub(crate) fn validate(&self) -> SchemResult<()> {
        let point = |p: [f64; 2]| p.iter().all(|v| v.abs() <= i64::MAX as f64);
        let length = |v: f64| (0.0..=i64::MAX as f64).contains(&v);
        if !self
            .triangles
            .iter()
            .all(|t| point(t.a) && point(t.b) && point(t.c))
            || !self
                .capsules
                .iter()
                .all(|c| point(c.p0) && point(c.p1) && length(c.width_mgu))
            || !self
                .circles
                .iter()
                .all(|c| point(c.center) && length(c.radius_mgu) && length(c.stroke_width_mgu))
            || !self
                .texts
                .iter()
                .all(|t| point(t.anchor) && length(pt_to_mgu(t.size_pt)))
            || (self.grid.show
                && (self.grid.minor_step_mgu <= 0
                    || self.grid.major_every <= 0
                    || !length(self.grid.minor_dot_mgu)
                    || !length(self.grid.major_dot_mgu)
                    || !length(self.grid.fade_below_px)))
        {
            return Err(SchemError::InvalidOp(
                "invalid display list geometry".into(),
            ));
        }
        // A single user-defined dashed line can otherwise allocate billions of
        // segments before an output backend even sees its first primitive.
        const MAX_DASHES: usize = 8_000_000;
        let mut dashes = 0usize;
        for c in self.capsules.iter().filter(|c| c.dashed) {
            let len = (c.p1[0] - c.p0[0]).hypot(c.p1[1] - c.p0[1]);
            dashes = dashes.saturating_add((len / (DASH_MGU + GAP_MGU)).ceil() as usize);
            if dashes > MAX_DASHES {
                return Err(SchemError::ResourceLimit {
                    resource: "dash segments",
                    actual: dashes,
                    limit: MAX_DASHES,
                });
            }
        }
        Ok(())
    }

    /// Bound per-dot vector commands independently of raster resolution.
    pub(crate) fn vector_grid(&self, vp: &Viewport) -> SchemResult<Option<ProjectedGrid>> {
        vp.validate()?;
        self.validate()?;
        let Some(grid) = self.grid.project(vp) else {
            return Ok(None);
        };
        const MAX_DOTS: usize = 2_000_000;
        let pad = 2.0 * grid.radii[0].max(grid.radii[1]) + 1.0;
        let count = |size| (((size as f64 + pad) / grid.step).ceil() as usize).saturating_add(1);
        let dots = count(vp.width_px).saturating_mul(count(vp.height_px));
        if dots > MAX_DOTS {
            return Err(SchemError::ResourceLimit {
                resource: "vector grid dots",
                actual: dots,
                limit: MAX_DOTS,
            });
        }
        Ok(Some(grid))
    }

    /// Expand all `texts` into exact stroke capsules for pixel-identical CPU/GPU/PDF rendering.
    #[must_use]
    pub fn expanded_text_capsules(&self) -> Vec<CapsulePrim> {
        let mut out = Vec::new();
        self.append_text_capsules(&mut out);
        out
    }

    fn append_text_capsules(&self, out: &mut Vec<CapsulePrim>) {
        for t in &self.texts {
            for_each_math_stroke(&t.run, t.anchor, t.size_pt, t.h_align, t.v_align, |s| {
                out.push(CapsulePrim {
                    p0: s.p0,
                    p1: s.p1,
                    width_mgu: s.width_mgu,
                    color: t.color,
                    dashed: false,
                    layer: t.layer,
                });
            });
        }
    }

    /// Expand dashed geometric capsules (wires, symbols, borders) without text glyph strokes.
    #[must_use]
    pub fn expanded_geometry_capsules(&self) -> Vec<CapsulePrim> {
        let mut out = Vec::with_capacity(self.capsules.len());
        for c in &self.capsules {
            if c.dashed {
                emit_dashed_capsule(*c, DASH_MGU, GAP_MGU, &mut out);
            } else {
                out.push(*c);
            }
        }
        out
    }

    /// Expand dashed capsules into concrete dash sub-segments so CPU, GPU, and PDF render dashes identically.
    #[must_use]
    pub fn expanded_capsules_with_text(&self) -> Vec<CapsulePrim> {
        let mut out = self.expanded_geometry_capsules();
        self.append_text_capsules(&mut out);
        out
    }
}

fn emit_dashed_capsule(c: CapsulePrim, dash_mgu: f64, gap_mgu: f64, out: &mut Vec<CapsulePrim>) {
    let dx = c.p1[0] - c.p0[0];
    let dy = c.p1[1] - c.p0[1];
    let len = (dx * dx + dy * dy).sqrt();
    if !len.is_finite() || len <= 1.0 {
        out.push(CapsulePrim { dashed: false, ..c });
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let period = dash_mgu + gap_mgu;
    let mut dist = 0.0;
    while dist < len {
        let end = (dist + dash_mgu).min(len);
        out.push(CapsulePrim {
            p0: [c.p0[0] + ux * dist, c.p0[1] + uy * dist],
            p1: [c.p0[0] + ux * end, c.p0[1] + uy * end],
            width_mgu: c.width_mgu,
            color: c.color,
            dashed: false,
            layer: c.layer,
        });
        dist += period;
    }
}

fn pt_to_mgu(pt: f64) -> f64 {
    pt * 1_000.0
}

fn expand_bounds(bounds: &mut Option<RectI64>, p: PointI64) {
    let r = RectI64::from_point(p);
    *bounds = Some(match *bounds {
        Some(cur) => cur.union(r),
        None => r,
    });
}

fn expand_bounds_f64(bounds: &mut Option<RectI64>, p: [f64; 2]) {
    expand_bounds(
        bounds,
        PointI64::new(p[0].round() as i64, p[1].round() as i64),
    );
}

/// Compile a `SchematicDb` into a backend-agnostic [`DisplayList`].
pub fn build_display_list(
    db: &SchematicDb,
    symbols: &SymbolLibrary,
    theme: &ThemePalette,
    opts: &RenderOptions,
) -> SchemResult<DisplayList> {
    let mut capsules = Vec::new();
    let mut circles = Vec::new();
    let mut triangles = Vec::new();
    let mut texts = Vec::new();
    let mut placement = crate::placement::Placement::default();
    let mut device_badges: Vec<DeviceBadgeReq> = Vec::new();
    let mut device_bodies: Vec<RectI64> = Vec::new();
    let mut unknown_symbols = Vec::new();
    let mut bounds: Option<RectI64> = None;

    let crossing_style = opts.crossing_override.unwrap_or(theme.crossing);

    // 1. Collect wires deterministically.
    let mut wires: Vec<_> = db.wires.iter().map(|(_, w)| w.clone()).collect();
    wires.sort();

    // Detect interior orthogonal crossings if `BridgeHop` is enabled.
    let mut horiz_hops: BTreeMap<usize, Vec<i64>> = BTreeMap::new();
    if crossing_style == CrossingStyle::BridgeHop {
        for (i, wi) in wires.iter().enumerate() {
            if wi.p0.y == wi.p1.y {
                let (hx0, hx1) = (wi.p0.x.min(wi.p1.x), wi.p0.x.max(wi.p1.x));
                let hy = wi.p0.y;
                for wj in &wires {
                    if wj.p0.x == wj.p1.x {
                        let vx = wj.p0.x;
                        let (vy0, vy1) = (wj.p0.y.min(wj.p1.y), wj.p0.y.max(wj.p1.y));
                        if vx > hx0 && vx < hx1 && hy > vy0 && hy < vy1 {
                            horiz_hops.entry(i).or_default().push(vx);
                        }
                    }
                }
            }
        }
    }

    for (idx, w) in wires.iter().enumerate() {
        expand_bounds(&mut bounds, w.p0);
        expand_bounds(&mut bounds, w.p1);
        let (color, width_mgu) = if w.bus_width > 1 {
            (theme.ink_bus, pt_to_mgu(theme.bus_pt))
        } else {
            (theme.ink_wire, pt_to_mgu(theme.wire_pt))
        };

        if let Some(xs) = horiz_hops.get_mut(&idx) {
            xs.sort_unstable();
            xs.dedup();
            let hop_r = 2_400.0;
            let y = w.p0.y as f64;
            let mut cur_x = w.p0.x.min(w.p1.x) as f64;
            let end_x = w.p0.x.max(w.p1.x) as f64;
            for &cx_i in xs.iter() {
                let cx = cx_i as f64;
                if cx - hop_r > cur_x {
                    capsules.push(CapsulePrim {
                        p0: [cur_x, y],
                        p1: [cx - hop_r, y],
                        width_mgu,
                        color,
                        dashed: false,
                        layer: LayerGroup::Wires,
                    });
                }
                emit_arc_capsules(
                    [cx, y],
                    hop_r,
                    180.0,
                    -180.0,
                    width_mgu,
                    color,
                    LayerGroup::Wires,
                    &mut capsules,
                );
                cur_x = (cx + hop_r).min(end_x);
            }
            if end_x > cur_x {
                capsules.push(CapsulePrim {
                    p0: [cur_x, y],
                    p1: [end_x, y],
                    width_mgu,
                    color,
                    dashed: false,
                    layer: LayerGroup::Wires,
                });
            }
        } else {
            capsules.push(CapsulePrim {
                p0: [w.p0.x as f64, w.p0.y as f64],
                p1: [w.p1.x as f64, w.p1.y as f64],
                width_mgu,
                color,
                dashed: false,
                layer: LayerGroup::Wires,
            });
        }
    }

    // 2. Junction dots (`3.80 pt` diameter filled circles in `ink_wire`).
    let mut junctions: Vec<_> = db.junctions.iter().map(|(_, j)| j.clone()).collect();
    junctions.sort();
    let j_radius = 0.5 * pt_to_mgu(theme.junction_dot_diameter_pt);
    for j in &junctions {
        expand_bounds(&mut bounds, j.pos);
        circles.push(CirclePrim {
            center: [j.pos.x as f64, j.pos.y as f64],
            radius_mgu: j_radius,
            stroke_width_mgu: 0.0,
            color: theme.ink_wire,
            filled: true,
            layer: LayerGroup::Junctions,
        });
    }

    // 3. Instances & clean-room symbol artwork.
    let mut instances: Vec<_> = db.instances.iter().map(|(_, i)| i.clone()).collect();
    instances.sort_by(|a, b| a.refdes.cmp(&b.refdes));

    for inst in &instances {
        expand_bounds(&mut bounds, inst.origin);
        let is_selected = opts.selected_refdes.iter().any(|r| r == &inst.refdes);
        if let Some(sym) = symbols.resolve_instance(db, inst) {
            if let Some(var) = SymbolLibrary::resolve_variant(&sym, inst.variant.as_deref()) {
                let world_bbox = inst
                    .transform
                    .apply_rect_to_world(var.body_bbox, inst.origin)?;
                expand_bounds(
                    &mut bounds,
                    PointI64::new(world_bbox.min_x, world_bbox.min_y),
                );
                expand_bounds(
                    &mut bounds,
                    PointI64::new(world_bbox.max_x, world_bbox.max_y),
                );

                if is_selected {
                    emit_rect_outline(
                        world_bbox,
                        pt_to_mgu(theme.selection_outline_pt),
                        theme.accent_copper,
                        true,
                        LayerGroup::Annotations,
                        &mut capsules,
                    );
                }

                let art_texts = texts.len();
                for prim in &var.primitives {
                    emit_symbol_primitive(
                        prim,
                        inst,
                        theme,
                        &mut capsules,
                        &mut circles,
                        &mut triangles,
                        &mut texts,
                        &mut bounds,
                    )?;
                }

                // EM-backed badge & status dot for EM devices.
                if inst.em_block.is_some() {
                    // Keep the badge clear of the symbol's own pin-index text
                    // (`P1`/`P2`), whose corner moves with rotation.
                    let avoid: Vec<RectI64> = texts[art_texts..]
                        .iter()
                        .map(crate::placement::text_bounds)
                        .collect();
                    emit_em_badge(
                        world_bbox,
                        inst.transform.is_mirrored(),
                        &avoid,
                        opts.overlays.em_cache_hits.get(&inst.refdes).copied(),
                        theme,
                        &mut capsules,
                        &mut circles,
                        &mut triangles,
                        &mut texts,
                        &mut bounds,
                    );
                }

                // Optional pin dots.
                if opts.show_pin_dots {
                    for (_, pin_world, _) in symbols.instance_pins_world(db, inst)? {
                        circles.push(CirclePrim {
                            center: [pin_world.x as f64, pin_world.y as f64],
                            radius_mgu: 1_200.0,
                            stroke_width_mgu: 500.0,
                            color: theme.accent_copper,
                            filled: false,
                            layer: LayerGroup::Annotations,
                        });
                    }
                }

                // Instance refdes & compact parameter label (always upright, never inverted).
                placement.bodies.push(world_bbox);
                let first = texts.len();
                // Virtual connectivity symbols (`#GND`, `#PWR`, `#LBL`, `#PORT`, ...) are
                // not parts: their glyph already says what they are, so no refdes text.
                let virtual_symbol = sym.refdes_prefix.starts_with('#');
                emit_instance_labels(
                    inst,
                    &sym.params,
                    virtual_symbol,
                    world_bbox,
                    theme,
                    opts,
                    &mut texts,
                )?;
                if inst.label_offset.is_none() && texts.len() > first {
                    placement.devices.push((first..texts.len(), world_bbox));
                }

                // Device OP / Adjoint overlay badges: collected here, placed after every body is
                // known (orientation-aware + de-overlapped), see `place_device_badges`.
                let faces_left = device_faces_left(inst.transform);
                if let Some(op_badge) = opts.overlays.device_ops.get(&inst.refdes) {
                    device_badges.push(DeviceBadgeReq {
                        text: op_badge.summary.clone(),
                        accent: if op_badge.warning {
                            theme.status_warn
                        } else {
                            theme.accent_teal
                        },
                        body: world_bbox,
                        faces_left,
                        adjoint: false,
                    });
                }
                if let Some(adj_text) = opts.overlays.adjoint_badges.get(&inst.refdes) {
                    device_badges.push(DeviceBadgeReq {
                        text: adj_text.clone(),
                        accent: theme.accent_copper,
                        body: world_bbox,
                        faces_left,
                        adjoint: true,
                    });
                }
                device_bodies.push(world_bbox);
            }
        } else {
            // Never silently drop unknown symbols: record diagnostic + draw explicit error box.
            if !unknown_symbols.contains(&inst.symbol) {
                unknown_symbols.push(inst.symbol.clone());
            }
            let r = RectI64::from_point(inst.origin).expanded(GRID_STEP_MGU)?;
            expand_bounds(&mut bounds, PointI64::new(r.min_x, r.min_y));
            expand_bounds(&mut bounds, PointI64::new(r.max_x, r.max_y));
            emit_rect_outline(
                r,
                pt_to_mgu(theme.device_body_pt),
                theme.status_error,
                true,
                LayerGroup::Symbols,
                &mut capsules,
            );
            texts.push(TextPrim {
                anchor: [inst.origin.x as f64, inst.origin.y as f64],
                run: MathTextRun::plain(&inst.refdes),
                size_pt: theme.refdes_pt,
                color: theme.status_error,
                h_align: TextAlign::Center,
                v_align: TextVAlign::Middle,
                layer: LayerGroup::Labels,
            });
        }
    }

    // 3b. Device OP / Adjoint badges, placed together so no two ever collide.
    for (req, [bx, by]) in place_device_badges(&device_badges, &device_bodies, theme.badge_pt) {
        emit_pill_badge(
            [bx, by],
            &req.text,
            theme.badge_pt,
            req.accent,
            theme.canvas_paper,
            &mut capsules,
            &mut triangles,
            &mut texts,
            &mut bounds,
        );
    }

    // 4. Net labels (including Razavi supply bars & ground symbols).
    let mut labels: Vec<_> = db.labels.iter().map(|(_, l)| l.clone()).collect();
    labels.sort();
    for label in &labels {
        expand_bounds(&mut bounds, label.pos);
        let x = label.pos.x as f64;
        let y = label.pos.y as f64;
        match label.kind {
            LabelKind::Supply => {
                // Razavi short horizontal bar 1.2G wide, 0.6G above anchor.
                let bar_y = y + 6_000.0;
                capsules.push(CapsulePrim {
                    p0: [x, y],
                    p1: [x, bar_y],
                    width_mgu: pt_to_mgu(theme.device_body_pt),
                    color: theme.ink_device,
                    dashed: false,
                    layer: LayerGroup::Symbols,
                });
                capsules.push(CapsulePrim {
                    p0: [x - 6_000.0, bar_y],
                    p1: [x + 6_000.0, bar_y],
                    width_mgu: pt_to_mgu(theme.channel_heavy_pt),
                    color: theme.ink_device,
                    dashed: false,
                    layer: LayerGroup::Symbols,
                });
                let text_y = bar_y + 2_600.0;
                expand_bounds_f64(&mut bounds, [x - 6_000.0, text_y + 8_000.0]);
                expand_bounds_f64(&mut bounds, [x + 6_000.0, y]);
                texts.push(TextPrim {
                    anchor: [x, text_y],
                    run: MathTextRun::parse_identifier(&label.name, theme.italic_refdes_letter),
                    size_pt: theme.net_label_pt,
                    color: theme.ink_text_primary,
                    h_align: TextAlign::Center,
                    v_align: TextVAlign::Baseline,
                    layer: LayerGroup::Labels,
                });
            }
            LabelKind::Ground => {
                // Classic understated three tapering horizontal ground bars.
                let stem_end = y - 6_000.0;
                let w = pt_to_mgu(theme.device_body_pt);
                capsules.push(CapsulePrim {
                    p0: [x, y],
                    p1: [x, stem_end],
                    width_mgu: w,
                    color: theme.ink_device,
                    dashed: false,
                    layer: LayerGroup::Symbols,
                });
                capsules.push(CapsulePrim {
                    p0: [x - 6_000.0, stem_end],
                    p1: [x + 6_000.0, stem_end],
                    width_mgu: w,
                    color: theme.ink_device,
                    dashed: false,
                    layer: LayerGroup::Symbols,
                });
                capsules.push(CapsulePrim {
                    p0: [x - 3_800.0, stem_end - 2_800.0],
                    p1: [x + 3_800.0, stem_end - 2_800.0],
                    width_mgu: w,
                    color: theme.ink_device,
                    dashed: false,
                    layer: LayerGroup::Symbols,
                });
                capsules.push(CapsulePrim {
                    p0: [x - 1_600.0, stem_end - 5_600.0],
                    p1: [x + 1_600.0, stem_end - 5_600.0],
                    width_mgu: w,
                    color: theme.ink_device,
                    dashed: false,
                    layer: LayerGroup::Symbols,
                });
                expand_bounds_f64(&mut bounds, [x - 6_000.0, stem_end - 7_000.0]);
                expand_bounds_f64(&mut bounds, [x + 6_000.0, y]);
            }
            LabelKind::Local | LabelKind::Global | LabelKind::Bus => {
                let text_y = y + 2_200.0;
                let run = MathTextRun::parse_identifier(&label.name, theme.italic_refdes_letter);
                placement.terminals.push(texts.len());
                texts.push(TextPrim {
                    anchor: [x + 1_600.0, text_y],
                    run,
                    size_pt: theme.net_label_pt,
                    color: if label.kind == LabelKind::Bus {
                        theme.ink_bus
                    } else {
                        theme.ink_text_primary
                    },
                    h_align: TextAlign::Left,
                    v_align: TextVAlign::Baseline,
                    layer: LayerGroup::Labels,
                });
                // Optional live node voltage pill overlay.
                if let Some(volt_str) = opts.overlays.node_voltages.get(&label.name) {
                    emit_pill_badge(
                        [x + 1_600.0, y - 7_500.0],
                        volt_str,
                        theme.badge_pt,
                        theme.accent_teal,
                        theme.canvas_paper,
                        &mut capsules,
                        &mut triangles,
                        &mut texts,
                        &mut bounds,
                    );
                }
            }
        }
    }

    // 5. Hierarchical sheet ports (clean terminal circles + direction chevrons + math labels).
    let mut ports: Vec<_> = db.ports.iter().map(|(_, p)| p.clone()).collect();
    ports.sort();
    for port in &ports {
        expand_bounds(&mut bounds, port.pos);
        let x = port.pos.x as f64;
        let y = port.pos.y as f64;
        let port_r = 2_400.0;
        circles.push(CirclePrim {
            center: [x, y],
            radius_mgu: port_r,
            stroke_width_mgu: pt_to_mgu(theme.device_body_pt),
            color: theme.ink_device,
            filled: false,
            layer: LayerGroup::Symbols,
        });
        let (h_align, dx) = match port.direction {
            PinDirection::Input => (TextAlign::Right, -4_800.0),
            PinDirection::Output => (TextAlign::Left, 4_800.0),
            _ => (TextAlign::Center, 0.0),
        };
        let dy = match port.direction {
            PinDirection::Input | PinDirection::Output => 0.0,
            _ => 5_500.0,
        };
        let run = MathTextRun::parse_identifier(&port.name, theme.italic_refdes_letter);
        placement.terminals.push(texts.len());
        texts.push(TextPrim {
            anchor: [x + dx, y + dy],
            run,
            size_pt: theme.net_label_pt,
            color: theme.ink_text_primary,
            h_align,
            v_align: TextVAlign::Middle,
            layer: LayerGroup::Labels,
        });
        if let Some(volt_str) = opts.overlays.node_voltages.get(&port.name) {
            emit_pill_badge(
                [x + dx, y - 8_000.0],
                volt_str,
                theme.badge_pt,
                theme.accent_teal,
                theme.canvas_paper,
                &mut capsules,
                &mut triangles,
                &mut texts,
                &mut bounds,
            );
        }
    }

    // 6. Freeform annotations.
    let mut annotations: Vec<_> = db.annotations.iter().map(|(_, a)| a.clone()).collect();
    annotations.sort();
    for ann in &annotations {
        expand_bounds(&mut bounds, ann.pos);
        let size_pt = if ann.style.eq_ignore_ascii_case("title") {
            placement.captions.push((texts.len(), 1));
            theme.title_pt
        } else {
            if ann.style.eq_ignore_ascii_case("note") {
                placement.captions.push((texts.len(), -1));
            }
            theme.param_pt
        };
        texts.push(TextPrim {
            anchor: [ann.pos.x as f64, ann.pos.y as f64],
            run: MathTextRun::plain(&ann.text),
            size_pt,
            color: theme.ink_text_primary,
            h_align: TextAlign::Left,
            v_align: TextVAlign::Baseline,
            layer: LayerGroup::Annotations,
        });
    }

    // 7. ERC error/warning overlay badges.
    for marker in &opts.overlays.erc_markers {
        let color = if marker.is_error && marker.code.starts_with("LVS_") {
            Rgba8::rgb(0xB4, 0x23, 0x18)
        } else if marker.is_error {
            theme.status_error
        } else {
            theme.status_warn
        };
        let x = marker.pos.x as f64;
        let y = marker.pos.y as f64;
        circles.push(CirclePrim {
            center: [x, y],
            radius_mgu: 3_600.0,
            stroke_width_mgu: 1_200.0,
            color,
            filled: false,
            layer: LayerGroup::Annotations,
        });
        emit_pill_badge(
            [x + 4_500.0, y + 4_500.0],
            &marker.code,
            theme.badge_pt,
            color,
            theme.canvas_paper,
            &mut capsules,
            &mut triangles,
            &mut texts,
            &mut bounds,
        );
    }

    if let Some(text_bounds) = placement.apply(&mut texts, &capsules, &circles) {
        bounds = Some(bounds.map_or(text_bounds, |b| b.union(text_bounds)));
    }
    let bounds_mgu = bounds.unwrap_or(RectI64 {
        min_x: -4 * GRID_STEP_MGU,
        min_y: -4 * GRID_STEP_MGU,
        max_x: 4 * GRID_STEP_MGU,
        max_y: 4 * GRID_STEP_MGU,
    });

    let background = if opts.pub_white_bg {
        Rgba8::rgb(255, 255, 255)
    } else {
        theme.canvas_paper
    };

    let grid = GridSpec {
        show: opts.show_grid.unwrap_or(theme.grid_show),
        minor_step_mgu: theme.grid_minor_step_mgu,
        major_every: theme.grid_major_every,
        minor_color: theme.grid_minor,
        major_color: theme.grid_major,
        minor_dot_mgu: pt_to_mgu(theme.grid_minor_dot_pt),
        major_dot_mgu: pt_to_mgu(theme.grid_major_dot_pt),
        fade_below_px: theme.grid_fade_below_px,
    };

    let list = DisplayList {
        bounds_mgu,
        background,
        grid,
        capsules,
        circles,
        triangles,
        texts,
        unknown_symbols,
    };
    list.validate()?;
    Ok(list)
}

fn transform_point_f64(t: TransformD4, origin: PointI64, p: PointI64) -> SchemResult<[f64; 2]> {
    let w = t.apply_to_world(p, origin)?;
    Ok([w.x as f64, w.y as f64])
}

#[allow(clippy::too_many_arguments)]
fn emit_symbol_primitive(
    prim: &SymbolPrimitive,
    inst: &InstanceRec,
    theme: &ThemePalette,
    capsules: &mut Vec<CapsulePrim>,
    circles: &mut Vec<CirclePrim>,
    triangles: &mut Vec<TriPrim>,
    texts: &mut Vec<TextPrim>,
    bounds: &mut Option<RectI64>,
) -> SchemResult<()> {
    match prim {
        SymbolPrimitive::Line {
            p0,
            p1,
            role,
            dashed,
        } => {
            let s = theme.stroke_for(*role, *dashed);
            let a = transform_point_f64(inst.transform, inst.origin, *p0)?;
            let b = transform_point_f64(inst.transform, inst.origin, *p1)?;
            expand_bounds_f64(bounds, a);
            expand_bounds_f64(bounds, b);
            capsules.push(CapsulePrim {
                p0: a,
                p1: b,
                width_mgu: pt_to_mgu(s.width_pt),
                color: s.color,
                dashed: s.dashed,
                layer: LayerGroup::Symbols,
            });
        }
        SymbolPrimitive::Polyline {
            points,
            closed,
            filled,
            role,
            dashed,
        } => {
            let s = theme.stroke_for(*role, *dashed);
            let mut world_pts = Vec::with_capacity(points.len());
            for p in points {
                let w = transform_point_f64(inst.transform, inst.origin, *p)?;
                expand_bounds_f64(bounds, w);
                world_pts.push(w);
            }
            if *filled && world_pts.len() >= 3 {
                // Fan triangulation (convex arrowheads, triangles, diamonds, polygons in clean-room symbols).
                let v0 = world_pts[0];
                for i in 1..(world_pts.len() - 1) {
                    triangles.push(TriPrim {
                        a: v0,
                        b: world_pts[i],
                        c: world_pts[i + 1],
                        color: s.color,
                        layer: LayerGroup::Symbols,
                    });
                }
            }
            let width_mgu = pt_to_mgu(s.width_pt);
            for w in world_pts.windows(2) {
                capsules.push(CapsulePrim {
                    p0: w[0],
                    p1: w[1],
                    width_mgu,
                    color: s.color,
                    dashed: s.dashed,
                    layer: LayerGroup::Symbols,
                });
            }
            if *closed && world_pts.len() >= 3 {
                capsules.push(CapsulePrim {
                    p0: *world_pts.last().unwrap(),
                    p1: world_pts[0],
                    width_mgu,
                    color: s.color,
                    dashed: s.dashed,
                    layer: LayerGroup::Symbols,
                });
            }
        }
        SymbolPrimitive::Circle {
            center,
            radius_mgu,
            filled,
            role,
        } => {
            let s = theme.stroke_for(*role, false);
            let c = transform_point_f64(inst.transform, inst.origin, *center)?;
            let r = (*radius_mgu).max(0) as f64;
            expand_bounds_f64(bounds, [c[0] - r, c[1] - r]);
            expand_bounds_f64(bounds, [c[0] + r, c[1] + r]);
            circles.push(CirclePrim {
                center: c,
                radius_mgu: r,
                stroke_width_mgu: if *filled { 0.0 } else { pt_to_mgu(s.width_pt) },
                color: s.color,
                filled: *filled,
                layer: LayerGroup::Symbols,
            });
        }
        SymbolPrimitive::Arc {
            center,
            radius_mgu,
            start_deg,
            sweep_deg,
            role,
        } => {
            let s = theme.stroke_for(*role, false);
            let r = (*radius_mgu).max(0) as f64;
            let width_mgu = pt_to_mgu(s.width_pt);
            let steps = ((sweep_deg.abs() / 12.0).ceil() as usize).clamp(4, 36);
            let mut prev: Option<[f64; 2]> = None;
            for i in 0..=steps {
                let frac = i as f64 / steps as f64;
                let ang = (start_deg + sweep_deg * frac).to_radians();
                let lx = center.x as f64 + r * ang.cos();
                let ly = center.y as f64 + r * ang.sin();
                let m = inst.transform.matrix();
                let wx = inst.origin.x as f64 + (m[0][0] as f64 * lx + m[0][1] as f64 * ly);
                let wy = inst.origin.y as f64 + (m[1][0] as f64 * lx + m[1][1] as f64 * ly);
                let cur = [wx, wy];
                expand_bounds_f64(bounds, cur);
                if let Some(p0) = prev {
                    capsules.push(CapsulePrim {
                        p0,
                        p1: cur,
                        width_mgu,
                        color: s.color,
                        dashed: s.dashed,
                        layer: LayerGroup::Symbols,
                    });
                }
                prev = Some(cur);
            }
        }
        SymbolPrimitive::Rect {
            rect,
            filled,
            role,
            dashed,
        } => {
            let s = theme.stroke_for(*role, *dashed);
            let world = inst.transform.apply_rect_to_world(*rect, inst.origin)?;
            expand_bounds(bounds, PointI64::new(world.min_x, world.min_y));
            expand_bounds(bounds, PointI64::new(world.max_x, world.max_y));
            if *filled {
                let a = [world.min_x as f64, world.min_y as f64];
                let b = [world.max_x as f64, world.min_y as f64];
                let c = [world.max_x as f64, world.max_y as f64];
                let d = [world.min_x as f64, world.max_y as f64];
                triangles.push(TriPrim {
                    a,
                    b,
                    c,
                    color: s.color,
                    layer: LayerGroup::Symbols,
                });
                triangles.push(TriPrim {
                    a,
                    b: c,
                    c: d,
                    color: s.color,
                    layer: LayerGroup::Symbols,
                });
            }
            emit_rect_outline(
                world,
                pt_to_mgu(s.width_pt),
                s.color,
                s.dashed,
                LayerGroup::Symbols,
                capsules,
            );
        }
        SymbolPrimitive::Text {
            pos,
            text,
            size_pt,
            role,
        } => {
            // Upright text invariant: transform the anchor position, NEVER invert/rotate the glyph baseline!
            let s = theme.stroke_for(*role, false);
            let anchor = transform_point_f64(inst.transform, inst.origin, *pos)?;
            expand_bounds_f64(bounds, anchor);
            texts.push(TextPrim {
                anchor,
                run: MathTextRun::plain(text),
                size_pt: *size_pt,
                color: s.color,
                h_align: TextAlign::Center,
                v_align: TextVAlign::Middle,
                layer: LayerGroup::Symbols,
            });
        }
    }
    Ok(())
}

fn emit_rect_outline(
    rect: RectI64,
    width_mgu: f64,
    color: Rgba8,
    dashed: bool,
    layer: LayerGroup,
    capsules: &mut Vec<CapsulePrim>,
) {
    let p00 = [rect.min_x as f64, rect.min_y as f64];
    let p10 = [rect.max_x as f64, rect.min_y as f64];
    let p11 = [rect.max_x as f64, rect.max_y as f64];
    let p01 = [rect.min_x as f64, rect.max_y as f64];
    for (a, b) in [(p00, p10), (p10, p11), (p11, p01), (p01, p00)] {
        capsules.push(CapsulePrim {
            p0: a,
            p1: b,
            width_mgu,
            color,
            dashed,
            layer,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_arc_capsules(
    center: [f64; 2],
    radius: f64,
    start_deg: f64,
    sweep_deg: f64,
    width_mgu: f64,
    color: Rgba8,
    layer: LayerGroup,
    capsules: &mut Vec<CapsulePrim>,
) {
    let steps = 12usize;
    let mut prev: Option<[f64; 2]> = None;
    for i in 0..=steps {
        let ang = (start_deg + sweep_deg * (i as f64 / steps as f64)).to_radians();
        let cur = [
            center[0] + radius * ang.cos(),
            center[1] + radius * ang.sin(),
        ];
        if let Some(p0) = prev {
            capsules.push(CapsulePrim {
                p0,
                p1: cur,
                width_mgu,
                color,
                dashed: false,
                layer,
            });
        }
        prev = Some(cur);
    }
}

/// One OP / Adjoint device badge awaiting placement.
#[derive(Debug, Clone)]
struct DeviceBadgeReq {
    text: String,
    accent: Rgba8,
    body: RectI64,
    /// The symbol's local `+x` points left in the world (`MY`, `R180`, ...): its badge goes on
    /// the left, away from a mirrored partner such as `M3` facing `M4`.
    faces_left: bool,
    adjoint: bool,
}

/// Padding (`mgu`) kept between any two device badges (≈ 2-4 px at working zoom).
pub const DEVICE_BADGE_PAD_MGU: f64 = 1_500.0;
/// Gap (`mgu`) between a device body and its badge.
const DEVICE_BADGE_GAP_MGU: f64 = 3_500.0;

/// `true` when `transform` maps the symbol's local `+x` axis to world `-x` (or, for quarter
/// turns, when it mirrors), i.e. the device body faces left.
fn device_faces_left(transform: TransformD4) -> bool {
    let m = transform.matrix();
    m[0][0] < 0 || (m[0][0] == 0 && transform.is_mirrored())
}

/// Pill rectangle `[x0, y0, x1, y1]` of a badge anchored at `[x0, center_y]`.
fn pill_rect(anchor: [f64; 2], text: &str, size_pt: f64) -> [f64; 4] {
    let tw = measure_math_run_mgu(&MathTextRun::plain(text), size_pt);
    let half_h = size_pt * 720.0;
    [
        anchor[0],
        anchor[1] - half_h,
        anchor[0] + tw + 2.0 * 2_400.0,
        anchor[1] + half_h,
    ]
}

fn rects_overlap(a: [f64; 4], b: [f64; 4], pad: f64) -> bool {
    a[0] < b[2] + pad && b[0] < a[2] + pad && a[1] < b[3] + pad && b[1] < a[3] + pad
}

/// Orientation-aware placement of OP / Adjoint device badges followed by a deterministic
/// greedy de-overlap: badges are visited in refdes order (OP before Adjoint) and each takes the
/// nearest free offset (outward first, then vertical) that keeps [`DEVICE_BADGE_PAD_MGU`] from
/// every badge placed before it and, when possible, from every device body. Returns the pill
/// anchors (left edge, vertical middle).
fn place_device_badges<'a>(
    reqs: &'a [DeviceBadgeReq],
    bodies: &[RectI64],
    size_pt: f64,
) -> Vec<(&'a DeviceBadgeReq, [f64; 2])> {
    const STEP: f64 = 1_000.0;
    let body_rects: Vec<[f64; 4]> = bodies
        .iter()
        .map(|b| {
            [
                b.min_x as f64,
                b.min_y as f64,
                b.max_x as f64,
                b.max_y as f64,
            ]
        })
        .collect();
    let mut placed: Vec<[f64; 4]> = Vec::with_capacity(reqs.len());
    let mut out = Vec::with_capacity(reqs.len());
    for req in reqs {
        let base = pill_rect([0.0, 0.0], &req.text, size_pt);
        let width = base[2] - base[0];
        let half_h = 0.5 * (base[3] - base[1]);
        let cy = if req.adjoint {
            req.body.max_y as f64 + 4_500.0
        } else {
            req.body.min_y as f64 - 2_000.0
        };
        let x0 = if req.faces_left {
            req.body.min_x as f64 - DEVICE_BADGE_GAP_MGU - width
        } else {
            req.body.max_x as f64 + DEVICE_BADGE_GAP_MGU
        };
        let side = if req.faces_left { -1.0 } else { 1.0 };
        let rect_at =
            |dx: f64, dy: f64| [x0 + dx, cy + dy - half_h, x0 + dx + width, cy + dy + half_h];
        let free = |r: [f64; 4], avoid_bodies: bool| {
            !placed
                .iter()
                .any(|p| rects_overlap(r, *p, DEVICE_BADGE_PAD_MGU))
                && (!avoid_bodies || !body_rects.iter().any(|b| rects_overlap(r, *b, 0.0)))
        };
        let search = |avoid_bodies: bool| -> Option<(f64, f64)> {
            for d in 0..=60_i32 {
                for x in 0..=d.min(24) {
                    let dx = f64::from(x) * side * STEP;
                    let dy = f64::from(d - x) * STEP;
                    for (cx, cy) in [(dx, dy), (dx, -dy)] {
                        if free(rect_at(cx, cy), avoid_bodies) {
                            return Some((cx, cy));
                        }
                    }
                }
            }
            None
        };
        let (dx, dy) = search(true).or_else(|| search(false)).unwrap_or_else(|| {
            // Dense fallback: stack below every badge placed so far (always free).
            let floor = placed.iter().map(|p| p[1]).fold(cy - half_h, f64::min);
            (0.0, floor - DEVICE_BADGE_PAD_MGU - half_h - cy - STEP)
        });
        let r = rect_at(dx, dy);
        placed.push(r);
        out.push((req, [r[0], cy + dy]));
    }
    out
}

/// Pick the EM badge anchor (left edge, vertical middle of the pill). The status dot
/// sits `2_400` MGU left of the anchor. Vertical bodies take the side opposite the
/// refdes, horizontal ones go below or above, and every candidate must miss `avoid`.
fn em_badge_anchor(
    world_bbox: RectI64,
    mirrored: bool,
    avoid: &[RectI64],
    theme: &ThemePalette,
) -> [f64; 2] {
    const GAP: f64 = 2_500.0;
    const DOT: f64 = 3_800.0;
    let width = measure_math_run_mgu(&MathTextRun::plain("EM"), theme.badge_pt) + 2.0 * 2_400.0;
    let half_h = theme.badge_pt * 720.0;
    let (min_x, max_x) = (world_bbox.min_x as f64, world_bbox.max_x as f64);
    let (min_y, max_y) = (world_bbox.min_y as f64, world_bbox.max_y as f64);
    let (cx, cy) = ((min_x + max_x) * 0.5, (min_y + max_y) * 0.5);
    let left = [min_x - GAP - width, cy];
    let right = [max_x + GAP + DOT, cy];
    let below = [cx - width * 0.5, min_y - GAP - half_h];
    let above = [cx - width * 0.5, max_y + GAP + half_h];
    let corner = [max_x + GAP, max_y - 2_000.0];
    let candidates = if world_bbox.height_u128() >= world_bbox.width_u128() {
        if mirrored {
            [right, left, corner, below]
        } else {
            [left, right, corner, below]
        }
    } else {
        [below, above, corner, right]
    };
    let rect = |a: [f64; 2]| RectI64 {
        min_x: (a[0] - DOT) as i64,
        max_x: (a[0] + width) as i64,
        min_y: (a[1] - half_h) as i64,
        max_y: (a[1] + half_h) as i64,
    };
    candidates
        .into_iter()
        .find(|&a| {
            let r = rect(a);
            !avoid.iter().any(|t| t.intersects(r))
        })
        .unwrap_or(corner)
}

#[allow(clippy::too_many_arguments)]
fn emit_em_badge(
    world_bbox: RectI64,
    mirrored: bool,
    avoid: &[RectI64],
    cache_hit: Option<bool>,
    theme: &ThemePalette,
    capsules: &mut Vec<CapsulePrim>,
    circles: &mut Vec<CirclePrim>,
    triangles: &mut Vec<TriPrim>,
    texts: &mut Vec<TextPrim>,
    bounds: &mut Option<RectI64>,
) {
    let [bx, by] = em_badge_anchor(world_bbox, mirrored, avoid, theme);
    emit_pill_badge(
        [bx, by],
        "EM",
        theme.badge_pt,
        theme.accent_em_indigo,
        theme.canvas_paper,
        capsules,
        triangles,
        texts,
        bounds,
    );
    let dot_color = match cache_hit {
        Some(true) => theme.accent_teal,
        Some(false) => theme.status_warn,
        None => theme.accent_em_indigo,
    };
    circles.push(CirclePrim {
        center: [bx - 2_400.0, by],
        radius_mgu: 1_400.0,
        stroke_width_mgu: 0.0,
        color: dot_color,
        filled: true,
        layer: LayerGroup::Annotations,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_pill_badge(
    anchor: [f64; 2],
    text: &str,
    size_pt: f64,
    accent: Rgba8,
    bg_fill: Rgba8,
    capsules: &mut Vec<CapsulePrim>,
    triangles: &mut Vec<TriPrim>,
    texts: &mut Vec<TextPrim>,
    bounds: &mut Option<RectI64>,
) {
    let run = MathTextRun::plain(text);
    let tw = measure_math_run_mgu(&run, size_pt);
    let pad_x = 2_400.0;
    let half_h = size_pt * 720.0;
    let x0 = anchor[0];
    let x1 = anchor[0] + tw + 2.0 * pad_x;
    let y0 = anchor[1] - half_h;
    let y1 = anchor[1] + half_h;
    expand_bounds_f64(bounds, [x0, y0]);
    expand_bounds_f64(bounds, [x1, y1]);

    let a = [x0, y0];
    let b = [x1, y0];
    let c = [x1, y1];
    let d = [x0, y1];
    triangles.push(TriPrim {
        a,
        b,
        c,
        color: bg_fill,
        layer: LayerGroup::Annotations,
    });
    triangles.push(TriPrim {
        a,
        b: c,
        c: d,
        color: bg_fill,
        layer: LayerGroup::Annotations,
    });
    let border_w = 800.0;
    for (p0, p1) in [(a, b), (b, c), (c, d), (d, a)] {
        capsules.push(CapsulePrim {
            p0,
            p1,
            width_mgu: border_w,
            color: accent,
            dashed: false,
            layer: LayerGroup::Annotations,
        });
    }
    texts.push(TextPrim {
        anchor: [x0 + pad_x, anchor[1]],
        run,
        size_pt,
        color: accent,
        h_align: TextAlign::Left,
        v_align: TextVAlign::Middle,
        layer: LayerGroup::Annotations,
    });
}

fn emit_instance_labels(
    inst: &InstanceRec,
    param_schemas: &[rustschem_core::ParamSchema],
    virtual_symbol: bool,
    world_bbox: RectI64,
    theme: &ThemePalette,
    opts: &RenderOptions,
    texts: &mut Vec<TextPrim>,
) -> SchemResult<()> {
    let (anchor, h_align) = if let Some(off) = inst.label_offset {
        let pos = inst.origin.checked_add(off)?;
        ([pos.x as f64, pos.y as f64], TextAlign::Left)
    } else if inst.transform.is_mirrored() {
        (
            [
                world_bbox.min_x as f64 - 2_800.0,
                inst.origin.y as f64 + 3_000.0,
            ],
            TextAlign::Right,
        )
    } else {
        (
            [
                world_bbox.max_x as f64 + 2_800.0,
                inst.origin.y as f64 + 3_000.0,
            ],
            TextAlign::Left,
        )
    };

    if virtual_symbol {
        return Ok(());
    }
    let ref_run = MathTextRun::parse_identifier(&inst.refdes, theme.italic_refdes_letter);
    texts.push(TextPrim {
        anchor,
        run: ref_run,
        size_pt: theme.refdes_pt,
        color: theme.ink_text_primary,
        h_align,
        v_align: TextVAlign::Baseline,
        layer: LayerGroup::Labels,
    });

    if !opts.show_params {
        return Ok(());
    }

    // Format concise Razavi parameter line (`W/L = 10/0.13`, `10 kΩ`, `100 fF`, etc.).
    let param_line = format_instance_param_line(inst, param_schemas);
    if !param_line.is_empty() {
        let py = anchor[1] - pt_to_mgu(theme.param_pt + 0.4 * theme.refdes_pt + 1.0);
        let prun = MathTextRun::plain(&param_line);
        texts.push(TextPrim {
            anchor: [anchor[0], py],
            run: prun,
            size_pt: theme.param_pt,
            color: theme.ink_text_param,
            h_align,
            v_align: TextVAlign::Baseline,
            layer: LayerGroup::Labels,
        });
    }
    Ok(())
}

fn format_instance_param_line(
    inst: &InstanceRec,
    schemas: &[rustschem_core::ParamSchema],
) -> String {
    if let (Some(w), Some(l)) = (inst.params.get("w"), inst.params.get("l")) {
        let mut s = format!("{w}/{l}");
        if let Some(m) = inst.params.get("m").or_else(|| inst.params.get("ng")) {
            if m != "1" {
                s.push_str(&format!(" x{m}"));
            }
        }
        return s;
    }
    for key in ["r", "c", "l", "dc", "z0", "val"] {
        if let Some(v) = inst.params.get(key) {
            let unit = schemas
                .iter()
                .find(|s| s.key == key)
                .and_then(|s| s.unit.as_deref())
                .or(match key {
                    "r" | "z0" => Some("Ω"),
                    "c" => Some("F"),
                    "l" => Some("H"),
                    _ => None,
                });
            return format_si_display(v, unit);
        }
    }
    String::new()
}
