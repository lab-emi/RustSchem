// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! Symbol-aware v2 contacts use the very same D4 transform and sweep as v1.
use rustschem_core::{
    PinDirection, ResolvedPin, ResourceLimits, SchemResult, extract_connectivity,
    v2::{BitGraph, RIPPER, SheetDoc, bit_connectivity, invalid},
};
use rustschem_symbols::SymbolLibrary;

pub fn resolve_bits(sheet: &SheetDoc, limits: &ResourceLimits) -> SchemResult<BitGraph> {
    sheet.validate(limits)?;
    let mut pins = Vec::new();
    let symbols = SymbolLibrary::builtin();
    for i in &sheet.instances {
        let mut push = |id: &str, pos| -> SchemResult<()> {
            limits.check_usize("resolved pins", pins.len() + 1, 1_048_576)?;
            pins.push(ResolvedPin {
                refdes: i.refdes.clone(),
                pin: id.to_string(),
                pos: i.transform.apply_to_world(pos, i.origin)?,
                direction: PinDirection::Passive,
                optional_bulk: false,
                is_mos_gate_or_bjt_base: false,
            });
            Ok(())
        };
        if i.symbol == RIPPER {
            for p in &symbols
                .get(RIPPER)
                .ok_or_else(|| invalid("missing bus ripper"))?
                .pins
            {
                push(&p.name, p.pos)?
            }
        } else {
            for p in &sheet.cells[i.cell()].symbol.pins {
                push(&p.port_id, p.pos)?
            }
        }
    }
    let geo = extract_connectivity(&sheet.geometry(limits)?, &pins)?;
    bit_connectivity(sheet, &geo, limits)
}
