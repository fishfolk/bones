use std::sync::Arc;

use egui::Context;
use egui_wgpu::wgpu::{CommandEncoder, Device, Queue, StoreOp, TextureFormat, TextureView};
use egui_wgpu::{wgpu, Renderer, ScreenDescriptor};
use egui_winit::State;
use winit::event::WindowEvent;
use winit::window::Window;

use crate::bones;

pub struct EguiRenderer {
    state: State,
    pub renderer: Renderer,
    frame_started: bool,
    pending_free: Vec<egui::TextureId>,
}

impl EguiRenderer {
    pub fn context(&self) -> &Context {
        self.state.egui_ctx()
    }

    pub fn new(
        device: &Device,
        output_color_format: TextureFormat,
        output_depth_format: Option<TextureFormat>,
        msaa_samples: u32,
        window: &Window,
    ) -> EguiRenderer {
        let egui_context = Context::default();

        let max_texture_side = device.limits().max_texture_dimension_2d as usize;
        let egui_state = egui_winit::State::new(
            egui_context,
            egui::viewport::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(max_texture_side),
        );
        let egui_renderer = Renderer::new(
            device,
            output_color_format,
            output_depth_format,
            msaa_samples,
            true,
        );

        EguiRenderer {
            state: egui_state,
            renderer: egui_renderer,
            frame_started: false,
            pending_free: Vec::new(),
        }
    }

    pub fn handle_input(&mut self, window: &Window, event: &WindowEvent) {
        let _ = self.state.on_window_event(window, event);
    }

    pub fn ppp(&mut self, v: f32) {
        self.context().set_pixels_per_point(v);
    }

    pub fn take_raw_input(&mut self, window: &Window) -> egui::RawInput {
        self.state.take_egui_input(window)
    }

    pub fn begin_frame_with_raw_input(&mut self, raw_input: egui::RawInput) {
        self.state.egui_ctx().begin_pass(raw_input);
        self.frame_started = true;
    }

    pub fn end_frame_and_draw(
        &mut self,
        device: &Device,
        queue: &Queue,
        encoder: &mut CommandEncoder,
        window: &Window,
        window_surface_view: &TextureView,
        screen_descriptor: ScreenDescriptor,
    ) {
        if !self.frame_started {
            debug_assert!(
                false,
                "begin_frame must be called before end_frame_and_draw"
            );
            tracing::error!("end_frame_and_draw called without an active egui frame; skipping");
            return;
        }

        self.ppp(screen_descriptor.pixels_per_point);

        let full_output = self.state.egui_ctx().end_pass();

        self.state
            .handle_platform_output(window, full_output.platform_output);

        let tris = self
            .state
            .egui_ctx()
            .tessellate(full_output.shapes, self.state.egui_ctx().pixels_per_point());
        for (id, image_delta) in &full_output.textures_delta.set {
            self.renderer
                .update_texture(device, queue, *id, image_delta);
        }
        self.renderer
            .update_buffers(device, queue, encoder, &tris, &screen_descriptor);
        let rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: window_surface_view,
                resolve_target: None,
                ops: egui_wgpu::wgpu::Operations {
                    load: egui_wgpu::wgpu::LoadOp::Load,
                    store: StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            label: Some("egui main render pass"),
            occlusion_query_set: None,
        });

        self.renderer
            .render(&mut rpass.forget_lifetime(), &tris, &screen_descriptor);
        self.pending_free.extend(full_output.textures_delta.free);

        self.frame_started = false;
    }

    /// Free textures marked for destruction **after** `queue.submit` so `wgpu` does not validate a
    /// command buffer or pending `queue.write_texture` against an already-destroyed texture.
    pub fn free_pending_textures(&mut self) {
        for id in self.pending_free.drain(..) {
            self.renderer.free_texture(&id);
        }
    }

    pub fn defer_free_texture(&mut self, id: egui::TextureId) {
        self.pending_free.push(id);
    }

    /// Ends an active egui pass when the swapchain surface cannot be rendered to (e.g. minimized
    /// window with `0x0` size), still applying texture deltas so font/image uploads are not lost.
    pub fn end_frame_discard(&mut self, device: &Device, queue: &Queue, window: &Window) {
        if !self.frame_started {
            return;
        }

        let full_output = self.state.egui_ctx().end_pass();
        self.state
            .handle_platform_output(window, full_output.platform_output);

        for (id, image_delta) in &full_output.textures_delta.set {
            self.renderer
                .update_texture(device, queue, *id, image_delta);
        }
        if !full_output.textures_delta.set.is_empty()
            && (!full_output.textures_delta.free.is_empty() || !self.pending_free.is_empty())
        {
            queue.submit([]);
        }
        self.pending_free.extend(full_output.textures_delta.free);
        self.free_pending_textures();

        self.frame_started = false;
    }
}

/// Startup helper registering the `egui` context, `EguiTextures` temp handle, and fonts.
pub fn setup_egui(game: &mut bones::Game, ctx: &egui::Context) {
    game.insert_shared_resource(bones::EguiCtx(ctx.clone()));

    if let Some(egui_textures) = game.shared_resource_cell::<bones::EguiTextures>() {
        ctx.data_mut(|map| {
            map.insert_temp(egui::Id::NULL, egui_textures);
        });
    }

    if let Some(bones_assets) = game.get_shared_resource::<bones::AssetServer>() {
        update_egui_fonts(ctx, &bones_assets);
    }
}

/// Builds a deadlock-free lazy texture loader backed directly by `egui`'s `TextureManager` lock
/// (never acquiring `egui::Context`'s outer `RwLock`, which widgets like `BorderedFrame` and
/// `BorderedButton` already hold for reading inside `ui.data(...)`).
fn build_lazy_egui_loader(
    assets: bones::AssetServer,
    ctx: &egui::Context,
    max_side: usize,
    pixel_art: bool,
) -> bones::EguiTextureLoader {
    let tex_manager = ctx.tex_manager();
    let filter = if pixel_art {
        egui::TextureFilter::Nearest
    } else {
        egui::TextureFilter::Linear
    };

    Arc::new(move |handle: bones::Handle<bones::Image>| {
        let untyped = handle.untyped();
        let cid = *assets.store.asset_ids.get(&untyped)?.value();

        // Copy pixel data and drop the DashMap shard guard before locking `tex_manager` so
        // `AssetServer` locks and `egui`'s `TextureManager` lock never overlap.
        let color_image = {
            let asset = assets.store.assets.get(&cid)?;
            let bones::Image::Data(data) = asset.data.try_cast_ref::<bones::Image>().ok()? else {
                return None;
            };

            if let Some(rgba) = data.as_rgba8() {
                let (w, h) = (rgba.width() as usize, rgba.height() as usize);
                if w > max_side || h > max_side {
                    tracing::warn!(
                        "Skipping egui texture upload for {:?} ({}x{} exceeds max texture side {})",
                        handle,
                        w,
                        h,
                        max_side
                    );
                    return None;
                }
                egui::ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw())
            } else {
                let rgba = data.to_rgba8();
                let (w, h) = (rgba.width() as usize, rgba.height() as usize);
                if w > max_side || h > max_side {
                    tracing::warn!(
                        "Skipping egui texture upload for {:?} ({}x{} exceeds max texture side {})",
                        handle,
                        w,
                        h,
                        max_side
                    );
                    return None;
                }
                egui::ColorImage::from_rgba_unmultiplied([w, h], rgba.as_raw())
            }
        };

        let tex_id = tex_manager.write().alloc(
            format!("Texture {:?}", untyped),
            egui::ImageData::from(color_image),
            egui::TextureOptions {
                magnification: filter,
                minification: filter,
                ..Default::default()
            },
        );
        let tex = egui::TextureHandle::new(tex_manager.clone(), tex_id);
        Some((cid, tex))
    })
}

/// Attaches an on-demand lazy loader to [`bones::EguiTextures`] so `AssetServer` images are only
/// uploaded into `egui` when UI code actually requests them via `EguiTextures::get`/`try_get`.
pub fn attach_lazy_egui_loader(
    game: &bones::Game,
    ctx: &egui::Context,
    device: &wgpu::Device,
    pixel_art: bool,
) {
    let Some(asset_server) = game.get_shared_resource::<bones::AssetServer>() else {
        return;
    };
    let Some(egui_textures) = game.get_shared_resource::<bones::EguiTextures>() else {
        return;
    };

    let assets: bones::AssetServer = (*asset_server).clone();
    let max_side = device.limits().max_texture_dimension_2d as usize;
    egui_textures.set_loader(Some(build_lazy_egui_loader(
        assets, ctx, max_side, pixel_art,
    )));
}

/// Processes hot-reloaded assets, refreshes fonts only when a `Font` asset changed, and syncs
/// only lazily-loaded `EguiTextures` (O(0) when no `AssetServer` images are rendered in `egui`).
pub fn sync_assets_and_egui(game: &mut bones::Game, ctx: &egui::Context) {
    profiling::scope!("renderer::sync_assets_and_egui");
    let mut fonts_changed = false;
    if let Some(mut asset_server) = game.get_shared_resource_mut::<bones::AssetServer>() {
        asset_server.handle_asset_changes(|server, handle| {
            let cid = server
                .store
                .asset_ids
                .get(&handle)
                .map(|entry| *entry.value());
            if let Some(cid) = cid {
                if let Some(asset) = server.store.assets.get(&cid) {
                    if asset.data.try_cast_ref::<bones::Font>().is_ok() {
                        fonts_changed = true;
                    }
                }
            }
        });
    }

    if let Some(asset_server) = game.get_shared_resource::<bones::AssetServer>() {
        if fonts_changed {
            update_egui_fonts(ctx, &asset_server);
        }
        if let Some(egui_textures) = game.get_shared_resource::<bones::EguiTextures>() {
            egui_textures.sync_with_assets(&asset_server);
        }
    }
}

pub fn update_egui_fonts(ctx: &egui::Context, bones_assets: &bones::AssetServer) {
    let mut fonts = egui::FontDefinitions::default();

    for entry in bones_assets.store.assets.iter() {
        let asset = entry.value();
        if let Ok(font) = asset.try_cast_ref::<bones::Font>() {
            let previous = fonts
                .font_data
                .insert(font.family_name.to_string(), font.data.clone().into());
            if previous.is_some() {
                tracing::warn!(
                    "{} Found two fonts with the same family name, using only the latest one",
                    font.family_name
                );
            }
            fonts
                .families
                .entry(egui::FontFamily::Name(font.family_name.clone()))
                .or_default()
                .push(font.family_name.to_string());
        }
    }

    ctx.set_fonts(fonts);
}

pub fn default_load_progress(asset_server: &bones::AssetServer, ctx: &egui::Context) {
    let errored = asset_server.load_progress.errored();

    egui::CentralPanel::default().show(ctx, |ui| {
        let height = ui.available_height();

        let space_size = 0.03;
        let spinner_size = 0.07;
        let text_size = 0.034;
        ui.vertical_centered(|ui| {
            ui.add_space(height * 0.3);

            if errored > 0 {
                ui.label(
                    egui::RichText::new("⚠")
                        .color(egui::Color32::RED)
                        .size(height * spinner_size),
                );
                ui.add_space(height * space_size);
                ui.label(
                    egui::RichText::new(format!(
                        "Error loading {errored} asset{}.",
                        if errored > 1 { "s" } else { "" }
                    ))
                    .color(egui::Color32::RED)
                    .size(height * text_size * 0.75),
                );
            } else {
                ui.add(egui::Spinner::new().size(height * spinner_size));
                ui.add_space(height * space_size);
                ui.label(egui::RichText::new("Loading").size(height * text_size));
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_egui_loader_does_not_deadlock_inside_ctx_data_read_lock() {
        let mut game = bones::Game::new();
        let assets = game.init_shared_resource::<bones::AssetServer>();
        let handle: bones::Handle<bones::Image> = bones::UntypedHandle {
            rid: bones::Ulid(77),
        }
        .typed();
        let cid = bones::Cid([7; 32]);
        let rgba = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 128, 0, 255]));
        assets.store.asset_ids.insert(handle.untyped(), cid);
        assets.store.assets.insert(
            cid,
            bones::LoadedAsset {
                cid,
                pack_spec: None,
                loc: bones::AssetLoc {
                    path: std::path::PathBuf::from("/ui/panel.png"),
                    pack: None,
                },
                dependencies: Vec::new(),
                data: bones::SchemaBox::new(bones::Image::Data(image::DynamicImage::ImageRgba8(
                    rgba,
                ))),
            },
        );
        let assets_owned: bones::AssetServer = (*assets).clone();
        drop(assets);

        game.insert_shared_resource(bones::EguiTextures::default());
        let ctx = egui::Context::default();
        setup_egui(&mut game, &ctx);
        game.shared_resource::<bones::EguiTextures>()
            .set_loader(Some(build_lazy_egui_loader(assets_owned, &ctx, 2048, true)));

        ctx.begin_pass(egui::RawInput::default());
        // Mirrors `BorderedFrame` and `BorderedButton`, which call `EguiTextures::get` while
        // holding `egui::Context::data`'s read lock.
        let tex_id = ctx.data(|map| {
            map.get_temp::<bones::AtomicResource<bones::EguiTextures>>(egui::Id::NULL)
                .unwrap()
                .borrow()
                .unwrap()
                .get(handle)
        });
        let output = ctx.end_pass();

        assert!(output
            .textures_delta
            .set
            .iter()
            .any(|(id, _)| *id == tex_id));
    }
}
