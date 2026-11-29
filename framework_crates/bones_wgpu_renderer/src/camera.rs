use bones_framework::{
    glam::{DMat4, DQuat, DVec3, Mat4, UVec2, Vec2, Vec3},
    prelude::{self as bones, Ustr},
};

/// Scale factor applied to world pixel coordinates on CPU and GPU to keep clip-space numbers small.
/// Must match `pixel_scale` in `atlas_sprite.wgsl`, `line.wgsl`, and standalone custom shaders.
pub const PIXEL_SCALE: f32 = 0.001;

/// Per-camera uniform padded to 256 bytes so each camera can be bound with a WebGPU dynamic offset.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CameraTransform {
    pub transform: [[f32; 4]; 4],
    pub screen_size: [f32; 2],
    pub time: f32,
    pub _pad1: u32,
    pub _align_pad: [[u32; 4]; 11],
}

/// Physical viewport rectangle and depth range clamped to the render target bounds so
/// `wgpu::RenderPass::set_viewport` never fails validation on window resize.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedViewport {
    pub position: Vec2,
    pub size: Vec2,
    pub depth_min: f32,
    pub depth_max: f32,
    pub is_custom: bool,
}

/// Populates `out` with all visible session names sorted deterministically by `(session.priority, name)`.
///
/// Unlike `game.sorted_session_keys`, this stays accurate before the first `game.step()` or when
/// systems create/modify sessions mid-frame.
pub fn sorted_visible_sessions_into(game: &bones::Game, out: &mut Vec<Ustr>) {
    out.clear();
    let mut keyed: Vec<(i32, Ustr)> = game
        .sessions
        .iter()
        .filter(|(_, s)| s.visible)
        .map(|(name, s)| (s.priority, *name))
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    out.extend(keyed.into_iter().map(|(_, name)| name));
}

/// Convenience wrapper returning a newly allocated list of sorted visible sessions.
pub fn sorted_visible_sessions(game: &bones::Game) -> Vec<Ustr> {
    let mut out = Vec::new();
    sorted_visible_sessions_into(game, &mut out);
    out
}

pub fn resolve_camera_viewport(
    camera: &bones::Camera,
    target_size: UVec2,
) -> Option<ResolvedViewport> {
    if target_size.x == 0 || target_size.y == 0 {
        return None;
    }

    if let Some(vp) = camera.viewport.option() {
        if vp.position.x >= target_size.x || vp.position.y >= target_size.y {
            return None;
        }
        let max_w = target_size.x - vp.position.x;
        let max_h = target_size.y - vp.position.y;
        let w = vp.size.x.min(max_w);
        let h = vp.size.y.min(max_h);
        if w == 0 || h == 0 {
            return None;
        }

        // `bones::Viewport::default()` initializes both depth bounds to 0.0; treat that as the
        // standard [0.0, 1.0] depth range, and clamp/order explicit bounds into WebGPU's [0.0, 1.0].
        let (depth_min, depth_max) = if vp.depth_min == 0.0 && vp.depth_max == 0.0 {
            (0.0, 1.0)
        } else {
            let d0 = vp.depth_min.clamp(0.0, 1.0);
            let d1 = vp.depth_max.clamp(0.0, 1.0);
            (d0.min(d1), d0.max(d1))
        };

        Some(ResolvedViewport {
            position: vp.position.as_vec2(),
            size: UVec2::new(w, h).as_vec2(),
            depth_min,
            depth_max,
            is_custom: true,
        })
    } else {
        Some(ResolvedViewport {
            position: Vec2::ZERO,
            size: target_size.as_vec2(),
            depth_min: 0.0,
            depth_max: 1.0,
            is_custom: false,
        })
    }
}

/// Computes `(view_width, view_height)` in world pixels for `camera` in a physical viewport of
/// `viewport_size` at DPI `scale_factor`.
pub fn camera_view_size(
    camera: &bones::Camera,
    viewport_size: Vec2,
    scale_factor: f32,
) -> Option<(f32, f32)> {
    if viewport_size.x <= 0.0 || viewport_size.y <= 0.0 || !viewport_size.is_finite() {
        return None;
    }
    let safe_scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let aspect = viewport_size.x / viewport_size.y;
    let (w, h) = match camera.size {
        bones::CameraSize::Fixed { width, height } => (width, height),
        bones::CameraSize::FixedHeight(h) => (h * aspect, h),
        bones::CameraSize::FixedWidth(w) => (w, w / aspect),
        bones::CameraSize::Window { pixels_per_unit } => {
            let ppu = if pixels_per_unit.is_finite() && pixels_per_unit > 0.0 {
                pixels_per_unit
            } else {
                1.0
            };
            let logical_size = viewport_size / safe_scale;
            (logical_size.x / ppu, logical_size.y / ppu)
        }
        bones::CameraSize::Min {
            min_width,
            min_height,
        } => {
            if viewport_size.x * min_height > min_width * viewport_size.y {
                (min_height * aspect, min_height)
            } else {
                (min_width, min_width / aspect)
            }
        }
        bones::CameraSize::Max {
            max_width,
            max_height,
        } => {
            if viewport_size.x * max_height < max_width * viewport_size.y {
                (max_height * aspect, max_height)
            } else {
                (max_width, max_width / aspect)
            }
        }
    };

    if w <= 0.0 || h <= 0.0 || !w.is_finite() || !h.is_finite() {
        None
    } else {
        Some((w, h))
    }
}

/// Computes the orthographic camera-to-clip matrix in `f64` before rounding to `Mat4` so large
/// world coordinates preserve full `f32` precision while maintaining the `PIXEL_SCALE` WGSL ABI.
pub fn camera_to_clip_matrix(transform: &bones::Transform, view_size_px: (f32, f32)) -> Mat4 {
    let pixel_scale = PIXEL_SCALE as f64;
    let camera_width = view_size_px.0 as f64 * pixel_scale;
    let camera_height = view_size_px.1 as f64 * pixel_scale;

    let cam_translation = DVec3::new(
        transform.translation.x as f64 * pixel_scale,
        transform.translation.y as f64 * pixel_scale,
        transform.translation.z as f64,
    );
    let cam_rot = DQuat::from_xyzw(
        transform.rotation.x as f64,
        transform.rotation.y as f64,
        transform.rotation.z as f64,
        transform.rotation.w as f64,
    )
    .normalize();

    let view = DMat4::from_rotation_translation(cam_rot, cam_translation).inverse();
    let proj = DMat4::orthographic_rh(
        -camera_width * 0.5,
        camera_width * 0.5,
        -camera_height * 0.5,
        camera_height * 0.5,
        -10_000.0,
        10_000.0,
    );
    (proj * view).as_mat4()
}

/// Converts a physical screen cursor position `(x, y)` (top-left origin) to 2D world space
/// using the active camera.
pub fn screen_to_world_2d(
    game: &bones::Game,
    screen_pos: Vec2,
    target_size: UVec2,
    scale_factor: f32,
) -> Option<Vec2> {
    if target_size.x == 0 || target_size.y == 0 {
        return None;
    }

    let mut candidates: Vec<(ResolvedViewport, (f32, f32), bones::Transform)> = Vec::new();
    for session_name in sorted_visible_sessions(game) {
        let Some(session) = game.sessions.get(session_name) else {
            continue;
        };
        let entities = session.world.resource::<bones::Entities>();
        let cameras = session.world.component::<bones::Camera>();
        let transforms = session.world.component::<bones::Transform>();

        let mut session_cameras: Vec<(i32, ResolvedViewport, (f32, f32), bones::Transform)> =
            Vec::new();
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
            session_cameras.push((camera.priority, vp, view_size, *transform));
        }
        session_cameras.sort_by(|a, b| a.0.cmp(&b.0));
        candidates.extend(
            session_cameras
                .into_iter()
                .map(|(_, vp, vs, tr)| (vp, vs, tr)),
        );
    }

    if candidates.is_empty() {
        return None;
    }

    let &(vp, (camera_width_px, camera_height_px), transform) = candidates
        .iter()
        .rev()
        .find(|(vp, _, _)| {
            screen_pos.x >= vp.position.x
                && screen_pos.x <= vp.position.x + vp.size.x
                && screen_pos.y >= vp.position.y
                && screen_pos.y <= vp.position.y + vp.size.y
        })
        .or_else(|| candidates.last())?;

    let rel = screen_pos - vp.position;
    let ndc = Vec2::new(
        (rel.x / vp.size.x) * 2.0 - 1.0,
        1.0 - (rel.y / vp.size.y) * 2.0,
    );
    let local = Vec3::new(
        ndc.x * (camera_width_px * 0.5),
        ndc.y * (camera_height_px * 0.5),
        0.0,
    );
    let world = (transform.rotation * local) + transform.translation;
    Some(world.truncate())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_camera_viewport_clamps_to_render_target_and_depth_bounds() {
        let mut cam = bones::Camera {
            viewport: bones::Set(bones::Viewport {
                position: UVec2::new(600, 400),
                size: UVec2::new(500, 500),
                ..Default::default()
            }),
            ..Default::default()
        };

        let vp = resolve_camera_viewport(&cam, UVec2::new(800, 600)).unwrap();
        assert_eq!(vp.position, Vec2::new(600.0, 400.0));
        assert_eq!(vp.size, Vec2::new(200.0, 200.0));
        assert_eq!((vp.depth_min, vp.depth_max), (0.0, 1.0));
        assert!(vp.is_custom);

        assert!(resolve_camera_viewport(&cam, UVec2::new(500, 300)).is_none());

        cam.viewport = bones::Set(bones::Viewport {
            position: UVec2::new(0, 0),
            size: UVec2::new(100, 100),
            depth_min: 1.5,
            depth_max: -0.2,
        });
        let vp2 = resolve_camera_viewport(&cam, UVec2::new(800, 600)).unwrap();
        assert_eq!((vp2.depth_min, vp2.depth_max), (0.0, 1.0));
    }

    #[test]
    fn camera_view_size_handles_hidpi_window_scaling_and_invalid_inputs() {
        let win_cam = bones::Camera {
            size: bones::CameraSize::Window {
                pixels_per_unit: 2.0,
            },
            ..Default::default()
        };
        assert_eq!(
            camera_view_size(&win_cam, Vec2::new(2560.0, 1440.0), 2.0),
            Some((640.0, 360.0))
        );

        let zero_cam = bones::Camera {
            size: bones::CameraSize::FixedHeight(0.0),
            ..Default::default()
        };
        assert_eq!(
            camera_view_size(&zero_cam, Vec2::new(800.0, 600.0), 1.0),
            None
        );
    }

    #[test]
    fn visible_sessions_sort_by_priority_before_first_step() {
        let mut game = bones::Game::new();
        game.sessions
            .create_with("overlay", |s: &mut bones::Session| {
                s.priority = 10;
            });
        game.sessions
            .create_with("world", |s: &mut bones::Session| {
                s.priority = 0;
            });
        game.sessions
            .create_with("hidden", |s: &mut bones::Session| {
                s.priority = 5;
                s.visible = false;
            });

        assert_eq!(
            sorted_visible_sessions(&game),
            vec![bones::ustr("world"), bones::ustr("overlay")]
        );
    }

    #[test]
    fn screen_to_world_2d_respects_hidpi_window_camera() {
        let mut game = bones::Game::new();
        game.sessions
            .create_with("world", |s: &mut bones::Session| {
                let ent = s.world.resource_mut::<bones::Entities>().create();
                s.world.component_mut::<bones::Camera>().insert(
                    ent,
                    bones::Camera {
                        size: bones::CameraSize::Window {
                            pixels_per_unit: 1.0,
                        },
                        ..Default::default()
                    },
                );
                s.world
                    .component_mut::<bones::Transform>()
                    .insert(ent, bones::Transform::default());
            });

        let world = screen_to_world_2d(
            &game,
            Vec2::new(2560.0, 1440.0),
            UVec2::new(2560, 1440),
            2.0,
        )
        .unwrap();
        assert!((world.x - 640.0).abs() < 1e-3);
        assert!((world.y + 360.0).abs() < 1e-3);
    }

    #[test]
    fn camera_to_clip_matrix_maps_camera_center_to_ndc_origin() {
        let tr = bones::Transform::from_translation(Vec3::new(12345.5, -6789.25, 1000.0));
        let m = camera_to_clip_matrix(&tr, (426.6667, 240.0));
        let center_scaled = Vec3::new(
            tr.translation.x * PIXEL_SCALE,
            tr.translation.y * PIXEL_SCALE,
            0.0,
        );
        let ndc = m * center_scaled.extend(1.0);
        assert!(ndc.x.abs() < 1e-5, "ndc.x = {}", ndc.x);
        assert!(ndc.y.abs() < 1e-5, "ndc.y = {}", ndc.y);
    }
}
