use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use bones_framework::{
    glam::{UVec2, Vec2},
    input::gilrs::process_gamepad_events,
    prelude as bones,
};
use pollster::FutureExt;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow},
    window::{Fullscreen, Window, WindowId},
};

use crate::{
    camera::screen_to_world_2d,
    convert::IntoBones,
    rumble,
    state::{RenderOutcome, State},
    ui,
};

const MINIMIZED_TICK_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScheduleAction {
    control_flow: ControlFlow,
    request_redraw: bool,
    exit: bool,
}

/// Tracks redraw scheduling and minimized throttling so visible windows always stay in
/// `ControlFlow::Poll` with a guaranteed redraw queued and minimized windows step at ~60 Hz.
#[derive(Default)]
struct RedrawScheduler {
    minimized_next_tick: Option<Instant>,
    redraw_scheduled: bool,
}

impl RedrawScheduler {
    fn schedule_active(&mut self) -> ScheduleAction {
        self.minimized_next_tick = None;
        self.redraw_scheduled = true;
        ScheduleAction {
            control_flow: ControlFlow::Poll,
            request_redraw: true,
            exit: false,
        }
    }

    fn on_render_outcome(&mut self, outcome: RenderOutcome, now: Instant) -> ScheduleAction {
        match outcome {
            RenderOutcome::OutOfMemory => {
                self.minimized_next_tick = None;
                self.redraw_scheduled = false;
                ScheduleAction {
                    control_flow: ControlFlow::Wait,
                    request_redraw: false,
                    exit: true,
                }
            }
            RenderOutcome::Minimized => {
                // Throttle minimized stepping to ~60 Hz instead of spinning at 100% CPU.
                let next_tick = now + MINIMIZED_TICK_INTERVAL;
                self.minimized_next_tick = Some(next_tick);
                self.redraw_scheduled = false;
                ScheduleAction {
                    control_flow: ControlFlow::WaitUntil(next_tick),
                    request_redraw: false,
                    exit: false,
                }
            }
            RenderOutcome::Rendered | RenderOutcome::Skipped => self.schedule_active(),
        }
    }

    fn on_about_to_wait(&mut self, is_minimized: bool, now: Instant) -> ScheduleAction {
        if is_minimized {
            if let Some(next_tick) = self.minimized_next_tick {
                if now < next_tick {
                    return ScheduleAction {
                        control_flow: ControlFlow::WaitUntil(next_tick),
                        request_redraw: false,
                        exit: false,
                    };
                }
            }
            // Schedule the next minimized wake-up while requesting a redraw immediately so
            // platforms delivering minimized redraws step at ~60 Hz and platforms deferring
            // minimized redraws avoid 100% CPU spin.
            let next_tick = now + MINIMIZED_TICK_INTERVAL;
            self.minimized_next_tick = Some(next_tick);
            self.redraw_scheduled = false;
            return ScheduleAction {
                control_flow: ControlFlow::WaitUntil(next_tick),
                request_redraw: true,
                exit: false,
            };
        }

        // Window is visible: never throttle with `WaitUntil`, and guarantee a redraw is queued
        // even if a previous redraw was dropped/coalesced or skipped during a focus/resize event.
        self.minimized_next_tick = None;
        let request_redraw = !std::mem::take(&mut self.redraw_scheduled);
        ScheduleAction {
            control_flow: ControlFlow::Poll,
            request_redraw,
            exit: false,
        }
    }
}

fn apply_schedule_action(event_loop: &ActiveEventLoop, window: &Window, action: ScheduleAction) {
    if action.exit {
        event_loop.exit();
        return;
    }
    event_loop.set_control_flow(action.control_flow);
    if action.request_redraw {
        window.request_redraw();
    }
}

pub struct WindowConfig {
    pub title: String,
    pub size: Vec2,
    pub min_size: Option<Vec2>,
    pub resizable: bool,
    pub fullscreen: bool,
    pub icon: Option<winit::window::Icon>,
    pub present_mode: wgpu::PresentMode,
}

impl WindowConfig {
    fn window_attributes(&self, want_fullscreen: bool) -> winit::window::WindowAttributes {
        let mut attrs = Window::default_attributes()
            .with_title(self.title.clone())
            .with_resizable(self.resizable)
            .with_window_icon(self.icon.clone());

        if self.size.x > 0.0 && self.size.y > 0.0 {
            attrs = attrs.with_inner_size(winit::dpi::LogicalSize::new(
                self.size.x as f64,
                self.size.y as f64,
            ));
        }

        if let Some(min_size) = self.min_size {
            if min_size.x > 0.0 && min_size.y > 0.0 {
                attrs = attrs.with_min_inner_size(winit::dpi::LogicalSize::new(
                    min_size.x as f64,
                    min_size.y as f64,
                ));
            }
        }

        if want_fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }

        attrs
    }
}

pub fn extract_scan_code(physical_key: &winit::keyboard::PhysicalKey) -> bones::Maybe<u32> {
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        use winit::platform::scancode::PhysicalKeyExtScancode;
        if let Some(scancode) = physical_key.to_scancode() {
            return bones::Set(scancode);
        }
    }

    match physical_key {
        winit::keyboard::PhysicalKey::Code(_) => bones::Unset,
        winit::keyboard::PhysicalKey::Unidentified(native_key_code) => match native_key_code {
            winit::keyboard::NativeKeyCode::Android(u) => bones::Set(*u),
            winit::keyboard::NativeKeyCode::MacOS(u) => bones::Set(*u as u32),
            winit::keyboard::NativeKeyCode::Windows(u) => bones::Set(*u as u32),
            winit::keyboard::NativeKeyCode::Xkb(u) => bones::Set(*u),
            winit::keyboard::NativeKeyCode::Unidentified => bones::Unset,
        },
    }
}

struct GpuRuntime {
    state: State,
    queue: Arc<wgpu::Queue>,
    device: Arc<wgpu::Device>,
    adapter: Arc<wgpu::Adapter>,
}

/// Top-level winit application wrapper.
///
/// Wrapped in an `Option` so all GPU, window, and game resources tear down in deterministic order
/// inside [`ApplicationHandler::exiting`] while the display connection (`ActiveEventLoop`) is alive.
pub struct App(Option<AppState>);

pub struct AppState {
    gpu: Option<GpuRuntime>,
    instance: Arc<wgpu::Instance>,
    game: bones::Game,
    rumble_manager: rumble::RumbleManager,
    pressed_keys: HashSet<(Option<u32>, Option<bones::KeyCode>)>,
    pressed_mouse_buttons: HashSet<bones::MouseButton>,
    preload_assets: bool,
    pixel_art: bool,
    debug_hotkeys: bool,
    window_config: WindowConfig,
    last_frame_instant: Option<bones::Instant>,
    frame_time_history: VecDeque<f64>,
    redraw_scheduler: RedrawScheduler,
}

impl App {
    pub fn new(
        game: bones::Game,
        instance: Arc<wgpu::Instance>,
        window_config: WindowConfig,
        preload_assets: bool,
        pixel_art: bool,
        debug_hotkeys: bool,
    ) -> Self {
        Self(Some(AppState {
            gpu: None,
            instance,
            game,
            rumble_manager: rumble::RumbleManager::default(),
            pressed_keys: HashSet::new(),
            pressed_mouse_buttons: HashSet::new(),
            preload_assets,
            pixel_art,
            debug_hotkeys,
            window_config,
            last_frame_instant: None,
            frame_time_history: VecDeque::with_capacity(20),
            redraw_scheduler: RedrawScheduler::default(),
        }))
    }

    pub fn shutdown(&mut self) {
        let Some(mut app) = self.0.take() else {
            return;
        };

        if let Some(gpu) = app.gpu.as_ref() {
            let _ = gpu.device.poll(wgpu::Maintain::Wait);
        }

        // Clear egui texture handles and drop game sessions/resources so game drop hooks run cleanly
        // before releasing GPU and display resources.
        if let Some(mut egui_textures) = app.game.get_shared_resource_mut::<bones::EguiTextures>() {
            egui_textures.clear_all();
        }
        if let Some(gpu) = app.gpu.as_ref() {
            gpu.state
                .egui_renderer
                .context()
                .data_mut(|map| map.clear());
        }
        app.game.sessions = Default::default();
        app.game.shared_resources.clear();
        drop(app.game);
        drop(app.rumble_manager);

        // Keep `Arc<Window>` alive while dropping `State` (egui_renderer, pipelines, buffers,
        // atlas pool, and wgpu::Surface) and while tearing down the wgpu device and instance.
        let window = app.gpu.as_ref().map(|g| g.state.window.clone());
        if let Some(mut gpu) = app.gpu.take() {
            gpu.state.egui_renderer.free_pending_textures();
            let _ = gpu.device.poll(wgpu::Maintain::Wait);
            drop(gpu.state);

            let _ = gpu.device.poll(wgpu::Maintain::Wait);
            drop(gpu.queue);
            drop(gpu.device);
            drop(gpu.adapter);
        }

        drop(app.instance);
        drop(window);
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(this) = self.0.as_mut() {
            this.resumed(event_loop);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(this) = self.0.as_mut() {
            this.window_event(event_loop, id, event);
        }
    }

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let Some(this) = self.0.as_mut() {
            this.device_event(event_loop, device_id, event);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(this) = self.0.as_mut() {
            this.about_to_wait(event_loop);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.shutdown();
    }
}

impl AppState {
    fn request_compatible_adapter(&self, surface: &wgpu::Surface<'_>) -> Option<wgpu::Adapter> {
        self.instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(surface),
                force_fallback_adapter: false,
            })
            .block_on()
            .or_else(|| {
                self.instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::None,
                        compatible_surface: Some(surface),
                        force_fallback_adapter: false,
                    })
                    .block_on()
            })
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        // Guard against duplicate window creation if `resumed` fires while a window already exists.
        if let Some(gpu) = &mut self.gpu {
            let surface = match self.instance.create_surface(gpu.state.window.clone()) {
                Ok(surface) => surface,
                Err(err) => {
                    tracing::error!("Failed to recreate wgpu surface on resume: {err}");
                    event_loop.exit();
                    return;
                }
            };
            let caps = surface.get_capabilities(&gpu.adapter);
            if !gpu.state.reattach_surface(&mut self.game, surface, caps) {
                event_loop.exit();
                return;
            }
            gpu.state.sync_window_state(&mut self.game);
            let action = self.redraw_scheduler.schedule_active();
            apply_schedule_action(event_loop, &gpu.state.window, action);
            return;
        }

        let want_fullscreen = self
            .game
            .get_shared_resource::<bones::Window>()
            .map(|w| w.fullscreen)
            .unwrap_or(self.window_config.fullscreen);

        let window =
            match event_loop.create_window(self.window_config.window_attributes(want_fullscreen)) {
                Ok(w) => Arc::new(w),
                Err(err) => {
                    tracing::error!("Failed to create OS window: {err}");
                    event_loop.exit();
                    return;
                }
            };

        let surface = match self.instance.create_surface(window.clone()) {
            Ok(s) => s,
            Err(err) => {
                tracing::error!("Failed to create wgpu surface: {err}");
                event_loop.exit();
                return;
            }
        };

        let Some(adapter) = self.request_compatible_adapter(&surface) else {
            tracing::error!("No compatible wgpu graphics adapter found for window surface");
            event_loop.exit();
            return;
        };
        let adapter_info = adapter.get_info();
        tracing::debug!(
            "Initialized wgpu adapter: {} ({:?})",
            adapter_info.name,
            adapter_info.backend
        );

        let required_limits = wgpu::Limits::default().using_resolution(adapter.limits());
        let (device, queue) = match adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    required_limits,
                    ..Default::default()
                },
                None,
            )
            .block_on()
        {
            Ok((d, q)) => (Arc::new(d), Arc::new(q)),
            Err(err) => {
                tracing::error!("Failed to request wgpu device: {err}");
                event_loop.exit();
                return;
            }
        };

        let surface_caps = surface.get_capabilities(&adapter);
        let Some(state) = State::new(
            window.clone(),
            surface,
            surface_caps,
            device.clone(),
            queue.clone(),
            self.pixel_art,
            self.preload_assets,
            self.window_config.present_mode,
            self.debug_hotkeys,
        ) else {
            tracing::error!("Window surface reported no supported texture formats");
            event_loop.exit();
            return;
        };

        ui::setup_egui(&mut self.game, &state.egui_renderer.context().clone());
        ui::attach_lazy_egui_loader(
            &self.game,
            state.egui_renderer.context(),
            &device,
            self.pixel_art,
        );
        state.sync_window_state(&mut self.game);

        self.gpu = Some(GpuRuntime {
            state,
            queue,
            device,
            adapter: Arc::new(adapter),
        });

        let action = self.redraw_scheduler.schedule_active();
        apply_schedule_action(event_loop, &window, action);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if event_loop.exiting() {
            return;
        }
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };

        if gpu.state.is_minimized() {
            let inner = gpu.state.window.inner_size();
            if inner.width > 0 && inner.height > 0 {
                gpu.state.resize(inner);
                gpu.state.sync_window_state(&mut self.game);
            }
        }

        let action = self
            .redraw_scheduler
            .on_about_to_wait(gpu.state.is_minimized(), Instant::now());
        apply_schedule_action(event_loop, &gpu.state.window, action);
    }

    fn update_frame_diagnostics(
        last_frame_instant: &mut Option<bones::Instant>,
        frame_time_history: &mut VecDeque<f64>,
        game: &mut bones::Game,
    ) {
        let now = bones::Instant::now();
        if let Some(last) = last_frame_instant.replace(now) {
            let dt_secs = now.duration_since(last).as_secs_f64();
            if dt_secs > 0.0 {
                const MAX_HISTORY: usize = 20;
                if frame_time_history.len() >= MAX_HISTORY {
                    frame_time_history.pop_front();
                }
                frame_time_history.push_back(dt_secs);

                let avg_dt =
                    frame_time_history.iter().sum::<f64>() / frame_time_history.len() as f64;
                let fps = 1.0 / dt_secs;
                let fps_avg = if avg_dt > 0.0 { 1.0 / avg_dt } else { 0.0 };
                let frame_time_ms = dt_secs * 1000.0;
                let frame_time_avg_ms = avg_dt * 1000.0;

                let mut diag = game.init_shared_resource::<bones::debug::FrameDiagState>();
                diag.fps = fps;
                diag.fps_avg = fps_avg;
                if fps < diag.min_fps {
                    diag.min_fps = fps;
                }
                if fps > diag.max_fps {
                    diag.max_fps = fps;
                }
                diag.frame_time = frame_time_ms;
                diag.frame_time_avg = frame_time_avg_ms;
                if frame_time_ms < diag.min_frame_time {
                    diag.min_frame_time = frame_time_ms;
                }
                if frame_time_ms > diag.max_frame_time {
                    diag.max_frame_time = frame_time_ms;
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::CloseRequested) {
            event_loop.exit();
            return;
        }

        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        let state = &mut gpu.state;

        if matches!(event, WindowEvent::RedrawRequested) {
            // Mark the frame boundary immediately before opening `renderer::frame` so frame work
            // aligns at `0 ms` on the left in `puffin_viewer` and any inter-frame OS/compositor
            // wait appears on the right as headroom.
            profiling::finish_frame!();

            let outcome = {
                profiling::scope!("renderer::frame");

                #[cfg(not(target_arch = "wasm32"))]
                if self
                    .game
                    .get_shared_resource::<bones::ExitBones>()
                    .is_some_and(|exit| exit.0)
                {
                    event_loop.exit();
                    return;
                }

                Self::update_frame_diagnostics(
                    &mut self.last_frame_instant,
                    &mut self.frame_time_history,
                    &mut self.game,
                );

                {
                    profiling::scope!("renderer::gamepad_events");
                    self.game.insert_shared_resource(process_gamepad_events());
                }
                let scale_factor = (state.window.scale_factor() as f32).max(f32::EPSILON);
                let screen_pos = self
                    .game
                    .get_shared_resource::<bones::MouseScreenPosition>()
                    .and_then(|p| p.0);
                let world_pos = screen_pos.and_then(|logical_sp| {
                    screen_to_world_2d(
                        &self.game,
                        logical_sp * scale_factor,
                        UVec2::new(state.size.width, state.size.height),
                        scale_factor,
                    )
                });
                self.game
                    .insert_shared_resource(bones::MouseWorldPosition(world_pos));

                let outcome = state.render(&mut self.game);

                if let Some(mut rumble) =
                    self.game.get_shared_resource_mut::<bones::GamepadsRumble>()
                {
                    self.rumble_manager.process(&mut rumble);
                }

                if let Some(mut keyboard_inputs) =
                    self.game.get_shared_resource_mut::<bones::KeyboardInputs>()
                {
                    keyboard_inputs.key_events.clear();
                }
                if let Some(mut mouse_inputs) =
                    self.game.get_shared_resource_mut::<bones::MouseInputs>()
                {
                    mouse_inputs.wheel_events.clear();
                    mouse_inputs.button_events.clear();
                    mouse_inputs.movement = Vec2::ZERO;
                }

                outcome
            };

            let action = self
                .redraw_scheduler
                .on_render_outcome(outcome, Instant::now());
            apply_schedule_action(event_loop, &state.window, action);
            return;
        }

        profiling::scope!("renderer::window_event");

        // Forward non-redraw events to egui first (including key repeats for text editing).
        state.egui_renderer.handle_input(&state.window, &event);

        match event {
            WindowEvent::Focused(focused) => {
                if let Some(mut bones_window) = self.game.get_shared_resource_mut::<bones::Window>()
                {
                    bones_window.focused = focused;
                }
                if focused {
                    if state.is_minimized() {
                        let inner = state.window.inner_size();
                        if inner.width > 0 && inner.height > 0 {
                            state.resize(inner);
                            state.sync_window_state(&mut self.game);
                        }
                    }
                    if !state.is_minimized() {
                        let action = self.redraw_scheduler.schedule_active();
                        apply_schedule_action(event_loop, &state.window, action);
                    }
                } else {
                    if !self.pressed_keys.is_empty() {
                        if let Some(mut keyboard_inputs) =
                            self.game.get_shared_resource_mut::<bones::KeyboardInputs>()
                        {
                            for (scan_code, key_code) in self.pressed_keys.drain() {
                                keyboard_inputs.key_events.push(bones::KeyboardEvent {
                                    scan_code: scan_code.into(),
                                    key_code: key_code.into(),
                                    button_state: bones::ButtonState::Released,
                                });
                            }
                        } else {
                            self.pressed_keys.clear();
                        }
                    }
                    if !self.pressed_mouse_buttons.is_empty() {
                        if let Some(mut mouse_inputs) =
                            self.game.get_shared_resource_mut::<bones::MouseInputs>()
                        {
                            for button in self.pressed_mouse_buttons.drain() {
                                mouse_inputs.button_events.push(bones::MouseButtonEvent {
                                    button,
                                    state: bones::ButtonState::Released,
                                });
                            }
                        } else {
                            self.pressed_mouse_buttons.clear();
                        }
                    }
                }
            }
            WindowEvent::Occluded(false) => {
                if state.is_minimized() {
                    let inner = state.window.inner_size();
                    if inner.width > 0 && inner.height > 0 {
                        state.resize(inner);
                        state.sync_window_state(&mut self.game);
                    }
                }
                if !state.is_minimized() {
                    let action = self.redraw_scheduler.schedule_active();
                    apply_schedule_action(event_loop, &state.window, action);
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let size = state.window.inner_size();
                state.resize(size);
                state.sync_window_state(&mut self.game);
                if size.width > 0 && size.height > 0 {
                    let action = self.redraw_scheduler.schedule_active();
                    apply_schedule_action(event_loop, &state.window, action);
                }
            }
            WindowEvent::Resized(size) => {
                state.resize(size);
                state.sync_window_state(&mut self.game);
                if size.width > 0 && size.height > 0 {
                    let action = self.redraw_scheduler.schedule_active();
                    apply_schedule_action(event_loop, &state.window, action);
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.repeat {
                    return;
                }
                let scan_code = extract_scan_code(&event.physical_key);
                let key_code = match event.physical_key {
                    winit::keyboard::PhysicalKey::Code(code) => code.into_bones(),
                    winit::keyboard::PhysicalKey::Unidentified(_) => bones::Unset,
                };
                let button_state: bones::ButtonState = event.state.into_bones();
                let key_id = (scan_code.option(), key_code.option());
                if button_state.pressed() {
                    self.pressed_keys.insert(key_id);
                } else {
                    self.pressed_keys.remove(&key_id);
                }
                let ev = bones::KeyboardEvent {
                    scan_code,
                    key_code,
                    button_state,
                };
                if let Some(mut keyboard_inputs) =
                    self.game.get_shared_resource_mut::<bones::KeyboardInputs>()
                {
                    keyboard_inputs.key_events.push(ev);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let ev: bones::MouseScrollEvent = delta.into_bones();
                if let Some(mut mouse_inputs) =
                    self.game.get_shared_resource_mut::<bones::MouseInputs>()
                {
                    mouse_inputs.wheel_events.push(ev);
                }
            }
            WindowEvent::MouseInput {
                state: btn_state,
                button,
                ..
            } => {
                let bones_button: bones::MouseButton = button.into_bones();
                let bones_state: bones::ButtonState = btn_state.into_bones();
                if bones_state.pressed() {
                    self.pressed_mouse_buttons.insert(bones_button);
                } else {
                    self.pressed_mouse_buttons.remove(&bones_button);
                }
                let ev = bones::MouseButtonEvent {
                    button: bones_button,
                    state: bones_state,
                };
                if let Some(mut mouse_inputs) =
                    self.game.get_shared_resource_mut::<bones::MouseInputs>()
                {
                    mouse_inputs.button_events.push(ev);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale_factor = (state.window.scale_factor() as f32).max(f32::EPSILON);
                let physical_sp = Vec2::new(position.x as f32, position.y as f32);
                let logical_sp = physical_sp / scale_factor;
                let world_pos = screen_to_world_2d(
                    &self.game,
                    physical_sp,
                    UVec2::new(state.size.width, state.size.height),
                    scale_factor,
                );
                self.game
                    .insert_shared_resource(bones::MouseScreenPosition(Some(logical_sp)));
                self.game
                    .insert_shared_resource(bones::MouseWorldPosition(world_pos));
            }
            WindowEvent::CursorLeft { .. } => {
                self.game
                    .insert_shared_resource(bones::MouseScreenPosition(None));
                self.game
                    .insert_shared_resource(bones::MouseWorldPosition(None));
            }
            _ => (),
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let winit::event::DeviceEvent::MouseMotion { delta } = event {
            if self
                .gpu
                .as_ref()
                .is_some_and(|g| g.state.window.has_focus())
            {
                let delta = Vec2::new(delta.0 as f32, delta.1 as f32);
                if let Some(mut mouse_inputs) =
                    self.game.get_shared_resource_mut::<bones::MouseInputs>()
                {
                    mouse_inputs.movement += delta;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_key_extracts_scan_code() {
        let key = winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyA);
        let scancode = extract_scan_code(&key);
        #[cfg(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        assert!(scancode.option().is_some());
    }

    #[test]
    fn redraw_scheduler_keeps_visible_window_polling_and_recovers_from_missed_redraw() {
        let mut sched = RedrawScheduler::default();
        let t0 = Instant::now();

        // Normal rendered and skipped frames always stay in Poll and request a redraw.
        for outcome in [RenderOutcome::Rendered, RenderOutcome::Skipped] {
            let action = sched.on_render_outcome(outcome, t0);
            assert_eq!(action.control_flow, ControlFlow::Poll);
            assert!(action.request_redraw);
            assert!(!action.exit);

            // Immediate about_to_wait after RedrawRequested does not duplicate request_redraw,
            // and never switches to WaitUntil while visible.
            let wait_action = sched.on_about_to_wait(false, t0);
            assert_eq!(wait_action.control_flow, ControlFlow::Poll);
            assert!(!wait_action.request_redraw);
            assert!(!wait_action.exit);

            // If an iteration finishes without RedrawRequested firing (missed/dropped redraw),
            // about_to_wait guarantees a fresh request_redraw.
            let recovery_action = sched.on_about_to_wait(false, t0);
            assert_eq!(recovery_action.control_flow, ControlFlow::Poll);
            assert!(recovery_action.request_redraw);
            assert!(!recovery_action.exit);
        }
    }

    #[test]
    fn redraw_scheduler_throttles_minimized_and_resumes_immediately_when_visible() {
        let mut sched = RedrawScheduler::default();
        let t0 = Instant::now();

        let min_action = sched.on_render_outcome(RenderOutcome::Minimized, t0);
        assert_eq!(
            min_action.control_flow,
            ControlFlow::WaitUntil(t0 + MINIMIZED_TICK_INTERVAL)
        );
        assert!(!min_action.request_redraw);

        // Before deadline while minimized: keep waiting without requesting redraw.
        let before = sched.on_about_to_wait(true, t0 + Duration::from_millis(5));
        assert_eq!(
            before.control_flow,
            ControlFlow::WaitUntil(t0 + MINIMIZED_TICK_INTERVAL)
        );
        assert!(!before.request_redraw);

        // At deadline while minimized: request redraw and arm next fallback deadline.
        let t1 = t0 + MINIMIZED_TICK_INTERVAL;
        let at_deadline = sched.on_about_to_wait(true, t1);
        assert_eq!(
            at_deadline.control_flow,
            ControlFlow::WaitUntil(t1 + MINIMIZED_TICK_INTERVAL)
        );
        assert!(at_deadline.request_redraw);

        // Becoming visible clears any minimized throttling immediately.
        let visible = sched.on_about_to_wait(false, t1 + Duration::from_millis(1));
        assert_eq!(visible.control_flow, ControlFlow::Poll);
        assert!(visible.request_redraw);

        // OutOfMemory exits without requesting further redraws.
        let oom = sched.on_render_outcome(RenderOutcome::OutOfMemory, t1);
        assert!(oom.exit);
        assert!(!oom.request_redraw);
    }
}
