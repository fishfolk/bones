// Must match AtlasSpriteUniform in frame.rs (192 bytes, 16-byte aligned).
struct AtlasSpriteUniform {
    entity_type:    u32,
    _pad0:          u32,
    _pad1:          u32,
    _pad2:          u32,
    transform:      mat4x4<f32>,
    color_tint:     vec4<f32>,

    flip_x:         u32,
    flip_y:         u32,
    uv_min:         vec2<f32>,
    uv_max:         vec2<f32>,

    tile_size:      vec2<f32>,
    image_size:     vec2<f32>,
    padding:        vec2<f32>,
    offset:         vec2<f32>,

    columns:        u32,
    index:          u32,

    shader_params0: vec4<f32>,
    shader_params1: vec4<f32>,
};

struct CameraUniform {
    transform: mat4x4<f32>,
    screen_size: vec2<f32>,
    time: f32,
    _pad1: u32,
}

@group(0) @binding(0) var diffuseTex: texture_2d<f32>;
@group(0) @binding(1) var texSampler: sampler;

@group(1) @binding(0)
var<storage, read> sprite_data: array<AtlasSpriteUniform>;

@group(2) @binding(0)
var<storage, read> camera: CameraUniform;

struct VertexInput {
    @location(0) position: vec3<f32>,
    @location(1) uv:       vec2<f32>,
};

struct VertexOutput {
    @builtin(position) clipPos:    vec4<f32>,
    @location(0)       quad_uv:    vec2<f32>,
    @location(1) @interpolate(flat) inst_index: u32,
    @location(2)       world_pos:  vec2<f32>,
};

@vertex
fn vs_main(
    vert: VertexInput,
    @builtin(instance_index) idx: u32
) -> VertexOutput {
    let inst = sprite_data[idx];
    var out: VertexOutput;

    // Must match PIXEL_SCALE in camera.rs.
    let pixel_scale = 0.001;
    let uv_size = inst.tile_size * pixel_scale;
    let scaled_position = vec3<f32>(
        vert.position.x * uv_size.x,
        vert.position.y * uv_size.y,
        vert.position.z
    );

    let transform_scale = vec3<f32>(pixel_scale, pixel_scale, 1.0);
    let inst_mat = scale_translation(inst.transform, transform_scale);
    out.clipPos = camera.transform * (inst_mat * vec4<f32>(scaled_position, 1.0));

    var base_uv = vert.uv;
    if inst.flip_x == 1u { base_uv.x = 1.0 - base_uv.x; }
    if inst.flip_y == 1u { base_uv.y = 1.0 - base_uv.y; }
    out.quad_uv = base_uv;

    out.inst_index = idx;
    out.world_pos = (inst.transform * vec4<f32>(vert.position.xy * inst.tile_size, 0.0, 1.0)).xy;
    return out;
}

fn resolve_atlas_uv(inst: AtlasSpriteUniform, quad_uv_in: vec2<f32>) -> vec2<f32> {
    if inst.entity_type == 1u {
        // Inset slightly inside [0, 1] (at most 0.25 texels) so unpadded spritesheet tiles never bleed.
        let safe_tile_size = max(inst.tile_size, vec2<f32>(1.0, 1.0));
        let eps = min(vec2<f32>(1e-4, 1e-4), vec2<f32>(0.25, 0.25) / safe_tile_size);
        let quad_uv = clamp(quad_uv_in, eps, vec2<f32>(1.0, 1.0) - eps);

        let safe_image_size = max(inst.image_size, vec2<f32>(1.0, 1.0));
        let ts = inst.tile_size / safe_image_size;
        let ps = inst.padding / safe_image_size;
        let os = inst.offset / safe_image_size;

        let cols = max(inst.columns, 1u);
        let col = inst.index % cols;
        let row = inst.index / cols;

        let step = ts + ps;
        let tile_min = os + vec2<f32>(f32(col), f32(row)) * step;
        let tile_max = tile_min + ts;

        let tile_uv = clamp(mix(tile_min, tile_max, quad_uv), vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0));
        return mix(inst.uv_min, inst.uv_max, tile_uv);
    } else {
        let clamped_uv = clamp(quad_uv_in, vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 1.0));
        return mix(inst.uv_min, inst.uv_max, clamped_uv);
    }
}

fn scale_translation(matrix: mat4x4<f32>, translation_scale: vec3<f32>) -> mat4x4<f32> {
    return mat4x4<f32>(
        matrix[0],
        matrix[1],
        matrix[2],
        vec4<f32>(matrix[3].xyz * translation_scale, matrix[3].w)
    );
}

// @default_fragment
@fragment
fn fs_main(
    in: VertexOutput
) -> @location(0) vec4<f32> {
    let inst = sprite_data[in.inst_index];
    let uv = resolve_atlas_uv(inst, in.quad_uv);
    let tex_col = textureSampleLevel(diffuseTex, texSampler, uv, 0.0);
    return tex_col * inst.color_tint;
}
