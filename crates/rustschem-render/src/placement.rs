// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Keep automatic label groups together while avoiding nearby ink. The order
//! comes from the sorted schematic records, never from spatial index iteration.

use std::collections::BTreeMap;
use std::ops::Range;

use rustschem_core::{GRID_STEP_MGU, RectI64, SUBGRID_MGU};

use crate::vector_font::for_each_math_stroke;
use crate::{CapsulePrim, CirclePrim, TextAlign, TextPrim};

#[derive(Default)]
pub(crate) struct Placement {
    pub devices: Vec<(Range<usize>, RectI64)>,
    pub terminals: Vec<usize>,
    pub captions: Vec<(usize, i64)>,
    pub bodies: Vec<RectI64>,
}

// Long buses occupy a separate list to avoid indexing an unbounded span.
#[derive(Default)]
struct Obstacles {
    bins: BTreeMap<(i64, i64), Vec<RectI64>>,
    long: Vec<RectI64>,
}

fn bins(r: RectI64) -> Option<impl Iterator<Item = (i64, i64)>> {
    let cell = |x: i64| x.div_euclid(4 * GRID_STEP_MGU);
    let xs = cell(r.min_x)..=cell(r.max_x);
    let ys = cell(r.min_y)..=cell(r.max_y);
    if xs.size_hint().0.saturating_mul(ys.size_hint().0) > 64 {
        return None;
    }
    Some(ys.flat_map(move |y| xs.clone().map(move |x| (x, y))))
}

impl Obstacles {
    fn insert(&mut self, r: RectI64) {
        if let Some(keys) = bins(r) {
            for key in keys {
                self.bins.entry(key).or_default().push(r);
            }
        } else {
            self.long.push(r);
        }
    }

    fn intersects(&self, r: RectI64) -> bool {
        let overlaps = |b: &RectI64| b.intersects(r);
        if self.long.iter().any(overlaps) {
            return true;
        }
        if let Some(mut keys) = bins(r) {
            keys.any(|key| {
                self.bins
                    .get(&key)
                    .is_some_and(|bin| bin.iter().any(overlaps))
            })
        } else {
            self.bins.values().flatten().any(overlaps)
        }
    }

    fn offset(&self, rect: RectI64, side: i64, caption_dir: i64) -> Option<(i64, i64)> {
        // Search in increasing Manhattan distance on the fine schematic grid.
        // Title and footer lines retain their x alignment.
        if caption_dir != 0 {
            for i in 0..=120 {
                let dy = i * caption_dir * SUBGRID_MGU;
                if !self.intersects(shift(rect, 0, dy)) {
                    return Some((0, dy));
                }
            }
        } else {
            for d in 0..=48 {
                for x in 0..=d.min(14) {
                    let dx = x * side * SUBGRID_MGU;
                    let dy = (d - x) * SUBGRID_MGU;
                    for y in [dy, -dy] {
                        if !self.intersects(shift(rect, dx, y)) {
                            return Some((dx, y));
                        }
                        if dx != 0 && !self.intersects(shift(rect, -dx, y)) {
                            return Some((-dx, y));
                        }
                    }
                }
            }
        }
        None
    }
}

fn distance(p: Option<(i64, i64)>) -> i64 {
    p.map_or(i64::MAX, |(x, y)| x.abs() + y.abs())
}

fn reflect(x: i64, body: RectI64) -> i64 {
    (body.min_x as i128 + body.max_x as i128 - x as i128) as i64
}

fn shift(r: RectI64, x: i64, y: i64) -> RectI64 {
    RectI64 {
        min_x: r.min_x.saturating_add(x),
        max_x: r.max_x.saturating_add(x),
        min_y: r.min_y.saturating_add(y),
        max_y: r.max_y.saturating_add(y),
    }
}

fn ink(a: [f64; 2], b: [f64; 2], r: f64) -> RectI64 {
    RectI64 {
        min_x: (a[0].min(b[0]) - r).floor() as i64,
        min_y: (a[1].min(b[1]) - r).floor() as i64,
        max_x: (a[0].max(b[0]) + r).ceil() as i64,
        max_y: (a[1].max(b[1]) + r).ceil() as i64,
    }
}

pub(crate) fn text_bounds(text: &TextPrim) -> RectI64 {
    let mut bounds = ink(text.anchor, text.anchor, 0.0);
    for_each_math_stroke(
        &text.run,
        text.anchor,
        text.size_pt,
        text.h_align,
        text.v_align,
        |s| {
            bounds = bounds.union(ink(s.p0, s.p1, s.width_mgu * 0.5));
        },
    );
    bounds
}

impl Placement {
    pub fn apply(
        self,
        texts: &mut [TextPrim],
        lines: &[CapsulePrim],
        circles: &[CirclePrim],
    ) -> Option<RectI64> {
        let mut obstacles = Obstacles::default();
        for body in self.bodies {
            // The body box includes pin tips. Reserve its interior here and
            // use actual stroke extents for the surrounding pin artwork.
            let inset = (body.width_u128().min(body.height_u128()) / 4) as i64;
            obstacles.insert(body.expanded(-inset).unwrap_or(body));
        }
        for c in lines {
            obstacles.insert(ink(c.p0, c.p1, c.width_mgu * 0.5));
        }
        for c in circles {
            obstacles.insert(ink(
                c.center,
                c.center,
                c.radius_mgu + c.stroke_width_mgu * 0.5,
            ));
        }

        let groups = self
            .terminals
            .into_iter()
            .map(|i| (i..i + 1, 0, None))
            .chain(
                self.devices
                    .into_iter()
                    .map(|(range, body)| (range, 0, Some(body))),
            )
            .chain(
                self.captions
                    .into_iter()
                    .map(|(i, dir)| (i..i + 1, dir, None)),
            )
            .collect::<Vec<_>>();
        let mut fixed = vec![true; texts.len()];
        for (range, _, _) in &groups {
            fixed[range.clone()].fill(false);
        }
        let mut bounds: Vec<_> = texts.iter().map(text_bounds).collect();
        for (&rect, fixed) in bounds.iter().zip(fixed) {
            if fixed {
                obstacles.insert(rect);
            }
        }
        for (range, dir, body) in groups {
            let group = &mut texts[range.clone()];
            let original_size = group.last().unwrap().size_pt;
            let mut delta = (0, 0);
            let mut flip = false;
            for scale in [1.0, 0.9, 0.8, 0.7] {
                // In a narrow gap only the optional parameter row can shrink.
                // Keep the designator at full size and both lines together.
                if scale < 1.0 {
                    if body.is_none() || group.len() != 2 {
                        break;
                    }
                    group[1].size_pt = original_size * scale;
                    bounds[range.start + 1] = text_bounds(&group[1]);
                }
                let rect = bounds[range.clone()]
                    .iter()
                    .copied()
                    .reduce(RectI64::union)
                    .unwrap();
                let side = if group[0].h_align == TextAlign::Right {
                    -1
                } else {
                    1
                };
                let margin = if dir != 0 {
                    6_000
                } else if scale < 1.0 {
                    1_000
                } else {
                    2_000
                };
                let mut area = rect.expanded(margin).unwrap_or(rect);
                let mut best;
                if let Some(body) = body {
                    // Allow for wider glyph advances in the reader's SVG font stack.
                    let extra = if scale < 1.0 {
                        1_500
                    } else {
                        ((rect.width_u128() / 12) as i64).max(4_000)
                    };
                    if side > 0 {
                        area.max_x = area.max_x.saturating_add(extra);
                    } else {
                        area.min_x = area.min_x.saturating_sub(extra);
                    }
                    best = obstacles.offset(area, side, dir);
                    // Prefer a small nudge over changing sides.
                    if distance(best) > GRID_STEP_MGU {
                        let opposite = RectI64 {
                            min_x: reflect(area.max_x, body),
                            max_x: reflect(area.min_x, body),
                            ..area
                        };
                        let other = obstacles.offset(opposite, -side, dir);
                        if distance(other).saturating_add(GRID_STEP_MGU) < distance(best) {
                            best = other;
                            flip = true;
                        }
                    }
                } else {
                    best = obstacles.offset(area, side, dir);
                }
                if let Some(offset) = best {
                    delta = offset;
                    break;
                }
                group.last_mut().unwrap().size_pt = original_size;
                bounds[range.end - 1] = text_bounds(group.last().unwrap());
            }
            if flip && let Some(body) = body {
                for (text, rect) in group.iter_mut().zip(&mut bounds[range.clone()]) {
                    text.anchor[0] = reflect(text.anchor[0] as i64, body) as f64;
                    text.h_align = if text.h_align == TextAlign::Left {
                        TextAlign::Right
                    } else {
                        TextAlign::Left
                    };
                    *rect = text_bounds(text);
                }
            }
            let (dx, dy) = delta;
            for i in range.clone() {
                texts[i].anchor[0] += dx as f64;
                texts[i].anchor[1] += dy as f64;
                bounds[i] = shift(bounds[i], dx, dy);
            }
            obstacles.insert(
                bounds[range]
                    .iter()
                    .copied()
                    .reduce(RectI64::union)
                    .unwrap(),
            );
        }
        bounds.into_iter().reduce(RectI64::union)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rustschem_core::{PointI64, ResourceLimits};
    use rustschem_formats::read_rschem_file;
    use rustschem_symbols::SymbolLibrary;

    use super::*;
    use crate::{LayerGroup, RenderOptions, ThemePalette, build_display_list};

    #[test]
    fn separate_automatic_labels_but_respect_an_explicit_offset() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/canonical/diff_amp.rschem");
        let mut db = read_rschem_file(&path, &ResourceLimits::default()).unwrap();
        let symbols = SymbolLibrary::builtin();
        let theme = ThemePalette::paper_light();
        let compile =
            |db: &_| build_display_list(db, &symbols, &theme, &RenderOptions::default()).unwrap();
        let list = compile(&db);
        let labels: Vec<_> = list
            .texts
            .iter()
            .filter(|t| t.layer == LayerGroup::Labels)
            .collect();
        for (i, a) in labels.iter().enumerate() {
            let rect = text_bounds(a);
            for b in &labels[..i] {
                assert!(
                    !rect.intersects(text_bounds(b)),
                    "overlap between {:?} and {:?}",
                    a.run,
                    b.run
                );
            }
        }
        let id = db.find_instance("M1").unwrap();
        let device = db.instances.get_mut(id).unwrap();
        let offset = PointI64::new(1_000, 2_000);
        device.label_offset = Some(offset);
        let expected = device.origin.checked_add(offset).unwrap();
        let list = compile(&db);
        let m1 = list
            .texts
            .iter()
            .find(|t| t.run.plain_text() == "M1")
            .unwrap();
        assert_eq!(m1.anchor, [expected.x as f64, expected.y as f64]);
    }
}
