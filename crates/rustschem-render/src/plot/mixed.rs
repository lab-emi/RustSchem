// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

#![deny(unsafe_code)]
//! One scene for vector, raster and interactive mixed traces.
use super::*;
pub use rustschem_core::logic::BusFormat;
use rustschem_core::logic::DigitalTrace;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigitalPlotSeries {
    #[serde(flatten)]
    pub trace: DigitalTrace,
    #[serde(default)]
    pub format: BusFormat,
    #[serde(default)]
    pub expanded: bool,
}
impl std::ops::Deref for DigitalPlotSeries {
    type Target = DigitalTrace;
    fn deref(&self) -> &Self::Target {
        &self.trace
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BridgePlotMarker {
    pub time_s: f64,
    pub label: String,
}
pub(super) fn lane_count(spec: &PlotSpec) -> usize {
    spec.digital_series
        .iter()
        .map(|d| {
            if d.expanded && d.width > 1 {
                1 + d.width.min(65535)
            } else {
                1
            }
        })
        .sum()
}

fn draw_lane(
    c: &mut PlotCanvas,
    axes: Axes,
    lane: Area,
    d: &DigitalPlotSeries,
    bit: Option<usize>,
    pen: Pen,
) {
    let mid = lane.y + lane.h / 2.;
    let hi = lane.y + lane.h * 0.22;
    let lo = lane.bottom() - lane.h * 0.22;
    let col = c.colors;
    let name = if let Some(i) = bit {
        let n = d.left
            + if d.left > d.right {
                -(i as i64)
            } else {
                i as i64
            };
        format!("{}[{n}]", d.name)
    } else {
        d.name.clone()
    };
    c.text(
        [lane.x - 9., mid + 4.],
        name,
        11.,
        col.ink,
        TextAlign::Right,
    );
    c.line(
        [lane.x, lane.bottom()],
        [lane.right(), lane.bottom()],
        Pen::new(col.grid, 0.8),
    );
    let times = &d.transitions;
    let start = times.partition_point(|(fs, _)| (*fs as f64 / 1e15) <= axes.x.lo);
    let mut left = lane.x;
    let mut last = None;
    for i in start..=times.len() {
        let right = times.get(i).map_or(lane.right(), |(fs, _)| {
            axes.px(*fs as f64 / 1e15).min(lane.right())
        });
        if right <= left {
            continue;
        }
        let bits = i.checked_sub(1).map_or("X", |j| times[j].1.as_str());
        let w = right - left;
        if bit.is_none() && d.width > 1 {
            let taper = (w * 0.25).min(5.);
            let label = d.format.format(bits);
            let ink = if label == "X" {
                Pen::new(rgb(0xB42318), 1.4)
            } else if label == "Z" {
                Pen::new(col.muted, 1.3).dashed(&[4., 3.])
            } else {
                pen
            };
            c.path(
                [
                    [left, mid],
                    [left + taper, hi],
                    [right - taper, hi],
                    [right, mid],
                    [right - taper, lo],
                    [left + taper, lo],
                    [left, mid],
                ],
                ink,
            );
            if w > label.len() as f64 * 7. + 12. {
                c.text(
                    [left.midpoint(right), mid + 4.],
                    label,
                    12.,
                    ink.color,
                    TextAlign::Center,
                );
            }
        } else {
            let value = bits
                .as_bytes()
                .get(bit.unwrap_or(0))
                .copied()
                .unwrap_or(b'X')
                .to_ascii_uppercase();
            let y = match value {
                b'1' => hi,
                b'0' => lo,
                _ => mid,
            };
            if let Some(prev) = last
                && prev != y
            {
                c.line([left, prev], [left, y], pen)
            }
            last = Some(y);
            match value {
                b'X' => {
                    let red = rgb(0xB42318);
                    c.push(Shape::Rect(
                        Area {
                            x: left,
                            y: hi,
                            w,
                            h: lo - hi,
                        },
                        mix(col.paper, red, 0.22),
                    ));
                    let mut x = left;
                    while x + 7. < right {
                        c.line([x, lo], [x + 7., hi], Pen::new(red, 0.85));
                        x += 9.;
                    }
                    if w > 18. {
                        c.text([left + w / 2., mid + 4.], "X", 12., red, TextAlign::Center);
                    }
                }
                b'Z' => {
                    c.line(
                        [left, mid],
                        [right, mid],
                        Pen::new(col.muted, 1.35).dashed(&[5., 4.]),
                    );
                    if w > 18. {
                        c.text(
                            [left + w / 2., mid - 2.],
                            "Z",
                            11.,
                            col.muted,
                            TextAlign::Center,
                        );
                    }
                }
                _ => c.line([left, y], [right, y], pen),
            }
        }
        left = right;
        if right >= lane.right() {
            break;
        }
    }
}

pub(super) fn draw_mixed(
    c: &mut PlotCanvas,
    s: &PlotSpec,
    summary: &mut PlotSummary,
) -> SchemResult<()> {
    let col = c.colors;
    let lanes = lane_count(s);
    if lanes == 0 || lanes > 1024 {
        return Err(invalid("mixed plots require 1 to 1024 digital lanes"));
    }
    let mut x = Scale::empty(false);
    let mut y = Scale::empty(false);
    for series in &s.real_series {
        check_real(series)?;
        x.include(series.x[0]);
        x.include(series.x[series.x.len() - 1]);
        for &v in &series.y {
            y.include(v)
        }
        if let Some(cur) = s.cursors {
            summary.cursors.push(compute_cursor_readout(series, cur)?);
        }
    }
    let full = x.fit(0.)?;
    let x = match s.time_window {
        Some((lo, hi)) if lo.is_finite() && hi.is_finite() && lo < hi => Scale::span(lo, hi),
        Some(_) => return Err(invalid("invalid mixed time window")),
        None => full,
    };
    let mut area = c.pane(0, 1);
    area.x += 20.;
    area.w -= 20.;
    let pitch = (area.h * 0.58 / lanes as f64).clamp(23., 55.);
    let analog = Area {
        h: area.h - lanes as f64 * pitch,
        ..area
    };
    let axes = Axes {
        area: analog,
        x,
        y: y.fit(0.08)?,
    };
    axes.draw(
        c,
        0,
        "Time",
        "s",
        &s.y_label,
        &s.real_series[0].unit_y,
        false,
    );
    for (i, r) in s.real_series.iter().enumerate() {
        let pen = col.trace(i, None);
        if r.envelope.is_empty() || s.time_window.is_some() {
            let first = r.x.partition_point(|v| *v < x.lo).saturating_sub(1);
            let end = (r.x.partition_point(|v| *v <= x.hi) + 1).min(r.x.len());
            axes.trace(c, &r.x[first..end], &r.y[first..end], pen);
        } else {
            axes.envelope(c, &r.envelope, pen);
        }
    }
    c.layer("logic-grid", None, LayerGroup::Grid);
    for tick in x.ticks((area.w / 85.) as usize) {
        let px = axes.px(tick);
        c.line(
            [px, analog.bottom()],
            [px, area.bottom()],
            Pen::new(col.grid, 0.8),
        );
        c.text(
            [px, area.bottom() + 19.],
            si(tick, "s"),
            12.,
            col.muted,
            TextAlign::Center,
        );
    }
    c.text(
        [area.x + area.w / 2., area.bottom() + 41.],
        "Time (s)",
        13.,
        col.ink,
        TextAlign::Center,
    );
    let mut lane = Area {
        y: analog.bottom(),
        h: pitch,
        ..area
    };
    for (i, d) in s.digital_series.iter().enumerate() {
        d.validate()?;
        c.layer(format!("logic-{i}"), None, LayerGroup::Wires);
        let pen = col.trace(i + 2, None);
        draw_lane(c, axes, lane, d, None, pen);
        lane.y += pitch;
        if d.expanded && d.width > 1 {
            for j in 0..d.width {
                draw_lane(c, axes, lane, d, Some(j), pen);
                lane.y += pitch;
            }
        }
        if let Some(cur) = s.cursors {
            summary.digital_cursors.insert(
                d.name.clone(),
                [cur.x1, cur.x2].map(|t| d.formatted_at(t, d.format)),
            );
        }
    }
    c.layer("bridges", None, LayerGroup::Annotations);
    let mut occupied = std::collections::BTreeSet::new();
    for m in &s.bridge_markers {
        if !(x.lo..=x.hi).contains(&m.time_s) {
            continue;
        }
        let px = axes.px(m.time_s);
        if occupied.insert(px.round() as i64) {
            c.path(
                [[px - 3., area.y], [px, area.y + 5.], [px + 3., area.y]],
                Pen::new(col.series[3], 1.7),
            );
        }
    }
    c.legend(
        s.real_series
            .iter()
            .enumerate()
            .map(|(i, r)| (r.name.as_str(), col.trace(i, None))),
    );
    if let Some(cur) = s.cursors {
        c.layer("mixed-cursors", None, LayerGroup::Junctions);
        for (i, t) in [cur.x1, cur.x2].into_iter().enumerate() {
            if !(x.lo..=x.hi).contains(&t) {
                continue;
            }
            let px = axes.px(t);
            let color = col.series[1 + i];
            c.line(
                [px, area.y],
                [px, area.bottom()],
                Pen::new(color, 1.3).dashed(&[5., 3.]),
            );
            c.text(
                [px, area.y - 9.],
                format!("C{}", i + 1),
                12.,
                color,
                TextAlign::Center,
            );
        }
        let mut rows = vec![
            ("C1".into(), si(cur.x1, "s"), None),
            ("C2".into(), si(cur.x2, "s"), None),
            ("Δt".into(), si(cur.x2 - cur.x1, "s"), None),
        ];
        for (r, readout) in s.real_series.iter().zip(&summary.cursors) {
            rows.push((r.name.clone(), String::new(), None));
            rows.push((si(readout.y1, &r.unit_y), si(readout.y2, &r.unit_y), None));
        }
        for (name, [a, b]) in &summary.digital_cursors {
            rows.push((name.clone(), String::new(), None));
            rows.push((a.clone(), b.clone(), None));
        }
        c.card("mixed-readout", "C1                         C2", rows);
    }
    Ok(())
}

/// Borrowed drawing commands for the interactive plot dock, in logical paper units.
#[derive(Debug)]
pub enum MixedPrimitive<'a> {
    Path(&'a [[f64; 2]], Rgba8, f64, &'a [f64]),
    Rect([f64; 4], Rgba8),
    Text([f64; 2], &'a str, f64, Rgba8, TextAlign),
    Circle([f64; 2], f64, Rgba8, f64, bool),
}
/// Replay the export scene and return the shared time-axis rectangle in output pixels.
pub fn paint_mixed_scene(
    spec: &PlotSpec,
    theme: &ThemePalette,
    mut paint: impl FnMut(f64, Option<[f64; 4]>, MixedPrimitive<'_>),
) -> SchemResult<[f64; 4]> {
    if spec.kind != PlotKind::Mixed {
        return Err(invalid("expected mixed plot"));
    }
    let (c, _) = compose(spec, theme)?;
    let rect = |a: Area| [a.x, a.y, a.right(), a.bottom()];
    for layer in &c.layers {
        for shape in &layer.shapes {
            let primitive = match shape {
                Shape::Path(p, pen) => MixedPrimitive::Path(p, pen.color, pen.width, pen.dash),
                Shape::Text(p, s, size, color, align) => {
                    MixedPrimitive::Text(*p, s, *size, *color, *align)
                }
                Shape::Rect(a, color) => MixedPrimitive::Rect(rect(*a), *color),
                Shape::Circle(p, r, pen, filled) => {
                    MixedPrimitive::Circle(*p, *r, pen.color, pen.width, *filled)
                }
            };
            paint(c.scale, layer.clip.map(rect), primitive);
        }
    }
    let mut area = c.pane(0, 1);
    area.x += 20.;
    area.w -= 20.;
    Ok(rect(area).map(|p| p * c.scale))
}
