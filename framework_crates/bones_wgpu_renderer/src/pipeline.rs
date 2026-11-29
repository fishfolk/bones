use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use bones_framework::prelude as bones;

use crate::{
    camera::CameraTransform,
    frame::{PreparedSessionRender, SessionDrawCmd},
    line,
};

pub const DEFAULT_SPRITE_WGSL: &str = include_str!("atlas_sprite.wgsl");

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 3],
    pub tex_coords: [f32; 2],
}

impl Vertex {
    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        use std::mem;
        wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<Vertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x3,
                },
                wgpu::VertexAttribute {
                    offset: mem::size_of::<[f32; 3]>() as wgpu::BufferAddress,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x2,
                },
            ],
        }
    }
}

pub const VERTICES: &[Vertex] = &[
    // Top-left
    Vertex {
        position: [-0.5, 0.5, 0.0],
        tex_coords: [0.0, 0.0],
    },
    // Bottom-left
    Vertex {
        position: [-0.5, -0.5, 0.0],
        tex_coords: [0.0, 1.0],
    },
    // Bottom-right
    Vertex {
        position: [0.5, -0.5, 0.0],
        tex_coords: [1.0, 1.0],
    },
    // Top-right
    Vertex {
        position: [0.5, 0.5, 0.0],
        tex_coords: [1.0, 0.0],
    },
];

pub const INDICES: &[u16] = &[0, 1, 2, 0, 2, 3];

pub fn create_bind_group_layouts(
    device: &wgpu::Device,
) -> (
    wgpu::BindGroupLayout,
    wgpu::BindGroupLayout,
    wgpu::BindGroupLayout,
) {
    let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
        label: Some("texture_bind_group_layout"),
    });

    let storage_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("storage_bind_group_layout"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });

    let camera_entry_size =
        std::num::NonZeroU64::new(std::mem::size_of::<CameraTransform>() as u64);
    let camera_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("camera_bind_group_layout"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: true,
                min_binding_size: camera_entry_size,
            },
            count: None,
        }],
    });

    (texture_layout, storage_layout, camera_layout)
}

/// Strips `//` line comments and nested `/* ... */` WGSL block comments so entry-point detection
/// is not fooled by commented-out `@vertex` declarations.
fn strip_wgsl_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut block_depth: usize = 0;

    while i < bytes.len() {
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
        } else {
            let ch = source[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

pub fn is_standalone_sprite_wgsl(source: &str) -> bool {
    let stripped = strip_wgsl_comments(source);
    stripped.split_whitespace().any(|tok| tok == "@vertex")
        || stripped.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("fn vs_main")
        })
}

pub fn build_custom_sprite_wgsl(wgsl_source: &str) -> Cow<'_, str> {
    if is_standalone_sprite_wgsl(wgsl_source) {
        Cow::Borrowed(wgsl_source)
    } else if let Some((prelude, _)) = DEFAULT_SPRITE_WGSL.split_once("// @default_fragment") {
        Cow::Owned(format!("{prelude}\n{wgsl_source}"))
    } else {
        tracing::error!("Built-in atlas_sprite.wgsl is missing the `// @default_fragment` marker");
        Cow::Borrowed(wgsl_source)
    }
}

/// Owns the default sprite/line pipelines and cached custom sprite shader pipelines.
pub struct PipelineCache {
    sprite_pipeline_layout: wgpu::PipelineLayout,
    pub sprite_pipeline: wgpu::RenderPipeline,
    pub line_pipeline: wgpu::RenderPipeline,
    pub custom_sprite_pipelines: HashMap<bones::Handle<bones::Shader>, wgpu::RenderPipeline>,
    attempted_shaders: HashSet<bones::Handle<bones::Shader>>,
    view_format: wgpu::TextureFormat,
}

impl PipelineCache {
    pub fn new(
        device: &wgpu::Device,
        texture_layout: &wgpu::BindGroupLayout,
        storage_layout: &wgpu::BindGroupLayout,
        camera_layout: &wgpu::BindGroupLayout,
        view_format: wgpu::TextureFormat,
    ) -> Self {
        let sprite_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Sprite Render Pipeline Layout"),
                bind_group_layouts: &[texture_layout, storage_layout, camera_layout],
                push_constant_ranges: &[],
            });

        let sprite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Default Sprite Shader"),
            source: wgpu::ShaderSource::Wgsl(DEFAULT_SPRITE_WGSL.into()),
        });
        let sprite_pipeline = Self::create_sprite_pipeline_with_layout(
            device,
            &sprite_pipeline_layout,
            view_format,
            &sprite_shader,
            Some("Sprite Render Pipeline"),
        );

        let line_pipeline =
            Self::create_line_pipeline(device, storage_layout, camera_layout, view_format);

        Self {
            sprite_pipeline_layout,
            sprite_pipeline,
            line_pipeline,
            custom_sprite_pipelines: HashMap::new(),
            attempted_shaders: HashSet::new(),
            view_format,
        }
    }

    pub fn rebuild_for_format(
        &mut self,
        device: &wgpu::Device,
        storage_layout: &wgpu::BindGroupLayout,
        camera_layout: &wgpu::BindGroupLayout,
        view_format: wgpu::TextureFormat,
    ) {
        if self.view_format == view_format {
            return;
        }
        self.view_format = view_format;

        let sprite_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Default Sprite Shader"),
            source: wgpu::ShaderSource::Wgsl(DEFAULT_SPRITE_WGSL.into()),
        });
        self.sprite_pipeline = Self::create_sprite_pipeline_with_layout(
            device,
            &self.sprite_pipeline_layout,
            view_format,
            &sprite_shader,
            Some("Sprite Render Pipeline"),
        );
        self.line_pipeline =
            Self::create_line_pipeline(device, storage_layout, camera_layout, view_format);
        self.custom_sprite_pipelines.clear();
        self.attempted_shaders.clear();
    }

    fn create_sprite_pipeline_with_layout(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        view_format: wgpu::TextureFormat,
        shader: &wgpu::ShaderModule,
        label: Option<&str>,
    ) -> wgpu::RenderPipeline {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label,
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                buffers: &[Vertex::desc()],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: view_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview: None,
            cache: None,
        })
    }

    fn create_line_pipeline(
        device: &wgpu::Device,
        storage_layout: &wgpu::BindGroupLayout,
        camera_layout: &wgpu::BindGroupLayout,
        view_format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let line_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Line Shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("line.wgsl").into()),
        });

        let line_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Line Render Pipeline Layout"),
            bind_group_layouts: &[storage_layout, camera_layout],
            push_constant_ranges: &[],
        });

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Line Render Pipeline"),
            layout: Some(&line_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &line_shader,
                entry_point: Some("vs_main"),
                buffers: &[line::Vertex::desc()],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &line_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: view_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview: None,
            cache: None,
        })
    }

    pub fn compile_custom_sprite_pipeline(
        &self,
        device: &wgpu::Device,
        label: &str,
        wgsl_source: &str,
    ) -> Option<wgpu::RenderPipeline> {
        let source = build_custom_sprite_wgsl(wgsl_source);

        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(source),
        });
        if let Some(err) = pollster::block_on(device.pop_error_scope()) {
            tracing::warn!("Shader compilation failed for {label}: {err}");
            return None;
        }

        device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = Self::create_sprite_pipeline_with_layout(
            device,
            &self.sprite_pipeline_layout,
            self.view_format,
            &shader,
            Some(label),
        );
        if let Some(err) = pollster::block_on(device.pop_error_scope()) {
            tracing::warn!("Shader pipeline creation failed for {label}: {err}");
            return None;
        }

        Some(pipeline)
    }

    pub fn ensure_custom_shaders_compiled(
        &mut self,
        device: &wgpu::Device,
        game: &bones::Game,
        prepared_sessions: &[PreparedSessionRender],
    ) {
        let mut to_compile: Vec<(bones::Handle<bones::Shader>, String, String)> = Vec::new();
        let mut seen: HashSet<bones::Handle<bones::Shader>> = HashSet::new();

        {
            let Some(asset_server) = game.get_shared_resource::<bones::AssetServer>() else {
                return;
            };

            for prepared in prepared_sessions {
                for draw_cmd in &prepared.draws {
                    let SessionDrawCmd::SpriteBatch {
                        shader: Some(handle),
                        ..
                    } = draw_cmd
                    else {
                        continue;
                    };
                    if self.custom_sprite_pipelines.contains_key(handle)
                        || self.attempted_shaders.contains(handle)
                        || !seen.insert(*handle)
                    {
                        continue;
                    }
                    let Some(Ok(shader)) = asset_server.try_get(*handle) else {
                        continue;
                    };
                    let label = shader
                        .path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| format!("{handle:?}"));
                    to_compile.push((*handle, label, shader.source.clone()));
                }
            }
        }

        for (handle, label, source) in to_compile {
            self.attempted_shaders.insert(handle);
            if let Some(pipeline) = self.compile_custom_sprite_pipeline(device, &label, &source) {
                self.custom_sprite_pipelines.insert(handle, pipeline);
            }
        }
    }

    pub fn reload_shaders_from_disk(&mut self, device: &wgpu::Device, game: &bones::Game) {
        let shader_paths: Vec<(bones::Handle<bones::Shader>, PathBuf)> = {
            let Some(asset_server) = game.get_shared_resource::<bones::AssetServer>() else {
                return;
            };
            asset_server
                .store
                .asset_ids
                .iter()
                .filter_map(|entry| {
                    let handle = (*entry.key()).typed::<bones::Shader>();
                    let cid = *entry.value();
                    let asset = asset_server.store.assets.get(&cid)?;
                    let shader = asset.data.try_cast_ref::<bones::Shader>().ok()?;
                    let path = shader.path.clone()?;
                    Some((handle, path))
                })
                .collect()
        };

        for (handle, path) in shader_paths {
            let label = path.display().to_string();
            let wgsl_source = match std::fs::read_to_string(&path) {
                Ok(source) => source,
                Err(err) => {
                    tracing::warn!("Failed to read shader {:?} (F5): {err}", path);
                    continue;
                }
            };

            self.attempted_shaders.insert(handle);
            if let Some(new_pipeline) =
                self.compile_custom_sprite_pipeline(device, &label, &wgsl_source)
            {
                self.custom_sprite_pipelines.insert(handle, new_pipeline);
                tracing::info!("Reloaded shader {:?} (F5)", path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pollster::FutureExt;

    #[test]
    fn standalone_detection_ignores_block_and_line_comments() {
        let frag_only = r#"
/* @vertex
fn vs_main() {} */
// @vertex fn vs_main() {}
@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(1.0);
}
"#;
        assert!(!is_standalone_sprite_wgsl(frag_only));
        assert!(is_standalone_sprite_wgsl(DEFAULT_SPRITE_WGSL));
    }

    #[test]
    fn wgsl_shaders_and_custom_pipeline_f5_fallback_validate() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Some(adapter) = instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .block_on()
        else {
            return;
        };
        let required_limits = wgpu::Limits::default().using_resolution(adapter.limits());
        let Ok((device, _queue)) = adapter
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

        let (texture_layout, storage_layout, camera_layout) = create_bind_group_layouts(&device);
        let mut cache = PipelineCache::new(
            &device,
            &texture_layout,
            &storage_layout,
            &camera_layout,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        );

        let valid_fragment_wgsl = r#"
@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let inst = sprite_data[in.inst_index];
    let uv = resolve_atlas_uv(inst, in.quad_uv);
    let tex_col = textureSampleLevel(diffuseTex, texSampler, uv, 0.0);
    let wave = 0.5 + 0.5 * sin(camera.time + in.world_pos.x * 0.05);
    return vec4<f32>(tex_col.rgb * inst.shader_params0.rgb * wave + inst.shader_params1.rgb * 0.0, tex_col.a);
}
"#;
        assert!(cache
            .compile_custom_sprite_pipeline(&device, "fragment_only.wgsl", valid_fragment_wgsl)
            .is_some());
        assert!(cache
            .compile_custom_sprite_pipeline(&device, "standalone.wgsl", DEFAULT_SPRITE_WGSL)
            .is_some());
        assert!(cache
            .compile_custom_sprite_pipeline(&device, "broken.wgsl", "invalid wgsl @@@")
            .is_none());
        assert!(cache
            .compile_custom_sprite_pipeline(
                &device,
                "missing_entry.wgsl",
                "fn helper() -> f32 { return 1.0; }"
            )
            .is_none());

        let temp_dir = std::env::temp_dir().join(format!(
            "bones_wgpu_shader_reload_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let shader_path = temp_dir.join("water.wgsl");
        std::fs::write(&shader_path, valid_fragment_wgsl).unwrap();

        let mut game = bones::Game::new();
        let assets = game.init_shared_resource::<bones::AssetServer>();
        let handle: bones::Handle<bones::Shader> = bones::UntypedHandle {
            rid: bones::Ulid(42),
        }
        .typed();
        let cid = bones::Cid([7; 32]);
        assets.store.asset_ids.insert(handle.untyped(), cid);
        assets.store.assets.insert(
            cid,
            bones::LoadedAsset {
                cid,
                pack_spec: None,
                loc: bones::AssetLoc {
                    path: PathBuf::from("/shaders/water.wgsl"),
                    pack: None,
                },
                dependencies: Vec::new(),
                data: bones::SchemaBox::new(bones::Shader {
                    source: valid_fragment_wgsl.to_string(),
                    path: Some(shader_path.clone()),
                }),
            },
        );
        drop(assets);

        cache.reload_shaders_from_disk(&device, &game);
        assert!(cache.custom_sprite_pipelines.contains_key(&handle));

        // Broken WGSL on disk keeps the last working pipeline.
        std::fs::write(&shader_path, "invalid wgsl syntax !!!").unwrap();
        cache.reload_shaders_from_disk(&device, &game);
        assert!(cache.custom_sprite_pipelines.contains_key(&handle));

        // Missing file on disk keeps the last working pipeline.
        std::fs::remove_file(&shader_path).unwrap();
        cache.reload_shaders_from_disk(&device, &game);
        assert!(cache.custom_sprite_pipelines.contains_key(&handle));

        // Restoring valid WGSL recompiles cleanly.
        std::fs::write(&shader_path, valid_fragment_wgsl).unwrap();
        cache.reload_shaders_from_disk(&device, &game);
        assert!(cache.custom_sprite_pipelines.contains_key(&handle));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
