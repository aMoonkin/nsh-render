use std::{f32::consts::PI, sync::Arc, time::Instant};

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3};
use nsh_render::{PointerPhase, RenderError, SceneUpdate};
use nsh_render_wgpu::{WgpuContext, WgpuScene, WgpuTarget, wgpu};
use serde_json::{Value as JsonValue, json};
use wgpu::util::DeviceExt;

const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth24Plus;
const SHADER: &str = r#"
struct Camera {
    view_proj: mat4x4f,
    eye: vec4f,
    params: vec4f,
};
@group(0) @binding(0) var<uniform> camera: Camera;

struct VertexInput {
    @location(0) position: vec3f,
    @location(1) normal: vec3f,
    @location(2) color: vec4f,
};
struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) world_position: vec3f,
    @location(1) normal: vec3f,
    @location(2) color: vec4f,
};

@vertex
fn vertex(input: VertexInput) -> VertexOutput {
    var out: VertexOutput;
    out.position = camera.view_proj * vec4f(input.position, 1.0);
    out.world_position = input.position;
    out.normal = normalize(input.normal);
    out.color = input.color;
    return out;
}

@fragment
fn fragment(input: VertexOutput) -> @location(0) vec4f {
    let light = normalize(vec3f(0.55, 0.85, 0.45));
    let diffuse = max(dot(normalize(input.normal), light), 0.0);
    let view = normalize(camera.eye.xyz - input.world_position);
    let half_vector = normalize(light + view);
    let specular = pow(max(dot(normalize(input.normal), half_vector), 0.0), 48.0);
    let lit = input.color.rgb * (0.22 + 0.72 * diffuse) + vec3f(specular * 0.22);
    let normal_color = normalize(input.normal) * 0.5 + vec3f(0.5);
    let shaded = mix(lit, normal_color, camera.params.x);
    return vec4f(shaded, input.color.a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    position: [f32; 3],
    normal: [f32; 3],
    color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CameraUniform {
    view_proj: [[f32; 4]; 4],
    eye: [f32; 4],
    params: [f32; 4],
}

struct Camera {
    yaw: f32,
    pitch: f32,
    distance: f32,
    dragging: bool,
    eye: Vec3,
}

impl Default for Camera {
    fn default() -> Self {
        let yaw = -0.72;
        let pitch = 0.48;
        let distance = 6.2;
        Self {
            yaw,
            pitch,
            distance,
            dragging: false,
            eye: camera_eye(yaw, pitch, distance),
        }
    }
}

impl Camera {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn update(&mut self) {
        self.pitch = self.pitch.clamp(-1.35, 1.35);
        self.distance = self.distance.clamp(2.4, 18.0);
        self.eye = camera_eye(self.yaw, self.pitch, self.distance);
    }

    fn event(&self) -> JsonValue {
        json!({
            "yaw": self.yaw,
            "pitch": self.pitch,
            "distance": self.distance,
        })
    }
}

fn camera_eye(yaw: f32, pitch: f32, distance: f32) -> Vec3 {
    Vec3::new(
        distance * pitch.cos() * yaw.cos(),
        distance * pitch.sin(),
        distance * pitch.cos() * yaw.sin(),
    )
}

struct SharedDccResources {
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    index_count: u32,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
}

impl SharedDccResources {
    fn new(cx: &WgpuContext) -> Result<Self, RenderError> {
        let device = &cx.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("DCC viewport shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("DCC camera layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("DCC pipeline layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("DCC mesh pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x3,
                        1 => Float32x3,
                        2 => Float32x4
                    ],
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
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
        });
        let (vertices, indices) = scene_geometry();
        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("DCC shared vertices"),
            contents: bytemuck::cast_slice(&vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        let index_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("DCC shared indices"),
            contents: bytemuck::cast_slice(&indices),
            usage: wgpu::BufferUsages::INDEX,
        });
        Ok(Self {
            vertex_buffer,
            index_buffer,
            index_count: indices.len() as u32,
            pipeline,
            bind_group_layout,
        })
    }
}

pub struct DccScene {
    camera: Camera,
    normal_colors: bool,
    turntable: bool,
    last_frame: Option<Instant>,
    shared: Option<Arc<SharedDccResources>>,
    bind_group: Option<wgpu::BindGroup>,
    uniform: Option<wgpu::Buffer>,
    depth: Option<(wgpu::Texture, wgpu::TextureView, (u32, u32))>,
}

impl Default for DccScene {
    fn default() -> Self {
        Self {
            camera: Camera::default(),
            normal_colors: false,
            turntable: true,
            last_frame: None,
            shared: None,
            bind_group: None,
            uniform: None,
            depth: None,
        }
    }
}

impl WgpuScene for DccScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        let shared =
            cx.shared_resource("dcc-demo/mesh-pipeline-v1", || SharedDccResources::new(cx))?;
        let uniform = cx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("DCC viewport camera uniform"),
            size: size_of::<CameraUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = cx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("DCC viewport camera bind group"),
            layout: &shared.bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });
        self.shared = Some(shared);
        self.uniform = Some(uniform);
        self.bind_group = Some(bind_group);
        cx.emit(
            "deviceReady",
            json!({
                "domainId": cx.domain_id(),
                "backend": format!("{:?}", cx.adapter.backend),
            }),
        );
        Ok(())
    }

    fn update(&mut self, cx: &WgpuContext, update: SceneUpdate) -> Result<(), RenderError> {
        match update {
            SceneUpdate::Prop { name, value } => match &*name {
                "turntable" => {
                    self.turntable = value.as_ref().and_then(JsonValue::as_bool).unwrap_or(true)
                }
                "shading" => {
                    self.normal_colors =
                        value.as_ref().and_then(JsonValue::as_str) == Some("normals")
                }
                _ => {}
            },
            SceneUpdate::Command { name, .. } if &*name == "resetCamera" => {
                self.camera.reset();
                cx.emit("cameraChange", self.camera.event());
            }
            SceneUpdate::Input(nsh_render::RenderInput::Pointer { phase, delta, .. }) => {
                match phase {
                    PointerPhase::Down => {
                        self.camera.dragging = true;
                        cx.emit("selectionChange", json!({ "ids": ["cube"] }));
                    }
                    PointerPhase::Move if self.camera.dragging => {
                        self.camera.yaw -= delta[0] * 0.008;
                        self.camera.pitch += delta[1] * 0.008;
                        self.camera.update();
                        cx.emit("cameraChange", self.camera.event());
                    }
                    PointerPhase::Up => self.camera.dragging = false,
                    _ => {}
                }
            }
            SceneUpdate::Input(nsh_render::RenderInput::Scroll { delta, .. }) => {
                self.camera.distance *= (-delta[1] * 0.012).exp();
                self.camera.update();
                cx.emit("cameraChange", self.camera.event());
            }
            _ => {}
        }
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        let dt = self.last_frame.replace(target.now).map_or(0.0, |previous| {
            target.now.duration_since(previous).as_secs_f32().min(0.1)
        });
        if self.turntable && !self.camera.dragging {
            self.camera.yaw = (self.camera.yaw + dt * 0.32).rem_euclid(2.0 * PI);
            self.camera.update();
        }
        self.ensure_depth(cx, target.size);
        let projection = Mat4::perspective_rh(
            45.0_f32.to_radians(),
            target.size.width as f32 / target.size.height.max(1) as f32,
            0.1,
            100.0,
        );
        let view = Mat4::look_at_rh(self.camera.eye, Vec3::new(0.0, 0.25, 0.0), Vec3::Y);
        let uniform = CameraUniform {
            view_proj: (projection * view).to_cols_array_2d(),
            eye: self.camera.eye.extend(1.0).into(),
            params: [self.normal_colors as u32 as f32, 0.0, 0.0, 0.0],
        };
        cx.queue.write_buffer(
            self.uniform.as_ref().unwrap(),
            0,
            bytemuck::bytes_of(&uniform),
        );
        let shared = self.shared.as_ref().unwrap();
        let (_, depth, _) = self.depth.as_ref().unwrap();
        let mut pass = target
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("DCC main pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.018,
                            g: 0.023,
                            b: 0.035,
                            a: 1.0,
                        }),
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
        pass.set_pipeline(&shared.pipeline);
        pass.set_bind_group(0, self.bind_group.as_ref().unwrap(), &[]);
        pass.set_vertex_buffer(0, shared.vertex_buffer.slice(..));
        pass.set_index_buffer(shared.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..shared.index_count, 0, 0..1);
        drop(pass);
        Ok(())
    }

    fn teardown(&mut self) {
        self.shared = None;
        self.bind_group = None;
        self.uniform = None;
        self.depth = None;
    }
}

impl DccScene {
    fn ensure_depth(&mut self, cx: &WgpuContext, size: nsh_render::PhysicalSize) {
        let extent = (size.width, size.height);
        if self
            .depth
            .as_ref()
            .is_some_and(|(_, _, old)| *old == extent)
        {
            return;
        }
        let texture = cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("DCC depth"),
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
        self.depth = Some((texture, view, extent));
    }
}

fn scene_geometry() -> (Vec<Vertex>, Vec<u32>) {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    // Grid: independent quads keep the demo free of a second line pipeline.
    for i in -10_i32..=10 {
        let color = if i == 0 {
            [0.22, 0.38, 0.48, 1.0]
        } else {
            [0.11, 0.15, 0.19, 1.0]
        };
        add_quad(
            &mut vertices,
            &mut indices,
            [-10.0, 0.0, i as f32],
            [10.0, 0.0, i as f32],
            0.018,
            true,
            color,
        );
        add_quad(
            &mut vertices,
            &mut indices,
            [i as f32, 0.0, -10.0],
            [i as f32, 0.0, 10.0],
            0.018,
            false,
            color,
        );
    }
    add_cube(&mut vertices, &mut indices);
    (vertices, indices)
}

fn add_quad(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u32>,
    start: [f32; 3],
    end: [f32; 3],
    width: f32,
    along_x: bool,
    color: [f32; 4],
) {
    let base = vertices.len() as u32;
    let offset = if along_x {
        [0.0, 0.0, width]
    } else {
        [width, 0.0, 0.0]
    };
    let points = [
        start,
        end,
        [end[0] + offset[0], end[1], end[2] + offset[2]],
        [start[0] + offset[0], start[1], start[2] + offset[2]],
    ];
    for position in points {
        vertices.push(Vertex {
            position,
            normal: [0.0, 1.0, 0.0],
            color,
        });
    }
    indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

fn add_cube(vertices: &mut Vec<Vertex>, indices: &mut Vec<u32>) {
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
    ];
    for (normal, tangent, bitangent) in faces {
        let base = vertices.len() as u32;
        for (u, v) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let position = Vec3::new(0.0, 1.0, 0.0)
                + Vec3::from(normal) * 0.9
                + Vec3::from(tangent) * (u * 0.9)
                + Vec3::from(bitangent) * (v * 0.9);
            vertices.push(Vertex {
                position: position.into(),
                normal,
                color: [0.84, 0.36, 0.12, 1.0],
            });
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
}
