//! The DCC viewport scene shared by every presentation path: the WGSL
//! shader, the mesh and ground-grid geometry, the orbit camera and the
//! render pass. `DccScene.rs` drives it on the macOS wgpu worker;
//! `web.rs` drives it from the WebAssembly WebGPU path.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3};
use nsh_render::{
    PhysicalSize, PointerButton, PointerPhase, ReadbackRequest, ReadbackResult, RenderError,
    SceneUpdate,
};
use serde_json::{Value as JsonValue, json};
use wgpu::util::DeviceExt;

pub(crate) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth24Plus;
/// The picking id texture's format: one document id per texel, 0 for none.
pub(crate) const ID_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;
pub(crate) const SHADER: &str = r#"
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

@fragment
fn fragment_id(input: VertexOutput) -> @location(0) u32 {
    // The document id of the demo's one selectable object, the cube. When a
    // second Piece arrives, replace this constant with a per-object id
    // lookup from a Piece table.
    return 1u;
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

/// The camera manipulation in progress: an orbit or a pan drag.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gesture {
    Orbit,
    Pan,
}

/// A plain left press that is not yet resolved: released in place it is
/// a click (a pick); dragged past a few logical points it becomes an
/// orbit. The web host, whose synthesized events carry no modifiers,
/// depends on this promotion for its drag orbit.
struct ClickCandidate {
    /// The press position, where the pick lands on a click.
    position: [f32; 2],
    /// The distance dragged since the press, in logical points.
    moved: f32,
}

struct Camera {
    yaw: f32,
    pitch: f32,
    distance: f32,
    target: Vec3,
    gesture: Option<Gesture>,
    click: Option<ClickCandidate>,
    eye: Vec3,
}

impl Default for Camera {
    fn default() -> Self {
        let yaw = -0.72;
        let pitch = 0.48;
        let distance = 6.2;
        let target = Vec3::new(0.0, 0.25, 0.0);
        Self {
            yaw,
            pitch,
            distance,
            target,
            gesture: None,
            click: None,
            eye: target + camera_offset(yaw, pitch, distance),
        }
    }
}

impl Camera {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a press or drag holds the camera (the turntable pauses).
    fn dragging(&self) -> bool {
        self.gesture.is_some() || self.click.is_some()
    }

    fn update(&mut self) {
        self.pitch = self.pitch.clamp(-1.35, 1.35);
        self.distance = self.distance.clamp(2.4, 18.0);
        self.eye = self.target + camera_offset(self.yaw, self.pitch, self.distance);
    }

    /// Pans the target by a view-proportional amount: one logical point
    /// of drag moves the target by a fixed fraction of the distance, so
    /// the pan speed scales with the zoom.
    fn pan(&mut self, delta: [f32; 2]) {
        let scale = self.distance * 0.0015;
        let forward = -camera_offset(self.yaw, self.pitch, 1.0);
        let right = forward.cross(Vec3::Y).normalize();
        let up = right.cross(forward);
        self.target += right * (delta[0] * scale) + up * (-delta[1] * scale);
    }

    fn event(&self) -> JsonValue {
        json!({
            "yaw": self.yaw,
            "pitch": self.pitch,
            "distance": self.distance,
            "target": [self.target.x, self.target.y, self.target.z],
        })
    }
}

/// The camera's offset from its target for a yaw, pitch and distance.
fn camera_offset(yaw: f32, pitch: f32, distance: f32) -> Vec3 {
    Vec3::new(
        distance * pitch.cos() * yaw.cos(),
        distance * pitch.sin(),
        distance * pitch.cos() * yaw.sin(),
    )
}

/// The pipeline and mesh buffers every view of the scene shares.
pub(crate) struct SharedDccResources {
    vertex_buffer: wgpu::Buffer,
    index_buffer: wgpu::Buffer,
    index_count: u32,
    pipeline: wgpu::RenderPipeline,
    /// The picking pipeline: same geometry, one document id per fragment.
    id_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
}

/// Creates the shared pipeline and mesh buffers for `target_format`.
pub(crate) fn shared_resources(
    device: &wgpu::Device,
    target_format: wgpu::TextureFormat,
) -> Result<SharedDccResources, RenderError> {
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
                format: target_format,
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
    // The picking pass renders the same geometry into the id texture:
    // integer output, no blending, the same depth test so the frontmost
    // fragment wins exactly as in the color pass.
    let id_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("DCC id pipeline"),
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
            entry_point: Some("fragment_id"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: ID_FORMAT,
                blend: None,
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
    Ok(SharedDccResources {
        vertex_buffer,
        index_buffer,
        index_count: indices.len() as u32,
        pipeline,
        id_pipeline,
        bind_group_layout,
    })
}

/// The scene's state and per-view GPU resources. The presentation paths own
/// device creation, targets and readback; events they should forward come
/// back through the `emit` callbacks.
pub(crate) struct DccSceneCore {
    camera: Camera,
    normal_colors: bool,
    turntable: bool,
    shared: Option<Arc<SharedDccResources>>,
    bind_group: Option<wgpu::BindGroup>,
    uniform: Option<wgpu::Buffer>,
    depth: Option<(wgpu::Texture, wgpu::TextureView, (u32, u32))>,
    /// The picking id texture and its view, recreated on a size or device
    /// generation change.
    id: Option<(wgpu::Texture, wgpu::TextureView, (u32, u32))>,
    /// Whether the id pass renders and clicks pick (the macOS host; the
    /// web host has no readback service yet).
    picking: bool,
    /// The latest pointer-down position in logical points, awaiting its
    /// readback request on the next recorded frame.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pending_pick: Option<[f32; 2]>,
    /// The next pick request id.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pick_serial: u64,
    /// The only request whose result is still accepted.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    latest_pick: Option<u64>,
}

impl DccSceneCore {
    pub(crate) fn new() -> Self {
        Self {
            camera: Camera::default(),
            normal_colors: false,
            turntable: true,
            shared: None,
            bind_group: None,
            uniform: None,
            depth: None,
            id: None,
            picking: false,
            pending_pick: None,
            pick_serial: 0,
            latest_pick: None,
        }
    }

    /// Creates the view's camera uniform and bind group on the shared
    /// resources.
    pub(crate) fn attach(&mut self, device: &wgpu::Device, shared: Arc<SharedDccResources>) {
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("DCC viewport camera uniform"),
            size: size_of::<CameraUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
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
    }

    /// Releases the view's GPU resources.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn detach(&mut self) {
        self.shared = None;
        self.bind_group = None;
        self.uniform = None;
        self.depth = None;
        self.id = None;
    }

    /// The camera's yaw, pitch and distance for status displays.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn camera(&self) -> (f32, f32, f32) {
        (self.camera.yaw, self.camera.pitch, self.camera.distance)
    }

    /// Applies one ordered update, forwarding the events it causes.
    pub(crate) fn apply(
        &mut self,
        update: &SceneUpdate,
        emit: &mut dyn FnMut(&'static str, JsonValue),
    ) {
        match update {
            SceneUpdate::Prop { name, value } => match &**name {
                "turntable" => {
                    self.turntable = value.as_ref().and_then(JsonValue::as_bool).unwrap_or(true)
                }
                "shading" => {
                    self.normal_colors =
                        value.as_ref().and_then(JsonValue::as_str) == Some("normals")
                }
                _ => {}
            },
            SceneUpdate::Command { name, .. } if &**name == "resetCamera" => {
                self.camera.reset();
                emit("cameraChange", self.camera.event());
            }
            SceneUpdate::Input(nsh_render::RenderInput::Pointer(pointer)) => {
                match pointer.phase {
                    PointerPhase::Down => {
                        match pointer.button {
                            Some(PointerButton::Left) if pointer.modifiers.alt => {
                                // Alt + left starts an orbit immediately.
                                self.camera.click = None;
                                self.camera.gesture = Some(Gesture::Orbit);
                            }
                            Some(PointerButton::Left) => {
                                // A plain left press is a click
                                // candidate: released in place it picks;
                                // dragged past the threshold it orbits.
                                self.camera.gesture = None;
                                self.camera.click = Some(ClickCandidate {
                                    position: pointer.position,
                                    moved: 0.0,
                                });
                            }
                            Some(PointerButton::Middle) => {
                                self.camera.click = None;
                                self.camera.gesture = Some(Gesture::Pan);
                            }
                            Some(PointerButton::Right) => {
                                // The right button pans, as DCC viewports
                                // usually do; a right click alone changes
                                // nothing.
                                self.camera.click = None;
                                self.camera.gesture = Some(Gesture::Pan);
                            }
                            _ => {}
                        }
                    }
                    PointerPhase::Move => {
                        if let Some(click) = &mut self.camera.click {
                            click.moved += pointer.delta[0].hypot(pointer.delta[1]);
                            if click.moved > 4.0 {
                                self.camera.click = None;
                                self.camera.gesture = Some(Gesture::Orbit);
                            }
                        }
                        match self.camera.gesture {
                            Some(Gesture::Orbit) => {
                                self.camera.yaw -= pointer.delta[0] * 0.008;
                                self.camera.pitch += pointer.delta[1] * 0.008;
                                self.camera.update();
                                emit("cameraChange", self.camera.event());
                            }
                            Some(Gesture::Pan) => {
                                self.camera.pan(pointer.delta);
                                self.camera.update();
                                emit("cameraChange", self.camera.event());
                            }
                            None => {}
                        }
                    }
                    PointerPhase::Up => {
                        if let Some(click) = self.camera.click.take() {
                            self.pick(click.position, emit);
                        }
                        self.camera.gesture = None;
                    }
                    // A cancellation must end the gesture: nothing may be
                    // stuck in a drag when the window loses focus.
                    PointerPhase::Cancel => {
                        self.camera.click = None;
                        self.camera.gesture = None;
                    }
                    _ => {}
                }
            }
            SceneUpdate::Input(nsh_render::RenderInput::Scroll { delta, .. }) => {
                self.camera.distance *= (-delta[1] * 0.012).exp();
                self.camera.update();
                emit("cameraChange", self.camera.event());
            }
            SceneUpdate::Input(nsh_render::RenderInput::Pinch { magnification, .. }) => {
                // A pinch zooms like a precise scroll: the magnification
                // ratio maps to an exponential distance change.
                self.camera.distance *= (-magnification * 4.0).exp();
                self.camera.update();
                emit("cameraChange", self.camera.event());
            }
            _ => {}
        }
    }

    /// Fires the pick of a resolved click at a logical position: the real
    /// readback where picking is on, the placeholder selection elsewhere.
    fn pick(&mut self, position: [f32; 2], emit: &mut dyn FnMut(&'static str, JsonValue)) {
        if self.picking {
            // The real pick is read back from the id texture on the next
            // recorded frame; only the latest click is kept.
            self.pending_pick = Some(position);
        } else {
            // The web host has no readback service yet: keep the
            // placeholder selection.
            emit("selectionChanged", json!({ "ids": ["cube"] }));
        }
    }

    /// Advances the turntable by `dt` seconds, unless a drag holds the camera.
    pub(crate) fn advance(&mut self, dt: f32) {
        if self.turntable && !self.camera.dragging() {
            use std::f32::consts::PI;
            self.camera.yaw = (self.camera.yaw + dt * 0.32).rem_euclid(2.0 * PI);
            self.camera.update();
        }
    }

    /// Records the scene's render pass into `encoder` for a color target of
    /// `size`, recreating the depth buffer when the size changed.
    pub(crate) fn record(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        size: PhysicalSize,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<(), RenderError> {
        self.ensure_depth(device, size);
        if self.picking {
            self.ensure_id(device, size);
        }
        let projection = Mat4::perspective_rh(
            45.0_f32.to_radians(),
            size.width as f32 / size.height.max(1) as f32,
            0.1,
            100.0,
        );
        let view_matrix = Mat4::look_at_rh(self.camera.eye, self.camera.target, Vec3::Y);
        let uniform = CameraUniform {
            view_proj: (projection * view_matrix).to_cols_array_2d(),
            eye: self.camera.eye.extend(1.0).into(),
            params: [self.normal_colors as u32 as f32, 0.0, 0.0, 0.0],
        };
        queue.write_buffer(
            self.uniform.as_ref().unwrap(),
            0,
            bytemuck::bytes_of(&uniform),
        );
        let shared = self.shared.as_ref().unwrap();
        let (_, depth, _) = self.depth.as_ref().unwrap();
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("DCC main pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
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
        if self.picking {
            let (_, id_view, _) = self.id.as_ref().unwrap();
            // The id pass renders the same geometry with the same depth
            // test right after the color pass, into the id texture cleared
            // to 0, so a picked texel is the frontmost fragment of exactly
            // this frame.
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("DCC id pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: id_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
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
            pass.set_pipeline(&shared.id_pipeline);
            pass.set_bind_group(0, self.bind_group.as_ref().unwrap(), &[]);
            pass.set_vertex_buffer(0, shared.vertex_buffer.slice(..));
            pass.set_index_buffer(shared.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..shared.index_count, 0, 0..1);
        }
        Ok(())
    }

    fn ensure_depth(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        let extent = (size.width, size.height);
        if self
            .depth
            .as_ref()
            .is_some_and(|(_, _, old)| *old == extent)
        {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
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

    fn ensure_id(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        let extent = (size.width, size.height);
        if self.id.as_ref().is_some_and(|(_, _, old)| *old == extent) {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("DCC picking ids"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: ID_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.id = Some((texture, view, extent));
    }
}

/// GPU picking: the id pass, the click's readback request and the
/// selection. Only the latest request's result is accepted; everything
/// older — a superseded click or a dead device generation — is dropped.
/// The web host has no readback service yet, so these are used only by the
/// macOS scene.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl DccSceneCore {
    /// Turns GPU picking on or off.
    pub(crate) fn set_picking(&mut self, picking: bool) {
        self.picking = picking;
        if !picking {
            self.pending_pick = None;
            self.latest_pick = None;
        }
    }

    /// The picking id texture of the current size and generation, once a
    /// frame recorded it.
    pub(crate) fn id_texture(&self) -> Option<&wgpu::Texture> {
        self.id.as_ref().map(|(texture, _, _)| texture)
    }

    /// Takes the pending click, if any, as a 1×1 readback request: the
    /// logical position scaled to physical texels, rounded and clamped
    /// into the target.
    pub(crate) fn take_pick(
        &mut self,
        scale_factor: f32,
        size: PhysicalSize,
    ) -> Option<ReadbackRequest> {
        let position = self.pending_pick.take()?;
        if !self.picking || size.is_empty() {
            return None;
        }
        let origin = [
            (position[0] * scale_factor)
                .round()
                .clamp(0.0, size.width.saturating_sub(1) as f32) as u32,
            (position[1] * scale_factor)
                .round()
                .clamp(0.0, size.height.saturating_sub(1) as f32) as u32,
        ];
        Some(self.request_pick(origin))
    }

    /// Registers the next pick request at a physical texel; only the
    /// latest request's result is accepted.
    pub(crate) fn request_pick(&mut self, origin: [u32; 2]) -> ReadbackRequest {
        self.pick_serial += 1;
        let request = self.pick_serial;
        self.latest_pick = Some(request);
        ReadbackRequest {
            request,
            origin,
            size: PhysicalSize::new(1, 1),
        }
    }

    /// Resolves one delivered pick result. The id is one little-endian u32:
    /// 1 is the cube (the id fragment's document id); 0 clicked empty
    /// space and clears the selection.
    pub(crate) fn resolve_pick(
        &mut self,
        result: &ReadbackResult,
        generation: u64,
        emit: &mut dyn FnMut(&'static str, JsonValue),
    ) {
        if result.generation != generation || self.latest_pick != Some(result.request) {
            return;
        }
        self.latest_pick = None;
        let id = result
            .bytes
            .first_chunk::<4>()
            .map_or(0, |bytes| u32::from_le_bytes(*bytes));
        let ids: &[&str] = if id == 1 { &["cube"] } else { &[] };
        emit("selectionChanged", json!({ "ids": ids }));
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
