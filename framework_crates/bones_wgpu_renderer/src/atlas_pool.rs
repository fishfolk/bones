use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use bones_framework::prelude as bones;
use guillotiere::{size2, AllocId, Allocation, AtlasAllocator};

#[derive(Clone, Copy, Debug)]
pub struct CachedAtlasAllocation {
    pub atlas_id: usize,
    pub alloc: Allocation,
    pub cid: bones::Cid,
    pub pixel_size: (u32, u32),
    pub pad: (u32, u32),
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub image_size: [f32; 2],
    pub last_used_generation: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingUpload {
    handle: bones::Handle<bones::Image>,
    cid: bones::Cid,
    dirty_rect: Option<bones::ImageRect>,
}

#[derive(Clone, Copy)]
struct AtlasWriteTarget {
    atlas_id: usize,
    alloc: Allocation,
    pad: (u32, u32),
}

/// Packed upload slice metadata written into a reusable staging buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubRectUpload {
    pub alloc_offset_x: u32,
    pub alloc_offset_y: u32,
    pub upload_w: u32,
    pub upload_h: u32,
    pub bytes_per_row: u32,
    pub byte_len: usize,
}

/// Pool of GPU texture atlases supporting stable `Handle<Image>` slots, in-place dirty-rect
/// sub-uploads, persistent staging memory, and empty-page VRAM reclamation.
pub struct AtlasPool {
    device: Arc<wgpu::Device>,
    layout: Arc<wgpu::BindGroupLayout>,
    sampler: wgpu::Sampler,
    atlases: Vec<Option<TextureAtlas>>,
    max_atlases: usize,
    pub default_atlas_size: (u32, u32),
    pub max_texture_dimension_2d: u32,
    pub generation: u64,
    pub cache: HashMap<bones::Handle<bones::Image>, CachedAtlasAllocation>,
    staging_buffer: Vec<u8>,
    pending_uploads: Vec<PendingUpload>,
    pending_seen: HashSet<bones::Handle<bones::Image>>,
    stale_keys: Vec<bones::Handle<bones::Image>>,
    queued_dirty: HashMap<bones::Handle<bones::Image>, Option<bones::ImageRect>>,
}

impl AtlasPool {
    pub fn new(
        device: &Arc<wgpu::Device>,
        layout: &Arc<wgpu::BindGroupLayout>,
        preferred_atlas_size: (u32, u32),
        max_atlases: usize,
        pixel_art: bool,
    ) -> Self {
        let max_texture_dimension_2d = device.limits().max_texture_dimension_2d;
        let default_atlas_size = (
            preferred_atlas_size.0.min(max_texture_dimension_2d),
            preferred_atlas_size.1.min(max_texture_dimension_2d),
        );

        let filter_mode = if pixel_art {
            wgpu::FilterMode::Nearest
        } else {
            wgpu::FilterMode::Linear
        };
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("AtlasPool Shared Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: filter_mode,
            min_filter: filter_mode,
            mipmap_filter: filter_mode,
            ..Default::default()
        });

        AtlasPool {
            device: device.clone(),
            layout: layout.clone(),
            sampler,
            atlases: Vec::new(),
            max_atlases,
            default_atlas_size,
            max_texture_dimension_2d,
            generation: 0,
            cache: HashMap::new(),
            staging_buffer: Vec::new(),
            pending_uploads: Vec::new(),
            pending_seen: HashSet::new(),
            stale_keys: Vec::new(),
            queued_dirty: HashMap::new(),
        }
    }

    pub fn get_atlas(&self, id: usize) -> Option<&TextureAtlas> {
        self.atlases.get(id).and_then(Option::as_ref)
    }

    pub fn active_atlas_count(&self) -> usize {
        self.atlases.iter().filter(|a| a.is_some()).count()
    }

    pub fn active_atlases(&self) -> impl Iterator<Item = &TextureAtlas> {
        self.atlases.iter().filter_map(Option::as_ref)
    }

    /// Allocates space for an image of `image_size` `(width, height)`, reserving a 1px extruded
    /// border on each side whenever the GPU 2D texture limit permits so sampling never bleeds into
    /// adjacent packed sprites.
    ///
    /// Returns `(atlas_id, allocation, atlas_size, (pad_x, pad_y))`.
    pub fn allocate_for_image(
        &mut self,
        image_size: (u32, u32),
    ) -> Result<(usize, Allocation, (u32, u32), (u32, u32)), String> {
        let (img_w, img_h) = image_size;
        if img_w == 0 || img_h == 0 {
            return Err(format!(
                "AtlasPool: cannot allocate zero-sized image {:?}",
                image_size
            ));
        }
        if img_w > self.max_texture_dimension_2d || img_h > self.max_texture_dimension_2d {
            return Err(format!(
                "AtlasPool: image {:?} exceeds GPU max_texture_dimension_2d ({})",
                image_size, self.max_texture_dimension_2d
            ));
        }

        let pad_x = u32::from(img_w.saturating_add(2) <= self.max_texture_dimension_2d);
        let pad_y = u32::from(img_h.saturating_add(2) <= self.max_texture_dimension_2d);
        let alloc_w = img_w + 2 * pad_x;
        let alloc_h = img_h + 2 * pad_y;
        let alloc_size = (alloc_w as i32, alloc_h as i32);

        for (idx, slot) in self.atlases.iter_mut().enumerate() {
            if let Some(atlas) = slot.as_mut() {
                if let Some(alloc) = atlas.allocate(alloc_size) {
                    return Ok((idx, alloc, atlas.size, (pad_x, pad_y)));
                }
            }
        }

        if self.active_atlas_count() < self.max_atlases {
            let free_slot = self.atlases.iter().position(Option::is_none);
            let id = free_slot.unwrap_or(self.atlases.len());
            let atlas_size = (
                self.default_atlas_size.0.max(alloc_w),
                self.default_atlas_size.1.max(alloc_h),
            );

            let mut atlas =
                TextureAtlas::new(&self.device, &self.layout, &self.sampler, id, atlas_size);
            let alloc = atlas.allocate(alloc_size).ok_or_else(|| {
                format!(
                    "AtlasPool: newly created {:?} atlas could not fit {:?}",
                    atlas_size, alloc_size
                )
            })?;
            if let Some(slot_idx) = free_slot {
                self.atlases[slot_idx] = Some(atlas);
            } else {
                self.atlases.push(Some(atlas));
            }
            return Ok((id, alloc, atlas_size, (pad_x, pad_y)));
        }

        Err(format!(
            "AtlasPool: all {} atlases are full, cannot allocate image {:?}",
            self.max_atlases, image_size
        ))
    }

    /// Frees the given allocation back into its atlas, making space reusable.
    pub fn deallocate(&mut self, atlas_id: usize, alloc: Allocation) -> bool {
        if let Some(atlas) = self.atlases.get_mut(atlas_id).and_then(Option::as_mut) {
            atlas.deallocate(alloc.id);
            true
        } else {
            false
        }
    }

    /// Drops GPU textures for any atlas pages whose active allocation count reached zero.
    pub fn reclaim_empty_atlases(&mut self) -> usize {
        let mut reclaimed = 0;
        for slot in &mut self.atlases {
            if slot.as_ref().is_some_and(|atlas| atlas.allocated == 0) {
                if let Some(atlas) = slot.take() {
                    tracing::debug!(
                        "Reclaimed empty atlas #{} ({}x{})",
                        atlas.id,
                        atlas.size.0,
                        atlas.size.1
                    );
                    reclaimed += 1;
                }
            }
        }
        while matches!(self.atlases.last(), Some(None)) {
            self.atlases.pop();
        }
        reclaimed
    }

    fn write_region_to_atlas(
        &mut self,
        queue: &wgpu::Queue,
        target: AtlasWriteTarget,
        raw_rgba: &[u8],
        img_size: (u32, u32),
        dirty_rect: Option<bones::ImageRect>,
    ) {
        let Some(upload) = pack_subrect_extruded_rgba(
            raw_rgba,
            img_size.0,
            img_size.1,
            target.pad.0,
            target.pad.1,
            dirty_rect,
            &mut self.staging_buffer,
        ) else {
            return;
        };

        let Some(atlas) = self.atlases.get(target.atlas_id).and_then(Option::as_ref) else {
            return;
        };

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &atlas.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: target.alloc.rectangle.min.x as u32 + upload.alloc_offset_x,
                    y: target.alloc.rectangle.min.y as u32 + upload.alloc_offset_y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &self.staging_buffer[..upload.byte_len],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(upload.bytes_per_row),
                rows_per_image: Some(upload.upload_h),
            },
            wgpu::Extent3d {
                width: upload.upload_w,
                height: upload.upload_h,
                depth_or_array_layers: 1,
            },
        );
    }
}

/// Packs either the full image or a dirty sub-rectangle into `staging` (256-byte row-aligned),
/// extruding 1px border texels only on edges touched by the dirty rectangle.
pub fn pack_subrect_extruded_rgba(
    raw_rgba: &[u8],
    img_w: u32,
    img_h: u32,
    pad_x: u32,
    pad_y: u32,
    dirty_rect: Option<bones::ImageRect>,
    staging: &mut Vec<u8>,
) -> Option<SubRectUpload> {
    if img_w == 0 || img_h == 0 {
        return None;
    }

    let (dx, dy, dw, dh) = match dirty_rect {
        None => (0, 0, img_w, img_h),
        Some(rect) => {
            let x = rect.x.min(img_w);
            let y = rect.y.min(img_h);
            let w = rect.width.min(img_w - x);
            let h = rect.height.min(img_h - y);
            if w == 0 || h == 0 {
                return None;
            }
            (x, y, w, h)
        }
    };

    let left_pad = if dx == 0 { pad_x } else { 0 };
    let right_pad = if dx + dw == img_w { pad_x } else { 0 };
    let top_pad = if dy == 0 { pad_y } else { 0 };
    let bottom_pad = if dy + dh == img_h { pad_y } else { 0 };

    let upload_w = dw + left_pad + right_pad;
    let upload_h = dh + top_pad + bottom_pad;
    let unpadded_src_row_bytes = (dw as usize) * 4;
    let unpadded_dst_stride = (upload_w as usize) * 4;
    let padded_stride = unpadded_dst_stride.div_ceil(256) * 256;
    let total_bytes = padded_stride * (upload_h as usize);

    if staging.len() < total_bytes {
        staging.resize(total_bytes, 0);
    }

    let write_row = |dst_row_slice: &mut [u8], src_row: &[u8]| {
        let inner_start = (left_pad as usize) * 4;
        let inner_end = inner_start + unpadded_src_row_bytes;
        dst_row_slice[inner_start..inner_end].copy_from_slice(src_row);
        if left_pad > 0 {
            let first_px = &src_row[0..4];
            for px in 0..(left_pad as usize) {
                dst_row_slice[px * 4..(px + 1) * 4].copy_from_slice(first_px);
            }
        }
        if right_pad > 0 {
            let last_px = &src_row[unpadded_src_row_bytes - 4..unpadded_src_row_bytes];
            for px in 0..(right_pad as usize) {
                let start = inner_end + px * 4;
                dst_row_slice[start..start + 4].copy_from_slice(last_px);
            }
        }
    };

    let img_row_stride = (img_w as usize) * 4;
    let dx_bytes = (dx as usize) * 4;

    for row in 0..(dh as usize) {
        let src_offset = ((dy as usize) + row) * img_row_stride + dx_bytes;
        let src_row = &raw_rgba[src_offset..src_offset + unpadded_src_row_bytes];
        let dst_row = (top_pad as usize) + row;
        let dst_offset = dst_row * padded_stride;
        write_row(
            &mut staging[dst_offset..dst_offset + unpadded_dst_stride],
            src_row,
        );
    }

    if top_pad > 0 {
        let first_src_offset = (dy as usize) * img_row_stride + dx_bytes;
        let first_src_row = &raw_rgba[first_src_offset..first_src_offset + unpadded_src_row_bytes];
        for py in 0..(top_pad as usize) {
            let dst_offset = py * padded_stride;
            write_row(
                &mut staging[dst_offset..dst_offset + unpadded_dst_stride],
                first_src_row,
            );
        }
    }

    if bottom_pad > 0 {
        let last_src_offset = ((dy as usize) + (dh as usize) - 1) * img_row_stride + dx_bytes;
        let last_src_row = &raw_rgba[last_src_offset..last_src_offset + unpadded_src_row_bytes];
        for py in 0..(bottom_pad as usize) {
            let dst_row = (top_pad as usize) + (dh as usize) + py;
            let dst_offset = dst_row * padded_stride;
            write_row(
                &mut staging[dst_offset..dst_offset + unpadded_dst_stride],
                last_src_row,
            );
        }
    }

    Some(SubRectUpload {
        alloc_offset_x: pad_x + dx - left_pad,
        alloc_offset_y: pad_y + dy - top_pad,
        upload_w,
        upload_h,
        bytes_per_row: padded_stride as u32,
        byte_len: total_bytes,
    })
}

pub struct TextureAtlas {
    pub id: usize,
    pub size: (u32, u32),
    pub allocator: AtlasAllocator,
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub bind_group: wgpu::BindGroup,
    pub allocated: usize,
}

impl TextureAtlas {
    pub fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        id: usize,
        size: (u32, u32),
    ) -> Self {
        let allocator = AtlasAllocator::new(size2(size.0 as i32, size.1 as i32));

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(&format!("Atlas #{}", id)),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });

        let view = texture.create_view(&Default::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
            label: Some(&format!("Atlas BG #{}", id)),
        });

        TextureAtlas {
            id,
            size,
            allocator,
            texture,
            view,
            bind_group,
            allocated: 0,
        }
    }

    pub fn allocate(&mut self, size: (i32, i32)) -> Option<Allocation> {
        let alloc = self.allocator.allocate(size.into());
        if alloc.is_some() {
            self.allocated += 1;
        }
        alloc
    }

    pub fn deallocate(&mut self, alloc_id: AllocId) {
        self.allocated = self.allocated.saturating_sub(1);
        self.allocator.deallocate(alloc_id);
    }
}

/// Borrow raw RGBA8 bytes without cloning when `img` is already `DynamicImage::ImageRgba8`.
fn rgba8_view(img: &image::DynamicImage) -> (Cow<'_, [u8]>, u32, u32) {
    if let Some(rgba) = img.as_rgba8() {
        (Cow::Borrowed(rgba.as_raw()), rgba.width(), rgba.height())
    } else {
        let rgba = img.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        (Cow::Owned(rgba.into_raw()), w, h)
    }
}

/// Synchronizes all active sprite/atlas/tilemap textures across `game.sessions` into `atlas_pool`.
///
/// Reuses existing atlas allocations in place whenever an image's `Cid` changes with matching
/// dimensions or when partial sub-rects are queued via [`bones::DynamicImageUpdates`]. Reclaims
/// empty GPU atlas pages automatically when their allocation count reaches zero.
pub fn update_atlas_pool(game: &bones::Game, atlas_pool: &mut AtlasPool, queue: &wgpu::Queue) {
    profiling::scope!("renderer::update_atlas_pool");
    let Some(assets) = game.get_shared_resource::<bones::AssetServer>() else {
        return;
    };

    atlas_pool.queued_dirty.clear();
    if let Some(mut updates) = game.get_shared_resource_mut::<bones::DynamicImageUpdates>() {
        atlas_pool.queued_dirty.extend(updates.drain());
    }

    atlas_pool.generation = atlas_pool.generation.wrapping_add(1);
    let gen = atlas_pool.generation;
    atlas_pool.pending_uploads.clear();
    atlas_pool.pending_seen.clear();
    atlas_pool.stale_keys.clear();

    {
        let cache = &mut atlas_pool.cache;
        let pending_uploads = &mut atlas_pool.pending_uploads;
        let pending_seen = &mut atlas_pool.pending_seen;
        let queued_dirty = &atlas_pool.queued_dirty;

        let mut mark_image = |image_handle: bones::Handle<bones::Image>| {
            if image_handle == bones::Handle::default() {
                return;
            }
            let Some(cid) = assets
                .store
                .asset_ids
                .get(&image_handle.untyped())
                .map(|entry| *entry.value())
            else {
                return;
            };

            if let Some(cached) = cache.get_mut(&image_handle) {
                cached.last_used_generation = gen;
                let cid_changed = cached.cid != cid;
                let dirty = queued_dirty.get(&image_handle).copied();
                if (cid_changed || dirty.is_some()) && pending_seen.insert(image_handle) {
                    let dirty_rect = if cid_changed { None } else { dirty.flatten() };
                    pending_uploads.push(PendingUpload {
                        handle: image_handle,
                        cid,
                        dirty_rect,
                    });
                }
            } else if pending_seen.insert(image_handle) {
                pending_uploads.push(PendingUpload {
                    handle: image_handle,
                    cid,
                    dirty_rect: None,
                });
            }
        };

        // Mark every image across all sessions so temporarily hidden sessions (e.g. behind a pause
        // overlay) keep their atlas allocations warm while despawned assets are reclaimed.
        for (_session_name, session) in game.sessions.iter() {
            let entities = session.world.resource::<bones::Entities>();
            let sprites = session.world.component::<bones::Sprite>();
            let atlases = session.world.component::<bones::AtlasSprite>();
            let tile_layers = session.world.component::<bones::TileLayer>();

            for (_ent, sprite) in entities.iter_with(&sprites) {
                mark_image(sprite.image);
            }
            for (_ent, atlas_sprite) in entities.iter_with(&atlases) {
                if atlas_sprite.atlas == bones::Handle::default() {
                    continue;
                }
                if let Some(Ok(atlas)) = assets.try_get(atlas_sprite.atlas) {
                    mark_image(atlas.image);
                }
            }
            for (_ent, tile_layer) in entities.iter_with(&tile_layers) {
                if tile_layer.atlas == bones::Handle::default() {
                    continue;
                }
                if let Some(Ok(atlas)) = assets.try_get(tile_layer.atlas) {
                    mark_image(atlas.image);
                }
            }
        }
    }

    // Sweep unused allocations before uploading new ones so freed atlas space is immediately reusable.
    atlas_pool.stale_keys.extend(
        atlas_pool
            .cache
            .iter()
            .filter_map(|(k, v)| (v.last_used_generation != gen).then_some(*k)),
    );
    let stale_count = atlas_pool.stale_keys.len();
    for i in 0..stale_count {
        let key = atlas_pool.stale_keys[i];
        if let Some(removed) = atlas_pool.cache.remove(&key) {
            tracing::debug!(
                "Reclaiming unused texture allocation from atlas {}: {:?}",
                removed.atlas_id,
                key
            );
            atlas_pool.deallocate(removed.atlas_id, removed.alloc);
        }
    }
    if stale_count > 0 {
        atlas_pool.reclaim_empty_atlases();
    }

    let upload_count = atlas_pool.pending_uploads.len();
    for i in 0..upload_count {
        let pending = atlas_pool.pending_uploads[i];
        let Some(Ok(image)) = assets.try_get(pending.handle) else {
            continue;
        };
        let bones::Image::Data(img) = &*image else {
            continue;
        };

        let (raw, w, h) = rgba8_view(img);

        if let Some(existing) = atlas_pool.cache.get(&pending.handle).copied() {
            if existing.pixel_size == (w, h) {
                atlas_pool.write_region_to_atlas(
                    queue,
                    AtlasWriteTarget {
                        atlas_id: existing.atlas_id,
                        alloc: existing.alloc,
                        pad: existing.pad,
                    },
                    &raw,
                    (w, h),
                    pending.dirty_rect,
                );
                if let Some(entry) = atlas_pool.cache.get_mut(&pending.handle) {
                    entry.cid = pending.cid;
                    entry.last_used_generation = gen;
                }
                continue;
            }

            // Image dimensions changed; replace its atlas slot.
            atlas_pool.cache.remove(&pending.handle);
            atlas_pool.deallocate(existing.atlas_id, existing.alloc);
            atlas_pool.reclaim_empty_atlases();
        }

        let (atlas_id, alloc, (atlas_w, atlas_h), (pad_x, pad_y)) =
            match atlas_pool.allocate_for_image((w, h)) {
                Ok(res) => res,
                Err(err) => {
                    tracing::error!("{err}");
                    continue;
                }
            };

        let rect = alloc.rectangle;
        let inner_min_x = rect.min.x as u32 + pad_x;
        let inner_min_y = rect.min.y as u32 + pad_y;
        let uv_min = [
            inner_min_x as f32 / atlas_w as f32,
            inner_min_y as f32 / atlas_h as f32,
        ];
        let uv_max = [
            (inner_min_x + w) as f32 / atlas_w as f32,
            (inner_min_y + h) as f32 / atlas_h as f32,
        ];
        let image_size = [w as f32, h as f32];

        atlas_pool.write_region_to_atlas(
            queue,
            AtlasWriteTarget {
                atlas_id,
                alloc,
                pad: (pad_x, pad_y),
            },
            &raw,
            (w, h),
            None,
        );

        atlas_pool.cache.insert(
            pending.handle,
            CachedAtlasAllocation {
                atlas_id,
                alloc,
                cid: pending.cid,
                pixel_size: (w, h),
                pad: (pad_x, pad_y),
                uv_min,
                uv_max,
                image_size,
                last_used_generation: gen,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pollster::FutureExt;

    #[test]
    fn extruded_full_upload_replicates_edges_and_aligns_rows() {
        let raw = [
            255, 0, 0, 255, 0, 255, 0, 255, // row 0
            0, 0, 255, 255, 255, 255, 255, 255, // row 1
        ];
        let mut staging = Vec::new();
        let upload = pack_subrect_extruded_rgba(&raw, 2, 2, 1, 1, None, &mut staging).unwrap();
        assert_eq!((upload.alloc_offset_x, upload.alloc_offset_y), (0, 0));
        assert_eq!(
            (upload.upload_w, upload.upload_h, upload.bytes_per_row),
            (4, 4, 256)
        );
        assert_eq!(upload.byte_len, 256 * 4);

        let px = |x: usize, y: usize| -> [u8; 4] {
            let off = y * (upload.bytes_per_row as usize) + x * 4;
            [
                staging[off],
                staging[off + 1],
                staging[off + 2],
                staging[off + 3],
            ]
        };

        assert_eq!(px(0, 0), [255, 0, 0, 255]);
        assert_eq!(px(1, 0), [255, 0, 0, 255]);
        assert_eq!(px(2, 0), [0, 255, 0, 255]);
        assert_eq!(px(3, 0), [0, 255, 0, 255]);
        assert_eq!(px(1, 1), [255, 0, 0, 255]);
        assert_eq!(px(2, 1), [0, 255, 0, 255]);
        assert_eq!(px(1, 2), [0, 0, 255, 255]);
        assert_eq!(px(2, 2), [255, 255, 255, 255]);
        assert_eq!(px(0, 3), [0, 0, 255, 255]);
        assert_eq!(px(3, 3), [255, 255, 255, 255]);
    }

    #[test]
    fn dirty_subrect_skips_untouched_borders_and_extrudes_touched_edges() {
        // 4x4 image where pixel (x, y) has color [x, y, 100, 255].
        let mut raw = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                raw.extend_from_slice(&[x, y, 100, 255]);
            }
        }
        let mut staging = Vec::new();

        // Strictly interior rect (1, 1, 2, 2): zero border padding touched.
        let interior = pack_subrect_extruded_rgba(
            &raw,
            4,
            4,
            1,
            1,
            Some(bones::ImageRect::new(1, 1, 2, 2)),
            &mut staging,
        )
        .unwrap();
        assert_eq!((interior.alloc_offset_x, interior.alloc_offset_y), (2, 2));
        assert_eq!((interior.upload_w, interior.upload_h), (2, 2));
        assert_eq!(&staging[0..4], &[1, 1, 100, 255]);
        assert_eq!(&staging[4..8], &[2, 1, 100, 255]);

        // Top-left corner rect (0, 0, 2, 2): extrudes left + top only, not right/bottom.
        let tl = pack_subrect_extruded_rgba(
            &raw,
            4,
            4,
            1,
            1,
            Some(bones::ImageRect::new(0, 0, 2, 2)),
            &mut staging,
        )
        .unwrap();
        assert_eq!((tl.alloc_offset_x, tl.alloc_offset_y), (0, 0));
        assert_eq!((tl.upload_w, tl.upload_h), (3, 3));
        assert_eq!(&staging[0..4], &[0, 0, 100, 255]); // extruded top-left corner
        assert_eq!(&staging[4..8], &[0, 0, 100, 255]); // extruded top row x=0
        assert_eq!(&staging[8..12], &[1, 0, 100, 255]); // extruded top row x=1
    }

    #[test]
    fn dirty_rect_and_cid_update_reuse_slot_and_reclaim_empty_pages() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Some(adapter) = instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .block_on()
        else {
            return;
        };
        let required_limits = wgpu::Limits::default().using_resolution(adapter.limits());
        let Ok((device, queue)) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    required_limits,
                    ..Default::default()
                },
                None,
            )
            .block_on()
        else {
            return;
        };

        let device = Arc::new(device);
        let (texture_layout, _, _) = crate::pipeline::create_bind_group_layouts(&device);
        let texture_layout = Arc::new(texture_layout);
        let mut atlas_pool = AtlasPool::new(&device, &texture_layout, (64, 64), 4, true);

        let mut game = bones::Game::new();
        let assets = game.init_shared_resource::<bones::AssetServer>();
        let img_handle: bones::Handle<bones::Image> = bones::UntypedHandle {
            rid: bones::Ulid(1),
        }
        .typed();
        let cid1 = bones::Cid([1; 32]);
        let rgba = image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 20, 30, 255]));
        assets.store.asset_ids.insert(img_handle.untyped(), cid1);
        assets.store.assets.insert(
            cid1,
            bones::LoadedAsset {
                cid: cid1,
                pack_spec: None,
                loc: bones::AssetLoc {
                    path: std::path::PathBuf::from("/chunk.png"),
                    pack: None,
                },
                dependencies: Vec::new(),
                data: bones::SchemaBox::new(bones::Image::Data(image::DynamicImage::ImageRgba8(
                    rgba,
                ))),
            },
        );
        drop(assets);

        let sprite_ent = {
            let mut ent_out = None;
            game.sessions
                .create_with("world", |s: &mut bones::Session| {
                    let ent = s.world.resource_mut::<bones::Entities>().create();
                    s.world.component_mut::<bones::Sprite>().insert(
                        ent,
                        bones::Sprite {
                            image: img_handle,
                            color: bones::Color::WHITE,
                            ..Default::default()
                        },
                    );
                    ent_out = Some(ent);
                });
            ent_out.unwrap()
        };

        // Initial upload allocates slot on atlas 0.
        update_atlas_pool(&game, &mut atlas_pool, &queue);
        let initial = *atlas_pool.cache.get(&img_handle).unwrap();
        assert_eq!(atlas_pool.active_atlas_count(), 1);

        // Dirty-rect update keeps the exact same allocation ID and atlas slot.
        game.init_shared_resource::<bones::DynamicImageUpdates>()
            .mark_rect(img_handle, bones::ImageRect::new(2, 2, 4, 4));
        update_atlas_pool(&game, &mut atlas_pool, &queue);
        let after_dirty = *atlas_pool.cache.get(&img_handle).unwrap();
        assert_eq!(after_dirty.atlas_id, initial.atlas_id);
        assert_eq!(after_dirty.alloc.id, initial.alloc.id);

        // Legacy CID bump with identical dimensions ALSO reuses the same slot in place.
        let cid2 = bones::Cid([2; 32]);
        {
            let assets = game.shared_resource::<bones::AssetServer>();
            let (_, mut asset) = assets.store.assets.remove(&cid1).unwrap();
            asset.cid = cid2;
            assets.store.assets.insert(cid2, asset);
            assets.store.asset_ids.insert(img_handle.untyped(), cid2);
        }
        update_atlas_pool(&game, &mut atlas_pool, &queue);
        let after_cid = *atlas_pool.cache.get(&img_handle).unwrap();
        assert_eq!(after_cid.atlas_id, initial.atlas_id);
        assert_eq!(after_cid.alloc.id, initial.alloc.id);
        assert_eq!(after_cid.cid, cid2);

        // Despawning the sprite reclaims both the allocation and the empty atlas page.
        game.sessions
            .get_mut("world")
            .unwrap()
            .world
            .resource_mut::<bones::Entities>()
            .kill(sprite_ent);
        update_atlas_pool(&game, &mut atlas_pool, &queue);
        assert!(atlas_pool.cache.is_empty());
        assert_eq!(atlas_pool.active_atlas_count(), 0);
    }
}
