// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! `wgpu 30` analytical-SDF GPU schematic renderer with camera-relative anchor precision
//! and `GpuContext::from_external` zero-copy `TextureView` support.

use std::ops::Range;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use wgpu::util::DeviceExt;

use rustschem_core::{SchemError, SchemResult};
use serde::{Deserialize, Serialize};

use crate::cpu_raster::{RgbaImage, premultiplied, unpremultiply};
use crate::display_list::{DisplayList, GridSpec, LayerGroup, Viewport};
use crate::shaders;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Detected GPU adapter metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuAdapterInfo {
    pub adapter_name: String,
    pub backend: String,
}

/// Shareable headless or window-embedded `wgpu` context (zero `winit`/`egui` coupling).
#[derive(Debug, Clone)]
pub struct GpuContext {
    pub instance: Arc<wgpu::Instance>,
    pub adapter: Arc<wgpu::Adapter>,
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    pub info: GpuAdapterInfo,
}

impl GpuContext {
    /// Create a headless `wgpu` GPU context (Metal on macOS, Vulkan/DX12/software fallback elsewhere).
    pub fn new_headless() -> SchemResult<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let request = |power_preference, force_fallback_adapter| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference,
                compatible_surface: None,
                force_fallback_adapter,
                apply_limit_buckets: false,
            }))
        };
        let adapter = request(wgpu::PowerPreference::HighPerformance, false)
            .or_else(|_| request(wgpu::PowerPreference::LowPower, true))
            .map_err(|e| SchemError::Io(format!("no compatible GPU adapter: {e}")))?;
        let limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rustschem"),
            required_limits: wgpu::Limits {
                max_storage_buffer_binding_size:
                    limits.max_storage_buffer_binding_size.min(512 << 20),
                max_buffer_size: limits.max_buffer_size.min(1024 << 20),
                max_texture_dimension_2d: limits.max_texture_dimension_2d.min(16_384),
                ..Default::default()
            },
            memory_hints: wgpu::MemoryHints::Performance,
            ..Default::default()
        }))
        .map_err(|e| SchemError::Io(format!("GPU device creation: {e}")))?;
        Ok(Self::from_external(
            Arc::new(instance),
            Arc::new(adapter),
            Arc::new(device),
            Arc::new(queue),
        ))
    }

    /// Wrap externally owned `wgpu` handles for zero-copy embedding into `rustschem-app`.
    #[must_use]
    pub fn from_external(
        instance: Arc<wgpu::Instance>,
        adapter: Arc<wgpu::Adapter>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    ) -> Self {
        let ai = adapter.get_info();
        Self {
            instance,
            adapter,
            device,
            queue,
            info: GpuAdapterInfo {
                adapter_name: ai.name,
                backend: format!("{:?}", ai.backend),
            },
        }
    }
}

/// Wall-clock time per submitted and completed frame, excluding geometry upload and readback.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuBenchStats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub mean_ms: f64,
    pub adapter_name: String,
    pub backend: String,
}

// Layouts match the WGSL storage arrays. Pack channels in unpack4x8unorm order.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Triangle {
    a: [f32; 2],
    b: [f32; 2],
    c: [f32; 2],
    color: u32,
    padding: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Capsule {
    a: [f32; 2],
    b: [f32; 2],
    width: f32,
    color: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Circle {
    center: [f32; 2],
    radius: f32,
    stroke: f32,
    color: u32,
    filled: u32,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Camera {
    size: [f32; 2],
    cam_offset: [f32; 2],
    scale: f32,
    grid_step: f32,
    grid_radii: [f32; 2],
    grid_origin: [f32; 2],
    grid_phase: [f32; 2],
    major_every: f32,
    minor_color: u32,
    major_color: u32,
    padding: u32,
}

const TEXT_LOD_MIN_PX: f64 = 4.5;

#[derive(Debug)]
struct Batch {
    layer: LayerGroup,
    is_text: bool,
    pipeline: wgpu::RenderPipeline,
    bindings: wgpu::BindGroup,
    instances: Range<u32>,
}

#[derive(Debug)]
struct Scene {
    world_anchor: [f64; 2],
    background: wgpu::Color,
    grid: GridSpec,
    max_text_cap_mgu: f64,
    batches: Vec<Batch>,
}

impl Scene {
    fn camera(&self, vp: &Viewport) -> Camera {
        let mut camera = Camera {
            size: [vp.width_px as f32, vp.height_px as f32],
            cam_offset: relative(vp.center_mgu, self.world_anchor),
            scale: vp.mgu_per_px.recip() as f32,
            ..Camera::default()
        };
        if let Some(grid) = self.grid.project(vp) {
            camera.grid_step = grid.step as f32;
            camera.grid_radii = grid.radii.map(|r| r as f32);
            camera.grid_origin = grid.origin.map(|x| x as f32);
            camera.grid_phase = grid.phase.map(|x| x as f32);
            camera.major_every = self.grid.major_every as f32;
            camera.minor_color = u32::from_le_bytes(self.grid.minor_color.0);
            camera.major_color = u32::from_le_bytes(self.grid.major_color.0);
        }
        camera
    }
}

fn relative(p: [f64; 2], anchor: [f64; 2]) -> [f32; 2] {
    [(p[0] - anchor[0]) as f32, (p[1] - anchor[1]) as f32]
}

/// Instanced analytical-SDF GPU renderer. Geometry and bind groups outlive a frame.
#[derive(Debug)]
pub struct GpuRenderer {
    pub ctx: GpuContext,
    camera: wgpu::Buffer,
    grid: wgpu::RenderPipeline,
    grid_bindings: wgpu::BindGroup,
    triangles: wgpu::RenderPipeline,
    capsules: wgpu::RenderPipeline,
    circles: wgpu::RenderPipeline,
    scene: Option<Scene>,
}

impl GpuRenderer {
    /// Compile the pipelines once on the selected device.
    pub fn new(ctx: GpuContext) -> SchemResult<Self> {
        let device = &ctx.device;
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let camera = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("schematic camera"),
            size: size_of::<Camera>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let grid = pipeline(device, "dot grid", shaders::GRID_WGSL);
        let triangles = pipeline(device, "triangles", shaders::TRI_FILL_WGSL);
        let capsules = pipeline(device, "capsules", shaders::CAPSULE_SDF_WGSL);
        let circles = pipeline(device, "circles", shaders::CIRCLE_SDF_WGSL);
        if let Some(e) = pollster::block_on(scope.pop()) {
            return Err(SchemError::Io(format!("schematic pipeline: {e}")));
        }
        let grid_bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("grid"),
            layout: &grid.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera.as_entire_binding(),
            }],
        });
        Ok(Self {
            ctx,
            camera,
            grid,
            grid_bindings,
            triangles,
            capsules,
            circles,
            scene: None,
        })
    }

    /// Convert world positions to local f32 only after subtracting the f64 anchor.
    /// Each primitive family occupies one buffer, with one contiguous range per layer.
    pub fn upload_display_list(&mut self, list: &DisplayList) -> SchemResult<()> {
        list.validate()?;
        let center = list.bounds_mgu.center();
        let world_anchor = [center.x as f64, center.y as f64];
        let local = |p| relative(p, world_anchor);
        let mut batches = Vec::new();
        self.upload(
            &mut batches,
            false,
            &self.triangles,
            &list.triangles,
            |t| t.layer,
            |t| Triangle {
                a: local(t.a),
                b: local(t.b),
                c: local(t.c),
                color: u32::from_le_bytes(t.color.0),
                padding: 0,
            },
        )?;
        self.upload(
            &mut batches,
            false,
            &self.capsules,
            &list.expanded_geometry_capsules(),
            |c| c.layer,
            |c| Capsule {
                a: local(c.p0),
                b: local(c.p1),
                width: c.width_mgu as f32,
                color: u32::from_le_bytes(c.color.0),
            },
        )?;
        self.upload(
            &mut batches,
            true,
            &self.capsules,
            &list.expanded_text_capsules(),
            |c| c.layer,
            |c| Capsule {
                a: local(c.p0),
                b: local(c.p1),
                width: c.width_mgu as f32,
                color: u32::from_le_bytes(c.color.0),
            },
        )?;
        self.upload(
            &mut batches,
            false,
            &self.circles,
            &list.circles,
            |c| c.layer,
            |c| Circle {
                center: local(c.center),
                radius: c.radius_mgu as f32,
                stroke: c.stroke_width_mgu as f32,
                color: u32::from_le_bytes(c.color.0),
                filled: u32::from(c.filled),
            },
        )?;
        // Stable sort preserves triangles, geometric strokes, text strokes, then circles within a layer.
        batches.sort_by_key(|batch| batch.layer);
        let max_text_cap_mgu = list
            .texts
            .iter()
            .map(|t| t.size_pt * 1_000.0)
            .fold(0.0_f64, f64::max);
        let [r, g, b, a] = premultiplied(list.background).map(|v| f64::from(v) / 255.0);
        self.scene = Some(Scene {
            world_anchor,
            background: wgpu::Color { r, g, b, a },
            grid: list.grid,
            max_text_cap_mgu,
            batches,
        });
        Ok(())
    }

    fn upload<T, P: bytemuck::Pod>(
        &self,
        batches: &mut Vec<Batch>,
        is_text: bool,
        pipeline: &wgpu::RenderPipeline,
        source: &[T],
        layer_of: impl Fn(&T) -> LayerGroup,
        pack: impl Fn(&T) -> P,
    ) -> SchemResult<()> {
        if source.is_empty() {
            return Ok(());
        }
        let limits = self.ctx.device.limits();
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size) as usize
            / size_of::<P>();
        if source.len() > limit {
            return Err(SchemError::ResourceLimit {
                resource: "GPU primitive count",
                actual: source.len(),
                limit,
            });
        }
        let mut packed = Vec::with_capacity(source.len());
        let mut ranges = Vec::new();
        for layer in LayerGroup::ORDER {
            let start = packed.len() as u32;
            packed.extend(source.iter().filter(|p| layer_of(p) == layer).map(&pack));
            let end = packed.len() as u32;
            if start != end {
                ranges.push((layer, start..end));
            }
        }
        let device = &self.ctx.device;
        let storage = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("schematic primitives"),
            contents: bytemuck::cast_slice(&packed),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("schematic geometry"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.camera.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: storage.as_entire_binding(),
                },
            ],
        });
        for (layer, instances) in ranges {
            batches.push(Batch {
                layer,
                is_text,
                instances,
                pipeline: pipeline.clone(),
                bindings: bindings.clone(),
            });
        }
        Ok(())
    }

    /// Submit directly into a single-sampled, viewport-sized Rgba8Unorm render attachment.
    /// This does not block or read back pixels. Only the 64-byte camera uniform changes.
    pub fn render_into_view(&mut self, view: &wgpu::TextureView, vp: &Viewport) -> SchemResult<()> {
        self.draw(view, vp).map(|_| ())
    }

    fn draw(&self, view: &wgpu::TextureView, vp: &Viewport) -> SchemResult<wgpu::SubmissionIndex> {
        vp.validate()?;
        let scene = self.scene.as_ref().ok_or_else(|| {
            SchemError::InvalidOp("upload a display list before rendering".into())
        })?;
        let tex = view.texture();
        if tex.width() != vp.width_px
            || tex.height() != vp.height_px
            || tex.format() != FORMAT
            || tex.sample_count() != 1
            || !tex.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(SchemError::InvalidOp(
                "expected a viewport-sized Rgba8Unorm render target".into(),
            ));
        }
        let camera = scene.camera(vp);
        self.ctx
            .queue
            .write_buffer(&self.camera, 0, bytemuck::bytes_of(&camera));
        let mut encoder = self.ctx.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("schematic"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(scene.background),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if camera.grid_step > 0.0 {
                pass.set_pipeline(&self.grid);
                pass.set_bind_group(0, &self.grid_bindings, &[]);
                pass.draw(0..3, 0..1);
            }
            let show_text = scene.max_text_cap_mgu / vp.mgu_per_px >= TEXT_LOD_MIN_PX;
            for batch in &scene.batches {
                if batch.is_text && !show_text {
                    continue;
                }
                pass.set_pipeline(&batch.pipeline);
                pass.set_bind_group(0, &batch.bindings, &[]);
                pass.draw(0..4, batch.instances.clone());
            }
        }
        Ok(self.ctx.queue.submit([encoder.finish()]))
    }

    fn target(&self, vp: &Viewport, readback: bool) -> SchemResult<wgpu::Texture> {
        vp.validate()?;
        let limit = self.ctx.device.limits().max_texture_dimension_2d;
        let dimension = vp.width_px.max(vp.height_px);
        if dimension > limit {
            return Err(SchemError::ResourceLimit {
                resource: "GPU texture dimension",
                actual: dimension as usize,
                limit: limit as usize,
            });
        }
        let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        if readback {
            usage |= wgpu::TextureUsages::COPY_SRC;
        }
        Ok(self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("schematic frame"),
            size: wgpu::Extent3d {
                width: vp.width_px,
                height: vp.height_px,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage,
            view_formats: &[],
        }))
    }

    fn wait(&self, submission: wgpu::SubmissionIndex) -> SchemResult<()> {
        self.ctx
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .map_err(|e| SchemError::Io(format!("GPU synchronization: {e}")))?;
        Ok(())
    }

    /// Render once, copy to a row-aligned staging buffer and return tightly packed RGBA8.
    pub fn render_rgba(&mut self, list: &DisplayList, vp: &Viewport) -> SchemResult<RgbaImage> {
        let texture = self.target(vp, true)?;
        self.upload_display_list(list)?;
        self.render_into_view(&texture.create_view(&Default::default()), vp)?;
        self.readback(&texture)
    }

    fn readback(&self, texture: &wgpu::Texture) -> SchemResult<RgbaImage> {
        let width = texture.width();
        let height = texture.height();
        let row = width * 4;
        let pitch = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let size = u64::from(pitch) * u64::from(height);
        let limit = self.ctx.device.limits().max_buffer_size;
        if size > limit {
            return Err(SchemError::ResourceLimit {
                resource: "GPU readback bytes",
                actual: size as usize,
                limit: limit as usize,
            });
        }
        let device = &self.ctx.device;
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("schematic readback"),
            size,
            mapped_at_creation: false,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pitch),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        let submission = self.ctx.queue.submit([encoder.finish()]);
        let slice = staging.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = tx.send(result);
        });
        self.wait(submission)?;
        rx.recv()
            .map_err(|e| SchemError::Io(format!("GPU callback: {e}")))?
            .map_err(|e| SchemError::Io(format!("GPU map: {e}")))?;
        let mapped = slice
            .get_mapped_range()
            .map_err(|e| SchemError::Io(format!("GPU readback: {e}")))?;
        let mut pixels = Vec::with_capacity(row as usize * height as usize);
        for bytes in mapped.chunks_exact(pitch as usize) {
            pixels.extend_from_slice(&bytes[..row as usize]);
        }
        drop(mapped);
        staging.unmap();
        if self
            .scene
            .as_ref()
            .is_some_and(|scene| scene.background.a < 1.0)
        {
            unpremultiply(&mut pixels);
        }
        Ok(RgbaImage {
            width,
            height,
            pixels,
        })
    }

    /// Measure interactive rendering with a single upload and a reusable texture.
    /// Every sample includes encoding, submission and synchronization with the GPU.
    pub fn bench_gpu_frames(
        &mut self,
        list: &DisplayList,
        vp: &Viewport,
        frames: usize,
    ) -> SchemResult<GpuBenchStats> {
        if frames == 0 {
            return Err(SchemError::InvalidOp(
                "benchmark requires at least one frame".into(),
            ));
        }
        let target = self.target(vp, false)?;
        let view = target.create_view(&Default::default());
        self.upload_display_list(list)?;
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(frames)
            .map_err(|e| SchemError::InvalidOp(format!("frame count: {e}")))?;
        for i in 0..frames {
            let angle = std::f64::consts::TAU * i as f64 / frames as f64;
            let (sin, cos) = angle.sin_cos();
            let mut frame = *vp;
            frame.center_mgu[0] += 0.035 * vp.width_px as f64 * vp.mgu_per_px * sin;
            frame.center_mgu[1] += 0.025 * vp.height_px as f64 * vp.mgu_per_px * cos;
            frame.mgu_per_px *= 1.0 + 0.075 * sin;
            let start = Instant::now();
            let submission = self.draw(&view, &frame)?;
            self.wait(submission)?;
            samples.push(start.elapsed().as_secs_f64() * 1_000.0);
        }
        samples.sort_unstable_by(f64::total_cmp);
        let percentile = |p: usize| samples[(frames * p).div_ceil(100) - 1];
        Ok(GpuBenchStats {
            p50_ms: percentile(50),
            p95_ms: percentile(95),
            mean_ms: samples.iter().sum::<f64>() / frames as f64,
            adapter_name: self.ctx.info.adapter_name.clone(),
            backend: self.ctx.info.backend.clone(),
        })
    }
}

fn pipeline(device: &wgpu::Device, label: &str, body: &str) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(format!("{}{body}", shaders::COMMON).into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: FORMAT,
                blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests {
    use rustschem_core::{PointI64, SchematicDb, WireRec};
    use rustschem_symbols::SymbolLibrary;

    use super::*;
    use crate::{
        RenderOptions, ThemePalette, build_display_list, compute_foreground_iou, render_cpu_rgba,
    };

    #[test]
    fn pan_and_zoom_reuse_uploaded_geometry_and_view() {
        let origin = 1_000_000_000_004_000;
        let mut db = SchematicDb::new("camera", None);
        db.add_wire(WireRec {
            p0: PointI64::new(origin - 40_000, -origin - 10_000),
            p1: PointI64::new(origin + 40_000, -origin + 10_000),
            bus_width: 1,
            locked: false,
            net_hint: None,
        });
        let list = build_display_list(
            &db,
            &SymbolLibrary::builtin(),
            &ThemePalette::paper_light(),
            &RenderOptions::default(),
        )
        .unwrap();
        let mut vp = Viewport::fit_bounds(list.bounds_mgu, 513, 319, 0.1);
        let mut renderer = GpuRenderer::new(GpuContext::new_headless().unwrap()).unwrap();
        let target = renderer.target(&vp, true).unwrap();
        let view = target.create_view(&Default::default());
        assert!(renderer.render_into_view(&view, &vp).is_err());
        renderer.upload_display_list(&list).unwrap();
        let mut previous = None;
        for scale in [180.0, 77.5, 335.0] {
            vp.mgu_per_px = scale;
            vp.center_mgu[0] += 321.25;
            vp.center_mgu[1] -= 170.5;
            renderer.render_into_view(&view, &vp).unwrap();
            let gpu = renderer.readback(&target).unwrap();
            let cpu = render_cpu_rgba(&list, &vp);
            assert!(compute_foreground_iou(&gpu, &cpu, list.background) >= 0.990);
            if let Some(last) = previous {
                assert!(gpu.pixels != last);
            }
            previous = Some(gpu.pixels);
        }
    }
}
