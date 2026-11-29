use std::ops::Range;

use bones_framework::{
    glam::{UVec2, Vec2, Vec3},
    prelude::{self as bones, Ustr},
};

use crate::{
    atlas_pool::{AtlasPool, CachedAtlasAllocation},
    camera::{
        camera_to_clip_matrix, camera_view_size, resolve_camera_viewport, CameraTransform,
        ResolvedViewport,
    },
    convert,
    dynamic_storage::DynamicBuffer,
    line,
};

pub const ENTITY_TYPE_SPRITE: u32 = 0;
pub const ENTITY_TYPE_ATLAS_OR_TILE: u32 = 1;
pub const ENTITY_TYPE_LINE: u32 = 2;
pub const ENTITY_TYPE_VIEWPORT_BG: u32 = 3;

/// Per-instance GPU uniform matching `AtlasSpriteUniform` in `atlas_sprite.wgsl` and `line.wgsl`
/// (192 bytes, 16-byte aligned). Field offsets are preserved for custom standalone WGSL shaders.
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct AtlasSpriteUniform {
    pub entity_type: u32,
    pub _pad0: u32,
    pub _pad1: u32,
    pub _pad2: u32,
    pub transform: [[f32; 4]; 4],
    pub color_tint: [f32; 4],

    pub flip_x: u32,
    pub flip_y: u32,
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],

    pub tile_size: [f32; 2],
    pub image_size: [f32; 2],
    pub padding: [f32; 2],
    pub offset: [f32; 2],

    pub columns: u32,
    pub index: u32,

    pub shader_params0: [f32; 4],
    pub shader_params1: [f32; 4],
}

impl AtlasSpriteUniform {
    pub fn with_material(mut self, material: Option<&bones::SpriteMaterial>) -> Self {
        if let Some(material) = material {
            self.shader_params0 = material.params0.to_array();
            self.shader_params1 = material.params1.to_array();
        }
        self
    }

    pub fn from_atlas_sprite(
        atlas_sprite: &bones::AtlasSprite,
        atlas: &bones::Atlas,
        transform: &bones::Transform,
        uvs: ([f32; 2], [f32; 2]),
        image_size: Vec2,
    ) -> Self {
        let max_tiles = atlas.columns.saturating_mul(atlas.rows);
        let clamped_index = if max_tiles > 0 {
            atlas_sprite.index.min(max_tiles - 1)
        } else {
            0
        };

        Self {
            tile_size: atlas.tile_size.into(),
            columns: atlas.columns,
            padding: atlas.padding.into(),
            offset: atlas.offset.into(),
            index: clamped_index,
            image_size: image_size.into(),
            entity_type: ENTITY_TYPE_ATLAS_OR_TILE,
            flip_x: atlas_sprite.flip_x as u32,
            flip_y: atlas_sprite.flip_y as u32,
            color_tint: convert::color_to_linear_rgba_f32(atlas_sprite.color),
            transform: transform.to_matrix_none().to_cols_array_2d(),
            uv_min: uvs.0,
            uv_max: uvs.1,
            ..Default::default()
        }
    }

    pub fn from_tile(
        tile: &bones::Tile,
        atlas: &bones::Atlas,
        transform: &bones::Transform,
        uvs: ([f32; 2], [f32; 2]),
        image_size: Vec2,
        index: usize,
        tile_layer: &bones::TileLayer,
    ) -> Self {
        let mut transform = *transform;
        let grid_w = tile_layer.grid_size.x.max(1);
        let local_offset = Vec3::new(
            atlas.tile_size.x * ((index as u32 % grid_w) as f32 + 0.5),
            atlas.tile_size.y * ((index as u32 / grid_w) as f32 + 0.5),
            0.0,
        );
        transform.translation += transform.rotation * (local_offset * transform.scale);
        // Tiny sub-pixel expansion prevents hairline cracks between adjacent tiles under fractional zoom.
        transform.scale += Vec3::new(0.01, 0.01, 0.0);

        let max_tiles = atlas.columns.saturating_mul(atlas.rows);
        let clamped_index = if max_tiles > 0 {
            tile.idx.min(max_tiles - 1)
        } else {
            0
        };

        Self {
            tile_size: atlas.tile_size.into(),
            columns: atlas.columns,
            padding: atlas.padding.into(),
            offset: atlas.offset.into(),
            index: clamped_index,
            image_size: image_size.into(),
            entity_type: ENTITY_TYPE_ATLAS_OR_TILE,
            flip_x: tile.flip_x as u32,
            flip_y: tile.flip_y as u32,
            color_tint: convert::color_to_linear_rgba_f32(tile.color),
            transform: transform.to_matrix_none().to_cols_array_2d(),
            uv_min: uvs.0,
            uv_max: uvs.1,
            ..Default::default()
        }
    }

    pub fn from_sprite(
        sprite: &bones::Sprite,
        transform: &bones::Transform,
        uvs: ([f32; 2], [f32; 2]),
        image_size: Vec2,
    ) -> Self {
        Self {
            entity_type: ENTITY_TYPE_SPRITE,
            color_tint: convert::color_to_linear_rgba_f32(sprite.color),
            flip_x: sprite.flip_x as u32,
            flip_y: sprite.flip_y as u32,
            transform: transform.to_matrix_none().to_cols_array_2d(),
            uv_min: uvs.0,
            uv_max: uvs.1,
            tile_size: image_size.into(),
            image_size: image_size.into(),
            ..Default::default()
        }
    }
}

pub struct ResolvedCameraDraw {
    pub viewport: ResolvedViewport,
    pub uniform_offset: u32,
    pub load_clear_color: Option<wgpu::Color>,
    pub viewport_bg_draw: Option<line::LineDrawCall>,
}

pub enum SessionDrawCmd {
    SpriteBatch {
        atlas_id: usize,
        shader: Option<bones::Handle<bones::Shader>>,
        instances: Range<u32>,
    },
    Line(line::LineDrawCall),
}

pub struct PreparedSessionRender {
    pub session_name: Ustr,
    pub cameras: Vec<ResolvedCameraDraw>,
    pub draws: Vec<SessionDrawCmd>,
}

#[derive(Clone)]
enum RenderItemPayload {
    Sprite(AtlasSpriteUniform),
    Line {
        uniform: AtlasSpriteUniform,
        vert_range: Range<usize>,
        idx_range: Range<usize>,
    },
}

struct SortableRenderItem {
    z: f32,
    kind_order: u8,
    atlas_id: usize,
    shader: Option<bones::Handle<bones::Shader>>,
    payload: RenderItemPayload,
}

/// Persistent per-frame scratch buffers reused across frames to avoid steady-state heap churn.
#[derive(Default)]
pub struct FrameScratch {
    pub visible_sessions: Vec<Ustr>,
    pub camera_transforms: Vec<CameraTransform>,
    pub instances: Vec<AtlasSpriteUniform>,
    pub line_vertices: Vec<line::Vertex>,
    pub line_indices: Vec<u32>,
    staged_line_vertices: Vec<line::Vertex>,
    staged_line_indices: Vec<u32>,
    render_items: Vec<SortableRenderItem>,
    pub prepared_sessions: Vec<PreparedSessionRender>,
    session_pool: Vec<PreparedSessionRender>,
    line_tessellator: line::LineTessellator,
}

impl FrameScratch {
    pub fn new() -> Self {
        Self::default()
    }

    fn recycle_prepared_sessions(&mut self) {
        for mut session in self.prepared_sessions.drain(..) {
            session.cameras.clear();
            session.draws.clear();
            self.session_pool.push(session);
        }
    }

    fn take_prepared_session(&mut self, session_name: Ustr) -> PreparedSessionRender {
        if let Some(mut recycled) = self.session_pool.pop() {
            recycled.session_name = session_name;
            recycled.cameras.clear();
            recycled.draws.clear();
            recycled
        } else {
            PreparedSessionRender {
                session_name,
                cameras: Vec::new(),
                draws: Vec::new(),
            }
        }
    }
}

fn resolve_material_shader(
    material: Option<&bones::SpriteMaterial>,
) -> Option<bones::Handle<bones::Shader>> {
    material
        .map(|m| m.shader)
        .filter(|h| *h != bones::Handle::default())
}

fn lookup_cached_image(
    atlas_pool: &AtlasPool,
    image_handle: bones::Handle<bones::Image>,
) -> Option<&CachedAtlasAllocation> {
    if image_handle == bones::Handle::default() {
        return None;
    }
    atlas_pool.cache.get(&image_handle)
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_render_frame(
    game: &bones::Game,
    atlas_pool: &AtlasPool,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    camera_dynamic_uniform: &mut DynamicBuffer,
    dynamic_storage: &mut DynamicBuffer,
    line_buffers: &mut line::LineBuffers,
    scratch: &mut FrameScratch,
    target_size: UVec2,
    scale_factor: f32,
    frame_clear_color: bones::Color,
    elapsed_time: f32,
) {
    profiling::scope!("renderer::prepare_render_frame");

    let assets = game.get_shared_resource::<bones::AssetServer>();

    scratch.camera_transforms.clear();
    scratch.instances.clear();
    scratch.line_vertices.clear();
    scratch.line_indices.clear();
    scratch.staged_line_vertices.clear();
    scratch.staged_line_indices.clear();
    scratch.recycle_prepared_sessions();

    let mut viewport_bg_quad_range: Option<(i32, Range<u32>)> = None;
    let mut first_fullscreen_camera_seen = false;

    let session_count = scratch.visible_sessions.len();
    for session_idx in 0..session_count {
        let session_name = scratch.visible_sessions[session_idx];
        let Some(session) = game.sessions.get(session_name) else {
            continue;
        };

        let entities = session.world.resource::<bones::Entities>();
        let transforms = session.world.component::<bones::Transform>();
        let cameras = session.world.component::<bones::Camera>();
        let clear_color = session.world.get_resource::<bones::ClearColor>();

        let mut raw_cameras: Vec<(
            i32,
            &bones::Camera,
            &bones::Transform,
            ResolvedViewport,
            (f32, f32),
        )> = Vec::new();
        for (_ent, (camera, transform)) in entities.iter_with((&cameras, &transforms)) {
            if !camera.active {
                continue;
            }
            let Some(vp) = resolve_camera_viewport(camera, target_size) else {
                continue;
            };
            let Some(view_size) = camera_view_size(camera, vp.size, scale_factor) else {
                continue;
            };
            raw_cameras.push((camera.priority, camera, transform, vp, view_size));
        }

        if raw_cameras.is_empty() {
            continue;
        }
        raw_cameras.sort_by(|a, b| a.0.cmp(&b.0));

        let mut prepared_session = scratch.take_prepared_session(session_name);

        for (_, camera, transform, vp, view_size_px) in raw_cameras {
            let camera_to_clip = camera_to_clip_matrix(transform, view_size_px);

            let uniform_offset = (scratch.camera_transforms.len() as u32)
                * (std::mem::size_of::<CameraTransform>() as u32);
            scratch.camera_transforms.push(CameraTransform {
                transform: camera_to_clip.to_cols_array_2d(),
                screen_size: vp.size.into(),
                time: elapsed_time,
                ..Default::default()
            });

            let mut load_clear_color = None;
            let mut viewport_bg_draw = None;

            if vp.is_custom {
                if camera.draw_background_color {
                    let color = match (camera.background_color.option(), clear_color.as_deref()) {
                        (Some(color), _) => color,
                        (None, Some(color)) => color.0,
                        (None, None) => frame_clear_color,
                    };
                    let (base_vertex, index_range) = viewport_bg_quad_range
                        .get_or_insert_with(|| {
                            let bv = scratch.line_vertices.len() as i32;
                            let is = scratch.line_indices.len() as u32;
                            let white = [1.0, 1.0, 1.0, 1.0];
                            scratch.line_vertices.extend_from_slice(&[
                                line::Vertex {
                                    position: [-1.0, -1.0],
                                    color: white,
                                },
                                line::Vertex {
                                    position: [1.0, -1.0],
                                    color: white,
                                },
                                line::Vertex {
                                    position: [1.0, 1.0],
                                    color: white,
                                },
                                line::Vertex {
                                    position: [-1.0, 1.0],
                                    color: white,
                                },
                            ]);
                            scratch.line_indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                            let ie = scratch.line_indices.len() as u32;
                            (bv, is..ie)
                        })
                        .clone();

                    let instance_index = scratch.instances.len() as u32;
                    scratch.instances.push(AtlasSpriteUniform {
                        entity_type: ENTITY_TYPE_VIEWPORT_BG,
                        color_tint: convert::color_to_linear_rgba_f32(color),
                        ..Default::default()
                    });
                    viewport_bg_draw = Some(line::LineDrawCall {
                        index_range,
                        base_vertex,
                        instance_index,
                    });
                }
            } else {
                let is_first_fullscreen = !first_fullscreen_camera_seen;
                first_fullscreen_camera_seen = true;

                if camera.draw_background_color {
                    if let Some(explicit_color) = camera.background_color.option() {
                        load_clear_color = Some(convert::color_to_wgpu(explicit_color));
                    } else if is_first_fullscreen {
                        let fallback = clear_color
                            .as_deref()
                            .map(|c| c.0)
                            .unwrap_or(frame_clear_color);
                        load_clear_color = Some(convert::color_to_wgpu(fallback));
                    }
                }
            }

            prepared_session.cameras.push(ResolvedCameraDraw {
                viewport: vp,
                uniform_offset,
                load_clear_color,
                viewport_bg_draw,
            });
        }

        let sprites = session.world.component::<bones::Sprite>();
        let atlases = session.world.component::<bones::AtlasSprite>();
        let tile_layers = session.world.component::<bones::TileLayer>();
        let tiles = session.world.component::<bones::Tile>();
        let paths = session.world.component::<bones::Path2d>();
        let materials = session.world.component::<bones::SpriteMaterial>();

        scratch.render_items.clear();

        for (ent, (sprite, transform)) in entities.iter_with((&sprites, &transforms)) {
            let Some(cached) = lookup_cached_image(atlas_pool, sprite.image) else {
                continue;
            };
            let image_size = Vec2::new(cached.image_size[0], cached.image_size[1]);
            let material = materials.get(ent);
            scratch.render_items.push(SortableRenderItem {
                z: transform.translation.z,
                kind_order: 0,
                atlas_id: cached.atlas_id,
                shader: resolve_material_shader(material),
                payload: RenderItemPayload::Sprite(
                    AtlasSpriteUniform::from_sprite(
                        sprite,
                        transform,
                        (cached.uv_min, cached.uv_max),
                        image_size,
                    )
                    .with_material(material),
                ),
            });
        }

        if let Some(ref assets) = assets {
            for (ent, (atlas_sprite, transform)) in entities.iter_with((&atlases, &transforms)) {
                if atlas_sprite.atlas == bones::Handle::default() {
                    continue;
                }
                let Some(Ok(atlas)) = assets.try_get(atlas_sprite.atlas) else {
                    continue;
                };
                let Some(cached) = lookup_cached_image(atlas_pool, atlas.image) else {
                    continue;
                };
                let image_size = Vec2::new(cached.image_size[0], cached.image_size[1]);
                let material = materials.get(ent);
                scratch.render_items.push(SortableRenderItem {
                    z: transform.translation.z,
                    kind_order: 0,
                    atlas_id: cached.atlas_id,
                    shader: resolve_material_shader(material),
                    payload: RenderItemPayload::Sprite(
                        AtlasSpriteUniform::from_atlas_sprite(
                            atlas_sprite,
                            &atlas,
                            transform,
                            (cached.uv_min, cached.uv_max),
                            image_size,
                        )
                        .with_material(material),
                    ),
                });
            }

            for (layer_ent, (tile_layer, transform)) in
                entities.iter_with((&tile_layers, &transforms))
            {
                if tile_layer.grid_size.x == 0
                    || tile_layer.grid_size.y == 0
                    || tile_layer.atlas == bones::Handle::default()
                {
                    continue;
                }
                let Some(Ok(atlas)) = assets.try_get(tile_layer.atlas) else {
                    continue;
                };
                let Some(cached) = lookup_cached_image(atlas_pool, atlas.image) else {
                    continue;
                };
                let image_size = Vec2::new(cached.image_size[0], cached.image_size[1]);
                let layer_material = materials.get(layer_ent);
                let max_slots = (tile_layer.grid_size.x as usize)
                    .saturating_mul(tile_layer.grid_size.y as usize);

                for (slot_idx, tile_ent) in tile_layer.tiles.iter().take(max_slots).enumerate() {
                    let Some(tile_ent) = tile_ent else {
                        continue;
                    };
                    let Some(tile) = tiles.get(*tile_ent) else {
                        continue;
                    };
                    let material = materials.get(*tile_ent).or(layer_material);
                    scratch.render_items.push(SortableRenderItem {
                        z: transform.translation.z,
                        kind_order: 0,
                        atlas_id: cached.atlas_id,
                        shader: resolve_material_shader(material),
                        payload: RenderItemPayload::Sprite(
                            AtlasSpriteUniform::from_tile(
                                tile,
                                &atlas,
                                transform,
                                (cached.uv_min, cached.uv_max),
                                image_size,
                                slot_idx,
                                tile_layer,
                            )
                            .with_material(material),
                        ),
                    });
                }
            }
        }

        {
            profiling::scope!("renderer::tessellate_paths");
            for (_ent, (path, transform)) in entities.iter_with((&paths, &transforms)) {
                let vert_start = scratch.staged_line_vertices.len();
                let idx_start = scratch.staged_line_indices.len();
                if !scratch.line_tessellator.tessellate_into(
                    path,
                    vert_start,
                    &mut scratch.staged_line_vertices,
                    &mut scratch.staged_line_indices,
                ) {
                    continue;
                }
                let vert_end = scratch.staged_line_vertices.len();
                let idx_end = scratch.staged_line_indices.len();

                let mut line_transform = *transform;
                // Offset paths slightly towards the camera so they draw over co-located sprites.
                line_transform.translation.z += 0.0001;

                scratch.render_items.push(SortableRenderItem {
                    z: line_transform.translation.z,
                    kind_order: 1,
                    atlas_id: 0,
                    shader: None,
                    payload: RenderItemPayload::Line {
                        uniform: AtlasSpriteUniform {
                            entity_type: ENTITY_TYPE_LINE,
                            transform: line_transform.to_matrix_none().to_cols_array_2d(),
                            color_tint: convert::color_to_linear_rgba_f32(path.color),
                            ..Default::default()
                        },
                        vert_range: vert_start..vert_end,
                        idx_range: idx_start..idx_end,
                    },
                });
            }
        }

        // Stable sort back-to-front (ascending Z), grouping same-Z sprites by `(atlas_id, shader)`
        // for instanced batching while interleaving `Path2d` lines at their true Z depth.
        scratch.render_items.sort_by(|a, b| {
            a.z.total_cmp(&b.z)
                .then_with(|| a.kind_order.cmp(&b.kind_order))
                .then_with(|| a.atlas_id.cmp(&b.atlas_id))
                .then_with(|| a.shader.map(|h| h.id).cmp(&b.shader.map(|h| h.id)))
        });

        for item in scratch.render_items.drain(..) {
            match item.payload {
                RenderItemPayload::Sprite(uniform) => {
                    let instance_idx = scratch.instances.len() as u32;
                    scratch.instances.push(uniform);
                    if let Some(SessionDrawCmd::SpriteBatch {
                        atlas_id,
                        shader,
                        instances: range,
                    }) = prepared_session.draws.last_mut()
                    {
                        if *atlas_id == item.atlas_id
                            && *shader == item.shader
                            && range.end == instance_idx
                        {
                            range.end = instance_idx + 1;
                            continue;
                        }
                    }
                    prepared_session.draws.push(SessionDrawCmd::SpriteBatch {
                        atlas_id: item.atlas_id,
                        shader: item.shader,
                        instances: instance_idx..instance_idx + 1,
                    });
                }
                RenderItemPayload::Line {
                    uniform,
                    vert_range,
                    idx_range,
                } => {
                    // Merge consecutive line draws that share the exact same transform (e.g.
                    // multi-color particle batches and wireframe layers at the same Z).
                    if let Some(SessionDrawCmd::Line(last_draw)) = prepared_session.draws.last_mut()
                    {
                        if scratch.instances[last_draw.instance_index as usize].transform
                            == uniform.transform
                        {
                            let vertex_delta =
                                (scratch.line_vertices.len() as i32 - last_draw.base_vertex) as u32;
                            scratch
                                .line_vertices
                                .extend_from_slice(&scratch.staged_line_vertices[vert_range]);
                            scratch.line_indices.extend(
                                scratch.staged_line_indices[idx_range]
                                    .iter()
                                    .map(|&idx| idx + vertex_delta),
                            );
                            last_draw.index_range.end = scratch.line_indices.len() as u32;
                            continue;
                        }
                    }

                    let instance_index = scratch.instances.len() as u32;
                    scratch.instances.push(uniform);

                    let base_vertex = scratch.line_vertices.len() as i32;
                    let index_start = scratch.line_indices.len() as u32;
                    scratch
                        .line_vertices
                        .extend_from_slice(&scratch.staged_line_vertices[vert_range]);
                    scratch
                        .line_indices
                        .extend_from_slice(&scratch.staged_line_indices[idx_range]);
                    let index_end = scratch.line_indices.len() as u32;

                    prepared_session
                        .draws
                        .push(SessionDrawCmd::Line(line::LineDrawCall {
                            index_range: index_start..index_end,
                            base_vertex,
                            instance_index,
                        }));
                }
            }
        }

        scratch.prepared_sessions.push(prepared_session);
    }

    camera_dynamic_uniform.write_pods(device, queue, &scratch.camera_transforms);
    dynamic_storage.write_pods(device, queue, &scratch.instances);
    line_buffers.write_buffers(device, queue, &scratch.line_vertices, &scratch.line_indices);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        atlas_pool::update_atlas_pool, camera::sorted_visible_sessions_into,
        pipeline::create_bind_group_layouts,
    };
    use bones_framework::glam::Vec4;
    use pollster::FutureExt;
    use std::sync::Arc;

    #[test]
    fn uniform_layouts_match_wgsl_alignment_and_offsets() {
        assert_eq!(std::mem::align_of::<AtlasSpriteUniform>(), 16);
        assert_eq!(std::mem::size_of::<AtlasSpriteUniform>(), 192);
        assert_eq!(std::mem::offset_of!(AtlasSpriteUniform, transform), 16);
        assert_eq!(std::mem::offset_of!(AtlasSpriteUniform, color_tint), 80);
        assert_eq!(
            std::mem::offset_of!(AtlasSpriteUniform, shader_params0),
            160
        );
        assert_eq!(
            std::mem::offset_of!(AtlasSpriteUniform, shader_params1),
            176
        );

        assert_eq!(std::mem::size_of::<CameraTransform>(), 256);
        assert_eq!(std::mem::offset_of!(CameraTransform, time), 72);
    }

    #[test]
    fn atlas_and_tile_indices_clamp_to_bounds() {
        let atlas = bones::Atlas {
            tile_size: Vec2::new(16.0, 16.0),
            columns: 4,
            rows: 3,
            ..Default::default()
        };
        let sprite = bones::AtlasSprite {
            index: 99,
            atlas: bones::Handle::default(),
            ..Default::default()
        };
        let uniform = AtlasSpriteUniform::from_atlas_sprite(
            &sprite,
            &atlas,
            &bones::Transform::default(),
            ([0.0, 0.0], [1.0, 1.0]),
            Vec2::new(64.0, 48.0),
        );
        assert_eq!(uniform.index, 11);

        let empty_atlas = bones::Atlas {
            columns: 0,
            rows: 0,
            ..atlas
        };
        let empty_uniform = AtlasSpriteUniform::from_atlas_sprite(
            &sprite,
            &empty_atlas,
            &bones::Transform::default(),
            ([0.0, 0.0], [1.0, 1.0]),
            Vec2::new(64.0, 48.0),
        );
        assert_eq!(empty_uniform.index, 0);
    }

    #[test]
    fn tile_uniform_with_zero_grid_width_does_not_divide_by_zero() {
        let tile = bones::Tile::default();
        let atlas = bones::Atlas {
            tile_size: Vec2::new(16.0, 16.0),
            columns: 4,
            rows: 4,
            ..Default::default()
        };
        let layer = bones::TileLayer {
            map: bones::EntityGridMap {
                tiles: Vec::new(),
                grid_size: UVec2::ZERO,
            },
            atlas: bones::Handle::default(),
        };
        let uniform = AtlasSpriteUniform::from_tile(
            &tile,
            &atlas,
            &bones::Transform::default(),
            ([0.0, 0.0], [1.0, 1.0]),
            Vec2::new(64.0, 64.0),
            0,
            &layer,
        );
        assert_eq!(uniform.entity_type, ENTITY_TYPE_ATLAS_OR_TILE);
    }

    #[test]
    fn prepare_render_frame_batches_sprites_and_merges_same_transform_lines() {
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
        let (texture_layout, storage_layout, camera_layout) = create_bind_group_layouts(&device);
        let texture_layout = Arc::new(texture_layout);
        let storage_layout = Arc::new(storage_layout);
        let camera_layout = Arc::new(camera_layout);
        let camera_entry_size =
            std::num::NonZeroU64::new(std::mem::size_of::<CameraTransform>() as u64);

        let mut atlas_pool = AtlasPool::new(&device, &texture_layout, (256, 256), 4, true);
        let mut dynamic_storage =
            DynamicBuffer::new(&device, storage_layout, 64, wgpu::BufferUsages::STORAGE);
        let mut camera_dynamic_uniform = DynamicBuffer::new_with_binding_size(
            &device,
            camera_layout,
            64,
            wgpu::BufferUsages::STORAGE,
            camera_entry_size,
        );
        let mut line_buffers = line::LineBuffers::new(&device);
        let mut scratch = FrameScratch::new();

        let mut game = bones::Game::new();
        let assets = game.init_shared_resource::<bones::AssetServer>();
        let img_handle = bones::UntypedHandle {
            rid: bones::Ulid(1),
        }
        .typed();
        let img_cid = bones::Cid([1; 32]);
        let rgba = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 255, 255, 255]));
        assets.store.asset_ids.insert(img_handle.untyped(), img_cid);
        assets.store.assets.insert(
            img_cid,
            bones::LoadedAsset {
                cid: img_cid,
                pack_spec: None,
                loc: bones::AssetLoc {
                    path: std::path::PathBuf::from("/test.png"),
                    pack: None,
                },
                dependencies: Vec::new(),
                data: bones::SchemaBox::new(bones::Image::Data(image::DynamicImage::ImageRgba8(
                    rgba,
                ))),
            },
        );
        drop(assets);

        let shader_a = bones::UntypedHandle {
            rid: bones::Ulid(10),
        }
        .typed();
        let shader_b = bones::UntypedHandle {
            rid: bones::Ulid(20),
        }
        .typed();

        game.sessions
            .create_with("world", |s: &mut bones::Session| {
                let mut entities = s.world.resource_mut::<bones::Entities>();
                let cam_ent = entities.create();
                let s1 = entities.create();
                let s2 = entities.create();
                let s3 = entities.create();
                let s4 = entities.create();
                let l1 = entities.create();
                let l2 = entities.create();
                drop(entities);

                let mut transforms = s.world.component_mut::<bones::Transform>();
                transforms.insert(cam_ent, bones::Transform::default());
                for ent in [s1, s2, s3, s4] {
                    transforms.insert(ent, bones::Transform::default());
                }
                transforms.insert(
                    l1,
                    bones::Transform::from_translation(Vec3::new(0.0, 0.0, 5.0)),
                );
                transforms.insert(
                    l2,
                    bones::Transform::from_translation(Vec3::new(0.0, 0.0, 5.0)),
                );

                s.world
                    .component_mut::<bones::Camera>()
                    .insert(cam_ent, bones::Camera::default());

                let mut sprites = s.world.component_mut::<bones::Sprite>();
                for ent in [s1, s2, s3, s4] {
                    sprites.insert(
                        ent,
                        bones::Sprite {
                            image: img_handle,
                            color: bones::Color::WHITE,
                            ..Default::default()
                        },
                    );
                }

                let mut materials = s.world.component_mut::<bones::SpriteMaterial>();
                materials.insert(
                    s1,
                    bones::SpriteMaterial {
                        shader: shader_a,
                        params0: Vec4::new(1.0, 2.0, 3.0, 4.0),
                        params1: Vec4::new(5.0, 6.0, 7.0, 8.0),
                    },
                );
                materials.insert(
                    s2,
                    bones::SpriteMaterial {
                        shader: shader_b,
                        params0: Vec4::splat(9.0),
                        params1: Vec4::splat(10.0),
                    },
                );
                materials.insert(
                    s3,
                    bones::SpriteMaterial {
                        shader: shader_a,
                        params0: Vec4::splat(11.0),
                        params1: Vec4::splat(12.0),
                    },
                );

                let mut paths = s.world.component_mut::<bones::Path2d>();
                paths.insert(
                    l1,
                    bones::Path2d {
                        color: bones::Color::RED,
                        points: vec![Vec2::ZERO, Vec2::new(5.0, 0.0)],
                        thickness: 1.0,
                        line_breaks: Vec::new(),
                    },
                );
                paths.insert(
                    l2,
                    bones::Path2d {
                        color: bones::Color::BLUE,
                        points: vec![Vec2::new(10.0, 0.0), Vec2::new(15.0, 0.0)],
                        thickness: 1.0,
                        line_breaks: Vec::new(),
                    },
                );
            });

        update_atlas_pool(&game, &mut atlas_pool, &queue);
        sorted_visible_sessions_into(&game, &mut scratch.visible_sessions);
        prepare_render_frame(
            &game,
            &atlas_pool,
            &device,
            &queue,
            &mut camera_dynamic_uniform,
            &mut dynamic_storage,
            &mut line_buffers,
            &mut scratch,
            UVec2::new(800, 600),
            1.0,
            bones::Color::BLACK,
            1.5,
        );

        assert_eq!(scratch.prepared_sessions.len(), 1);
        let sprite_batches: Vec<(Option<bones::Handle<bones::Shader>>, Range<u32>)> = scratch
            .prepared_sessions[0]
            .draws
            .iter()
            .filter_map(|cmd| match cmd {
                SessionDrawCmd::SpriteBatch {
                    shader, instances, ..
                } => Some((*shader, instances.clone())),
                SessionDrawCmd::Line(_) => None,
            })
            .collect();

        assert_eq!(
            sprite_batches,
            vec![(None, 0..1), (Some(shader_a), 1..3), (Some(shader_b), 3..4)]
        );

        // Both same-transform Path2d entities merge into one LineDrawCall with 12 indices (2 quads).
        let line_draws: Vec<Range<u32>> = scratch.prepared_sessions[0]
            .draws
            .iter()
            .filter_map(|cmd| match cmd {
                SessionDrawCmd::Line(draw) => Some(draw.index_range.clone()),
                SessionDrawCmd::SpriteBatch { .. } => None,
            })
            .collect();
        assert_eq!(line_draws, vec![0..12]);
    }
}
