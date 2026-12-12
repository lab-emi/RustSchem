// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Semantic SVG layers with upright, selectable mathematical labels.

use std::fmt::Write;
use std::path::Path;

use rustschem_core::SchemResult;

use crate::display_list::{DASH_MGU, GAP_MGU};
use crate::{DisplayList, LayerGroup, Rgba8, ScriptPos, TextAlign, TextPrim, Viewport};

/// Export the camera rectangle in SVG user units, with one user unit per pixel.
pub fn render_svg_string(list: &DisplayList, vp: &Viewport) -> SchemResult<String> {
    let grid = list.vector_grid(vp)?;
    let (w, h) = (vp.width_px, vp.height_px);
    let mut svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" stroke-linecap="round" stroke-linejoin="round">
<rect width="{w}" height="{h}" fill="{}" opacity="{}" shape-rendering="crispEdges"/>
"#,
        list.background.to_svg_hex(),
        list.background.alpha_f32()
    );
    for layer in LayerGroup::ORDER {
        let id = match layer {
            LayerGroup::Grid => "grid",
            LayerGroup::Wires => "wires",
            LayerGroup::Symbols => "symbols",
            LayerGroup::Junctions => "junctions",
            LayerGroup::Labels => "labels",
            LayerGroup::Annotations => "annotations",
        };
        writeln!(svg, r#"<g id="{id}">"#).unwrap();
        if layer == LayerGroup::Grid
            && let Some(grid) = grid
        {
            grid.for_band(w, 0, h as usize, |p, r, color| disc(&mut svg, p, r, color));
        }
        for t in list.triangles.iter().filter(|t| t.layer == layer) {
            let [[ax, ay], [bx, by], [cx, cy]] = [t.a, t.b, t.c].map(|p| vp.world_to_px(p));
            writeln!(
                svg,
                r#"<polygon points="{ax},{ay} {bx},{by} {cx},{cy}" fill="{}" opacity="{}"/>"#,
                t.color.to_svg_hex(),
                t.color.alpha_f32()
            )
            .unwrap();
        }
        for line in list.capsules.iter().filter(|c| c.layer == layer) {
            let [x1, y1] = vp.world_to_px(line.p0);
            let [x2, y2] = vp.world_to_px(line.p1);
            write!(svg, r#"<line x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}" stroke="{}" stroke-width="{}" opacity="{}""#,
                line.color.to_svg_hex(), line.width_mgu / vp.mgu_per_px, line.color.alpha_f32()).unwrap();
            if line.dashed {
                write!(
                    svg,
                    r#" stroke-dasharray="{} {}""#,
                    DASH_MGU / vp.mgu_per_px,
                    GAP_MGU / vp.mgu_per_px
                )
                .unwrap();
            }
            svg.push_str("/>\n");
        }
        for text in list.texts.iter().filter(|t| t.layer == layer) {
            label(&mut svg, vp, text);
        }
        for c in list.circles.iter().filter(|c| c.layer == layer) {
            let [cx, cy] = vp.world_to_px(c.center);
            let r = c.radius_mgu / vp.mgu_per_px;
            if c.filled {
                disc(&mut svg, [cx, cy], r, c.color);
            } else {
                writeln!(svg, r#"<circle cx="{cx}" cy="{cy}" r="{r}" fill="none" stroke="{}" stroke-width="{}" opacity="{}"/>"#,
                    c.color.to_svg_hex(), c.stroke_width_mgu / vp.mgu_per_px, c.color.alpha_f32()).unwrap();
            }
        }
        svg.push_str("</g>\n");
    }
    svg.push_str("</svg>\n");
    Ok(svg)
}

fn disc(svg: &mut String, [cx, cy]: [f64; 2], r: f64, color: Rgba8) {
    writeln!(
        svg,
        r#"<circle cx="{cx}" cy="{cy}" r="{r}" fill="{}" opacity="{}"/>"#,
        color.to_svg_hex(),
        color.alpha_f32()
    )
    .unwrap();
}

fn label(svg: &mut String, vp: &Viewport, text: &TextPrim) {
    let [x, y] = vp.world_to_px(text.anchor);
    // Our stroke font is sized by cap height. CSS font-size measures the
    // em square instead, with capitals about 70% of an em in the math stack.
    let cap_height = text.size_pt * 1_000.0 / vp.mgu_per_px;
    let size = cap_height / 0.70;
    let anchor = match text.h_align {
        TextAlign::Left => "start",
        TextAlign::Center => "middle",
        TextAlign::Right => "end",
    };
    let baseline = y - cap_height * text.v_align.baseline_offset();
    write!(svg, r#"<text x="{x}" y="{baseline}" text-anchor="{anchor}" font-family="STIX Two Math, Latin Modern Math, serif" font-size="{size}" fill="{}" opacity="{}" xml:space="preserve">"#,
        text.color.to_svg_hex(), text.color.alpha_f32()).unwrap();
    // Whitespace between spans would become part of the mathematical expression.
    for span in &text.run.spans {
        svg.push_str("<tspan");
        if span.italic {
            svg.push_str(r#" font-style="italic""#);
        }
        match span.script {
            ScriptPos::Normal => (),
            ScriptPos::Sub => svg.push_str(r#" baseline-shift="sub" font-size="68%""#),
            ScriptPos::Sup => svg.push_str(r#" baseline-shift="super" font-size="68%""#),
        }
        svg.push('>');
        for ch in span.text.chars() {
            match ch {
                '&' => svg.push_str("&amp;"),
                '<' => svg.push_str("&lt;"),
                '>' => svg.push_str("&gt;"),
                '"' => svg.push_str("&quot;"),
                '\'' => svg.push_str("&apos;"),
                '\t' | '\r' | '\n' => svg.push(ch),
                '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => svg.push(char::REPLACEMENT_CHARACTER),
                _ => svg.push(ch),
            }
        }
        svg.push_str("</tspan>");
    }
    svg.push_str("</text>\n");
}

/// Write SVG, creating missing parent directories.
pub fn write_svg_file(path: &Path, list: &DisplayList, vp: &Viewport) -> SchemResult<()> {
    crate::write_export(path, render_svg_string(list, vp)?)
}
