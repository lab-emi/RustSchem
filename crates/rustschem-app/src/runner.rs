// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Direct `winit 0.30` event loop + `wgpu 30` swapchain + zero-copy `egui-wgpu 0.37` host.
//!
//! * The schematic canvas renders through [`GpuRenderer::render_into_view`] into an offscreen
//!   `Rgba8Unorm` texture that `egui` samples in place (`register_native_texture`): no CPU
//!   readback, no copies. The display list is uploaded only when the scene is dirty; camera
//!   moves rewrite a 64-byte uniform.
//! * Idle discipline: the loop sleeps in `ControlFlow::Wait` and redraws only on window/input
//!   events, background completions (`EventLoopProxy`), `egui` animation deadlines, or
//!   [`WorkbenchState::needs_redraw`]. There is no busy loop.
//! * Trackpad pinch zooms around the cursor; wheel / two-finger scroll and drags pan & zoom via
//!   the Canvas tab; dropped files open in place.
//! * `--watch-focus <focus.json>` polls the file's mtime every 25 ms on a helper thread and
//!   pushes parsed cross-probe updates to the UI thread: semantic `rusteda.focus.v1` messages
//!   (echo-suppressed by `origin` / `seq`, resolved to instances and nets, eased camera glide) and
//!   legacy coordinate payloads. `Focus Layout` publishes to the same file, so the link with
//!   `RustLayout` is bidirectional.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use egui::TextureId;
use egui_dock::DockState;
use rustschem_core::{SchemError, SchemResult};
use rustschem_render::{GpuContext, GpuRenderer, Viewport};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowAttributes, WindowId};

use crate::cross_probe::{FocusMessage, FocusPayload, read_focus_payload};
use crate::panels::{
    DockTab, HostAction, ViewportBridge, all_tabs_dock_state, default_dock_state,
    draw_workbench_ui, execute_host_action, log, open_file, poll_background,
};
use crate::state::{
    CrossProbeFocus, LaunchConfig, SemanticFocusOutcome, WorkbenchState, load_cross_probe_focus,
};
use crate::theme::apply_theme;

/// Poll interval of the `--watch-focus` cross-probe file watcher.
pub const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Logical window size (points) used for the desktop window and headless frames.
pub const DEFAULT_WINDOW_POINTS: [f32; 2] = [1512.0, 982.0];

/// Pixels-per-point used by headless frames (Retina).
pub const HEADLESS_PIXELS_PER_POINT: f32 = 2.0;

/// Wakeup events delivered to the `winit` loop from helper threads.
#[derive(Debug, Clone)]
pub enum UserEvent {
    /// A background tuner / simulation run finished.
    BackgroundUpdate,
    /// The `--watch-focus` file changed and holds a legacy coordinate payload.
    FocusUpdated(Box<CrossProbeFocus>),
    /// The `--watch-focus` file changed and holds a `rusteda.focus.v1` semantic message.
    SemanticFocus(Box<FocusMessage>),
    /// The `--watch-focus` file changed but could not be parsed.
    FocusError(String),
    /// Host actions (native dialogs) are queued; run them outside the redraw handler.
    DrainActions,
}

// ---------------------------------------------------------------------------------------------
// `--watch-focus` mtime watcher
// ---------------------------------------------------------------------------------------------

/// File change fingerprint (`mtime`, `len`).
pub type FocusStamp = (SystemTime, u64);

/// `Some(stamp)` when `path`'s `(mtime, len)` changed since `last` (missing files: `None`).
fn changed_stamp(path: &Path, last: &mut Option<FocusStamp>) -> Option<FocusStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = (meta.modified().ok()?, meta.len());
    if *last == Some(stamp) {
        return None;
    }
    *last = Some(stamp);
    Some(stamp)
}

/// Check `path` once; returns the parsed legacy coordinate focus when its `(mtime, len)` changed
/// since `last`.
///
/// Missing files are ignored (the producer may not have written it yet). A `rusteda.focus.v1`
/// message is reported as an error here; [`poll_focus_payload`] accepts both formats.
pub fn poll_focus_file(
    path: &Path,
    last: &mut Option<FocusStamp>,
) -> Option<SchemResult<CrossProbeFocus>> {
    changed_stamp(path, last)?;
    Some(load_cross_probe_focus(path))
}

/// Check `path` once; returns the parsed semantic or legacy payload when it changed since `last`.
pub fn poll_focus_payload(
    path: &Path,
    last: &mut Option<FocusStamp>,
) -> Option<SchemResult<FocusPayload>> {
    changed_stamp(path, last)?;
    Some(read_focus_payload(path))
}

/// Background `--watch-focus` thread; stopped and joined on drop.
#[derive(Debug)]
pub struct FocusWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FocusWatcher {
    /// Spawn a watcher that polls `path` every [`FOCUS_POLL_INTERVAL`] and pushes updates
    /// through `proxy`.
    ///
    /// # Errors
    /// Returns [`SchemError::Io`] when the thread cannot be spawned.
    pub fn spawn(path: PathBuf, proxy: EventLoopProxy<UserEvent>) -> SchemResult<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("rustschem-watch-focus".into())
            .spawn(move || {
                let mut last = None;
                while !stop_flag.load(Ordering::Relaxed) {
                    if let Some(result) = poll_focus_payload(&path, &mut last) {
                        let event = match result {
                            Ok(FocusPayload::Semantic(msg)) => {
                                UserEvent::SemanticFocus(Box::new(msg))
                            }
                            Ok(FocusPayload::Legacy(focus)) => {
                                UserEvent::FocusUpdated(Box::new(focus))
                            }
                            Err(e) => UserEvent::FocusError(format!("{}: {e}", path.display())),
                        };
                        if proxy.send_event(event).is_err() {
                            break; // event loop closed
                        }
                    }
                    std::thread::sleep(FOCUS_POLL_INTERVAL);
                }
            })
            .map_err(|e| SchemError::Io(format!("watch-focus thread: {e}")))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for FocusWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GPU window host
// ---------------------------------------------------------------------------------------------

struct OffscreenTarget {
    // Owns the GPU allocation behind `view`.
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    tex_id: TextureId,
    width: u32,
    height: u32,
}

/// Result of one presented frame.
struct FrameOutcome {
    /// Redraw again right away (pending interaction settle or `egui` asked for it).
    immediate: bool,
    /// `egui` animation / tooltip deadline.
    repaint_after: Option<Duration>,
}

struct GpuWindowState {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    renderer: GpuRenderer,
    egui_ctx: egui::Context,
    egui_winit: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    canvas_target: Option<OffscreenTarget>,
    uploaded: bool,
    upload_generation: u64,
    last_rendered: Option<(Viewport, u64)>,
    gpu_info: String,
    title: String,
}

impl GpuWindowState {
    fn new(window: Arc<Window>, state: &WorkbenchState) -> SchemResult<Self> {
        let size = window.inner_size();
        let instance = Arc::new(wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_without_display_handle(),
        ));
        let surface = instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| SchemError::Io(format!("wgpu create_surface failed: {e}")))?;
        let adapter = Arc::new(
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            }))
            .map_err(|e| SchemError::Io(format!("no compatible GPU adapter: {e}")))?,
        );
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rustschem-app-device"),
            required_features: wgpu::Features::empty(),
            required_limits: adapter.limits(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        }))
        .map_err(|e| SchemError::Io(format!("wgpu request_device failed: {e}")))?;
        let device = Arc::new(device);
        let queue = Arc::new(queue);

        let caps = surface.get_capabilities(&adapter);
        // Non-sRGB swapchain: egui composites in gamma space, matching the Rgba8Unorm canvas.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| SchemError::Io("surface reports no texture formats".into()))?;
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &surface_config);

        let gpu_ctx =
            GpuContext::from_external(instance, adapter, Arc::clone(&device), Arc::clone(&queue));
        let gpu_info = format!("{} ({})", gpu_ctx.info.adapter_name, gpu_ctx.info.backend);
        let renderer = GpuRenderer::new(gpu_ctx)?;

        let egui_ctx = egui::Context::default();
        apply_theme(&egui_ctx, state.theme);
        let egui_winit = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer =
            egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());

        Ok(Self {
            window,
            surface,
            surface_config,
            device,
            queue,
            renderer,
            egui_ctx,
            egui_winit,
            egui_renderer,
            canvas_target: None,
            uploaded: false,
            upload_generation: 0,
            last_rendered: None,
            gpu_info,
            title: String::new(),
        })
    }

    /// (Re)create the offscreen canvas texture at `w x h` physical pixels; the `egui` texture id
    /// stays stable across resizes.
    fn ensure_canvas_target(&mut self, w: u32, h: u32) -> TextureId {
        let limit = self.device.limits().max_texture_dimension_2d.max(1);
        let (w, h) = (w.clamp(1, limit), h.clamp(1, limit));
        if let Some(t) = &self.canvas_target {
            if t.width == w && t.height == h {
                return t.tex_id;
            }
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rustschem-canvas-offscreen"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let tex_id = match self.canvas_target.take() {
            Some(old) => {
                self.egui_renderer.update_egui_texture_from_wgpu_texture(
                    &self.device,
                    &view,
                    wgpu::FilterMode::Linear,
                    old.tex_id,
                );
                old.tex_id
            }
            None => self.egui_renderer.register_native_texture(
                &self.device,
                &view,
                wgpu::FilterMode::Linear,
            ),
        };
        self.canvas_target = Some(OffscreenTarget {
            _texture: texture,
            view,
            tex_id,
            width: w,
            height: h,
        });
        self.last_rendered = None;
        tex_id
    }

    fn resize_surface(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    /// Upload the display list when the scene changed, then re-render the canvas texture only
    /// if the camera, size, or scene generation changed.
    fn update_canvas(
        &mut self,
        state: &mut WorkbenchState,
        bridge: &mut ViewportBridge,
        dl_rebuilt_in_ui: bool,
    ) {
        let Some([w, h]) = bridge.viewport_rect_px else {
            return;
        };
        let tex_id = self.ensure_canvas_target(w, h);
        bridge.texture_id = Some(tex_id);
        let Some(target) = &self.canvas_target else {
            return;
        };
        bridge.texture_size_px = [target.width, target.height];

        let needs_upload = !self.uploaded
            || dl_rebuilt_in_ui
            || state.scene_dirty
            || state.cached_display_list.is_none();
        if needs_upload {
            let uploaded = match state.rebuild_display_list_if_dirty() {
                Ok(dl) => self.renderer.upload_display_list(dl),
                Err(e) => Err(e),
            };
            match uploaded {
                Ok(()) => {
                    self.uploaded = true;
                    self.upload_generation = self.upload_generation.wrapping_add(1);
                }
                Err(e) => {
                    state.status_banner = format!("GPU upload failed: {e}");
                    return;
                }
            }
        }
        if !self.uploaded {
            return;
        }
        let vp = state.camera.to_viewport(target.width, target.height);
        if self.last_rendered == Some((vp, self.upload_generation)) {
            return;
        }
        let t0 = Instant::now();
        match self.renderer.render_into_view(&target.view, &vp) {
            Ok(()) => {
                self.last_rendered = Some((vp, self.upload_generation));
                bridge.last_gpu_frame_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            }
            Err(e) => state.status_banner = format!("GPU render failed: {e}"),
        }
    }

    fn render_frame(
        &mut self,
        state: &mut WorkbenchState,
        dock: &mut DockState<DockTab>,
        bridge: &mut ViewportBridge,
    ) -> FrameOutcome {
        bridge.gpu_info.clone_from(&self.gpu_info);
        let camera_before = state.camera;
        let dl_dirty_before = state.scene_dirty || state.cached_display_list.is_none();

        let raw_input = self.egui_winit.take_egui_input(&self.window);
        let mut full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            draw_workbench_ui(ui, state, dock, bridge);
        });
        bridge.theme_changed = false;
        self.egui_winit
            .handle_platform_output(&self.window, full_output.platform_output.clone());

        // Changes made late in the pass (e.g. a click in a tab drawn after the canvas) need one
        // settling frame so overlays and the GPU texture agree.
        let settle = state.camera != camera_before || state.scene_dirty;
        let dl_rebuilt_in_ui = dl_dirty_before && !state.scene_dirty;
        self.update_canvas(state, bridge, dl_rebuilt_in_ui);

        let paint_jobs = self.egui_ctx.tessellate(
            std::mem::take(&mut full_output.shapes),
            full_output.pixels_per_point,
        );
        for (id, deltas) in std::mem::take(&mut full_output.textures_delta.set) {
            for delta in &deltas {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, id, delta);
            }
        }
        let textures_to_free = std::mem::take(&mut full_output.textures_delta.free);
        let repaint_after = full_output
            .viewport_output
            .values()
            .map(|v| v.repaint_delay)
            .min()
            .filter(|d| *d < Duration::from_secs(10));

        let surface_tex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.surface_config);
                for id in &textures_to_free {
                    self.egui_renderer.free_texture(id);
                }
                return FrameOutcome {
                    immediate: true,
                    repaint_after,
                };
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                for id in &textures_to_free {
                    self.egui_renderer.free_texture(id);
                }
                return FrameOutcome {
                    immediate: false,
                    repaint_after,
                };
            }
        };
        let surface_view = surface_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point: full_output.pixels_per_point,
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rustschem-egui-encoder"),
            });
        let extra_cmds = self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &paint_jobs,
            &screen,
        );
        let clear = state.theme.ui_palette().panel.to_normalized_gamma_f32();
        {
            let rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustschem-swapchain-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &surface_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(clear[0]),
                            g: f64::from(clear[1]),
                            b: f64::from(clear[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut rpass = rpass.forget_lifetime();
            self.egui_renderer.render(&mut rpass, &paint_jobs, &screen);
        }
        self.queue.submit(
            extra_cmds
                .into_iter()
                .chain(std::iter::once(encoder.finish())),
        );
        self.window.pre_present_notify();
        self.queue.present(surface_tex);
        for id in &textures_to_free {
            self.egui_renderer.free_texture(id);
        }

        FrameOutcome {
            immediate: settle || repaint_after == Some(Duration::ZERO),
            repaint_after,
        }
    }

    fn sync_title(&mut self, state: &WorkbenchState) {
        let file = state
            .current_file
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            .unwrap_or("untitled");
        let title = format!(
            "{}{} - RustSchem",
            file,
            if state.dirty { " *" } else { "" }
        );
        if title != self.title {
            self.window.set_title(&title);
            self.title = title;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Application
// ---------------------------------------------------------------------------------------------

struct WorkbenchApp {
    state: WorkbenchState,
    dock: DockState<DockTab>,
    bridge: ViewportBridge,
    gpu: Option<GpuWindowState>,
    proxy: EventLoopProxy<UserEvent>,
    init_error: Option<SchemError>,
    repaint_at: Option<Instant>,
    _focus_watcher: Option<FocusWatcher>,
}

impl WorkbenchApp {
    fn request_redraw(&self) {
        if let Some(gpu) = &self.gpu {
            gpu.window.request_redraw();
        }
    }

    /// `true` when there are no unsaved edits or the user agreed to discard them.
    fn confirm_discard(&self) -> bool {
        if !self.state.dirty {
            return true;
        }
        let mut dialog = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Unsaved changes")
            .set_description("The schematic has unsaved changes. Quit without saving?")
            .set_buttons(rfd::MessageButtons::YesNo);
        if let Some(gpu) = &self.gpu {
            dialog = dialog.set_parent(gpu.window.as_ref());
        }
        dialog.show() == rfd::MessageDialogResult::Yes
    }

    fn drain_actions(&mut self, event_loop: &ActiveEventLoop) {
        let actions = self.bridge.take_actions();
        if actions.is_empty() {
            return;
        }
        let window = self.gpu.as_ref().map(|g| Arc::clone(&g.window));
        let new_dialog = |title: &str| {
            let dialog = rfd::FileDialog::new().set_title(title);
            match &window {
                Some(w) => dialog.set_parent(w.as_ref()),
                None => dialog,
            }
        };
        for action in actions {
            let quit = if action == HostAction::Quit {
                self.confirm_discard()
            } else {
                execute_host_action(&mut self.state, &mut self.bridge, action, &new_dialog)
            };
            if quit {
                event_loop.exit();
                return;
            }
        }
        self.request_redraw();
    }
}

/// Whether a window event is forwarded to `egui-winit`.
///
/// Pinch is handled by the host as a cursor-anchored camera zoom (forwarding it would zoom
/// twice). `RedrawRequested` is the host's own paint request: egui-winit answers it with
/// `repaint: true`, so echoing that back would redraw forever instead of idling.
fn forward_to_egui(event: &WindowEvent) -> bool {
    !matches!(
        event,
        WindowEvent::PinchGesture { .. } | WindowEvent::RedrawRequested
    )
}

impl ApplicationHandler<UserEvent> for WorkbenchApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gpu.is_some() {
            return;
        }
        let attrs = WindowAttributes::default()
            .with_title("RustSchem")
            .with_inner_size(LogicalSize::new(
                f64::from(DEFAULT_WINDOW_POINTS[0]),
                f64::from(DEFAULT_WINDOW_POINTS[1]),
            ));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.init_error = Some(SchemError::Io(format!("window creation failed: {e}")));
                event_loop.exit();
                return;
            }
        };
        match GpuWindowState::new(window, &self.state) {
            Ok(mut gpu) => {
                log(&mut self.state, format!("[gpu] {}", gpu.gpu_info));
                gpu.sync_title(&self.state);
                gpu.window.request_redraw();
                self.gpu = Some(gpu);
            }
            Err(e) => {
                self.init_error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::BackgroundUpdate => {
                poll_background(&mut self.state, &mut self.bridge);
            }
            UserEvent::FocusUpdated(focus) => {
                let [w, h] = self.bridge.viewport_rect_px.unwrap_or([1600, 1000]);
                let msg = focus
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("{} highlight(s)", focus.highlights.len()));
                self.state
                    .apply_cross_probe_focus(*focus, f64::from(w), f64::from(h));
                log(&mut self.state, format!("[focus] {msg}"));
            }
            UserEvent::SemanticFocus(msg) => {
                let [w, h] = self.bridge.viewport_rect_px.unwrap_or([1600, 1000]);
                match self
                    .state
                    .apply_semantic_focus(&msg, f64::from(w), f64::from(h))
                {
                    // Our own `Focus Layout` publication read back from the shared file.
                    SemanticFocusOutcome::Ignored(_) => {}
                    SemanticFocusOutcome::Applied { .. } => {
                        let line = format!(
                            "[focus] {} #{}: {}",
                            msg.origin,
                            msg.seq,
                            msg.describe_targets()
                        );
                        log(&mut self.state, line);
                    }
                }
            }
            UserEvent::FocusError(e) => {
                self.state.status_banner = format!("watch-focus: {e}");
                log(&mut self.state, format!("[focus] {e}"));
                self.state.redraw_needed = true;
            }
            UserEvent::DrainActions => self.drain_actions(event_loop),
        }
        if self.state.needs_redraw() {
            self.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        if forward_to_egui(&event) {
            let resp = gpu.egui_winit.on_window_event(&gpu.window, &event);
            if resp.repaint {
                gpu.window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested => {
                if self.confirm_discard() {
                    event_loop.exit();
                }
            }
            WindowEvent::Resized(size) => {
                gpu.resize_surface(size.width, size.height);
                gpu.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let size = gpu.window.inner_size();
                gpu.resize_surface(size.width, size.height);
                gpu.window.request_redraw();
            }
            WindowEvent::PinchGesture { delta, .. } => {
                let over_canvas = match (
                    self.bridge.canvas_rect,
                    gpu.egui_ctx.input(|i| i.pointer.latest_pos()),
                ) {
                    (Some(rect), Some(pos)) => rect.contains(pos),
                    _ => true,
                };
                if over_canvas && delta.is_finite() {
                    let [w, h] = self.bridge.viewport_rect_px.unwrap_or([1600, 1000]);
                    let (wf, hf) = (f64::from(w), f64::from(h));
                    let (cx, cy) = self.bridge.last_cursor_px.unwrap_or((wf * 0.5, hf * 0.5));
                    let factor = delta.exp().clamp(0.5, 2.0);
                    self.state.camera.zoom_at_screen_px(factor, cx, cy, wf, hf);
                    self.state.redraw_needed = true;
                    gpu.window.request_redraw();
                }
            }
            WindowEvent::HoveredFile(path) => {
                self.state.status_banner = format!("Drop to open {}", path.display());
                gpu.window.request_redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                self.state.status_banner.clear();
                gpu.window.request_redraw();
            }
            WindowEvent::DroppedFile(path) => {
                open_file(&mut self.state, &mut self.bridge, &path);
                gpu.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.repaint_at = None;
                poll_background(&mut self.state, &mut self.bridge);
                let gliding = self.state.advance_camera_glide(Instant::now());
                let outcome = gpu.render_frame(&mut self.state, &mut self.dock, &mut self.bridge);
                gpu.sync_title(&self.state);
                self.state.clear_redraw_flag();
                if !self.bridge.pending_actions.is_empty() {
                    let _ = self.proxy.send_event(UserEvent::DrainActions);
                }
                if outcome.immediate || gliding || self.state.needs_redraw() {
                    gpu.window.request_redraw();
                    event_loop.set_control_flow(ControlFlow::Wait);
                } else if let Some(delay) = outcome.repaint_after {
                    let at = Instant::now() + delay;
                    self.repaint_at = Some(at);
                    event_loop.set_control_flow(ControlFlow::WaitUntil(at));
                } else {
                    // Fully idle: sleep until the next OS / proxy event (0% CPU and GPU).
                    event_loop.set_control_flow(ControlFlow::Wait);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if poll_background(&mut self.state, &mut self.bridge) {
            self.request_redraw();
        }
        if let Some(at) = self.repaint_at {
            if Instant::now() >= at {
                self.repaint_at = None;
                self.request_redraw();
                event_loop.set_control_flow(ControlFlow::Wait);
            }
        }
    }
}

/// Launch the interactive `RustSchem` desktop workbench window (`rustschem view`).
///
/// # Errors
/// Returns [`SchemError::Io`] when the event loop, window, or `wgpu` surface cannot be created,
/// or when the `--watch-focus` thread cannot be spawned.
pub fn run_app(config: LaunchConfig) -> SchemResult<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| SchemError::Io(format!("event loop creation failed: {e}")))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();

    let initial_file = config.initial_file.clone();
    let watch_focus = config.watch_focus.clone();
    let mut state = WorkbenchState::new(config);
    let mut bridge = ViewportBridge::default();
    let wake = proxy.clone();
    bridge.wakeup = Some(Arc::new(move || {
        let _ = wake.send_event(UserEvent::BackgroundUpdate);
    }));
    match initial_file {
        Some(path) => open_file(&mut state, &mut bridge, &path),
        None => bridge.fit_pending = true,
    }
    let focus_watcher = match watch_focus {
        Some(path) => {
            log(
                &mut state,
                format!(
                    "[focus] watching {} every {} ms",
                    path.display(),
                    FOCUS_POLL_INTERVAL.as_millis()
                ),
            );
            Some(FocusWatcher::spawn(path, proxy.clone())?)
        }
        None => None,
    };

    let mut app = WorkbenchApp {
        state,
        dock: default_dock_state(),
        bridge,
        gpu: None,
        proxy,
        init_error: None,
        repaint_at: None,
        _focus_watcher: focus_watcher,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| SchemError::Io(format!("event loop exited with error: {e}")))?;
    match app.init_error.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------------------------
// Headless drivers (tests, CI, screenshots)
// ---------------------------------------------------------------------------------------------

fn headless_input() -> egui::RawInput {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(DEFAULT_WINDOW_POINTS[0], DEFAULT_WINDOW_POINTS[1]),
        )),
        ..Default::default()
    };
    if let Some(info) = input.viewports.get_mut(&egui::ViewportId::ROOT) {
        info.native_pixels_per_point = Some(HEADLESS_PIXELS_PER_POINT);
    } else {
        input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: Some(HEADLESS_PIXELS_PER_POINT),
                ..Default::default()
            },
        );
    }
    input
}

/// Run complete headless workbench frames with an explicit dock layout and return the final
/// frame's output together with its tessellated primitives.
///
/// Three passes run on one `egui` context so windows finish their sizing pass and paint.
pub fn drive_panels_frame_headless_with_dock(
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
) -> (egui::FullOutput, Vec<egui::ClippedPrimitive>) {
    let mut bridge = ViewportBridge {
        fit_pending: true,
        ..Default::default()
    };
    drive_headless_frames(state, dock, &mut bridge, &[], 3)
}

/// Run `passes` headless frames on one `egui` context with a caller-owned
/// [`ViewportBridge`]; `events` (keys, pointer, text) are injected into the
/// first pass only. Returns the final frame's output and tessellation.
pub fn drive_headless_frames(
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
    bridge: &mut ViewportBridge,
    events: &[egui::Event],
    passes: usize,
) -> (egui::FullOutput, Vec<egui::ClippedPrimitive>) {
    let ctx = egui::Context::default();
    apply_theme(&ctx, state.theme);
    let mut output = egui::FullOutput::default();
    for pass in 0..passes.max(1) {
        output.textures_delta.clear();
        let mut input = headless_input();
        if pass == 0 {
            input.events = events.to_vec();
        }
        output = ctx.run_ui(input, |ui| {
            draw_workbench_ui(ui, state, dock, bridge);
        });
    }
    output.textures_delta.clear();
    let primitives = ctx.tessellate(output.shapes.clone(), output.pixels_per_point);
    (output, primitives)
}

/// Run a complete headless frame of the workbench UI with all seven dock tabs visible
/// (no window, no GPU) and return the `egui` output for verification.
pub fn drive_panels_frame_headless(state: &mut WorkbenchState) -> egui::FullOutput {
    let mut dock = all_tabs_dock_state();
    drive_panels_frame_headless_with_dock(state, &mut dock).0
}

/// Concatenate every text run painted in `shapes` (newline-separated), for headless assertions.
#[must_use]
pub fn collect_painted_text(shapes: &[egui::epaint::ClippedShape]) -> String {
    fn walk(shape: &egui::Shape, out: &mut String) {
        match shape {
            egui::Shape::Text(t) => {
                out.push_str(t.galley.text());
                out.push('\n');
            }
            egui::Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    for clipped in shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// Geometry and text statistics of a headless frame (lets callers assert without naming `egui`
/// types).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeadlessFrameSummary {
    /// Clipped shapes emitted by the frame.
    pub shape_count: usize,
    /// Tessellated clipped primitives.
    pub primitive_count: usize,
    /// Tessellated mesh vertices.
    pub vertex_count: usize,
    /// Tessellated mesh indices.
    pub index_count: usize,
    /// All painted text runs, newline-separated.
    pub text: String,
}

/// Summarize a headless frame produced by [`drive_panels_frame_headless_with_dock`].
#[must_use]
pub fn summarize_headless_frame(
    output: &egui::FullOutput,
    primitives: &[egui::ClippedPrimitive],
) -> HeadlessFrameSummary {
    let (vertex_count, index_count) =
        primitives
            .iter()
            .fold((0, 0), |(v, i), p| match &p.primitive {
                egui::epaint::Primitive::Mesh(mesh) => {
                    (v + mesh.vertices.len(), i + mesh.indices.len())
                }
                egui::epaint::Primitive::Callback(_) => (v, i),
            });
    HeadlessFrameSummary {
        shape_count: output.shapes.len(),
        primitive_count: primitives.len(),
        vertex_count,
        index_count,
        text: collect_painted_text(&output.shapes),
    }
}

/// Drive headless frames with `dock` and summarize the final one.
pub fn drive_headless_summary(
    state: &mut WorkbenchState,
    dock: &mut DockState<DockTab>,
) -> HeadlessFrameSummary {
    let (output, primitives) = drive_panels_frame_headless_with_dock(state, dock);
    summarize_headless_frame(&output, &primitives)
}

/// The default dock layout with `tab` brought to the front of its leaf (per-tab headless sweeps).
#[must_use]
pub fn dock_with_active_tab(tab: DockTab) -> DockState<DockTab> {
    let mut dock = default_dock_state();
    if let Some(path) = dock.find_tab(&tab) {
        let _ = dock.set_active_tab(path);
    }
    dock
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redraw_requests_are_not_echoed_into_egui() {
        assert!(!forward_to_egui(&WindowEvent::RedrawRequested));
        assert!(forward_to_egui(&WindowEvent::Focused(true)));
        assert!(forward_to_egui(&WindowEvent::CloseRequested));
    }

    #[test]
    fn focus_poll_ignores_missing_files() {
        let mut last = None;
        let missing = std::env::temp_dir().join("rustschem-no-such-focus-file.json");
        assert!(poll_focus_file(&missing, &mut last).is_none());
        assert!(poll_focus_payload(&missing, &mut last).is_none());
        assert!(last.is_none());
    }
}
