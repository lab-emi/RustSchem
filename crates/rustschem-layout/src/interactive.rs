// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]

//! Interactive connection-aware editing primitives: rubber-band local re-routing on drag
//! and 2-terminal Auto-Splice onto existing wire segments.

use std::collections::BTreeSet;

use rustschem_core::{
    InstanceRec, PointI64, RectI64, SchemError, SchemResult, SchematicDb, TransformD4, WireRec,
    extract_connectivity,
};
use rustschem_symbols::SymbolLibrary;

use crate::{
    extract_sheet_connectivity,
    placer::Topology,
    resolve_sheet_pins,
    router::{Selection, route_selected},
};

/// Move a group atomically, rerouting just the union of its incident nets.
/// The returned count is the number of distinct instances translated.
pub fn rubber_band_move(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    refdes_list: &[String],
    delta_mgu: PointI64,
) -> SchemResult<usize> {
    if delta_mgu == PointI64::ZERO {
        return Ok(0);
    }
    rubber_band_edit(db, symbols, refdes_list, |inst| {
        inst.origin = inst.origin.checked_add(delta_mgu)?;
        Ok(())
    })
}

/// Re-orient one instance about its origin (rotate / mirror) and reroute just
/// its incident nets, so wires follow the moved pins instead of tearing off.
/// Returns `false` (and leaves `db` untouched) when the orientation is unchanged.
pub fn rubber_band_transform(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    refdes: &str,
    transform: TransformD4,
) -> SchemResult<bool> {
    let current = db
        .find_instance(refdes)
        .and_then(|id| db.instances.get(id))
        .ok_or_else(|| SchemError::NotFound {
            kind: "instance",
            name: refdes.into(),
        })?
        .transform;
    if current == transform {
        return Ok(false);
    }
    rubber_band_edit(db, symbols, &[refdes.to_owned()], |inst| {
        inst.transform = transform;
        Ok(())
    })?;
    Ok(true)
}

/// Apply `edit` to every listed instance, then reroute the union of their
/// incident nets on a staged copy; `db` changes only if everything succeeds.
fn rubber_band_edit(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    refdes_list: &[String],
    mut edit: impl FnMut(&mut InstanceRec) -> SchemResult<()>,
) -> SchemResult<usize> {
    let ids: BTreeSet<_> = refdes_list.iter().map(String::as_str).collect();
    if ids.is_empty() {
        return Ok(0);
    }
    let mut moved = db.clone();
    for &name in &ids {
        let inst = moved
            .find_instance(name)
            .and_then(|id| moved.instances.get_mut(id))
            .ok_or_else(|| SchemError::NotFound {
                kind: "instance",
                name: name.into(),
            })?;
        if inst.locked {
            return Err(SchemError::InvalidOp(format!("Instance {name} is locked")));
        }
        edit(inst)?;
    }
    let (pins, _) = resolve_sheet_pins(db, symbols)?;
    let graph = extract_connectivity(db, &pins)?;
    let mut selected = Selection::default();
    let mut nets: Topology = db
        .instances
        .iter()
        .map(|(_, i)| (i.refdes.clone(), Default::default()))
        .collect();
    let mut old_points: BTreeSet<_> = pins
        .iter()
        .filter(|p| ids.contains(p.refdes.as_str()))
        .map(|p| p.pos)
        .collect();
    for (name, net) in graph.nets {
        if net.pins.len() == 1 && net.wire_indices.is_empty() && net.explicit_names.is_empty() {
            continue; // moving an open pin must not invent a label
        }
        if net.pins.iter().any(|p| ids.contains(p.refdes.as_str())) {
            selected.names.insert(name.clone());
            selected
                .wires
                .extend(net.wire_indices.iter().map(|&i| (i, name.clone())));
        }
        for p in net.pins {
            nets.entry(p.refdes)
                .or_default()
                .insert(p.pin, name.clone());
        }
    }
    for (index, (_, w)) in db.wires.iter().enumerate() {
        if selected.wires.contains_key(&index) && !w.locked {
            old_points.extend([w.p0, w.p1]);
        }
    }
    for (id, j) in db.junctions.iter() {
        if old_points.contains(&j.pos) {
            moved.junctions.remove(id);
        }
    }
    route_selected(&mut moved, symbols, &nets, Some(&selected))?;
    *db = moved;
    Ok(ids.len())
}

/// Insert a two-terminal symbol in series only if both transformed pin
/// positions lie on the same editable segment. A miss is a no-op.
pub fn auto_splice_instance(
    db: &mut SchematicDb,
    symbols: &SymbolLibrary,
    refdes: &str,
    symbol: &str,
    origin: PointI64,
    transform: TransformD4,
) -> SchemResult<bool> {
    let inst = InstanceRec {
        refdes: refdes.into(),
        symbol: symbol.into(),
        origin,
        transform,
        variant: None,
        subsheet: None,
        params: Default::default(),
        pin_nets: Default::default(),
        em_block: None,
        label_offset: None,
        locked: false,
        spice_ignore: false,
        lvs_ignore: false,
    };
    let pins = symbols.instance_pins_world(db, &inst)?;
    let [a, b] = pins.as_slice() else {
        return Ok(false);
    };
    let (lo, hi) = (a.1.min(b.1), a.1.max(b.1));
    if lo == hi {
        return Ok(false);
    }
    let Some((id, w)) = db
        .wires
        .iter()
        .find(|(_, w)| {
            let span = RectI64::from_corners(w.p0, w.p1);
            !w.locked
                && (w.p0.x == w.p1.x || w.p0.y == w.p1.y)
                && span.contains_point(lo)
                && span.contains_point(hi)
        })
        .map(|(id, w)| (id, w.clone()))
    else {
        return Ok(false);
    };
    let mut edited = db.clone();
    edited.add_instance(inst)?;
    edited.wires.remove(id);
    for (p0, p1) in [(w.p0.min(w.p1), lo), (hi, w.p0.max(w.p1))] {
        if p0 != p1 {
            edited.add_wire(WireRec {
                p0,
                p1,
                ..w.clone()
            });
        }
    }
    // Preserve user wire hints on both sides. Extraction gives disconnected
    // components distinct canonical names, even when hints are identical.
    let graph = extract_sheet_connectivity(&edited, symbols)?;
    let sides: BTreeSet<_> = pins
        .iter()
        .filter_map(|(pin, _, _)| graph.pin_to_net.get(&(refdes.to_owned(), pin.clone())))
        .collect();
    for name in sides {
        for p in &graph.nets[name].pins {
            if let Some(id) = edited.find_instance(&p.refdes)
                && let Some(i) = edited.instances.get_mut(id)
            {
                i.pin_nets.insert(p.pin.clone(), name.clone());
            }
        }
    }
    *db = edited;
    Ok(true)
}
