//! The DCC viewport scene used by every presentation path: the mesh and
//! ground-grid geometry, the orbit camera and the render pass; its WGSL is
//! in `shaders/scene.wgsl`. `hosts/native.rs` drives it on the native wgpu
//! render worker (macOS and Windows); `hosts/web.rs` drives it from the
//! WebAssembly WebGPU path.

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Vec3};
use nsh_render::wgpu::{self, util::DeviceExt};
use nsh_render::{
    PhysicalSize, PointerButton, PointerInput, PointerPhase, ReadbackRequest, ReadbackResult,
    RenderError, SceneUpdate,
};
use serde_json::{Value as JsonValue, json};

use crate::protocol::{
    COMMAND_RESET_CAMERA, CUBE, EVENT_CAMERA_CHANGE, EVENT_SELECTION_CHANGED, FIELD_DISTANCE,
    FIELD_IDS, FIELD_PITCH, FIELD_TARGET, FIELD_YAW, PROP_SHADING, PROP_TURNTABLE,
    SHADING_MATERIAL, SHADING_NORMALS,
};

pub(crate) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth24Plus;
/// The picking id texture's format: one document id per texel, 0 for none.
pub(crate) const ID_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;
/// The document id the id shader writes for the cube, the one selectable
/// object.
const CUBE_DOCUMENT_ID: u32 = 1;
/// The scene's WGSL: the color pass and the id pass share the vertex shader.
const SHADER: &str = include_str!("shaders/scene.wgsl");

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

/// How far a press may move, in logical points, before it becomes an
/// orbit instead of a click.
const CLICK_DRAG_THRESHOLD: f32 = 4.0;

/// The pointer interaction in progress. A plain left press stays pending
/// until released in place (a pick) or dragged past [`CLICK_DRAG_THRESHOLD`]
/// (an orbit); the web host, whose synthesized events carry no modifiers,
/// depends on that promotion for its drag orbit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum PointerGesture {
    /// No interaction: the turntable runs.
    #[default]
    Idle,
    /// A plain left press, not yet resolved.
    PressPending {
        /// The press position, where the pick lands on a click.
        position: [f32; 2],
        /// The distance dragged since the press, in logical points.
        moved: f32,
    },
    /// An orbit drag.
    Orbit,
    /// A pan drag.
    Pan,
}

/// The interaction a button press starts.
enum PressAction {
    Orbit,
    Click([f32; 2]),
    Pan,
}

/// Binds a button press to the interaction it starts. Alt+left orbits, a
/// plain left press waits for a click, and middle or right pans, as DCC
/// viewports usually do; other buttons do nothing.
fn press_binding(pointer: &PointerInput) -> Option<PressAction> {
    match pointer.button {
        Some(PointerButton::Left) if pointer.modifiers.alt => Some(PressAction::Orbit),
        Some(PointerButton::Left) => Some(PressAction::Click(pointer.position)),
        Some(PointerButton::Middle | PointerButton::Right) => Some(PressAction::Pan),
        _ => None,
    }
}

struct Camera {
    yaw: f32,
    pitch: f32,
    distance: f32,
    target: Vec3,
    gesture: PointerGesture,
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
            gesture: PointerGesture::Idle,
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
        !matches!(self.gesture, PointerGesture::Idle)
    }

    /// Starts the interaction a press binds to; other buttons leave the
    /// current state alone.
    fn press(&mut self, pointer: &PointerInput) {
        match press_binding(pointer) {
            Some(PressAction::Orbit) => self.gesture = PointerGesture::Orbit,
            Some(PressAction::Click(position)) => {
                self.gesture = PointerGesture::PressPending {
                    position,
                    moved: 0.0,
                };
            }
            Some(PressAction::Pan) => self.gesture = PointerGesture::Pan,
            None => {}
        }
    }

    /// Applies one move sample; returns whether the camera changed.
    fn drag(&mut self, delta: [f32; 2]) -> bool {
        let promote = match &mut self.gesture {
            PointerGesture::PressPending { moved, .. } => {
                *moved += delta[0].hypot(delta[1]);
                *moved > CLICK_DRAG_THRESHOLD
            }
            _ => false,
        };
        if promote {
            self.gesture = PointerGesture::Orbit;
        }
        match self.gesture {
            PointerGesture::Orbit => {
                self.yaw -= delta[0] * 0.008;
                self.pitch += delta[1] * 0.008;
                self.update();
                true
            }
            PointerGesture::Pan => {
                self.pan(delta);
                self.update();
                true
            }
            _ => false,
        }
    }

    /// Ends the interaction, returning the click of a press released in
    /// place.
    fn release(&mut self) -> Option<[f32; 2]> {
        let pick = match self.gesture {
            PointerGesture::PressPending { position, .. } => Some(position),
            _ => None,
        };
        self.gesture = PointerGesture::Idle;
        pick
    }

    /// Ends the interaction without a pick.
    fn cancel(&mut self) {
        self.gesture = PointerGesture::Idle;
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
            (FIELD_YAW): self.yaw,
            (FIELD_PITCH): self.pitch,
            (FIELD_DISTANCE): self.distance,
            (FIELD_TARGET): [self.target.x, self.target.y, self.target.z],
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

/// The domain-wide key of the shared mesh pipeline and buffers.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const SHARED_RESOURCE_KEY: &str = "dcc-demo/mesh-pipeline-v1";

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

/// The scene's GPU resources for one device generation: the camera uniform
/// and bind group, the depth buffer and picking id texture, and the shared
/// pipeline and mesh buffers. Created by [`Scene::attach`] and dropped by
/// [`Scene::detach`]; the two textures are recreated when the target size
/// changes.
struct SceneGpu {
    shared: Arc<SharedDccResources>,
    bind_group: wgpu::BindGroup,
    uniform: wgpu::Buffer,
    depth: Option<(wgpu::Texture, wgpu::TextureView, (u32, u32))>,
    id: Option<(wgpu::Texture, wgpu::TextureView, (u32, u32))>,
}

impl SceneGpu {
    fn new(device: &wgpu::Device, shared: Arc<SharedDccResources>) -> Self {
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
        Self {
            shared,
            bind_group,
            uniform,
            depth: None,
            id: None,
        }
    }

    fn id_texture(&self) -> Option<&wgpu::Texture> {
        self.id.as_ref().map(|(texture, _, _)| texture)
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

/// How the scene shades its meshes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Shading {
    /// Lit material colors.
    #[default]
    Material,
    /// Surface normals as colors.
    Normals,
}

impl Shading {
    /// Parses the `shading` prop's value; `None` for an unknown mode.
    fn from_name(name: &str) -> Option<Self> {
        match name {
            SHADING_MATERIAL => Some(Self::Material),
            SHADING_NORMALS => Some(Self::Normals),
            _ => None,
        }
    }

    /// The `camera.params.x` value the fragment shader mixes by.
    fn shader_param(self) -> f32 {
        match self {
            Self::Material => 0.0,
            Self::Normals => 1.0,
        }
    }
}

/// The scene's per-view settings: how meshes are shaded, and whether the
/// turntable runs.
struct ViewSettings {
    shading: Shading,
    turntable: bool,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            shading: Shading::default(),
            turntable: true,
        }
    }
}

/// The scene: its CPU state and per-view GPU resources. It owns the camera,
/// view settings, input semantics, picking requests and the render passes,
/// and knows nothing about the runtime that drives it. Its GPU resources
/// live in a [`SceneGpu`] rebuilt for each device generation; the
/// presentation paths own device creation, targets and readback, and events
/// they should forward come back through the `emit` callbacks.
pub(crate) struct Scene {
    camera: Camera,
    view: ViewSettings,
    /// The GPU resources of the current device generation.
    gpu: Option<SceneGpu>,
    /// Whether the id pass renders. A resolved click is always recorded in
    /// `pending_pick`; a host with a readback turns it into a pick request,
    /// one without a readback consumes it through [`Self::take_click`].
    picking: bool,
    /// The latest resolved click position in logical points, awaiting the
    /// host: a readback request on a host with picking, a placeholder
    /// selection on one without it.
    pending_pick: Option<[f32; 2]>,
    /// The next pick request id.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pick_serial: u64,
    /// The only request whose result is still accepted.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    latest_pick: Option<u64>,
}

impl Scene {
    pub(crate) fn new() -> Self {
        Self {
            camera: Camera::default(),
            view: ViewSettings::default(),
            gpu: None,
            picking: false,
            pending_pick: None,
            pick_serial: 0,
            latest_pick: None,
        }
    }

    /// Creates this device generation's GPU resources on the shared
    /// pipeline and buffers.
    pub(crate) fn attach(&mut self, device: &wgpu::Device, shared: Arc<SharedDccResources>) {
        self.gpu = Some(SceneGpu::new(device, shared));
    }

    /// Releases the view's GPU resources.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn detach(&mut self) {
        self.gpu = None;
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
                PROP_TURNTABLE => {
                    self.view.turntable =
                        value.as_ref().and_then(JsonValue::as_bool).unwrap_or(true)
                }
                PROP_SHADING => {
                    self.view.shading = value
                        .as_ref()
                        .and_then(JsonValue::as_str)
                        .and_then(Shading::from_name)
                        .unwrap_or_default();
                }
                _ => {}
            },
            SceneUpdate::Command { name, .. } if &**name == COMMAND_RESET_CAMERA => {
                self.camera.reset();
                emit(EVENT_CAMERA_CHANGE, self.camera.event());
            }
            SceneUpdate::Input(nsh_render::RenderInput::Pointer(pointer)) => {
                self.on_pointer(pointer, emit);
            }
            SceneUpdate::Input(nsh_render::RenderInput::Scroll { delta, .. }) => {
                self.camera.distance *= (-delta[1] * 0.012).exp();
                self.camera.update();
                emit(EVENT_CAMERA_CHANGE, self.camera.event());
            }
            SceneUpdate::Input(nsh_render::RenderInput::Pinch { magnification, .. }) => {
                // A pinch zooms like a precise scroll: the magnification
                // ratio maps to an exponential distance change.
                self.camera.distance *= (-magnification * 4.0).exp();
                self.camera.update();
                emit(EVENT_CAMERA_CHANGE, self.camera.event());
            }
            _ => {}
        }
    }

    /// Dispatches one pointer sample to the interaction it belongs to.
    fn on_pointer(
        &mut self,
        pointer: &PointerInput,
        emit: &mut dyn FnMut(&'static str, JsonValue),
    ) {
        match pointer.phase {
            PointerPhase::Down => self.on_pointer_down(pointer),
            PointerPhase::Move => self.on_pointer_move(pointer, emit),
            PointerPhase::Up => self.on_pointer_up(),
            PointerPhase::Cancel => self.on_pointer_cancel(),
            _ => {}
        }
    }

    fn on_pointer_down(&mut self, pointer: &PointerInput) {
        self.camera.press(pointer);
    }

    fn on_pointer_move(
        &mut self,
        pointer: &PointerInput,
        emit: &mut dyn FnMut(&'static str, JsonValue),
    ) {
        if self.camera.drag(pointer.delta) {
            emit(EVENT_CAMERA_CHANGE, self.camera.event());
        }
    }

    fn on_pointer_up(&mut self) {
        if let Some(position) = self.camera.release() {
            self.pick(position);
        }
    }

    /// A cancellation must end the interaction: nothing may be stuck in a
    /// drag when the window loses focus.
    fn on_pointer_cancel(&mut self) {
        self.camera.cancel();
    }

    /// Records the pick of a resolved click at a logical position. The
    /// scene only keeps the click; whether it becomes a readback request or
    /// a host-side placeholder is the host's decision.
    fn pick(&mut self, position: [f32; 2]) {
        // Only the latest click is kept.
        self.pending_pick = Some(position);
    }

    /// Takes the resolved click without turning it into a readback request.
    /// A host with no readback service consumes it here instead (the web
    /// host's placeholder selection).
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn take_click(&mut self) -> Option<[f32; 2]> {
        self.pending_pick.take()
    }

    /// Advances the turntable by `dt` seconds, unless a drag holds the camera.
    pub(crate) fn advance(&mut self, dt: f32) {
        if self.view.turntable && !self.camera.dragging() {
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
        let gpu = self.gpu.as_mut().expect("record called before attach");
        gpu.ensure_depth(device, size);
        if self.picking {
            gpu.ensure_id(device, size);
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
            params: [self.view.shading.shader_param(), 0.0, 0.0, 0.0],
        };
        queue.write_buffer(&gpu.uniform, 0, bytemuck::bytes_of(&uniform));
        let shared = gpu.shared.as_ref();
        let (_, depth, _) = gpu.depth.as_ref().unwrap();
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
        pass.set_bind_group(0, &gpu.bind_group, &[]);
        pass.set_vertex_buffer(0, shared.vertex_buffer.slice(..));
        pass.set_index_buffer(shared.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..shared.index_count, 0, 0..1);
        drop(pass);
        if self.picking {
            let (_, id_view, _) = gpu.id.as_ref().unwrap();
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
            pass.set_bind_group(0, &gpu.bind_group, &[]);
            pass.set_vertex_buffer(0, shared.vertex_buffer.slice(..));
            pass.set_index_buffer(shared.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..shared.index_count, 0, 0..1);
        }
        Ok(())
    }
}

/// GPU picking: the id pass, the click's readback request and the
/// selection. Only the latest request's result is accepted; everything
/// older — a superseded click or a dead device generation — is dropped.
/// The web host has no readback service yet, so only the native host uses
/// these.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
impl Scene {
    /// Turns the id pass on or off. With it off, clicks still resolve to
    /// `pending_pick` for a host-side placeholder, but no readback request
    /// is valid.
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
        self.gpu.as_ref()?.id_texture()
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
        let ids: &[&str] = if id == CUBE_DOCUMENT_ID { &[CUBE] } else { &[] };
        emit(EVENT_SELECTION_CHANGED, json!({ (FIELD_IDS): ids }));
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

#[cfg(test)]
mod tests;
