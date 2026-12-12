// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Collision-free 8-quadrant schematic label placement avoiding wires, device bodies, and sibling labels.

use rustschem_core::{
    InstanceRec, PointI64 as Point, RectI64, SUBGRID_MGU as U, SchemError, SchemResult, SchematicDb,
};
use rustschem_symbols::SymbolLibrary;

// The renderer interprets label_offset as the left edge of an upright
// refdes baseline, relative to the origin, even for reflected symbols.
fn text_envelope(inst: &InstanceRec) -> (i64, i64) {
    let len = |s: &str| s.chars().count() as i64;
    let params = if let (Some(w), Some(l)) = (inst.params.get("w"), inst.params.get("l")) {
        let factor = inst.params.get("m").or_else(|| inst.params.get("ng"));
        len(w) + len(l) + 1 + factor.filter(|s| *s != "1").map_or(0, |s| len(s) + 2)
    } else {
        ["r", "c", "l", "dc", "z0", "val"]
            .iter()
            .find_map(|k| inst.params.get(*k))
            .map_or(0, |value| len(value) + 4)
    };
    let width = (len(&inst.refdes) * 7 * U).max(params * 6 * U) + 2 * U;
    let below = if params > 0 { 14 * U } else { 3 * U };
    (width, below)
}

/// Approximate extent of a placed refdes/parameter block, if the instance
/// carries an explicit label offset.
pub(crate) fn label_area(inst: &InstanceRec) -> Option<RectI64> {
    let anchor = inst.origin.checked_add(inst.label_offset?).ok()?;
    let (width, below) = text_envelope(inst);
    Some(RectI64::from_corners(
        anchor.checked_sub(Point::new(U, below)).ok()?,
        anchor.checked_add(Point::new(width, 9 * U)).ok()?,
    ))
}

fn choose(inst: &InstanceRec, b: RectI64, obstacles: &[RectI64]) -> SchemResult<(Point, RectI64)> {
    let (width, below) = text_envelope(inst);
    let above = 9 * U;
    let side = if inst.transform.is_mirrored() { -1 } else { 1 };
    let directions = [
        (side, 0),
        (-side, 0),
        (side, 1),
        (side, -1),
        (-side, 1),
        (-side, -1),
        (0, 1),
        (0, -1),
    ];
    let center = b.center();
    let candidate = |x: i64, y: i64| -> SchemResult<(Point, RectI64)> {
        let anchor = Point::new(x, y);
        let area = RectI64::from_corners(
            anchor.checked_sub(Point::new(U, below))?,
            anchor.checked_add(Point::new(width, above))?,
        );
        Ok((anchor.checked_sub(inst.origin)?, area))
    };
    // Minimize (overlaps, displacement, preference rank). Searching in
    // score order lets the first collision-free candidate terminate early.
    for step in 0..=30 {
        let gap = (step + 4) * U;
        for (sx, sy) in directions {
            let x = match sx {
                -1 => b.min_x.saturating_sub(gap + width),
                1 => b.max_x.saturating_add(gap),
                _ => center.x.saturating_sub(width / 2),
            };
            let y = match sy {
                -1 => b.min_y.saturating_sub(gap + above),
                1 => b.max_y.saturating_add(gap + below),
                _ => center.y.saturating_add((below - above) / 2),
            };
            let (offset, area) = candidate(x, y)?;
            if !obstacles.iter().any(|o| area.intersects(*o)) {
                return Ok((offset, area));
            }
        }
    }
    // A dense cluster may occupy every nearby quadrant. Jump past the
    // last obstacle intersecting this text row instead of accepting overlap.
    let y = center.y;
    let edge = obstacles
        .iter()
        .filter(|o| o.max_y >= y.saturating_sub(below) && o.min_y <= y.saturating_add(above))
        .map(|o| o.max_x)
        .max()
        .unwrap_or(b.max_x);
    candidate(edge.saturating_add(4 * U), y)
}

/// Place upright refdes and parameter blocks in deterministic reference order.
pub fn place_labels_collision_free(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
) -> SchemResult<usize> {
    let mut devices = Vec::new();
    let mut obstacles = Vec::new();
    for (id, inst) in db.instances.iter() {
        let body =
            symbols
                .instance_body_bbox_world(db, inst)?
                .ok_or_else(|| SchemError::NotFound {
                    kind: "symbol",
                    name: inst.symbol.clone(),
                })?;
        obstacles.push(body.expanded(U)?);
        if inst.em_block.is_some() {
            // The renderer anchors the EM pill and status dot below a
            // horizontal coil, or opposite the refdes on a vertical coil.
            let c = body.center();
            let badge = if body.width_u128() > body.height_u128() {
                Point::new(c.x, body.min_y - 7 * U)
            } else if inst.transform.is_mirrored() {
                Point::new(body.max_x + 12 * U, c.y)
            } else {
                Point::new(body.min_x - 12 * U, c.y)
            };
            let pad = Point::new(13 * U, 7 * U);
            obstacles.push(RectI64::from_corners(
                badge.checked_sub(pad)?,
                badge.checked_add(pad)?,
            ));
        }
        devices.push((id, inst, body));
    }
    for (_, w) in db.wires.iter() {
        obstacles.push(RectI64::from_corners(w.p0, w.p1).expanded(2 * U)?);
    }
    for (pos, name) in db
        .labels
        .iter()
        .map(|(_, l)| (l.pos, &l.name))
        .chain(db.ports.iter().map(|(_, p)| (p.pos, &p.name)))
    {
        let pad = Point::new((name.chars().count() as i64 * 4 + 2) * U, 12 * U);
        obstacles.push(RectI64::from_corners(
            pos.checked_sub(pad)?,
            pos.checked_add(pad)?,
        ));
    }
    devices.sort_by(|a, b| a.1.refdes.cmp(&b.1.refdes));
    let mut offsets = Vec::new();
    for (id, inst, body) in devices {
        let (offset, area) = choose(inst, body, &obstacles)?;
        obstacles.push(area.expanded(U)?);
        offsets.push((id, offset));
    }
    for (id, offset) in offsets {
        if let Some(inst) = db.instances.get_mut(id) {
            inst.label_offset = Some(offset);
        }
    }
    Ok(db.instances.len())
}
