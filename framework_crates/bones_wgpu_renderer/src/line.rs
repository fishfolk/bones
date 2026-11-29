use std::ops::Range;

use bones_framework::glam::Vec2;
use lyon::math::Point;
use lyon::path::Path;
use lyon::tessellation::{
    BuffersBuilder, StrokeOptions, StrokeTessellator, StrokeVertex, VertexBuffers,
};

use crate::bones::Path2d;

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 2],
    pub color: [f32; 4],
}

impl Vertex {
    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        use std::mem;
        wgpu::VertexBufferLayout {
            array_stride: mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: mem::size_of::<[f32; 2]>() as wgpu::BufferAddress,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x4,
                },
            ],
        }
    }
}

#[derive(Clone, Debug)]
pub struct LineDrawCall {
    pub index_range: Range<u32>,
    pub base_vertex: i32,
    pub instance_index: u32,
}

pub struct LineBuffers {
    pub vertex_buffer: wgpu::Buffer,
    vertex_capacity: u64,
    pub index_buffer: wgpu::Buffer,
    index_capacity: u64,
}

impl LineBuffers {
    const INITIAL_CAPACITY: u64 = 4096;

    pub fn new(device: &wgpu::Device) -> Self {
        let vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("line_vertex_buffer"),
            size: Self::INITIAL_CAPACITY,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("line_index_buffer"),
            size: Self::INITIAL_CAPACITY,
            usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            vertex_buffer,
            vertex_capacity: Self::INITIAL_CAPACITY,
            index_buffer,
            index_capacity: Self::INITIAL_CAPACITY,
        }
    }

    pub fn write_buffers(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        vertices: &[Vertex],
        indices: &[u32],
    ) {
        if !vertices.is_empty() {
            let needed = std::mem::size_of_val(vertices) as u64;
            if needed > self.vertex_capacity {
                let new_cap = (self.vertex_capacity.max(needed)) * 2;
                self.vertex_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("line_vertex_buffer (resized)"),
                    size: new_cap,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.vertex_capacity = new_cap;
            }
            queue.write_buffer(&self.vertex_buffer, 0, bytemuck::cast_slice(vertices));
        }

        if !indices.is_empty() {
            let needed = std::mem::size_of_val(indices) as u64;
            if needed > self.index_capacity {
                let new_cap = (self.index_capacity.max(needed)) * 2;
                self.index_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("line_index_buffer (resized)"),
                    size: new_cap,
                    usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.index_capacity = new_cap;
            }
            queue.write_buffer(&self.index_buffer, 0, bytemuck::cast_slice(indices));
        }
    }
}

/// Reusable tessellator for `Path2d` components.
///
/// Two-point disconnected segments take a direct 4-vertex oriented quad fast path (avoiding `lyon`
/// overhead for particle trails and wireframe overlays), while multi-segment polylines reuse a
/// persistent `StrokeTessellator`.
pub struct LineTessellator {
    stroke: StrokeTessellator,
    line_breaks_scratch: Vec<usize>,
    lyon_scratch: VertexBuffers<Vertex, u32>,
}

impl Default for LineTessellator {
    fn default() -> Self {
        Self::new()
    }
}

impl LineTessellator {
    pub fn new() -> Self {
        Self {
            stroke: StrokeTessellator::new(),
            line_breaks_scratch: Vec::new(),
            lyon_scratch: VertexBuffers::new(),
        }
    }

    /// Appends tessellated triangles for `path` into `out_vertices` and `out_indices` (using
    /// indices relative to `base_vertex_offset` inside `out_vertices`). Returns `true` if any
    /// triangles were produced.
    pub fn tessellate_into(
        &mut self,
        path: &Path2d,
        base_vertex_offset: usize,
        out_vertices: &mut Vec<Vertex>,
        out_indices: &mut Vec<u32>,
    ) -> bool {
        if path.points.len() < 2 || path.thickness <= 0.0 || !path.thickness.is_finite() {
            return false;
        }

        self.line_breaks_scratch.clear();
        self.line_breaks_scratch
            .extend_from_slice(&path.line_breaks);
        self.line_breaks_scratch.sort_unstable();
        self.line_breaks_scratch.dedup();

        let color = crate::convert::color_to_linear_rgba_f32(path.color);
        let half_width = path.thickness * 0.5;
        let initial_indices = out_indices.len();

        let mut lyon_builder: Option<lyon::path::Builder> = None;

        let mut handle_segment = |segment: &[Vec2]| {
            if segment.len() < 2 || !segment.iter().all(|p| p.is_finite()) {
                return;
            }
            if segment.len() == 2 {
                let a = segment[0];
                let b = segment[1];
                let delta = b - a;
                let len_sq = delta.length_squared();
                if len_sq <= f32::EPSILON * f32::EPSILON {
                    return;
                }
                let inv_len = len_sq.sqrt().recip();
                let normal = Vec2::new(-delta.y * inv_len, delta.x * inv_len) * half_width;
                let v0 = (out_vertices.len() - base_vertex_offset) as u32;
                out_vertices.extend_from_slice(&[
                    Vertex {
                        position: (a + normal).to_array(),
                        color,
                    },
                    Vertex {
                        position: (a - normal).to_array(),
                        color,
                    },
                    Vertex {
                        position: (b - normal).to_array(),
                        color,
                    },
                    Vertex {
                        position: (b + normal).to_array(),
                        color,
                    },
                ]);
                out_indices.extend_from_slice(&[v0, v0 + 1, v0 + 2, v0, v0 + 2, v0 + 3]);
            } else {
                let builder = lyon_builder.get_or_insert_with(Path::builder);
                let mut pts = segment.iter();
                if let Some(first) = pts.next() {
                    builder.begin(Point::new(first.x, first.y));
                    for pt in pts {
                        builder.line_to(Point::new(pt.x, pt.y));
                    }
                    builder.end(false);
                }
            }
        };

        let mut start = 0;
        for &break_point in &self.line_breaks_scratch {
            if break_point == 0 {
                continue;
            }
            let end = break_point.min(path.points.len());
            if start < end {
                handle_segment(&path.points[start..end]);
            }
            start = end;
            if start >= path.points.len() {
                break;
            }
        }
        if start < path.points.len() {
            handle_segment(&path.points[start..]);
        }

        if let Some(builder) = lyon_builder {
            let lyon_path = builder.build();
            let options = StrokeOptions::default().with_line_width(path.thickness);
            self.lyon_scratch.vertices.clear();
            self.lyon_scratch.indices.clear();

            if let Err(err) = self.stroke.tessellate_path(
                &lyon_path,
                &options,
                &mut BuffersBuilder::new(&mut self.lyon_scratch, |vertex: StrokeVertex| Vertex {
                    position: vertex.position().to_array(),
                    color,
                }),
            ) {
                tracing::warn!("Path2d tessellation failed: {err:?}");
            } else if !self.lyon_scratch.indices.is_empty() {
                let vertex_bias = (out_vertices.len() - base_vertex_offset) as u32;
                out_vertices.extend_from_slice(&self.lyon_scratch.vertices);
                out_indices.extend(
                    self.lyon_scratch
                        .indices
                        .iter()
                        .map(|&idx| idx + vertex_bias),
                );
            }
        }

        out_indices.len() > initial_indices
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_point_fast_path_splits_on_line_breaks_into_quads() {
        let a = Vec2::new(0.0, 0.0);
        let b = Vec2::new(10.0, 0.0);
        let c = Vec2::new(20.0, 20.0);
        let d = Vec2::new(30.0, 20.0);

        let path = Path2d {
            points: vec![a, b, c, d],
            line_breaks: vec![2, 4],
            thickness: 2.0,
            ..Default::default()
        };

        let mut tess = LineTessellator::new();
        let mut verts = Vec::new();
        let mut indices = Vec::new();
        assert!(tess.tessellate_into(&path, 0, &mut verts, &mut indices));
        // Two disconnected 2-point segments -> 2 quads (8 vertices, 12 indices).
        assert_eq!(verts.len(), 8);
        assert_eq!(indices.len(), 12);
    }

    #[test]
    fn multi_point_polyline_tessellates_with_lyon() {
        let path = Path2d {
            points: vec![
                Vec2::new(0.0, 0.0),
                Vec2::new(10.0, 0.0),
                Vec2::new(10.0, 10.0),
            ],
            thickness: 2.0,
            ..Default::default()
        };

        let mut tess = LineTessellator::new();
        let mut verts = Vec::new();
        let mut indices = Vec::new();
        assert!(tess.tessellate_into(&path, 0, &mut verts, &mut indices));
        assert!(!verts.is_empty());
        assert!(!indices.is_empty());
    }

    #[test]
    fn tessellate_path_ignores_non_finite_geometry() {
        let bad = Path2d {
            points: vec![Vec2::ZERO, Vec2::new(f32::NAN, 5.0)],
            thickness: 2.0,
            ..Default::default()
        };

        let mut tess = LineTessellator::new();
        let mut verts = Vec::new();
        let mut indices = Vec::new();
        assert!(!tess.tessellate_into(&bad, 0, &mut verts, &mut indices));
        assert!(verts.is_empty());
        assert!(indices.is_empty());
    }
}
