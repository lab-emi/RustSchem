// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Original Paper & Ink block artwork. Pin identity is independent of declaration order.
use rustschem_core::{
    GRID_STEP_MGU as G, PointI64, RectI64, StrokeRole, SymbolPrimitive, SymbolVariant,
    v2::{Discipline, PortDirection, PortShape, SYMBOL_SCHEMA_V2, SymbolDoc, SymbolPinDef},
};

fn side(p: &SymbolPinDef) -> usize {
    match p.discipline {
        Discipline::Supply => 2,
        Discipline::Ground => 3,
        _ if p.direction == PortDirection::Output => 1,
        _ => 0,
    }
}
pub fn block(name: &str, mut pins: Vec<SymbolPinDef>) -> SymbolDoc {
    let mut counts = [0i64; 4];
    let mut longest = 8;
    for p in &pins {
        counts[side(p)] += 1;
        longest = longest.max((p.name.len() + p.shape.range().len()) as i64)
    }
    let w = G * ((longest + 1) / 2 + 3).max(3 * counts[2].max(counts[3]));
    let h = G * (counts[0].max(counts[1]) + 2);
    let mut used = [0i64; 4];
    for p in &mut pins {
        let s = side(p);
        let offset = (2 * used[s] + 1 - counts[s]) * G;
        used[s] += 1;
        p.pos = match s {
            0 => PointI64::new(-w - 2 * G, offset),
            1 => PointI64::new(w + 2 * G, offset),
            2 => PointI64::new(offset * 2, h + 2 * G),
            _ => PointI64::new(offset * 2, -h - 2 * G),
        };
    }
    let body_bbox = RectI64::from_corners(PointI64::new(-w, -h), PointI64::new(w, h));
    let body = artwork(&pins, body_bbox);
    SymbolDoc {
        schema: SYMBOL_SCHEMA_V2.into(),
        id: name.into(),
        pins,
        body,
    }
}
pub fn artwork(pins: &[SymbolPinDef], body_bbox: RectI64) -> SymbolVariant {
    let mut primitives = vec![SymbolPrimitive::Rect {
        rect: body_bbox,
        filled: false,
        role: StrokeRole::Device,
        dashed: false,
    }];
    for p in pins {
        let mut end = p.pos;
        let mut pos = p.pos;
        let text = format!("{}{}", p.name, p.shape.range());
        match side(p) {
            0 => {
                end.x = body_bbox.min_x;
                pos.x = end.x + (text.len() as i64 + 2) * G / 4;
            }
            1 => {
                end.x = body_bbox.max_x;
                pos.x = end.x - (text.len() as i64 + 2) * G / 4;
            }
            2 => {
                end.y = body_bbox.max_y;
                pos.y = end.y - G;
            }
            _ => {
                end.y = body_bbox.min_y;
                pos.y = end.y + G;
            }
        }
        let role = if p.shape == PortShape::Scalar {
            StrokeRole::Device
        } else {
            StrokeRole::Bus
        };
        primitives.push(SymbolPrimitive::Line {
            p0: p.pos,
            p1: end,
            role,
            dashed: false,
        });
        primitives.push(SymbolPrimitive::Text {
            pos,
            text,
            size_pt: 7.5,
            role: StrokeRole::TextPrimary,
        });
    }
    SymbolVariant {
        body_bbox,
        primitives,
        extra_pins: vec![],
    }
}

/// Read-only projection for existing Paper & Ink renderers. The projected database
/// must never be serialized in place of its source (v1 has no lane metadata).
pub fn for_render(
    sheet: &rustschem_core::v2::SheetDoc,
    limits: &rustschem_core::ResourceLimits,
) -> rustschem_core::SchemResult<(rustschem_core::SchematicDb, crate::SymbolLibrary)> {
    use rustschem_core::{PinDirection, v2::RIPPER};
    let mut db = sheet.geometry(limits)?;
    let mut lib = crate::SymbolLibrary::builtin();
    for c in sheet.cells.values() {
        let id = format!("mixed:{}", c.id);
        let pins = c
            .symbol
            .pins
            .iter()
            .enumerate()
            .map(|(index, p)| rustschem_core::SymbolPinDef {
                name: p.name.clone(),
                pos: p.pos,
                direction: match p.direction {
                    PortDirection::Input => PinDirection::Input,
                    PortDirection::Output => PinDirection::Output,
                    PortDirection::Inout => PinDirection::InOut,
                },
                netlist_order: index as u16,
                optional_bulk: false,
            })
            .collect();
        lib.symbols.insert(
            id.clone(),
            rustschem_core::SymbolDoc {
                schema: rustschem_core::SYMBOL_SCHEMA_V1.into(),
                id,
                category: "mixed".into(),
                display_name: c.name.clone(),
                refdes_prefix: "U".into(),
                pdk: sheet.pdk.clone(),
                default_variant: "default".into(),
                variants: [("default".into(), c.symbol.body.clone())].into(),
                pins,
                params: vec![],
                netlist_templates: Default::default(),
                attribution: None,
            },
        );
    }
    for i in &sheet.instances {
        db.add_instance(rustschem_core::InstanceRec {
            refdes: i.refdes.clone(),
            symbol: if i.symbol == RIPPER {
                i.symbol.clone()
            } else {
                format!("mixed:{}", i.cell())
            },
            subsheet: None,
            variant: None,
            origin: i.origin,
            transform: i.transform,
            params: i
                .params
                .iter()
                .map(|(k, v)| (k.clone(), v.to_string()))
                .collect(),
            pin_nets: i.pin_nets.clone(),
            label_offset: i.label_offset,
            em_block: i.em_block.clone(),
            spice_ignore: i.spice_ignore,
            lvs_ignore: i.lvs_ignore,
            locked: i.locked,
        })?;
    }
    Ok((db, lib))
}
