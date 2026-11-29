//! Sprite rendering components.

use crate::prelude::*;

/// Sprite session plugin.
pub fn sprite_plugin(_session: &mut Session) {
    Sprite::register_schema();
    AtlasSprite::register_schema();
    ImageRect::register_schema();
    DynamicImageUpdates::register_schema();
}

/// Image component.
#[derive(Clone, HasSchema, Debug)]
#[schema(opaque, no_default)]
#[type_data(asset_loader(["png", "jpg", "jpeg"], ImageAssetLoader))]
pub enum Image {
    /// Loaded image data
    Data(image::DynamicImage),
    /// A reference to image data stored in the external bones renderer.
    External(u32),
}

/// Implements [`AssetLoader`] which attempts to return a [`SchemaBox`]
/// containing [`Image::Data`] schema data.
pub struct ImageAssetLoader;
impl AssetLoader for ImageAssetLoader {
    fn load(&self, _ctx: AssetLoadCtx, bytes: &[u8]) -> BoxedFuture<anyhow::Result<SchemaBox>> {
        let bytes = bytes.to_vec();
        Box::pin(async move {
            Ok(SchemaBox::new(Image::Data(image::load_from_memory(
                &bytes,
            )?)))
        })
    }
}

/// Atlas image component.
#[derive(Clone, HasSchema, Debug, Default)]
#[repr(C)]
#[type_data(metadata_asset("atlas"))]
pub struct Atlas {
    /// The image for the atlas.
    pub image: Handle<Image>,
    /// The size of each tile in the atlas.
    pub tile_size: Vec2,
    /// The number of rows in the atlas.
    pub rows: u32,
    /// The number of columns in the atlas.
    pub columns: u32,
    /// The amount of padding between tiles.
    pub padding: Vec2,
    /// The offset of the first tile from the top-left of the image.
    pub offset: Vec2,

    /// Map tile indices to extra collision metadata. This is optional and
    /// may not be specified for all tiles, or at all.
    pub tile_collision: SMap<String, AtlasCollisionTile>,
}

impl Atlas {
    /// Get the position in pixels of the top-left corner of the atlas tile with the given index.
    pub fn tile_pos(&self, idx: u32) -> Vec2 {
        let row = idx / self.columns;
        let col = idx % self.columns;
        uvec2(col, row).as_vec2() * self.tile_size
    }

    /// Get the size in pixels of the entire atlas image.
    pub fn size(&self) -> Vec2 {
        uvec2(self.columns, self.rows).as_vec2() * self.tile_size
    }
}

/// Metadata to define collider an atlas's tile.
#[derive(Copy, Clone, HasSchema, Debug, Default)]
#[repr(C)]
pub struct AtlasCollisionTile {
    /// min point on AABB
    pub min: Vec2,
    /// max point on AABB
    pub max: Vec2,
}

impl AtlasCollisionTile {
    /// Clamp values between range (0,0) and (1,1).
    ///
    /// How collision metadata is used is implementation specific,
    /// but if using normalized values to scale with tile size,
    /// this is useful for enforcing metadata is valid.
    pub fn clamped_values(&self) -> AtlasCollisionTile {
        let zero = Vec2::ZERO;
        let one = Vec2::new(1.0, 1.0);
        AtlasCollisionTile {
            min: self.min.clamp(zero, one),
            max: self.max.clamp(zero, one),
        }
    }

    /// Return true if both components of max are greater than min.
    /// false if equal on either axis
    pub fn has_area(&self) -> bool {
        let extent = self.max - self.min;
        extent.x > 0.0 && extent.y > 0.0
    }
}

/// A 2D sprite component
#[derive(Clone, HasSchema, Debug, Default)]
#[repr(C)]
pub struct Sprite {
    /// The sprite's color tint
    pub color: Color,
    /// The sprite image handle.
    pub image: Handle<Image>,
    /// Whether or not the flip the sprite horizontally.
    pub flip_x: bool,
    /// Whether or not the flip the sprite vertically.
    pub flip_y: bool,
}

/// An animated sprite component.
///
/// Represents one or more [`Atlas`]s stacked on top of each other, and possibly animated through a
/// range of frames out of the atlas.
#[derive(Debug, Default, Clone, HasSchema)]
#[repr(C)]
pub struct AtlasSprite {
    /// The sprite's color tint
    pub color: Color,
    /// This is the current index in the animation, with an `idx` of `0` meaning that the index in
    /// the sprite sheet will be `start`.
    ///
    /// If the idx is greater than `end - start`, then the animation will loop around.
    pub index: u32,
    /// The atlas handle.
    pub atlas: Handle<Atlas>,
    /// Whether or not the flip the sprite horizontally.
    pub flip_x: bool,
    /// Whether or not the flip the sprite vertically.
    pub flip_y: bool,
}

impl AtlasSprite {
    /// Create a new [`AtlasSprite`] from the given atlas handle.
    pub fn new(atlas: Handle<Atlas>) -> Self {
        Self {
            atlas,
            color: Color::WHITE,
            ..default()
        }
    }
}

/// Pixel rectangle `[x, x + width) × [y, y + height)` inside an [`Image`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, HasSchema)]
#[repr(C)]
pub struct ImageRect {
    /// Left pixel coordinate.
    pub x: u32,
    /// Top pixel coordinate.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl ImageRect {
    /// Create a pixel rectangle from `(x, y, width, height)`.
    #[inline]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Create a pixel rectangle from inclusive min/max coordinates (`min..=max`).
    #[inline]
    pub const fn from_inclusive(min_x: u32, min_y: u32, max_x: u32, max_y: u32) -> Self {
        Self {
            x: min_x,
            y: min_y,
            width: max_x.saturating_sub(min_x).saturating_add(1),
            height: max_y.saturating_sub(min_y).saturating_add(1),
        }
    }

    /// Return the minimal enclosing bounding rectangle of `self` and `other`.
    #[inline]
    pub fn union(self, other: Self) -> Self {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return self;
        }
        let min_x = self.x.min(other.x);
        let min_y = self.y.min(other.y);
        let max_x = self
            .x
            .saturating_add(self.width)
            .max(other.x.saturating_add(other.width));
        let max_y = self
            .y
            .saturating_add(self.height)
            .max(other.y.saturating_add(other.height));
        Self {
            x: min_x,
            y: min_y,
            width: max_x - min_x,
            height: max_y - min_y,
        }
    }
}

/// Shared resource queueing in-place sub-rectangle GPU uploads for dynamically mutated [`Image`]s.
///
/// Games that mutate pixel data inside [`AssetServer`] in place can record dirty rectangles here
/// instead of minting a new [`Cid`] per edit. The renderer updates the existing GPU atlas slot via
/// a partial sub-rect upload without reallocating or re-uploading unchanged pixels.
#[derive(Clone, Debug, Default, HasSchema)]
#[schema(opaque)]
pub struct DynamicImageUpdates {
    /// Pending dirty rectangles per image handle (`None` indicates a full-image upload).
    pub dirty: HashMap<Handle<Image>, Option<ImageRect>>,
}

impl DynamicImageUpdates {
    /// Queue a dirty sub-rectangle for `handle`, merging with any existing queued rect.
    pub fn mark_rect(&mut self, handle: Handle<Image>, rect: ImageRect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.dirty
            .entry(handle)
            .and_modify(|existing| {
                if let Some(prev) = existing {
                    *prev = prev.union(rect);
                }
            })
            .or_insert(Some(rect));
    }

    /// Queue a full-image in-place upload for `handle`.
    pub fn mark_full(&mut self, handle: Handle<Image>) {
        self.dirty.insert(handle, None);
    }

    /// Remove any pending update for `handle` (e.g. on unload/despawn).
    pub fn remove(&mut self, handle: Handle<Image>) {
        self.dirty.remove(&handle);
    }

    /// Drain all queued updates, leaving the queue empty.
    pub fn drain(&mut self) -> impl Iterator<Item = (Handle<Image>, Option<ImageRect>)> + '_ {
        self.dirty.drain()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_rect_union_and_dynamic_updates_merge_cleanly() {
        let a = ImageRect::from_inclusive(2, 4, 5, 7);
        assert_eq!(a, ImageRect::new(2, 4, 4, 4));
        let b = ImageRect::new(4, 2, 6, 4);
        assert_eq!(a.union(b), ImageRect::new(2, 2, 8, 6));
        assert_eq!(ImageRect::default().union(a), a);

        let handle: Handle<Image> = UntypedHandle { rid: Ulid(9) }.typed();
        let mut updates = DynamicImageUpdates::default();
        updates.mark_rect(handle, a);
        updates.mark_rect(handle, b);
        assert_eq!(
            updates.dirty.get(&handle),
            Some(&Some(ImageRect::new(2, 2, 8, 6)))
        );

        // Full update overrides partial rect and stays full on subsequent partial marks.
        updates.mark_full(handle);
        updates.mark_rect(handle, a);
        assert_eq!(updates.dirty.get(&handle), Some(&None));
    }
}
