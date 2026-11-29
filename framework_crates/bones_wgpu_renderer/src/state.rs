use std::sync::Arc;

use bones_framework::{
    glam::{UVec2, Vec2},
    prelude as bones,
};
use egui_wgpu::ScreenDescriptor;
use wgpu::util::DeviceExt;
use winit::window::{Fullscreen, Window};

use crate::{
    atlas_pool::{self, AtlasPool},
    camera::{sorted_visible_sessions_into, CameraTransform},
    convert,
    dynamic_storage::DynamicBuffer,
    frame::{self, FrameScratch, SessionDrawCmd},
    line,
    pipeline::{self, PipelineCache, INDICES, VERTICES},
    ui::{self, default_load_progress, EguiRenderer},
    LoadingContext,
};

pub enum AcquireOutcome {
    Acquired(wgpu::SurfaceTexture),
    Skip,
    OutOfMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderOutcome {
    Rendered,
    Minimized,
    Skipped,
    OutOfMemory,
}

fn asset_load_status(game: &mut bones::Game) {
    let Some(asset_server) = game.get_shared_resource::<bones::AssetServer>() else {
        return;
    };
    let Some(ctx) = game.get_shared_resource::<bones::EguiCtx>() else {
        return;
    };
    let Some(mut function) = game.get_shared_resource_mut::<LoadingContext>() else {
        default_load_progress(&asset_server, &ctx);
        return;
    };

    if asset_server.load_progress.is_finished() {
        return;
    }

    if let Some(function) = &mut function.0 {
        (function)(&asset_server, &ctx);
    } else {
        default_load_progress(&asset_server, &ctx);
    }
}

fn key_event_triggered(game: &bones::Game, key: bones::KeyCode, pressed: bool) -> bool {
    game.get_shared_resource::<bones::KeyboardInputs>()
        .is_some_and(|k| {
            k.key_events
                .iter()
                .any(|e| e.key_code.option() == Some(key) && e.button_state.pressed() == pressed)
        })
}

fn resolve_present_mode(
    requested: wgpu::PresentMode,
    supported: &[wgpu::PresentMode],
) -> (wgpu::PresentMode, bool) {
    match requested {
        wgpu::PresentMode::AutoVsync => {
            let mode = [wgpu::PresentMode::FifoRelaxed, wgpu::PresentMode::Fifo]
                .into_iter()
                .find(|m| supported.contains(m))
                .unwrap_or(wgpu::PresentMode::Fifo);
            (mode, false)
        }
        wgpu::PresentMode::AutoNoVsync => {
            let mode = [
                wgpu::PresentMode::Immediate,
                wgpu::PresentMode::Mailbox,
                wgpu::PresentMode::Fifo,
            ]
            .into_iter()
            .find(|m| supported.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
            (mode, false)
        }
        explicit if supported.contains(&explicit) => (explicit, false),
        _ => {
            let fallback = [wgpu::PresentMode::FifoRelaxed, wgpu::PresentMode::Fifo]
                .into_iter()
                .find(|m| supported.contains(m))
                .unwrap_or(wgpu::PresentMode::Fifo);
            (fallback, true)
        }
    }
}

fn should_reconfigure_on_suboptimal(
    current_size: winit::dpi::PhysicalSize<u32>,
    configured_size: winit::dpi::PhysicalSize<u32>,
    last_suboptimal_reconfigure_size: &mut Option<winit::dpi::PhysicalSize<u32>>,
) -> bool {
    if current_size != configured_size || *last_suboptimal_reconfigure_size != Some(current_size) {
        *last_suboptimal_reconfigure_size = Some(current_size);
        true
    } else {
        false
    }
}

pub struct State {
    pub egui_renderer: EguiRenderer,
    pub pipelines: PipelineCache,
    pub line_buffers: line::LineBuffers,
    pub atlas_pool: AtlasPool,
    pub dynamic_storage: DynamicBuffer,
    pub camera_dynamic_uniform: DynamicBuffer,
    pub vertex_buffer: wgpu::Buffer,
    pub index_buffer: wgpu::Buffer,
    pub frame_scratch: FrameScratch,
    pub surface: wgpu::Surface<'static>,
    pub surface_format: wgpu::TextureFormat,
    pub present_mode: wgpu::PresentMode,
    pub supported_present_modes: Vec<wgpu::PresentMode>,
    pub size: winit::dpi::PhysicalSize<u32>,
    needs_reconfigure: bool,
    suboptimal_reconfigured_size: Option<winit::dpi::PhysicalSize<u32>>,
    logged_present_mode: Option<wgpu::PresentMode>,
    egui_scale_factor: f32,
    egui_fonts_loaded: bool,
    preload_assets: bool,
    pixel_art: bool,
    debug_hotkeys: bool,
    debug_atlas_idx: Option<usize>,
    saved_session_states: Option<Vec<(bones::Ustr, bool, bool)>>,
    start_time: bones::Instant,
    pub queue: Arc<wgpu::Queue>,
    pub device: Arc<wgpu::Device>,
    pub window: Arc<Window>,
}

impl State {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        window: Arc<Window>,
        surface: wgpu::Surface<'static>,
        surface_caps: wgpu::SurfaceCapabilities,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        pixel_art: bool,
        preload_assets: bool,
        present_mode: wgpu::PresentMode,
        debug_hotkeys: bool,
    ) -> Option<Self> {
        let surface_format = surface_caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .or_else(|| surface_caps.formats.first().copied())?;

        let size = window.inner_size();
        let supported_present_modes = surface_caps.present_modes;
        let view_format = surface_format.add_srgb_suffix();

        let (texture_layout, storage_layout, camera_layout) =
            pipeline::create_bind_group_layouts(&device);
        let texture_layout = Arc::new(texture_layout);
        let storage_layout = Arc::new(storage_layout);
        let camera_layout = Arc::new(camera_layout);

        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Quad Vertex Buffer"),
            contents: bytemuck::cast_slice(VERTICES),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Quad Index Buffer"),
            contents: bytemuck::cast_slice(INDICES),
            usage: wgpu::BufferUsages::INDEX,
        });

        let camera_entry_size =
            std::num::NonZeroU64::new(std::mem::size_of::<CameraTransform>() as u64);
        let dynamic_storage = DynamicBuffer::new(
            &device,
            storage_layout.clone(),
            1024,
            wgpu::BufferUsages::STORAGE,
        );
        let camera_dynamic_uniform = DynamicBuffer::new_with_binding_size(
            &device,
            camera_layout.clone(),
            1024,
            wgpu::BufferUsages::STORAGE,
            camera_entry_size,
        );

        let pipelines = PipelineCache::new(
            &device,
            &texture_layout,
            &storage_layout,
            &camera_layout,
            view_format,
        );
        let atlas_pool = AtlasPool::new(&device, &texture_layout, (4096, 4096), 64, pixel_art);
        let egui_renderer = EguiRenderer::new(&device, view_format, None, 1, &window);
        let line_buffers = line::LineBuffers::new(&device);

        let mut state = Self {
            egui_renderer,
            pipelines,
            line_buffers,
            atlas_pool,
            dynamic_storage,
            camera_dynamic_uniform,
            vertex_buffer,
            index_buffer,
            frame_scratch: FrameScratch::new(),
            surface,
            surface_format,
            present_mode,
            supported_present_modes,
            size,
            needs_reconfigure: true,
            suboptimal_reconfigured_size: None,
            logged_present_mode: None,
            egui_scale_factor: 1.0,
            egui_fonts_loaded: false,
            preload_assets,
            pixel_art,
            debug_hotkeys,
            debug_atlas_idx: None,
            saved_session_states: None,
            start_time: bones::Instant::now(),
            queue,
            device,
            window,
        };
        state.configure_surface();
        Some(state)
    }

    pub fn is_minimized(&self) -> bool {
        self.size.width == 0 || self.size.height == 0
    }

    pub fn configure_surface(&mut self) {
        if self.size.width == 0 || self.size.height == 0 {
            self.needs_reconfigure = true;
            return;
        }
        let max_dim = self.device.limits().max_texture_dimension_2d.max(1);
        let width = self.size.width.min(max_dim);
        let height = self.size.height.min(max_dim);
        let (present_mode, fell_back_from_unsupported) =
            resolve_present_mode(self.present_mode, &self.supported_present_modes);

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: self.surface_format,
            view_formats: vec![self.surface_format.add_srgb_suffix()],
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            width,
            height,
            desired_maximum_frame_latency: 2,
            present_mode,
        };
        self.surface.configure(&self.device, &surface_config);
        self.needs_reconfigure = false;

        if self.logged_present_mode != Some(present_mode) {
            if fell_back_from_unsupported {
                tracing::warn!(
                    "Requested present mode {:?} is not supported by surface (available: {:?}); falling back to {:?}",
                    self.present_mode,
                    self.supported_present_modes,
                    present_mode,
                );
            }
            let vsync = !matches!(
                self.present_mode,
                wgpu::PresentMode::AutoNoVsync
                    | wgpu::PresentMode::Immediate
                    | wgpu::PresentMode::Mailbox
            );
            tracing::info!(
                vsync,
                requested_present_mode = ?self.present_mode,
                selected_present_mode = ?present_mode,
                available_present_modes = ?self.supported_present_modes,
                "Configured wgpu surface present mode"
            );
            self.logged_present_mode = Some(present_mode);
        }
    }

    pub fn resize(&mut self, new_size: winit::dpi::PhysicalSize<u32>) {
        if new_size == self.size && !self.needs_reconfigure {
            return;
        }
        self.size = new_size;
        self.suboptimal_reconfigured_size = None;
        if new_size.width == 0 || new_size.height == 0 {
            self.needs_reconfigure = true;
            return;
        }
        self.configure_surface();
    }

    pub fn sync_window_state(&self, game: &mut bones::Game) {
        if let Some(mut bones_window) = game.get_shared_resource_mut::<bones::Window>() {
            let inner_size = self.window.inner_size();
            if inner_size.width > 0 && inner_size.height > 0 {
                let logical: winit::dpi::LogicalSize<f32> =
                    inner_size.to_logical(self.window.scale_factor());
                bones_window.size = Vec2::new(logical.width, logical.height);
            }
            bones_window.focused = self.window.has_focus();

            let want_fullscreen = bones_window.fullscreen;
            let is_fullscreen = self.window.fullscreen().is_some();
            if want_fullscreen && !is_fullscreen {
                self.window
                    .set_fullscreen(Some(Fullscreen::Borderless(self.window.current_monitor())));
            } else if !want_fullscreen && is_fullscreen {
                self.window.set_fullscreen(None);
            }
        }
    }

    pub fn reattach_surface(
        &mut self,
        game: &mut bones::Game,
        surface: wgpu::Surface<'static>,
        cap: wgpu::SurfaceCapabilities,
    ) -> bool {
        let Some(new_format) = cap
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .or_else(|| cap.formats.first().copied())
        else {
            tracing::error!("Recreated surface reported no supported texture formats");
            return false;
        };

        let format_changed = new_format.add_srgb_suffix() != self.surface_format.add_srgb_suffix();
        self.surface = surface;
        self.surface_format = new_format;
        self.supported_present_modes = cap.present_modes;
        self.size = self.window.inner_size();
        self.needs_reconfigure = true;
        self.suboptimal_reconfigured_size = None;
        self.logged_present_mode = None;

        if format_changed {
            let view_format = self.surface_format.add_srgb_suffix();
            self.pipelines.rebuild_for_format(
                &self.device,
                &self.dynamic_storage.layout,
                &self.camera_dynamic_uniform.layout,
                view_format,
            );
            self.egui_renderer =
                EguiRenderer::new(&self.device, view_format, None, 1, &self.window);
            self.egui_fonts_loaded = false;
            if let Some(mut egui_textures) = game.get_shared_resource_mut::<bones::EguiTextures>() {
                egui_textures.clear_all();
            }
            ui::setup_egui(game, &self.egui_renderer.context().clone());
            ui::attach_lazy_egui_loader(
                game,
                self.egui_renderer.context(),
                &self.device,
                self.pixel_art,
            );
        }

        self.configure_surface();
        true
    }

    fn sync_egui_scale_factor(&mut self, game: &bones::Game) {
        for &session_name in &self.frame_scratch.visible_sessions {
            if let Some(session) = game.sessions.get(session_name) {
                if let Some(settings) = session.world.get_resource::<bones::EguiSettings>() {
                    if settings.scale.is_finite() && settings.scale > 0.0 {
                        self.egui_scale_factor = settings.scale as f32;
                    }
                }
            }
        }
    }

    fn sync_size_from_window(&mut self) {
        let inner = self.window.inner_size();
        if inner.width > 0 && inner.height > 0 {
            self.size = inner;
        }
    }

    fn acquire_surface_texture(&mut self) -> AcquireOutcome {
        if self.needs_reconfigure {
            self.sync_size_from_window();
            self.configure_surface();
        }
        if self.is_minimized() {
            return AcquireOutcome::Skip;
        }

        profiling::scope!("renderer::acquire_surface");
        match self.surface.get_current_texture() {
            Ok(texture) => {
                if texture.suboptimal {
                    let current_size = self.window.inner_size();
                    if should_reconfigure_on_suboptimal(
                        current_size,
                        self.size,
                        &mut self.suboptimal_reconfigured_size,
                    ) {
                        self.needs_reconfigure = true;
                    }
                } else {
                    self.suboptimal_reconfigured_size = None;
                }
                AcquireOutcome::Acquired(texture)
            }
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.suboptimal_reconfigured_size = None;
                self.sync_size_from_window();
                self.configure_surface();
                AcquireOutcome::Skip
            }
            Err(wgpu::SurfaceError::Timeout) => {
                tracing::warn!("Timed out acquiring next swapchain texture");
                let inner = self.window.inner_size();
                if inner.width > 0 && inner.height > 0 && inner != self.size {
                    self.size = inner;
                    self.needs_reconfigure = true;
                }
                AcquireOutcome::Skip
            }
            Err(wgpu::SurfaceError::OutOfMemory) => {
                tracing::error!("Swapchain out of memory; reclaiming atlas pages and exiting");
                AcquireOutcome::OutOfMemory
            }
            Err(wgpu::SurfaceError::Other) => {
                tracing::warn!(
                    "Failed to acquire swapchain texture (SurfaceError::Other); reconfiguring surface"
                );
                self.suboptimal_reconfigured_size = None;
                self.sync_size_from_window();
                self.configure_surface();
                AcquireOutcome::Skip
            }
        }
    }

    pub fn render(&mut self, game: &mut bones::Game) -> RenderOutcome {
        if self.is_minimized() {
            let inner = self.window.inner_size();
            if inner.width > 0 && inner.height > 0 {
                self.resize(inner);
            }
        }
        let is_minimized = self.is_minimized();
        self.sync_window_state(game);

        let assets_loaded = game
            .get_shared_resource::<bones::AssetServer>()
            .map(|asset_server| asset_server.load_progress.is_finished())
            .unwrap_or(true);

        if (!self.preload_assets || assets_loaded) && !self.egui_fonts_loaded {
            if let Some(bones_assets) = game.get_shared_resource::<bones::AssetServer>() {
                ui::update_egui_fonts(self.egui_renderer.context(), &bones_assets);
            }
            self.egui_fonts_loaded = true;
        }

        if self.preload_assets && !assets_loaded {
            return self.render_preload_frame(game, is_minimized);
        }

        if self.preload_assets {
            if let Some(saved) = self.saved_session_states.take() {
                for (name, active, visible) in saved {
                    if let Some(session) = game.sessions.get_mut(name) {
                        session.active = active;
                        session.visible = visible;
                    }
                }
            }
        }

        ui::sync_assets_and_egui(game, self.egui_renderer.context());

        let pixels_per_point = {
            profiling::scope!("renderer::egui_prep");
            sorted_visible_sessions_into(game, &mut self.frame_scratch.visible_sessions);
            self.sync_egui_scale_factor(game);
            let ppp = self.window.scale_factor() as f32 * self.egui_scale_factor;
            self.egui_renderer.ppp(ppp);

            let mut raw_input = self.egui_renderer.take_raw_input(&self.window);
            let input_hook = game
                .get_shared_resource::<bones::EguiInputHook>()
                .map(|h| h.0.clone());
            if let Some(input_hook) = input_hook {
                (input_hook)(game, &mut raw_input);
            }
            self.egui_renderer.begin_frame_with_raw_input(raw_input);
            ppp
        };

        {
            profiling::scope!("renderer::game_step");
            game.step(bones::Instant::now());
        }

        sorted_visible_sessions_into(game, &mut self.frame_scratch.visible_sessions);
        self.sync_egui_scale_factor(game);
        self.sync_window_state(game);

        if is_minimized || self.is_minimized() {
            self.egui_renderer
                .end_frame_discard(&self.device, &self.queue, &self.window);
            return RenderOutcome::Minimized;
        }

        let surface_texture = match self.acquire_surface_texture() {
            AcquireOutcome::Acquired(tex) => tex,
            AcquireOutcome::Skip => {
                self.egui_renderer
                    .end_frame_discard(&self.device, &self.queue, &self.window);
                return RenderOutcome::Skipped;
            }
            AcquireOutcome::OutOfMemory => {
                self.atlas_pool.reclaim_empty_atlases();
                self.egui_renderer
                    .end_frame_discard(&self.device, &self.queue, &self.window);
                return RenderOutcome::OutOfMemory;
            }
        };

        let tex_extent = surface_texture.texture.size();
        if tex_extent.width == 0 || tex_extent.height == 0 {
            self.needs_reconfigure = true;
            self.egui_renderer
                .end_frame_discard(&self.device, &self.queue, &self.window);
            return RenderOutcome::Skipped;
        }
        let target_size = UVec2::new(tex_extent.width, tex_extent.height);

        let mut frame_clear_bones_color = bones::Color::BLACK;
        for &session_name in self.frame_scratch.visible_sessions.iter().rev() {
            if let Some(session) = game.sessions.get(session_name) {
                if let Some(clear_color) = session.world.get_resource::<bones::ClearColor>() {
                    frame_clear_bones_color = clear_color.0;
                    break;
                }
            }
        }
        let frame_clear_color = convert::color_to_wgpu(frame_clear_bones_color);

        let scale_factor = (self.window.scale_factor() as f32).max(f32::EPSILON);
        let elapsed_time = self.start_time.elapsed().as_secs_f32();

        atlas_pool::update_atlas_pool(game, &mut self.atlas_pool, &self.queue);
        frame::prepare_render_frame(
            game,
            &self.atlas_pool,
            &self.device,
            &self.queue,
            &mut self.camera_dynamic_uniform,
            &mut self.dynamic_storage,
            &mut self.line_buffers,
            &mut self.frame_scratch,
            target_size,
            scale_factor,
            frame_clear_bones_color,
            elapsed_time,
        );

        if self.debug_hotkeys && key_event_triggered(game, bones::KeyCode::F5, true) {
            self.pipelines.reload_shaders_from_disk(&self.device, game);
        }
        self.pipelines.ensure_custom_shaders_compiled(
            &self.device,
            game,
            &self.frame_scratch.prepared_sessions,
        );

        let texture_view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.surface_format.add_srgb_suffix()),
                ..Default::default()
            });

        let mut encoder = self.device.create_command_encoder(&Default::default());

        self.encode_world_passes(&mut encoder, &texture_view, frame_clear_color);

        {
            profiling::scope!("renderer::egui_draw");
            let temp_tex_id = if self.debug_hotkeys {
                self.render_debug_atlas_overlay(game)
            } else {
                None
            };

            let screen_descriptor = ScreenDescriptor {
                size_in_pixels: [target_size.x, target_size.y],
                pixels_per_point,
            };

            self.egui_renderer.end_frame_and_draw(
                &self.device,
                &self.queue,
                &mut encoder,
                &self.window,
                &texture_view,
                screen_descriptor,
            );

            if let Some(tex_id) = temp_tex_id {
                self.egui_renderer.defer_free_texture(tex_id);
            }
        }

        {
            profiling::scope!("renderer::queue_submit");
            self.queue.submit([encoder.finish()]);
        }
        self.egui_renderer.free_pending_textures();

        {
            profiling::scope!("renderer::present");
            // Do NOT call `window.pre_present_notify()` here: on Wayland it registers a
            // `wl_surface.frame` callback in winit that (1) throttles `RedrawRequested` to
            // compositor VSync even when `.vsync(false)` (`Immediate`/`Mailbox`) is active, and
            // (2) permanently deadlocks `RedrawRequested` if `vkQueuePresentKHR` returns
            // `OUT_OF_DATE`/`LOST` without calling `wl_surface.commit()`.
            surface_texture.present();
        }

        RenderOutcome::Rendered
    }

    fn render_preload_frame(
        &mut self,
        game: &mut bones::Game,
        is_minimized: bool,
    ) -> RenderOutcome {
        if self.saved_session_states.is_none() {
            self.saved_session_states = Some(
                game.sessions
                    .iter()
                    .map(|(name, session)| (*name, session.active, session.visible))
                    .collect(),
            );
        }
        for (_, session) in game.sessions.iter_mut() {
            session.active = false;
        }

        if is_minimized {
            return RenderOutcome::Minimized;
        }

        sorted_visible_sessions_into(game, &mut self.frame_scratch.visible_sessions);
        self.sync_egui_scale_factor(game);
        let pixels_per_point = self.window.scale_factor() as f32 * self.egui_scale_factor;
        self.egui_renderer.ppp(pixels_per_point);

        let raw_input = self.egui_renderer.take_raw_input(&self.window);
        self.egui_renderer.begin_frame_with_raw_input(raw_input);
        asset_load_status(game);

        let surface_texture = match self.acquire_surface_texture() {
            AcquireOutcome::Acquired(tex) => tex,
            AcquireOutcome::Skip => {
                self.egui_renderer
                    .end_frame_discard(&self.device, &self.queue, &self.window);
                return RenderOutcome::Skipped;
            }
            AcquireOutcome::OutOfMemory => {
                self.egui_renderer
                    .end_frame_discard(&self.device, &self.queue, &self.window);
                return RenderOutcome::OutOfMemory;
            }
        };

        let tex_extent = surface_texture.texture.size();
        if tex_extent.width == 0 || tex_extent.height == 0 {
            self.needs_reconfigure = true;
            self.egui_renderer
                .end_frame_discard(&self.device, &self.queue, &self.window);
            return RenderOutcome::Skipped;
        }

        let texture_view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.surface_format.add_srgb_suffix()),
                ..Default::default()
            });

        let mut encoder = self.device.create_command_encoder(&Default::default());
        let screen_descriptor = ScreenDescriptor {
            size_in_pixels: [tex_extent.width, tex_extent.height],
            pixels_per_point,
        };

        self.egui_renderer.end_frame_and_draw(
            &self.device,
            &self.queue,
            &mut encoder,
            &self.window,
            &texture_view,
            screen_descriptor,
        );

        self.queue.submit([encoder.finish()]);
        self.egui_renderer.free_pending_textures();
        surface_texture.present();
        RenderOutcome::Rendered
    }

    fn encode_world_passes(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        texture_view: &wgpu::TextureView,
        frame_clear_color: wgpu::Color,
    ) {
        profiling::scope!("renderer::encode_world_passes");

        // Skip the dedicated clear pass when the very first camera pass already performs a full-target
        // `LoadOp::Clear`.
        let first_camera_clears = self
            .frame_scratch
            .prepared_sessions
            .first()
            .and_then(|s| s.cameras.first())
            .is_some_and(|cam| cam.load_clear_color.is_some());

        if !first_camera_clears {
            let _clear_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frame clear pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: texture_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(frame_clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum ActivePipeline {
            None,
            Sprite(Option<bones::Handle<bones::Shader>>),
            Line,
        }

        for prepared in &self.frame_scratch.prepared_sessions {
            tracing::debug!(
                "Render session {:?}: cameras={}, draw_cmds={}",
                prepared.session_name,
                prepared.cameras.len(),
                prepared.draws.len(),
            );

            for cam_draw in &prepared.cameras {
                let load_op = match cam_draw.load_clear_color {
                    Some(color) => wgpu::LoadOp::Clear(color),
                    None => wgpu::LoadOp::Load,
                };

                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("camera render pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: texture_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: load_op,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });

                let mut active_pipeline = ActivePipeline::None;
                let mut active_atlas_id: Option<usize> = None;

                if cam_draw.viewport.is_custom {
                    pass.set_viewport(
                        cam_draw.viewport.position.x,
                        cam_draw.viewport.position.y,
                        cam_draw.viewport.size.x,
                        cam_draw.viewport.size.y,
                        cam_draw.viewport.depth_min,
                        cam_draw.viewport.depth_max,
                    );

                    if let Some(ref bg_draw) = cam_draw.viewport_bg_draw {
                        pass.set_pipeline(&self.pipelines.line_pipeline);
                        pass.set_vertex_buffer(0, self.line_buffers.vertex_buffer.slice(..));
                        pass.set_index_buffer(
                            self.line_buffers.index_buffer.slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        pass.set_bind_group(0, self.dynamic_storage.get_bind_group(), &[]);
                        pass.set_bind_group(
                            1,
                            self.camera_dynamic_uniform.get_bind_group(),
                            &[cam_draw.uniform_offset],
                        );
                        pass.draw_indexed(
                            bg_draw.index_range.clone(),
                            bg_draw.base_vertex,
                            bg_draw.instance_index..bg_draw.instance_index + 1,
                        );
                        active_pipeline = ActivePipeline::Line;
                    }
                }

                for draw_cmd in &prepared.draws {
                    match draw_cmd {
                        SessionDrawCmd::SpriteBatch {
                            atlas_id,
                            shader,
                            instances,
                        } => {
                            let Some(atlas) = self.atlas_pool.get_atlas(*atlas_id) else {
                                continue;
                            };
                            let (resolved_key, pipeline) = match shader.as_ref().and_then(|h| {
                                self.pipelines
                                    .custom_sprite_pipelines
                                    .get(h)
                                    .map(|p| (*h, p))
                            }) {
                                Some((h, p)) => (ActivePipeline::Sprite(Some(h)), p),
                                None => (
                                    ActivePipeline::Sprite(None),
                                    &self.pipelines.sprite_pipeline,
                                ),
                            };
                            if active_pipeline != resolved_key {
                                pass.set_pipeline(pipeline);
                                if !matches!(active_pipeline, ActivePipeline::Sprite(_)) {
                                    pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
                                    pass.set_index_buffer(
                                        self.index_buffer.slice(..),
                                        wgpu::IndexFormat::Uint16,
                                    );
                                    pass.set_bind_group(
                                        1,
                                        self.dynamic_storage.get_bind_group(),
                                        &[],
                                    );
                                    pass.set_bind_group(
                                        2,
                                        self.camera_dynamic_uniform.get_bind_group(),
                                        &[cam_draw.uniform_offset],
                                    );
                                    active_atlas_id = None;
                                }
                                active_pipeline = resolved_key;
                            }
                            if active_atlas_id != Some(*atlas_id) {
                                pass.set_bind_group(0, &atlas.bind_group, &[]);
                                active_atlas_id = Some(*atlas_id);
                            }
                            pass.draw_indexed(0..6, 0, instances.clone());
                        }
                        SessionDrawCmd::Line(draw) => {
                            if active_pipeline != ActivePipeline::Line {
                                pass.set_pipeline(&self.pipelines.line_pipeline);
                                pass.set_vertex_buffer(
                                    0,
                                    self.line_buffers.vertex_buffer.slice(..),
                                );
                                pass.set_index_buffer(
                                    self.line_buffers.index_buffer.slice(..),
                                    wgpu::IndexFormat::Uint32,
                                );
                                pass.set_bind_group(0, self.dynamic_storage.get_bind_group(), &[]);
                                pass.set_bind_group(
                                    1,
                                    self.camera_dynamic_uniform.get_bind_group(),
                                    &[cam_draw.uniform_offset],
                                );
                                active_pipeline = ActivePipeline::Line;
                                active_atlas_id = None;
                            }
                            pass.draw_indexed(
                                draw.index_range.clone(),
                                draw.base_vertex,
                                draw.instance_index..draw.instance_index + 1,
                            );
                        }
                    }
                }
            }
        }
    }

    fn render_debug_atlas_overlay(&mut self, game: &bones::Game) -> Option<egui::TextureId> {
        let active_count = self.atlas_pool.active_atlas_count();
        if key_event_triggered(game, bones::KeyCode::F4, true) {
            self.debug_atlas_idx = match self.debug_atlas_idx {
                None if active_count > 0 => Some(0),
                Some(i) if i + 1 < active_count => Some(i + 1),
                _ => None,
            };
        }

        let display_idx = self.debug_atlas_idx?;
        let atlas = self.atlas_pool.active_atlases().nth(display_idx)?;
        let tex_id = self.egui_renderer.renderer.register_native_texture(
            &self.device,
            &atlas.view,
            wgpu::FilterMode::Nearest,
        );
        egui::Area::new(egui::Id::new("debug_atlas_overlay"))
            .order(egui::Order::Debug)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(self.egui_renderer.context(), |ui| {
                egui::Frame::popup(ui.style())
                    .fill(egui::Color32::from_black_alpha(220))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Atlas #{} ({}/{}) {}x{} [{} allocs] — F4 to cycle",
                                atlas.id,
                                display_idx + 1,
                                active_count,
                                atlas.size.0,
                                atlas.size.1,
                                atlas.allocated
                            ))
                            .color(egui::Color32::WHITE)
                            .strong(),
                        );
                        let max_h = ui.ctx().screen_rect().height() * 0.85;
                        let aspect = atlas.size.0 as f32 / atlas.size.1.max(1) as f32;
                        ui.image(egui::load::SizedTexture::new(
                            tex_id,
                            [max_h * aspect, max_h],
                        ));
                    });
            });
        Some(tex_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_present_mode_matches_wgpu_fallback_rules() {
        assert_eq!(
            resolve_present_mode(
                wgpu::PresentMode::AutoNoVsync,
                &[
                    wgpu::PresentMode::Fifo,
                    wgpu::PresentMode::Mailbox,
                    wgpu::PresentMode::Immediate
                ]
            ),
            (wgpu::PresentMode::Immediate, false)
        );
        assert_eq!(
            resolve_present_mode(
                wgpu::PresentMode::AutoNoVsync,
                &[wgpu::PresentMode::Fifo, wgpu::PresentMode::Mailbox]
            ),
            (wgpu::PresentMode::Mailbox, false)
        );
        assert_eq!(
            resolve_present_mode(wgpu::PresentMode::AutoNoVsync, &[wgpu::PresentMode::Fifo]),
            (wgpu::PresentMode::Fifo, false)
        );
        assert_eq!(
            resolve_present_mode(
                wgpu::PresentMode::AutoVsync,
                &[wgpu::PresentMode::Fifo, wgpu::PresentMode::FifoRelaxed]
            ),
            (wgpu::PresentMode::FifoRelaxed, false)
        );
        assert_eq!(
            resolve_present_mode(wgpu::PresentMode::AutoVsync, &[wgpu::PresentMode::Fifo]),
            (wgpu::PresentMode::Fifo, false)
        );
        assert_eq!(
            resolve_present_mode(
                wgpu::PresentMode::Immediate,
                &[wgpu::PresentMode::Fifo, wgpu::PresentMode::Immediate]
            ),
            (wgpu::PresentMode::Immediate, false)
        );
        assert_eq!(
            resolve_present_mode(wgpu::PresentMode::Immediate, &[wgpu::PresentMode::Fifo]),
            (wgpu::PresentMode::Fifo, true)
        );
    }

    #[test]
    fn suboptimal_reconfigure_guards_against_per_frame_thrashing() {
        let size_a = winit::dpi::PhysicalSize::new(1280, 720);
        let size_b = winit::dpi::PhysicalSize::new(1920, 1080);
        let mut last = None;

        // First suboptimal at current size schedules one reconfigure.
        assert!(should_reconfigure_on_suboptimal(size_a, size_a, &mut last));
        assert_eq!(last, Some(size_a));

        // Repeated suboptimal at the exact same size does not thrash every frame.
        assert!(!should_reconfigure_on_suboptimal(size_a, size_a, &mut last));

        // If the window size actually changed, reconfigure again.
        assert!(should_reconfigure_on_suboptimal(size_b, size_a, &mut last));
        assert_eq!(last, Some(size_b));
        assert!(!should_reconfigure_on_suboptimal(size_b, size_b, &mut last));
    }
}
