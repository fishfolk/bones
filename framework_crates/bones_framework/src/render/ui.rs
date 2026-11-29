//! UI resources & components.

use std::sync::Arc;

use crate::prelude::*;

pub use ::egui;
use serde::Deserialize;

pub mod widgets;

/// The Bones Framework UI plugin.
pub fn ui_plugin(_session: &mut Session) {
    // TODO: remove this plugin if it remains unused.
}

/// Resource containing the [`egui::Context`] that can be used to render UI.
#[derive(HasSchema, Clone, Debug, Default, Deref, DerefMut)]
pub struct EguiCtx(pub egui::Context);

/// [Shared resource](Game::insert_shared_resource) that, if inserted, allows you to modify the raw
/// egui input based on the state of the last game frame.
///
/// This can be useful, for example, for generating arrow-key and Enter key presses from gamepad
/// inputs.
#[derive(HasSchema, Clone, Deref, DerefMut)]
#[schema(no_default)]
pub struct EguiInputHook(pub Arc<dyn Fn(&mut Game, &mut egui::RawInput) + Sync + Send + 'static>);

impl EguiInputHook {
    /// Create a new egui input hook.
    pub fn new<F: Fn(&mut Game, &mut egui::RawInput) + Sync + Send + 'static>(hook: F) -> Self {
        Self(Arc::new(hook))
    }
}

/// Callback invoked by [`EguiTextures`] to lazily upload an [`Image`] asset into `egui` on demand.
///
/// Implementations must allocate directly through [`egui::Context::tex_manager`] rather than
/// calling [`egui::Context::load_texture`] or [`egui::Context::input`], because widgets such as
/// [`BorderedFrame`](crate::render::ui::widgets::BorderedFrame) call [`EguiTextures::get`] while
/// holding [`egui::Context::data`]'s read lock.
pub type EguiTextureLoader =
    Arc<dyn Fn(Handle<Image>) -> Option<(Cid, egui::TextureHandle)> + Sync + Send + 'static>;

#[derive(Default)]
struct LazyEguiTextures {
    textures: HashMap<Handle<Image>, (Cid, egui::TextureHandle)>,
    loader: Option<EguiTextureLoader>,
}

/// Resource that maps image handles to their associated egui textures.
///
/// Entries explicitly inserted via `DerefMut` (field `0`) are returned immediately. Otherwise, if
/// the renderer has attached a lazy loader, [`Self::get`] and [`Self::try_get`] upload the
/// requested [`Image`] into `egui` on first use—avoiding eager GPU uploads of sprites and dynamic
/// simulation textures that are never rendered in UI.
#[derive(HasSchema, Clone, Default)]
#[schema(opaque)]
pub struct EguiTextures(
    /// Explicitly registered egui texture handles.
    pub HashMap<Handle<Image>, egui::TextureHandle>,
    Arc<std::sync::Mutex<LazyEguiTextures>>,
);

impl std::ops::Deref for EguiTextures {
    type Target = HashMap<Handle<Image>, egui::TextureHandle>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for EguiTextures {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl EguiTextures {
    /// Attach or clear the renderer's lazy texture loader callback.
    pub fn set_loader(&self, loader: Option<EguiTextureLoader>) {
        let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
        cache.loader = loader;
    }

    /// Look up the [`egui::TextureId`] for `handle`, lazily uploading it into `egui` if needed.
    ///
    /// Returns `None` if the image is not loaded in [`AssetServer`] or exceeds GPU texture limits.
    pub fn try_get(&self, handle: Handle<Image>) -> Option<egui::TextureId> {
        if let Some(tex) = self.0.get(&handle) {
            return Some(tex.id());
        }

        let loader = {
            let cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, tex)) = cache.textures.get(&handle) {
                return Some(tex.id());
            }
            cache.loader.clone()
        }?;

        let (cid, tex) = loader(handle)?;
        let id = tex.id();
        let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
        cache.textures.insert(handle, (cid, tex));
        Some(id)
    }

    /// Get the [`egui::TextureId`] for the given bones [`Handle<Image>`].
    #[track_caller]
    pub fn get(&self, handle: Handle<Image>) -> egui::TextureId {
        self.try_get(handle)
            .unwrap_or_else(|| panic!("Image handle {handle:?} is not available in EguiTextures"))
    }

    /// Refresh any lazily loaded `egui` textures whose asset [`Cid`] changed and evict handles
    /// that were removed from [`AssetServer`].
    ///
    /// Work scales strictly with the number of images actually displayed in `egui` (zero work when
    /// no `AssetServer` images are used in `egui`).
    pub fn sync_with_assets(&self, asset_server: &AssetServer) {
        let (stale, loader) = {
            let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
            if cache.textures.is_empty() {
                return;
            }
            let mut stale = Vec::new();
            cache.textures.retain(|handle, (cached_cid, _)| {
                let Some(entry) = asset_server.store.asset_ids.get(&handle.untyped()) else {
                    return false;
                };
                if *entry.value() != *cached_cid {
                    stale.push(*handle);
                }
                true
            });
            if stale.is_empty() {
                return;
            }
            (stale, cache.loader.clone())
        };

        let Some(loader) = loader else {
            return;
        };

        for handle in stale {
            if let Some((cid, tex)) = loader(handle) {
                let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
                cache.textures.insert(handle, (cid, tex));
            } else {
                let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
                cache.textures.remove(&handle);
            }
        }
    }

    /// Remove `handle` from both explicit and lazy `egui` texture caches.
    pub fn remove_texture(&mut self, handle: Handle<Image>) {
        self.0.remove(&handle);
        let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
        cache.textures.remove(&handle);
    }

    /// Clear all explicit and lazy `egui` texture handles and detach any active loader.
    pub fn clear_all(&mut self) {
        self.0.clear();
        let mut cache = self.1.lock().unwrap_or_else(|e| e.into_inner());
        cache.textures.clear();
        cache.loader = None;
    }
}

/// A font asset.
#[derive(HasSchema, Clone)]
#[schema(no_default)]
#[type_data(asset_loader(["ttf", "otf"], FontLoader))]
pub struct Font {
    /// The name of the loaded font family.
    pub family_name: Arc<str>,
    /// The egui font data.
    pub data: egui::FontData,
    /// Whether or not this is a monospace font.
    pub monospace: bool,
}

/// Font metadata for buttons, headings, etc, describing the font, size, and color of text to be
/// rendered.
#[derive(HasSchema, Debug, serde::Deserialize, Clone)]
#[derive_type_data(SchemaDeserialize)]
pub struct FontMeta {
    /// The font-family to use.
    #[serde(deserialize_with = "deserialize_arc_str")]
    pub family: Arc<str>,
    /// The font size.
    pub size: f32,
    /// The font color.
    pub color: Color,
}

impl Default for FontMeta {
    fn default() -> Self {
        Self {
            family: "".into(),
            size: Default::default(),
            color: Default::default(),
        }
    }
}

impl From<FontMeta> for egui::FontSelection {
    fn from(val: FontMeta) -> Self {
        egui::FontSelection::FontId(val.id())
    }
}

impl FontMeta {
    /// Get the Egui font ID.
    pub fn id(&self) -> egui::FontId {
        egui::FontId::new(self.size, egui::FontFamily::Name(self.family.clone()))
    }

    /// Create an [`egui::RichText`] that can be passed to [`ui.label()`][egui::Ui::label].
    pub fn rich(&self, t: impl Into<String>) -> egui::RichText {
        egui::RichText::new(t).color(self.color).font(self.id())
    }

    /// Clone the font and set a new color.
    pub fn with_color(&self, color: Color) -> Self {
        Self {
            family: self.family.clone(),
            size: self.size,
            color,
        }
    }
}

fn deserialize_arc_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
    String::deserialize(d).map(|x| x.into())
}

/// The [`Font`] asset loader.
pub struct FontLoader;
impl AssetLoader for FontLoader {
    fn load(&self, _ctx: AssetLoadCtx, bytes: &[u8]) -> BoxedFuture<anyhow::Result<SchemaBox>> {
        let bytes = bytes.to_vec();
        Box::pin(async move {
            let (family_name, monospace) = {
                let face = ttf_parser::Face::parse(&bytes, 0)?;
                (
                    face.names()
                        .into_iter()
                        .filter(|x| x.name_id == ttf_parser::name_id::FAMILY)
                        .find_map(|x| x.to_string())
                        .ok_or_else(|| {
                            anyhow::format_err!("Could not read font family from font file")
                        })?
                        .into(),
                    face.is_monospaced(),
                )
            };
            let data = egui::FontData::from_owned(bytes.to_vec());

            Ok(SchemaBox::new(Font {
                family_name,
                data,
                monospace,
            }))
        })
    }
}

/// Resource for configuring egui rendering.
#[derive(HasSchema, Clone, Debug)]
#[repr(C)]
pub struct EguiSettings {
    /// Custom scale for the UI.
    pub scale: f64,
}

impl Default for EguiSettings {
    fn default() -> Self {
        Self { scale: 1.0 }
    }
}

/// Extension trait with helpers for the egui context
pub trait EguiContextExt {
    /// Clear the UI focus
    fn clear_focus(self);

    /// Get a global runtime state from the EGUI context, returning the default value if it is not
    /// present.
    ///
    /// This is just a convenience wrapper around Egui's built in temporary data store.
    ///
    /// The value will be cloned to get it out of the store without holding a lock.
    fn get_state<T: Clone + Default + Sync + Send + 'static>(self) -> T;

    /// Set a global runtime state from the EGUI context.
    ///
    /// This is just a convenience wrapper around Egui's built in temporary data store.
    fn set_state<T: Clone + Default + Sync + Send + 'static>(self, value: T);
}

impl EguiContextExt for &egui::Context {
    fn clear_focus(self) {
        self.memory_mut(|r| r.request_focus(egui::Id::NULL));
    }
    fn get_state<T: Clone + Default + Sync + Send + 'static>(self) -> T {
        self.data_mut(|data| data.get_temp_mut_or_default::<T>(egui::Id::NULL).clone())
    }
    fn set_state<T: Clone + Default + Sync + Send + 'static>(self, value: T) {
        self.data_mut(|data| *data.get_temp_mut_or_default::<T>(egui::Id::NULL) = value);
    }
}

/// Extension trait with helpers for egui responses
pub trait EguiResponseExt {
    /// Set this response to focused if nothing else is focused
    fn focus_by_default(self, ui: &mut egui::Ui) -> egui::Response;
}

impl EguiResponseExt for egui::Response {
    fn focus_by_default(self, ui: &mut egui::Ui) -> egui::Response {
        if ui.ctx().memory(|r| r.focused().is_none()) {
            ui.ctx().memory_mut(|r| r.request_focus(self.id));

            self
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn egui_textures_loads_lazily_refreshes_on_cid_change_and_evicts_removed() {
        let ctx = egui::Context::default();
        let asset_server = AssetServer::new(DummyIo::new([]), Version::new(0, 1, 0));
        let handle: Handle<Image> = UntypedHandle { rid: Ulid(11) }.typed();
        let cid1 = Cid([1; 32]);
        let cid2 = Cid([2; 32]);
        asset_server.store.asset_ids.insert(handle.untyped(), cid1);

        let load_calls = Arc::new(AtomicUsize::new(0));
        let load_calls_clone = load_calls.clone();
        let assets_clone = asset_server.clone();

        let tex_manager = ctx.tex_manager();
        let textures = EguiTextures::default();
        textures.set_loader(Some(Arc::new(move |h| {
            load_calls_clone.fetch_add(1, Ordering::SeqCst);
            let cid = *assets_clone.store.asset_ids.get(&h.untyped())?.value();
            let tex_id = tex_manager.write().alloc(
                format!("test-{h:?}"),
                egui::ImageData::from(egui::ColorImage::new([2, 2], egui::Color32::WHITE)),
                egui::TextureOptions::NEAREST,
            );
            let tex = egui::TextureHandle::new(tex_manager.clone(), tex_id);
            Some((cid, tex))
        })));

        // Unused assets are never uploaded on sync.
        textures.sync_with_assets(&asset_server);
        assert_eq!(load_calls.load(Ordering::SeqCst), 0);

        // First request inside `ctx.data(...)` read lock loads lazily without deadlocking;
        // second request hits cache.
        let id1 = ctx.data(|_| textures.try_get(handle)).unwrap();
        let id2 = textures.try_get(handle).unwrap();
        assert_eq!(id1, id2);
        assert_eq!(load_calls.load(Ordering::SeqCst), 1);

        // Hot-reload CID change refreshes the cached handle on sync.
        asset_server.store.asset_ids.insert(handle.untyped(), cid2);
        textures.sync_with_assets(&asset_server);
        assert_eq!(load_calls.load(Ordering::SeqCst), 2);

        // Removing the asset from AssetServer evicts it from the lazy cache.
        asset_server.store.asset_ids.remove(&handle.untyped());
        textures.sync_with_assets(&asset_server);
        assert!(textures.try_get(handle).is_none());
    }
}
