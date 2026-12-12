// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Single-page PDF 1.7 with vector strokes for all text. No fonts or bitmaps are embedded.

use std::collections::BTreeSet;
use std::path::Path;

use pdf_writer::types::{LineCapStyle, LineJoinStyle};
use pdf_writer::{Content, Name, Pdf, Rect, Ref};
use rustschem_core::SchemResult;

use crate::{DisplayList, LayerGroup, Rgba8, Viewport};

/// Export the visible world rectangle at RustSchem's paper scale of 1,000 mgu per point.
pub fn render_pdf_bytes(list: &DisplayList, vp: &Viewport) -> SchemResult<Vec<u8>> {
    let grid = list.vector_grid(vp)?;
    let pt_per_px = vp.mgu_per_px / 1_000.0;
    let width = vp.width_px as f64 * pt_per_px;
    let height = vp.height_px as f64 * pt_per_px;
    let point = |[x, y]: [f64; 2]| {
        [
            (width * 0.5 + (x - vp.center_mgu[0]) / 1_000.0) as f32,
            (height * 0.5 + (y - vp.center_mgu[1]) / 1_000.0) as f32,
        ]
    };
    let mut content = Content::new();
    content
        .set_line_cap(LineCapStyle::RoundCap)
        .set_line_join(LineJoinStyle::RoundJoin);
    let mut paint = Paint::default();
    paint.set(&mut content, list.background);
    content
        .rect(0.0, 0.0, width as f32, height as f32)
        .fill_nonzero();
    if let Some(grid) = grid {
        grid.for_band(vp.width_px, 0, vp.height_px as usize, |[x, y], r, color| {
            paint.set(&mut content, color);
            circle(
                &mut content,
                [(x * pt_per_px) as f32, (height - y * pt_per_px) as f32],
                (r * pt_per_px) as f32,
            );
            content.fill_nonzero();
        });
    }
    let capsules = list.expanded_capsules_with_text();
    for layer in LayerGroup::ORDER {
        for t in list.triangles.iter().filter(|t| t.layer == layer) {
            paint.set(&mut content, t.color);
            let [[ax, ay], [bx, by], [cx, cy]] = [t.a, t.b, t.c].map(point);
            content
                .move_to(ax, ay)
                .line_to(bx, by)
                .line_to(cx, cy)
                .close_path()
                .fill_nonzero();
        }
        for c in capsules.iter().filter(|c| c.layer == layer) {
            paint.set(&mut content, c.color);
            let [ax, ay] = point(c.p0);
            let [bx, by] = point(c.p1);
            content
                .set_line_width((c.width_mgu / 1_000.0) as f32)
                .move_to(ax, ay)
                .line_to(bx, by)
                .stroke();
        }
        for c in list.circles.iter().filter(|c| c.layer == layer) {
            paint.set(&mut content, c.color);
            circle(
                &mut content,
                point(c.center),
                (c.radius_mgu / 1_000.0) as f32,
            );
            if c.filled {
                content.fill_nonzero();
            } else {
                content
                    .set_line_width((c.stroke_width_mgu / 1_000.0) as f32)
                    .stroke();
            }
        }
    }

    let mut pdf = Pdf::new();
    pdf.set_version(1, 7);
    let [catalog, pages, page, stream] = [1, 2, 3, 4].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    let alpha_ref = |a: u8| Ref::new(5 + i32::from(a));
    {
        let mut page = pdf.page(page);
        page.parent(pages)
            .media_box(Rect::new(0.0, 0.0, width as f32, height as f32))
            .contents(stream);
        let mut resources = page.resources();
        if !paint.alphas.is_empty() {
            let mut states = resources.ext_g_states();
            for &a in &paint.alphas {
                states.pair(Name(format!("A{a}").as_bytes()), alpha_ref(a));
            }
        }
    }
    for a in paint.alphas {
        let alpha = f32::from(a) / 255.0;
        pdf.ext_graphics(alpha_ref(a))
            .stroking_alpha(alpha)
            .non_stroking_alpha(alpha);
    }
    pdf.stream(stream, &content.finish());
    Ok(pdf.finish())
}

#[derive(Default)]
struct Paint {
    current: Option<Rgba8>,
    alphas: BTreeSet<u8>,
}

impl Paint {
    fn set(&mut self, content: &mut Content, color: Rgba8) {
        if self.current == Some(color) {
            return;
        }
        let a = color.0[3];
        if self.current.map_or(255, |c| c.0[3]) != a {
            self.alphas.insert(a);
            content.set_parameters(Name(format!("A{a}").as_bytes()));
        }
        let [r, g, b, _] = color.to_f32_array();
        content.set_fill_rgb(r, g, b).set_stroke_rgb(r, g, b);
        self.current = Some(color);
    }
}

fn circle(content: &mut Content, [x, y]: [f32; 2], r: f32) {
    // Each quarter arc uses tangent handles of length 4/3 * tan(pi/8) * r.
    let k = 0.552_284_8 * r;
    content
        .move_to(x + r, y)
        .cubic_to(x + r, y + k, x + k, y + r, x, y + r)
        .cubic_to(x - k, y + r, x - r, y + k, x - r, y)
        .cubic_to(x - r, y - k, x - k, y - r, x, y - r)
        .cubic_to(x + k, y - r, x + r, y - k, x + r, y)
        .close_path();
}

/// Write PDF, creating missing parent directories.
pub fn write_pdf_file(path: &Path, list: &DisplayList, vp: &Viewport) -> SchemResult<()> {
    crate::write_export(path, render_pdf_bytes(list, vp)?)
}
