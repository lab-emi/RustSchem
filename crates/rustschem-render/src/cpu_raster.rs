// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Pure-Rust Rayon parallel analytical-SDF anti-aliased CPU rasterizer & PNG encoder,
//! plus binary foreground IoU visual parity oracle (`GPU` vs `CPU`).

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use rayon::prelude::*;
use rustschem_core::{SchemError, SchemResult};

use crate::display_list::{CapsulePrim, CirclePrim, DisplayList, TriPrim, Viewport};
use crate::theme::Rgba8;

/// Rendered RGBA8 image buffer (`width * height * 4` bytes, top-left origin).
#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    /// Save as a deterministic non-interlaced RGBA PNG file.
    pub fn save_png(&self, path: &Path) -> SchemResult<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| SchemError::Io(format!("{}: {e}", parent.display())))?;
            }
        }
        let file =
            File::create(path).map_err(|e| SchemError::Io(format!("{}: {e}", path.display())))?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Sub);
        let mut writer = encoder
            .write_header()
            .map_err(|e| SchemError::Io(format!("png header: {e}")))?;
        writer
            .write_image_data(&self.pixels)
            .map_err(|e| SchemError::Io(format!("png encode: {e}")))?;
        writer
            .finish()
            .map_err(|e| SchemError::Io(format!("png finish: {e}")))?;
        Ok(())
    }
}

/// Pre-projected screen-space primitive for tight inner-loop CPU SDF tile rasterization.
#[derive(Clone, Copy)]
struct ScreenCapsule {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    half_w: f32,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    color: [u8; 4],
}

#[derive(Clone, Copy)]
struct ScreenCircle {
    cx: f32,
    cy: f32,
    r: f32,
    half_stroke: f32,
    filled: bool,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    color: [u8; 4],
}

#[derive(Clone, Copy)]
struct ScreenTri {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    cx: f32,
    cy: f32,
    min_x: i32,
    max_x: i32,
    min_y: i32,
    max_y: i32,
    color: [u8; 4],
}

#[derive(Clone, Copy)]
enum DrawCmd {
    Tri(usize),
    Cap(usize),
    Cir(usize),
}

/// Render a [`DisplayList`] onto a Rayon-parallel CPU RGBA buffer using exact analytical SDF coverage.
///
/// The SDF coverage formula `clamp(0.5 - dist_px, 0.0, 1.0)` is intentionally identical to the
/// `wgpu` fragment shaders in `gpu.rs` to achieve `>= 99%` pixel IoU parity.
#[must_use]
pub fn render_cpu_rgba(list: &DisplayList, vp: &Viewport) -> RgbaImage {
    let width = vp.width_px.max(1);
    let height = vp.height_px.max(1);
    let wi = width as i32;
    let hi = height as i32;
    let inv_scale = (1.0 / vp.mgu_per_px) as f32;

    let all_caps = list.expanded_capsules_with_text();
    let mut tris = Vec::with_capacity(list.triangles.len());
    let mut caps = Vec::with_capacity(all_caps.len());
    let mut cirs = Vec::with_capacity(list.circles.len());

    // Build painter-ordered draw command list:
    // Triangles -> Capsules (wires, symbols, text) -> Circles (junction dots, source rings, badges).
    // Within each type, preserve layer ordering so Annotations paint over Symbols over Wires.
    let mut order: Vec<(u8, DrawCmd)> = Vec::new();

    for t in &list.triangles {
        if let Some(st) = project_tri(*t, vp, wi, hi) {
            let idx = tris.len();
            tris.push(st);
            order.push((t.layer as u8 * 3, DrawCmd::Tri(idx)));
        }
    }
    for c in &all_caps {
        if let Some(sc) = project_capsule(*c, vp, inv_scale, wi, hi) {
            let idx = caps.len();
            caps.push(sc);
            order.push((c.layer as u8 * 3 + 1, DrawCmd::Cap(idx)));
        }
    }
    for c in &list.circles {
        if let Some(sc) = project_circle(*c, vp, inv_scale, wi, hi) {
            let idx = cirs.len();
            cirs.push(sc);
            order.push((c.layer as u8 * 3 + 2, DrawCmd::Cir(idx)));
        }
    }
    order.sort_by_key(|(rank, _)| *rank);

    // Tile-bin primitives into horizontal scanline bands (`BAND_H = 32 px`) for fast cache-local Rayon work.
    const BAND_H: usize = 32;
    let num_bands = (height as usize).div_ceil(BAND_H);
    let mut band_bins: Vec<Vec<DrawCmd>> = vec![Vec::new(); num_bands];

    for &(_, cmd) in &order {
        let (y0, y1) = match cmd {
            DrawCmd::Tri(i) => (tris[i].min_y, tris[i].max_y),
            DrawCmd::Cap(i) => (caps[i].min_y, caps[i].max_y),
            DrawCmd::Cir(i) => (cirs[i].min_y, cirs[i].max_y),
        };
        let b0 = (y0.max(0) as usize) / BAND_H;
        let b1 = ((y1.min(hi - 1).max(0)) as usize) / BAND_H;
        for bin in &mut band_bins[b0..=b1.min(num_bands - 1)] {
            bin.push(cmd);
        }
    }

    // Prepare background grid dot parameters.
    let grid = list.grid.project(vp);
    let bg = premultiplied(list.background);
    let row_bytes = width as usize * 4;
    let mut pixels = vec![0u8; height as usize * row_bytes];

    pixels
        .par_chunks_mut(BAND_H * row_bytes)
        .enumerate()
        .for_each(|(band_idx, band_buf)| {
            let y_start = band_idx * BAND_H;
            let band_rows = band_buf.len() / row_bytes;
            let y_end = y_start + band_rows;

            // Fill paper background.
            band_buf.as_chunks_mut::<4>().0.fill(bg);

            // Analytical background dot grid.
            if let Some(grid) = grid {
                grid.for_band(width, y_start, y_end, |[cx, cy], radius, color| {
                    let (cx, cy, radius) = (cx as f32, cy as f32, radius as f32);
                    let x0 = ((cx - radius - 0.5).floor() as i32).max(0);
                    let x1 = ((cx + radius + 0.5).ceil() as i32).min(wi);
                    let y0 = ((cy - radius - 0.5).floor() as usize).max(y_start);
                    let y1 = ((cy + radius + 0.5).ceil() as usize).min(y_end);
                    for y in y0..y1 {
                        let row = &mut band_buf[(y - y_start) * row_bytes..];
                        let dy = y as f32 + 0.5 - cy;
                        for x in x0..x1 {
                            let dx = x as f32 + 0.5 - cx;
                            let d = (dx * dx + dy * dy).sqrt() - radius;
                            let cov = (0.5 - d).clamp(0.0, 1.0);
                            blend_pixel(&mut row[x as usize * 4..], color.0, cov);
                        }
                    }
                });
            }

            // Rasterize primitives clipped to this band.
            for &cmd in &band_bins[band_idx] {
                match cmd {
                    DrawCmd::Tri(idx) => {
                        let t = tris[idx];
                        let y0 = t.min_y.max(y_start as i32);
                        let y1 = t.max_y.min(y_end as i32 - 1);
                        let area = edge_fn(t.ax, t.ay, t.bx, t.by, t.cx, t.cy);
                        if area.abs() < 1e-4 {
                            continue;
                        }
                        let sign = if area > 0.0 { 1.0 } else { -1.0 };
                        let l0 = ((t.bx - t.ax).hypot(t.by - t.ay)).max(1e-4);
                        let l1 = ((t.cx - t.bx).hypot(t.cy - t.by)).max(1e-4);
                        let l2 = ((t.ax - t.cx).hypot(t.ay - t.cy)).max(1e-4);
                        for y in y0..=y1 {
                            let row = &mut band_buf[(y as usize - y_start) * row_bytes..];
                            let py = y as f32 + 0.5;
                            for x in t.min_x..=t.max_x {
                                let px = x as f32 + 0.5;
                                let d0 = -sign * edge_fn(t.ax, t.ay, t.bx, t.by, px, py) / l0;
                                let d1 = -sign * edge_fn(t.bx, t.by, t.cx, t.cy, px, py) / l1;
                                let d2 = -sign * edge_fn(t.cx, t.cy, t.ax, t.ay, px, py) / l2;
                                let sdf = d0.max(d1).max(d2);
                                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                                if cov > 0.0 {
                                    blend_pixel(&mut row[x as usize * 4..], t.color, cov);
                                }
                            }
                        }
                    }
                    DrawCmd::Cap(idx) => {
                        let c = caps[idx];
                        let y0 = c.min_y.max(y_start as i32);
                        let y1 = c.max_y.min(y_end as i32 - 1);
                        let abx = c.bx - c.ax;
                        let aby = c.by - c.ay;
                        let ab_len2 = abx * abx + aby * aby;
                        for y in y0..=y1 {
                            let row = &mut band_buf[(y as usize - y_start) * row_bytes..];
                            let py = y as f32 + 0.5;
                            for x in c.min_x..=c.max_x {
                                let px = x as f32 + 0.5;
                                let pax = px - c.ax;
                                let pay = py - c.ay;
                                let h = if ab_len2 > 1e-6 {
                                    ((pax * abx + pay * aby) / ab_len2).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let dx = pax - abx * h;
                                let dy = pay - aby * h;
                                let sdf = (dx * dx + dy * dy).sqrt() - c.half_w;
                                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                                if cov > 0.0 {
                                    blend_pixel(&mut row[x as usize * 4..], c.color, cov);
                                }
                            }
                        }
                    }
                    DrawCmd::Cir(idx) => {
                        let c = cirs[idx];
                        let y0 = c.min_y.max(y_start as i32);
                        let y1 = c.max_y.min(y_end as i32 - 1);
                        for y in y0..=y1 {
                            let row = &mut band_buf[(y as usize - y_start) * row_bytes..];
                            let py = y as f32 + 0.5;
                            let dy = py - c.cy;
                            for x in c.min_x..=c.max_x {
                                let px = x as f32 + 0.5;
                                let dx = px - c.cx;
                                let dist = (dx * dx + dy * dy).sqrt();
                                let sdf = if c.filled {
                                    dist - c.r
                                } else {
                                    (dist - c.r).abs() - c.half_stroke
                                };
                                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                                if cov > 0.0 {
                                    blend_pixel(&mut row[x as usize * 4..], c.color, cov);
                                }
                            }
                        }
                    }
                }
            }
        });

    if bg[3] != 255 {
        unpremultiply(&mut pixels);
    }
    RgbaImage {
        width,
        height,
        pixels,
    }
}

// Match the GPU's source-over blend state. Conversion back to straight RGBA
// is only needed for a translucent paper color.
pub(crate) fn premultiplied(Rgba8([r, g, b, a]): Rgba8) -> [u8; 4] {
    let channel = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
    [channel(r), channel(g), channel(b), a]
}

pub(crate) fn unpremultiply(pixels: &mut [u8]) {
    for px in pixels.as_chunks_mut::<4>().0 {
        let alpha = px[3] as u16;
        if alpha > 0 && alpha < 255 {
            for c in &mut px[..3] {
                *c = ((*c as u16 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
}

#[inline]
fn edge_fn(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (bx - ax) * (py - ay) - (by - ay) * (px - ax)
}

#[inline]
fn blend_pixel(dst: &mut [u8], src: [u8; 4], cov: f32) {
    let a = (src[3] as f32 / 255.0) * cov;
    if a <= 0.0 {
        return;
    }
    if a >= 0.999 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    let inv = 1.0 - a;
    dst[0] = (src[0] as f32 * a + dst[0] as f32 * inv + 0.5) as u8;
    dst[1] = (src[1] as f32 * a + dst[1] as f32 * inv + 0.5) as u8;
    dst[2] = (src[2] as f32 * a + dst[2] as f32 * inv + 0.5) as u8;
    dst[3] = (255.0 * a + dst[3] as f32 * inv + 0.5) as u8;
}

fn project_capsule(
    c: CapsulePrim,
    vp: &Viewport,
    inv_scale: f32,
    wi: i32,
    hi: i32,
) -> Option<ScreenCapsule> {
    let a = vp.world_to_px(c.p0);
    let b = vp.world_to_px(c.p1);
    let ax = a[0] as f32;
    let ay = a[1] as f32;
    let bx = b[0] as f32;
    let by = b[1] as f32;
    let half_w = (0.5 * c.width_mgu as f32 * inv_scale).max(0.55);
    let pad = half_w + 1.5;
    let min_x = (ax.min(bx) - pad).floor() as i32;
    let max_x = (ax.max(bx) + pad).ceil() as i32;
    let min_y = (ay.min(by) - pad).floor() as i32;
    let max_y = (ay.max(by) + pad).ceil() as i32;
    if max_x < 0 || min_x >= wi || max_y < 0 || min_y >= hi {
        return None;
    }
    Some(ScreenCapsule {
        ax,
        ay,
        bx,
        by,
        half_w,
        min_x: min_x.max(0),
        max_x: max_x.min(wi - 1),
        min_y: min_y.max(0),
        max_y: max_y.min(hi - 1),
        color: c.color.0,
    })
}

fn project_circle(
    c: CirclePrim,
    vp: &Viewport,
    inv_scale: f32,
    wi: i32,
    hi: i32,
) -> Option<ScreenCircle> {
    let p = vp.world_to_px(c.center);
    let cx = p[0] as f32;
    let cy = p[1] as f32;
    let r = (c.radius_mgu as f32 * inv_scale).max(0.6);
    let half_stroke = if c.filled {
        0.0
    } else {
        (0.5 * c.stroke_width_mgu as f32 * inv_scale).max(0.55)
    };
    let pad = r + half_stroke + 1.5;
    let min_x = (cx - pad).floor() as i32;
    let max_x = (cx + pad).ceil() as i32;
    let min_y = (cy - pad).floor() as i32;
    let max_y = (cy + pad).ceil() as i32;
    if max_x < 0 || min_x >= wi || max_y < 0 || min_y >= hi {
        return None;
    }
    Some(ScreenCircle {
        cx,
        cy,
        r,
        half_stroke,
        filled: c.filled,
        min_x: min_x.max(0),
        max_x: max_x.min(wi - 1),
        min_y: min_y.max(0),
        max_y: max_y.min(hi - 1),
        color: c.color.0,
    })
}

fn project_tri(t: TriPrim, vp: &Viewport, wi: i32, hi: i32) -> Option<ScreenTri> {
    let a = vp.world_to_px(t.a);
    let b = vp.world_to_px(t.b);
    let c = vp.world_to_px(t.c);
    let ax = a[0] as f32;
    let ay = a[1] as f32;
    let bx = b[0] as f32;
    let by = b[1] as f32;
    let cx = c[0] as f32;
    let cy = c[1] as f32;
    let min_x = (ax.min(bx).min(cx) - 1.5).floor() as i32;
    let max_x = (ax.max(bx).max(cx) + 1.5).ceil() as i32;
    let min_y = (ay.min(by).min(cy) - 1.5).floor() as i32;
    let max_y = (ay.max(by).max(cy) + 1.5).ceil() as i32;
    if max_x < 0 || min_x >= wi || max_y < 0 || min_y >= hi {
        return None;
    }
    Some(ScreenTri {
        ax,
        ay,
        bx,
        by,
        cx,
        cy,
        min_x: min_x.max(0),
        max_x: max_x.min(wi - 1),
        min_y: min_y.max(0),
        max_y: max_y.min(hi - 1),
        color: t.color.0,
    })
}

/// Compute binary foreground pixel Intersection-over-Union (IoU) between two same-sized RGBA images
/// against a known canvas background color `bg` (threshold `l1_rgb_diff > 18`).
#[must_use]
pub fn compute_foreground_iou(a: &RgbaImage, b: &RgbaImage, bg: Rgba8) -> f64 {
    if a.width != b.width || a.height != b.height || a.pixels.len() != b.pixels.len() {
        return 0.0;
    }
    let mut inter = 0u64;
    let mut union = 0u64;
    for (pa, pb) in a
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.pixels.as_chunks::<4>().0)
    {
        let fg_a = (pa[0].abs_diff(bg.0[0]) as u16
            + pa[1].abs_diff(bg.0[1]) as u16
            + pa[2].abs_diff(bg.0[2]) as u16)
            > 18;
        let fg_b = (pb[0].abs_diff(bg.0[0]) as u16
            + pb[1].abs_diff(bg.0[1]) as u16
            + pb[2].abs_diff(bg.0[2]) as u16)
            > 18;
        if fg_a && fg_b {
            inter += 1;
            union += 1;
        } else if fg_a || fg_b {
            union += 1;
        }
    }
    if union == 0 {
        1.0
    } else {
        inter as f64 / union as f64
    }
}
