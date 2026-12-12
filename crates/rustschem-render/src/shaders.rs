// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Screen-space distance functions. The fragments use pixel centers from
//! @builtin(position), independent of interpolation or multisample settings.

pub(super) const COMMON: &str = r#"
struct Camera {
    size: vec2f,
    cam_offset: vec2f,
    scale: f32,
    grid_step: f32,
    grid_radii: vec2f,
    grid_origin: vec2f,
    grid_phase: vec2f,
    major_every: f32,
    minor_color: u32,
    major_color: u32,
    padding: u32,
}
@group(0) @binding(0) var<uniform> camera: Camera;

fn screen(p: vec2f) -> vec2f {
    return camera.size * 0.5 + (p - camera.cam_offset) * vec2f(camera.scale, -camera.scale);
}
fn clip(p: vec2f) -> vec4f {
    return vec4f(p / camera.size * vec2f(2, -2) + vec2f(-1, 1), 0, 1);
}
fn corner(i: u32) -> vec2f {
    return vec2f(f32(i & 1u), f32(i >> 1u));
}
fn ink(color: u32, sdf: f32) -> vec4f {
    let c = unpack4x8unorm(color);
    return vec4f(c.rgb, c.a * clamp(0.5 - sdf, 0.0, 1.0));
}
"#;

pub(super) const GRID_WGSL: &str = r#"
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    return vec4f(corner(i) * 4.0 - vec2f(1.0), 0, 1);
}
@fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let index = round((p.xy - camera.grid_origin) / camera.grid_step);
    let dot_pos = camera.grid_origin + index * camera.grid_step;
    let n = index + camera.grid_phase;
    let major = all(n == round(n / camera.major_every) * camera.major_every);
    let radius = select(camera.grid_radii.x, camera.grid_radii.y, major);
    let color = select(camera.minor_color, camera.major_color, major);
    return ink(color, distance(p.xy, dot_pos) - radius);
}
"#;

pub(super) const TRI_FILL_WGSL: &str = r#"
struct Triangle { a: vec2f, b: vec2f, c: vec2f, color: u32, padding: u32 }
@group(0) @binding(1) var<storage, read> tris: array<Triangle>;
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) a: vec2f,
    @location(1) @interpolate(flat) b: vec2f,
    @location(2) @interpolate(flat) c: vec2f,
    @location(3) @interpolate(flat) color: u32,
}
fn edge(a: vec2f, b: vec2f, p: vec2f) -> f32 {
    let dir = b - a;
    let rel = p - a;
    return dir.x * rel.y - dir.y * rel.x;
}
fn edge_distance(a: vec2f, b: vec2f, p: vec2f) -> f32 {
    return edge(a, b, p) / max(distance(a, b), 1e-4);
}
@vertex fn vs_main(@builtin(vertex_index) i: u32, @builtin(instance_index) j: u32) -> Vertex {
    let t = tris[j];
    let a = screen(t.a);
    let b = screen(t.b);
    let c = screen(t.c);
    let low = floor(min(a, min(b, c)) - vec2f(1.5));
    let high = ceil(max(a, max(b, c)) + vec2f(1.5)) + vec2f(1.0);
    return Vertex(clip(mix(low, high, corner(i))), a, b, c, t.color);
}
@fragment fn fs_main(v: Vertex) -> @location(0) vec4f {
    let p = v.position.xy;
    let area = edge(v.a, v.b, v.c);
    if abs(area) < 1e-4 { discard; }
    let edges = -sign(area) * vec3f(edge_distance(v.a, v.b, p),
        edge_distance(v.b, v.c, p), edge_distance(v.c, v.a, p));
    return ink(v.color, max(edges.x, max(edges.y, edges.z)));
}
"#;

pub(super) const CAPSULE_SDF_WGSL: &str = r#"
struct Capsule { a: vec2f, b: vec2f, width: f32, color: u32 }
@group(0) @binding(1) var<storage, read> capsules: array<Capsule>;
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) a: vec2f,
    @location(1) @interpolate(flat) ab: vec2f,
    @location(2) @interpolate(flat) half_w: f32,
    @location(3) @interpolate(flat) color: u32,
}
@vertex fn vs_main(@builtin(vertex_index) i: u32, @builtin(instance_index) j: u32) -> Vertex {
    let c = capsules[j];
    let a = screen(c.a);
    let b = screen(c.b);
    let ab = b - a;
    let half_w = max(0.55, c.width * 0.5 * camera.scale);
    // Keep fragment work proportional to the stroke length, including diagonal wires.
    let len2 = dot(ab, ab);
    let axis = select(vec2f(1, 0), ab * inverseSqrt(max(len2, 1e-6)), len2 > 1e-6);
    let normal = vec2f(-axis.y, axis.x);
    let uv = corner(i);
    let pad = (uv * 2.0 - vec2f(1.0)) * (half_w + 0.75);
    let pos = mix(a, b, uv.x) + pad.x * axis + pad.y * normal;
    return Vertex(clip(pos), a, ab, half_w, c.color);
}
@fragment fn fs_main(v: Vertex) -> @location(0) vec4f {
    let pa = v.position.xy - v.a;
    let len2 = dot(v.ab, v.ab);
    let h = select(0.0, clamp(dot(pa, v.ab) / max(len2, 1e-6), 0.0, 1.0), len2 > 1e-6);
    return ink(v.color, length(pa - h * v.ab) - v.half_w);
}
"#;

pub(super) const CIRCLE_SDF_WGSL: &str = r#"
struct Circle { center: vec2f, radius: f32, stroke: f32, color: u32, filled: u32 }
@group(0) @binding(1) var<storage, read> circles: array<Circle>;
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(flat) center: vec2f,
    @location(1) @interpolate(flat) radius: f32,
    @location(2) @interpolate(flat) half_w: f32,
    @location(3) @interpolate(flat) color: u32,
}
@vertex fn vs_main(@builtin(vertex_index) i: u32, @builtin(instance_index) j: u32) -> Vertex {
    let c = circles[j];
    let center = screen(c.center);
    let radius = max(0.6, c.radius * camera.scale);
    let half_w = select(max(0.55, c.stroke * 0.5 * camera.scale), 0.0, c.filled != 0u);
    let pos = center + (corner(i) * 2.0 - vec2f(1.0)) * (radius + half_w + 0.75);
    return Vertex(clip(pos), center, radius, half_w, c.color);
}
@fragment fn fs_main(v: Vertex) -> @location(0) vec4f {
    let d = distance(v.position.xy, v.center) - v.radius;
    return ink(v.color, select(d, abs(d) - v.half_w, v.half_w > 0.0));
}
"#;
