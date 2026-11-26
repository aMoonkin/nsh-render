//! The backend-neutral scene vocabulary on wgpu.
//!
//! [`NeutralScene`] adapts any [`nsh_render_core::scene::Scene`] to
//! [`WgpuScene`]: it owns the application's scene, records the frame's draw
//! list into `WgpuTarget`, and rebuilds every derived resource per device
//! generation. Meshes upload once per generation and are cached; one
//! pipeline per shading mode and one line pipeline share a depth buffer and
//! a per-draw uniform slot (model matrix and color). There is no MSAA: the
//! pipeline sample count is 1, matching the capability the domain grants.
//!
//! The scene type stays backend-neutral; wgpu types appear only here, on
//! the backend side of the seam.

use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    num::NonZeroU64,
};

use nsh_render_core::{
    PhysicalSize, RenderError,
    scene::{self, Draw, Frame as SceneFrame, Mesh, Shading},
};
use wgpu::util::DeviceExt;

use crate::{WgpuContext, WgpuDeviceDomain, WgpuRuntime, WgpuScene, WgpuTarget};

const SHADER: &str = include_str!("neutral.wgsl");

/// The depth format: the vocabulary's depth is a single `f32` per texel.
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// `Globals`: a `mat4x4f` and two `vec4f`s.
const GLOBALS_BYTES: u32 = 96;
/// `PerDraw`: a `mat4x4f` and one `vec4f`.
const PER_DRAW_BYTES: u32 = 80;

static MESH_ATTRIBUTES: [wgpu::VertexAttribute; 2] =
    wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3];
static LINE_ATTRIBUTES: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x3];

/// A [`nsh_render_core::scene::Scene`] rendered by the wgpu backend.
///
/// Wrap an application scene and hand it to a runtime:
///
/// ```ignore
/// let runtime = WgpuRuntime::<NeutralScene<MyScene>>::new(domain);
/// let handle = runtime.spawn(NeutralScene::new(MyScene::new()), frames, events);
/// ```
pub struct NeutralScene<S> {
    scene: S,
    gpu: Option<NeutralGpu>,
}

impl<S> NeutralScene<S> {
    /// Wraps an application scene.
    pub fn new(scene: S) -> Self {
        Self { scene, gpu: None }
    }

    /// The wrapped scene.
    pub fn scene(&self) -> &S {
        &self.scene
    }

    /// The wrapped scene, mutably.
    pub fn scene_mut(&mut self) -> &mut S {
        &mut self.scene
    }
}

impl<S: scene::Scene + Send> WgpuScene for NeutralScene<S> {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        self.gpu = Some(NeutralGpu::new(&cx.device, cx.target_format()));
        Ok(())
    }

    fn update(
        &mut self,
        _cx: &WgpuContext,
        update: nsh_render_core::SceneUpdate,
    ) -> Result<(), RenderError> {
        self.scene.update(update)
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        let gpu = self
            .gpu
            .as_mut()
            .ok_or_else(|| RenderError::invalid("the neutral scene rendered before setup"))?;
        let view = scene::View::new(target.size, cx.scale_factor());
        let mut frame = SceneFrame::new();
        self.scene.frame(&view, &mut frame)?;
        gpu.render(cx, target, &frame);
        Ok(())
    }

    fn teardown(&mut self) {
        self.gpu = None;
    }
}

impl<S: scene::Scene + Send> WgpuRuntime<NeutralScene<S>> {
    /// A wgpu runtime whose scene is the backend-neutral vocabulary.
    pub fn neutral(domain: WgpuDeviceDomain) -> Self {
        Self::new(domain)
    }
}

struct NeutralGpu {
    pipelines: [wgpu::RenderPipeline; 2],
    line_pipeline: wgpu::RenderPipeline,
    globals_buffer: wgpu::Buffer,
    globals_bind_group: wgpu::BindGroup,
    model_layout: wgpu::BindGroupLayout,
    model_buffer: wgpu::Buffer,
    model_bind_group: wgpu::BindGroup,
    model_capacity: u32,
    /// The dynamic-offset stride: the device's uniform alignment, at least
    /// `PER_DRAW_BYTES`.
    model_stride: u32,
    /// Derived mesh buffers of this device generation, keyed by content.
    meshes: HashMap<u64, Geometry>,
    depth: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
}

impl NeutralGpu {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("neutral scene shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("neutral scene globals layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(u64::from(GLOBALS_BYTES)),
                },
                count: None,
            }],
        });
        let model_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("neutral scene per-draw layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: NonZeroU64::new(u64::from(PER_DRAW_BYTES)),
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("neutral scene pipeline layout"),
            bind_group_layouts: &[Some(&globals_layout), Some(&model_layout)],
            immediate_size: 0,
        });
        let mesh_layout = wgpu::VertexBufferLayout {
            array_stride: 24,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &MESH_ATTRIBUTES,
        };
        let line_layout = wgpu::VertexBufferLayout {
            array_stride: 12,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &LINE_ATTRIBUTES,
        };
        let flat = create_pipeline(
            device,
            &layout,
            &shader,
            format,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_flat",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout.clone(),
            },
        );
        let lambert = create_pipeline(
            device,
            &layout,
            &shader,
            format,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_lambert",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout,
            },
        );
        let line = create_pipeline(
            device,
            &layout,
            &shader,
            format,
            Pipeline {
                vertex_entry: "vertex_line",
                fragment_entry: "fragment_flat",
                topology: wgpu::PrimitiveTopology::LineList,
                vertices: line_layout,
            },
        );
        let globals_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("neutral scene globals"),
            size: u64::from(GLOBALS_BYTES),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let globals_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("neutral scene globals"),
            layout: &globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buffer.as_entire_binding(),
            }],
        });
        let alignment = device
            .limits()
            .min_uniform_buffer_offset_alignment
            .max(PER_DRAW_BYTES);
        let model_stride = alignment.div_ceil(16) * 16;
        let (model_buffer, model_bind_group) =
            create_model_binding(device, &model_layout, model_stride, 1);
        Self {
            pipelines: [flat, lambert],
            line_pipeline: line,
            globals_buffer,
            globals_bind_group,
            model_layout,
            model_buffer,
            model_bind_group,
            model_capacity: 1,
            model_stride,
            meshes: HashMap::new(),
            depth: None,
        }
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>, frame: &SceneFrame) {
        let draws = frame.draws();
        let slots = draws.len().max(1) as u32;
        if slots > self.model_capacity {
            let capacity = slots.next_power_of_two();
            let (buffer, bind_group) =
                create_model_binding(&cx.device, &self.model_layout, self.model_stride, capacity);
            self.model_buffer = buffer;
            self.model_bind_group = bind_group;
            self.model_capacity = capacity;
        }
        if !draws.is_empty() {
            let mut uniforms = vec![0_u8; draws.len() * self.model_stride as usize];
            for (slot, draw) in draws.iter().enumerate() {
                let (model, color) = match draw {
                    Draw::Mesh {
                        model, material, ..
                    } => (model, material.base_color),
                    Draw::Lines { model, color, .. } => (model, *color),
                };
                let mut bytes = Vec::with_capacity(PER_DRAW_BYTES as usize);
                write_mat4(&mut bytes, model);
                write_vec4(&mut bytes, color);
                let base = slot * self.model_stride as usize;
                uniforms[base..base + bytes.len()].copy_from_slice(&bytes);
            }
            cx.queue.write_buffer(&self.model_buffer, 0, &uniforms);
        }
        let mut globals = Vec::with_capacity(GLOBALS_BYTES as usize);
        write_mat4(&mut globals, &frame.camera());
        let light = frame.light();
        write_vec4(
            &mut globals,
            [
                light.direction[0],
                light.direction[1],
                light.direction[2],
                light.ambient,
            ],
        );
        write_vec4(&mut globals, light.color);
        cx.queue.write_buffer(&self.globals_buffer, 0, &globals);
        self.ensure_depth(&cx.device, target.size);

        let prepared = self.prepare(&cx.device, frame);
        let Some((_, depth, _)) = &self.depth else {
            return;
        };
        let mut pass = target
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("neutral scene pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear_color(frame.clear_color())),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        pass.set_bind_group(0, &self.globals_bind_group, &[]);
        for draw in &prepared {
            pass.set_pipeline(match draw.kind {
                Kind::Flat => &self.pipelines[0],
                Kind::Lambert => &self.pipelines[1],
                Kind::Line => &self.line_pipeline,
            });
            let offset = [draw.slot * self.model_stride];
            pass.set_bind_group(1, &self.model_bind_group, &offset);
            match &draw.geometry {
                Geometry::Indexed {
                    vertex,
                    index,
                    count,
                } => {
                    pass.set_vertex_buffer(0, vertex.slice(..));
                    pass.set_index_buffer(index.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..*count, 0, 0..1);
                }
                Geometry::Vertices { vertex, count } => {
                    pass.set_vertex_buffer(0, vertex.slice(..));
                    pass.draw(0..*count, 0..1);
                }
            }
        }
    }

    /// Uploads the frame's line geometry and collects every draw with its
    /// pipeline and uniform slot. Meshes are collected first so the
    /// documented "lines after meshes" order holds inside the one pass.
    fn prepare(&mut self, device: &wgpu::Device, frame: &SceneFrame) -> Vec<Prepared> {
        let mut prepared = Vec::with_capacity(frame.draws().len());
        for (slot, draw) in frame.draws().iter().enumerate() {
            if let Draw::Mesh { mesh, material, .. } = draw {
                let key = mesh_key(mesh);
                let geometry = match self.meshes.get(&key) {
                    Some(geometry) => geometry.clone(),
                    None => {
                        let geometry = build_mesh(device, mesh);
                        self.meshes.insert(key, geometry.clone());
                        geometry
                    }
                };
                if !geometry.is_empty() {
                    prepared.push(Prepared {
                        kind: match material.shading {
                            Shading::Flat => Kind::Flat,
                            Shading::Lambert => Kind::Lambert,
                        },
                        slot: slot as u32,
                        geometry,
                    });
                }
            }
        }
        for (slot, draw) in frame.draws().iter().enumerate() {
            if let Draw::Lines { lines, .. } = draw {
                let geometry = build_lines(device, &lines.positions);
                if !geometry.is_empty() {
                    prepared.push(Prepared {
                        kind: Kind::Line,
                        slot: slot as u32,
                        geometry,
                    });
                }
            }
        }
        prepared
    }

    fn ensure_depth(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        if self
            .depth
            .as_ref()
            .is_some_and(|(_, _, current)| *current == size)
        {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("neutral scene depth"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.depth = Some((texture, view, size));
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Flat,
    Lambert,
    Line,
}

struct Prepared {
    kind: Kind,
    slot: u32,
    geometry: Geometry,
}

/// The vertex buffers a draw uses. Cloning is cheap: buffers are handles.
#[derive(Clone)]
enum Geometry {
    Indexed {
        vertex: wgpu::Buffer,
        index: wgpu::Buffer,
        count: u32,
    },
    Vertices {
        vertex: wgpu::Buffer,
        count: u32,
    },
}

impl Geometry {
    fn is_empty(&self) -> bool {
        match self {
            Self::Indexed { count, .. } | Self::Vertices { count, .. } => *count == 0,
        }
    }
}

/// One pipeline's variable parts.
struct Pipeline<'a> {
    vertex_entry: &'a str,
    fragment_entry: &'a str,
    topology: wgpu::PrimitiveTopology,
    vertices: wgpu::VertexBufferLayout<'a>,
}

fn create_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    pipeline: Pipeline<'_>,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("neutral scene pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(pipeline.vertex_entry),
            compilation_options: Default::default(),
            buffers: std::slice::from_ref(&pipeline.vertices),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(pipeline.fragment_entry),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: pipeline.topology,
            // The vocabulary says nothing about winding; the depth test,
            // not culling, is what picks the visible surface.
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn create_model_binding(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    stride: u32,
    capacity: u32,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("neutral scene per-draw"),
        size: u64::from(stride) * u64::from(capacity),
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("neutral scene per-draw"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &buffer,
                offset: 0,
                size: NonZeroU64::new(u64::from(PER_DRAW_BYTES)),
            }),
        }],
    });
    (buffer, bind_group)
}

/// The content identity of a mesh for this generation's cache: equal
/// geometry maps to the same derived buffers, a changed mesh uploads anew.
fn mesh_key(mesh: &Mesh) -> u64 {
    let mut hasher = DefaultHasher::new();
    mesh.positions().len().hash(&mut hasher);
    for position in mesh.positions() {
        for component in position {
            component.to_bits().hash(&mut hasher);
        }
    }
    mesh.normals().len().hash(&mut hasher);
    for normal in mesh.normals() {
        for component in normal {
            component.to_bits().hash(&mut hasher);
        }
    }
    mesh.indices().hash(&mut hasher);
    hasher.finish()
}

fn build_mesh(device: &wgpu::Device, mesh: &Mesh) -> Geometry {
    let positions = mesh.positions();
    if mesh.normals().is_empty() {
        // No normals: expand every triangle with its geometric normal, as
        // the software backend does for the same mesh.
        let mut bytes = Vec::new();
        let mut count = 0_u32;
        for triangle in mesh.indices().as_chunks::<3>().0 {
            let Some([p0, p1, p2]) = triangle
                .map(|index| positions.get(index as usize).copied())
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .map(|positions| [positions[0], positions[1], positions[2]])
            else {
                continue;
            };
            let normal = normalize(cross(sub(p1, p0), sub(p2, p0)));
            for position in [p0, p1, p2] {
                push_vertex(&mut bytes, position, normal);
                count += 1;
            }
        }
        if count == 0 {
            return Geometry::Vertices {
                vertex: empty_vertex_buffer(device),
                count: 0,
            };
        }
        let vertex = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("neutral scene mesh"),
            contents: &bytes,
            usage: wgpu::BufferUsages::VERTEX,
        });
        Geometry::Vertices { vertex, count }
    } else {
        let mut bytes = Vec::with_capacity(positions.len() * 24);
        for (index, position) in positions.iter().enumerate() {
            let normal = mesh
                .normals()
                .get(index)
                .copied()
                .unwrap_or([0.0, 1.0, 0.0]);
            push_vertex(&mut bytes, *position, normal);
        }
        let mut indices = Vec::new();
        for triangle in mesh.indices().as_chunks::<3>().0 {
            if triangle
                .iter()
                .all(|index| (*index as usize) < positions.len())
            {
                indices.extend_from_slice(triangle);
            }
        }
        if indices.is_empty() || bytes.is_empty() {
            return Geometry::Vertices {
                vertex: empty_vertex_buffer(device),
                count: 0,
            };
        }
        let vertex = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("neutral scene mesh"),
            contents: &bytes,
            usage: wgpu::BufferUsages::VERTEX,
        });
        let index_bytes: Vec<u8> = indices
            .iter()
            .flat_map(|index| index.to_le_bytes())
            .collect();
        let index = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("neutral scene mesh indices"),
            contents: &index_bytes,
            usage: wgpu::BufferUsages::INDEX,
        });
        Geometry::Indexed {
            vertex,
            index,
            count: indices.len() as u32,
        }
    }
}

fn build_lines(device: &wgpu::Device, positions: &[[f32; 3]]) -> Geometry {
    let count = positions.len() / 2 * 2;
    if count == 0 {
        return Geometry::Vertices {
            vertex: empty_vertex_buffer(device),
            count: 0,
        };
    }
    let mut bytes = Vec::with_capacity(count * 12);
    for position in &positions[..count] {
        for component in position {
            bytes.extend_from_slice(&component.to_le_bytes());
        }
    }
    let vertex = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("neutral scene lines"),
        contents: &bytes,
        usage: wgpu::BufferUsages::VERTEX,
    });
    Geometry::Vertices {
        vertex,
        count: count as u32,
    }
}

/// A placeholder buffer for an empty draw, so a cached entry that holds no
/// geometry still has a handle. wgpu buffers cannot be zero-sized.
fn empty_vertex_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("neutral scene empty"),
        size: 24,
        usage: wgpu::BufferUsages::VERTEX,
        mapped_at_creation: false,
    })
}

fn push_vertex(bytes: &mut Vec<u8>, position: [f32; 3], normal: [f32; 3]) {
    for component in position.into_iter().chain(normal) {
        bytes.extend_from_slice(&component.to_le_bytes());
    }
}

fn write_mat4(bytes: &mut Vec<u8>, matrix: &[[f32; 4]; 4]) {
    for column in matrix {
        for component in column {
            bytes.extend_from_slice(&component.to_le_bytes());
        }
    }
}

fn write_vec4(bytes: &mut Vec<u8>, value: [f32; 4]) {
    for component in value {
        bytes.extend_from_slice(&component.to_le_bytes());
    }
}

/// The clear value in the target's premultiplied convention.
fn clear_color(color: [f32; 4]) -> wgpu::Color {
    let alpha = color[3].clamp(0.0, 1.0);
    wgpu::Color {
        r: f64::from(color[0].clamp(0.0, 1.0) * alpha),
        g: f64::from(color[1].clamp(0.0, 1.0) * alpha),
        b: f64::from(color[2].clamp(0.0, 1.0) * alpha),
        a: f64::from(alpha),
    }
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if length > 0.0 {
        [v[0] / length, v[1] / length, v[2] / length]
    } else {
        [0.0; 3]
    }
}
