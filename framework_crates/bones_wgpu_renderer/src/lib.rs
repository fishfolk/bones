//! Renderer for [`bones_framework`] [`Game`][bones::Game]s using [`wgpu`] and [`winit`].

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use bevy_tasks::{IoTaskPool, TaskPool};
use bones_framework::{glam::*, prelude as bones};
use winit::event_loop::{ControlFlow, EventLoop};

pub use wgpu;
pub use winit;

mod app;
mod atlas_pool;
mod camera;
mod convert;
mod dynamic_storage;
mod frame;
mod line;
mod pipeline;
mod rumble;
mod state;
mod storage;
mod ui;

pub use ui::{setup_egui, update_egui_fonts};

/// The prelude.
pub mod prelude {
    pub use crate::*;
}

#[derive(bones_schema::HasSchema, Default, bones::Deref, bones::DerefMut)]
#[schema(no_clone)]
pub(crate) struct LoadingContext(pub Option<LoadingFunction>);

/// Custom loading screen callback type used when [`BonesWgpuRenderer::preload`] is enabled.
pub type LoadingFunction =
    Box<dyn FnMut(&bones::AssetServer, &egui::Context) + Sync + Send + 'static>;

/// Renderer for [`bones_framework`] [`Game`][bones::Game]s using `wgpu`.
pub struct BonesWgpuRenderer {
    /// Whether to load all assets on startup with a loading screen,
    /// or skip straight to running the bones game immediately.
    pub preload: bool,
    /// Optional custom loading screen callback (ignored if [`Self::preload`] is `false`).
    pub custom_load_progress: Option<LoadingFunction>,
    /// Whether to use nearest-neighbor sampling for textures.
    pub pixel_art: bool,
    /// The bones game to run.
    pub game: bones::Game,
    /// The version of the game, used for the asset loader.
    pub game_version: bones::Version,
    /// The `(qualifier, organization, application)` tuple used to pick a persistent storage path.
    pub app_namespace: (String, String, String),
    /// The path to load assets from.
    pub asset_dir: PathBuf,
    /// The path to load asset packs from.
    pub packs_dir: PathBuf,
    /// The title of the window.
    pub window_title: String,
    /// The initial logical size of the window in pixels.
    pub window_size: Vec2,
    /// Optional minimum logical size of the window in pixels.
    pub min_window_size: Option<Vec2>,
    /// Whether the window can be resized by the user.
    pub window_resizable: bool,
    /// Whether the window should start in borderless fullscreen mode.
    pub fullscreen: bool,
    /// Optional icon for the window.
    pub window_icon: Option<winit::window::Icon>,
    /// Present mode used when configuring the swapchain surface (controls VSync).
    pub present_mode: wgpu::PresentMode,
    /// Whether built-in renderer debug hotkeys (`F4` atlas overlay, `F5` shader reload) are active.
    /// Defaults to `cfg!(debug_assertions)`.
    pub debug_hotkeys: bool,
}

impl Default for BonesWgpuRenderer {
    fn default() -> Self {
        Self::new(bones::Game::default())
    }
}

impl BonesWgpuRenderer {
    /// Create a new [`BonesWgpuRenderer`] for the provided game.
    pub fn new(game: bones::Game) -> Self {
        BonesWgpuRenderer {
            preload: true,
            custom_load_progress: None,
            pixel_art: true,
            game,
            game_version: bones::Version::new(0, 1, 0),
            app_namespace: ("local".into(), "developer".into(), "bones_demo_game".into()),
            asset_dir: PathBuf::from("assets"),
            packs_dir: PathBuf::from("packs"),
            window_title: "App".into(),
            window_size: Vec2::new(1280.0, 720.0),
            min_window_size: None,
            window_resizable: true,
            fullscreen: false,
            window_icon: None,
            present_mode: wgpu::PresentMode::AutoVsync,
            debug_hotkeys: cfg!(debug_assertions),
        }
    }

    /// Whether to load all assets on startup with a loading screen.
    pub fn preload(self, preload: bool) -> Self {
        Self { preload, ..self }
    }

    /// Insert a custom loading screen function used in place of the default.
    pub fn loading_screen(mut self, function: LoadingFunction) -> Self {
        self.custom_load_progress = Some(function);
        self
    }

    /// Whether to use nearest-neighbor sampling for textures.
    pub fn pixel_art(self, pixel_art: bool) -> Self {
        Self { pixel_art, ..self }
    }

    /// Set `(qualifier, organization, application)` for persistent storage.
    pub fn namespace(mut self, (qualifier, organization, application): (&str, &str, &str)) -> Self {
        self.app_namespace = (qualifier.into(), organization.into(), application.into());
        self
    }

    /// Set the path to load assets from.
    pub fn asset_dir(self, asset_dir: PathBuf) -> Self {
        Self { asset_dir, ..self }
    }

    /// Set the path to load asset packs from.
    pub fn packs_dir(self, packs_dir: PathBuf) -> Self {
        Self { packs_dir, ..self }
    }

    /// Set the version of the game, used for the asset loader.
    pub fn version(self, game_version: bones::Version) -> Self {
        Self {
            game_version,
            ..self
        }
    }

    /// Set the title of the window.
    pub fn window_title(mut self, title: impl Into<String>) -> Self {
        self.window_title = title.into();
        self
    }

    /// Alias for [`Self::window_title`].
    pub fn title(self, title: impl Into<String>) -> Self {
        self.window_title(title)
    }

    /// Set the initial logical size of the window in pixels.
    pub fn window_size(mut self, size: impl Into<Vec2>) -> Self {
        self.window_size = size.into();
        self
    }

    /// Set the minimum logical size of the window in pixels.
    pub fn min_window_size(mut self, min_size: impl Into<Vec2>) -> Self {
        self.min_window_size = Some(min_size.into());
        self
    }

    /// Set whether the window can be resized by the user.
    pub fn window_resizable(self, window_resizable: bool) -> Self {
        Self {
            window_resizable,
            ..self
        }
    }

    /// Set whether the window should start in borderless fullscreen mode.
    pub fn fullscreen(self, fullscreen: bool) -> Self {
        Self { fullscreen, ..self }
    }

    /// Set the window icon.
    pub fn window_icon(mut self, icon: winit::window::Icon) -> Self {
        self.window_icon = Some(icon);
        self
    }

    /// Set the swapchain present mode.
    pub fn present_mode(self, present_mode: wgpu::PresentMode) -> Self {
        Self {
            present_mode,
            ..self
        }
    }

    /// Enable or disable VSync (`AutoVsync` when `true`, `AutoNoVsync` when `false`).
    pub fn vsync(self, vsync: bool) -> Self {
        self.present_mode(if vsync {
            wgpu::PresentMode::AutoVsync
        } else {
            wgpu::PresentMode::AutoNoVsync
        })
    }

    /// Enable or disable built-in renderer debug hotkeys (`F4` atlas overlay, `F5` shader reload).
    pub fn debug_hotkeys(self, debug_hotkeys: bool) -> Self {
        Self {
            debug_hotkeys,
            ..self
        }
    }

    pub fn run(mut self) {
        let instance = Arc::new(wgpu::Instance::new(&wgpu::InstanceDescriptor::default()));

        self.game
            .insert_shared_resource(LoadingContext(self.custom_load_progress));

        IoTaskPool::init(TaskPool::default);
        if let Some(mut asset_server) = self.game.get_shared_resource_mut::<bones::AssetServer>() {
            asset_server.set_game_version(self.game_version.clone());
            asset_server.set_io(asset_io(&self.asset_dir, &self.packs_dir));

            if self.preload {
                let s = asset_server.clone();
                tracing::info!("Loading assets...");
                IoTaskPool::get()
                    .spawn(async move {
                        if let Err(err) = s.load_assets().await {
                            tracing::error!("Failed to preload assets: {err:?}");
                        }
                    })
                    .detach();
            }

            asset_server.watch_for_changes();
        }

        let mut storage = bones::Storage::with_backend(Box::new(storage::StorageBackend::new(
            &self.app_namespace.0,
            &self.app_namespace.1,
            &self.app_namespace.2,
        )));
        storage.load();
        self.game.insert_shared_resource(storage);

        self.game
            .insert_shared_resource(bones::EguiTextures::default());
        self.game
            .init_shared_resource::<bones::DynamicImageUpdates>();
        #[cfg(not(target_arch = "wasm32"))]
        self.game.init_shared_resource::<bones::ExitBones>();

        self.game.init_shared_resource::<bones::KeyboardInputs>();
        self.game.init_shared_resource::<bones::MouseInputs>();
        self.game.init_shared_resource::<bones::GamepadInputs>();
        self.game.init_shared_resource::<bones::GamepadsRumble>();
        self.game
            .init_shared_resource::<bones::MouseScreenPosition>();
        self.game
            .init_shared_resource::<bones::MouseWorldPosition>();
        {
            let mut bones_window = self.game.init_shared_resource::<bones::Window>();
            if self.fullscreen {
                bones_window.fullscreen = true;
            } else {
                self.fullscreen = bones_window.fullscreen;
            }
            if bones_window.size == Vec2::ZERO {
                bones_window.size = self.window_size;
            }
        }
        self.game
            .init_shared_resource::<bones::debug::FrameDiagState>();

        let event_loop = match EventLoop::builder().build() {
            Ok(el) => el,
            Err(err) => {
                tracing::error!("Failed to create winit event loop: {err}");
                return;
            }
        };
        event_loop.set_control_flow(ControlFlow::Poll);

        let window_config = app::WindowConfig {
            title: self.window_title,
            size: self.window_size,
            min_size: self.min_window_size,
            resizable: self.window_resizable,
            fullscreen: self.fullscreen,
            icon: self.window_icon,
            present_mode: self.present_mode,
        };

        let mut app = app::App::new(
            self.game,
            instance,
            window_config,
            self.preload,
            self.pixel_art,
            self.debug_hotkeys,
        );
        if let Err(err) = event_loop.run_app(&mut app) {
            tracing::error!("Event loop terminated with error: {err}");
        }
        app.shutdown();
    }
}

/// System for handling asset changes in the bones asset server.
pub fn handle_asset_changes(game: &mut bones::Game) {
    if let Some(mut asset_server) = game.get_shared_resource_mut::<bones::AssetServer>() {
        asset_server.handle_asset_changes(|_asset_server, _handle| {});
    }
}

/// A [`bones::AssetIo`] configured for web and local file access.
pub fn asset_io(asset_dir: &Path, packs_dir: &Path) -> impl bones::AssetIo + 'static {
    #[cfg(not(target_arch = "wasm32"))]
    {
        bones::FileAssetIo::new(asset_dir, packs_dir)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = asset_dir;
        let _ = packs_dir;
        let path = web_sys::window()
            .and_then(|w| w.location().pathname().ok())
            .unwrap_or_default();
        let base = path.rsplit_once('/').map(|x| x.0).unwrap_or(&path);
        bones::WebAssetIo::new(&format!("{base}/assets"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_builder_configures_window_options() {
        let renderer = BonesWgpuRenderer::new(bones::Game::new())
            .window_title("Bones Demo")
            .window_size(Vec2::new(1920.0, 1080.0))
            .min_window_size(Vec2::new(640.0, 360.0))
            .window_resizable(false)
            .fullscreen(true)
            .vsync(false)
            .debug_hotkeys(true);

        assert_eq!(renderer.window_title, "Bones Demo");
        assert_eq!(renderer.window_size, Vec2::new(1920.0, 1080.0));
        assert_eq!(renderer.min_window_size, Some(Vec2::new(640.0, 360.0)));
        assert!(!renderer.window_resizable);
        assert!(renderer.fullscreen);
        assert_eq!(renderer.present_mode, wgpu::PresentMode::AutoNoVsync);
        assert!(renderer.debug_hotkeys);
    }
}
