//! The backend-neutral scene vocabulary on wgpu.
//!
//! [`SceneRenderer`] records a [`nsh_render_scene::Frame`] draw list
//! onto a wgpu color target: one pipeline per shading mode, one line
//! pipeline, a depth buffer and one flat read-only storage buffer holding a
//! `PerDraw` record per draw. Meshes upload once per device generation and
//! are cached by [`nsh_render_scene::Mesh::id`]; a frame's consecutive draws
//! of one mesh and shading become one instanced draw call.
//!
//! The colour pipelines render at the granted sample count. When it is
//! greater than one, the caller supplies a multisampled view as `target` and
//! the presentable (single-sample) view as `resolve_target`; the id pass
//! always renders at one sample into its own depth buffer, so picking works
//! under MSAA exactly as it does without it.
//!
//! The crate deliberately names no host and no platform: every call takes
//! raw wgpu handles, so the native render worker (`nsh-render-wgpu`) and the
//! web presenter (`nsh-render-web`) share this one implementation. The scene
//! type stays backend-neutral; wgpu types appear only on this side of the
//! interface.

use std::{collections::HashMap, num::NonZeroU64, ops::Range};

use nsh_render_core::PhysicalSize;
use nsh_render_scene::{Draw, Frame as SceneFrame, Mesh, PickChannels, Shading};
use wgpu::util::DeviceExt;

const SHADER: &str = include_str!("neutral.wgsl");

/// The depth format: the vocabulary's depth is a single `f32` per texel.
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// The auxiliary normal target: a world-space unit normal encoded into RGB
/// as `normal * 0.5 + 0.5`. Eight bits per component keep it a four-byte
/// copy while staying well inside a pick's precision needs.
const NORMAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// The auxiliary UV target: one `f32` per component.
const UV_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg32Float;
/// The auxiliary depth target: clip-space depth in `0..=1`, one `f32`.
const PICK_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;

/// `Globals`: a `mat4x4f` and two `vec4f`s.
const GLOBALS_BYTES: u32 = 96;
/// `PerDraw`: a `mat4x4f`, a `vec4f` color and a `vec4u` id/padding. Already
/// 16-byte aligned, so it is a valid WGSL storage-array element.
const PER_DRAW_BYTES: u64 = 96;
/// How many frames a cached mesh may go undrawn before its buffers are
/// dropped. A scene that builds a temporary mesh every frame therefore
/// holds a bounded amount of GPU memory instead of leaking one upload per
/// frame.
const MESH_IDLE_FRAMES: u64 = 120;

static MESH_ATTRIBUTES: [wgpu::VertexAttribute; 3] =
    wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x3, 2 => Float32x2];
static LINE_ATTRIBUTES: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x3];

/// The GPU work the last [`SceneRenderer::render`] recorded, for tests and
/// diagnostics. Instanced batching shows up as one draw call for many
/// instances.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderSummary {
    /// Draw calls recorded in the colour pass.
    pub color_draw_calls: u32,
    /// Instances those calls drew.
    pub color_instances: u32,
    /// Draw calls recorded in the on-demand id pass (0 without a pick).
    pub id_draw_calls: u32,
    /// Instances those calls drew.
    pub id_instances: u32,
    /// Draw calls recorded across the auxiliary pick passes (0 without an
    /// auxiliary channel).
    pub pick_draw_calls: u32,
    /// Instances those calls drew.
    pub pick_instances: u32,
}

/// One device generation's pipelines and draw resources for the neutral
/// draw vocabulary.
///
/// Create it on a fresh device (or after a device restart), record one frame
/// at a time with [`Self::render`], and drop it to release every derived
/// resource. It owns the pipelines, the depth buffer, the per-draw storage
/// buffer, the reused line vertex buffer, the mesh upload cache and the
/// on-demand id target; the caller owns the device, the queue, the target
/// and the frame's encoder.
pub struct SceneRenderer {
    pipelines: [wgpu::RenderPipeline; 2],
    line_pipeline: wgpu::RenderPipeline,
    id_pipeline: wgpu::RenderPipeline,
    /// The line path of the multisampled id pass: it writes the line's
    /// depth into the id pass's own one-sample depth (and no id), so a line
    /// in front of a mesh hides it from a pick exactly as it does in the
    /// colour pass. Only used when the colour pass is multisampled.
    id_line_pipeline: wgpu::RenderPipeline,
    /// The auxiliary pick passes: one pipeline each, always one sample and
    /// tested `Equal` against the surface the colour pass kept.
    normal_pipeline: wgpu::RenderPipeline,
    uv_pipeline: wgpu::RenderPipeline,
    pick_depth_pipeline: wgpu::RenderPipeline,
    globals_buffer: wgpu::Buffer,
    globals_bind_group: wgpu::BindGroup,
    draws_layout: wgpu::BindGroupLayout,
    /// The per-draw records for both passes: the colour pass reads the
    /// first `draw_capacity` entries in draw order, the id pass reads the
    /// next `draw_capacity` entries in reverse draw order. One buffer, one
    /// binding: `first_instance` selects the region.
    draw_buffer: wgpu::Buffer,
    draw_bind_group: wgpu::BindGroup,
    draw_capacity: u32,
    /// Reused per-frame byte scratch for `draw_buffer`; `clear` keeps the
    /// allocation, so steady-state preparation allocates nothing.
    forward: Vec<u8>,
    reverse: Vec<u8>,
    globals_scratch: Vec<u8>,
    /// Derived mesh buffers of this device generation, keyed by mesh id.
    meshes: HashMap<u64, CachedMesh>,
    /// The frame counter the mesh cache's age eviction uses.
    frame_index: u64,
    /// The colour pipelines' sample count: the granted target's count.
    sample_count: u32,
    /// The colour pass's depth buffer, at `sample_count`.
    depth: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    /// The id pass's own single-sample depth buffer, allocated only when the
    /// colour pass is multisampled (a multisampled depth cannot attach to a
    /// single-sample id target).
    id_depth: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    /// The R32Uint id target, allocated only once a frame owes a pick.
    id_target: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    /// Auxiliary targets, each allocated only once a frame requests its
    /// channel. They share the pickup pass's one-sample depth test.
    normal_target: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    uv_target: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    pick_depth_target: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    /// Which auxiliary channels the last [`Self::render`] filled.
    aux_rendered: PickChannels,
    /// Whether the last [`Self::render`] recorded an id pass.
    id_rendered: bool,
    /// The one vertex buffer every frame's line geometry is streamed into;
    /// it is written, never recreated, once it is large enough.
    line_buffer: Option<wgpu::Buffer>,
    line_capacity: u64,
    line_scratch: Vec<u8>,
    /// Reused draw lists, so preparing a frame allocates nothing in steady
    /// state. `line_prepared` holds the line sets until the meshes are all
    /// collected, because lines draw after every mesh whatever order the
    /// frame made its calls in.
    prepared: Vec<Prepared>,
    line_prepared: Vec<Prepared>,
    id_prepared: Vec<Prepared>,
    /// The reverse-order mesh list the auxiliary passes and the one-sample id
    /// pass share: `Equal` against the winning depth keeps the first draw on
    /// a tie only when the draws run newest-first.
    aux_prepared: Vec<Prepared>,
    summary: RenderSummary,
}

#[derive(Clone)]
struct CachedMesh {
    geometry: Geometry,
    last_used: u64,
}

impl SceneRenderer {
    /// Creates the pipelines and persistent resources for `target_format`
    /// and `sample_count`.
    ///
    /// `sample_count` is the granted target's count: the colour pipelines
    /// and the colour depth render at it, while the id pass always renders
    /// at one sample into its own depth buffer.
    pub fn new(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        sample_count: u32,
    ) -> Self {
        let sample_count = sample_count.max(1);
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
        let draws_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("neutral scene per-draw layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(PER_DRAW_BYTES),
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("neutral scene pipeline layout"),
            bind_group_layouts: &[Some(&globals_layout), Some(&draws_layout)],
            immediate_size: 0,
        });
        let mesh_layout = wgpu::VertexBufferLayout {
            array_stride: 32,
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
            target_format,
            sample_count,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_flat",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout.clone(),
                depth: DepthMode::Color,
            },
        );
        let lambert = create_pipeline(
            device,
            &layout,
            &shader,
            target_format,
            sample_count,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_lambert",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout.clone(),
                depth: DepthMode::Color,
            },
        );
        let line = create_pipeline(
            device,
            &layout,
            &shader,
            target_format,
            sample_count,
            Pipeline {
                vertex_entry: "vertex_line",
                fragment_entry: "fragment_flat",
                topology: wgpu::PrimitiveTopology::LineList,
                vertices: line_layout.clone(),
                depth: DepthMode::Color,
            },
        );
        // Single-sampled by construction: when the colour pass is
        // multisampled, the id pass owns a separate one-sample depth and
        // renders the meshes in forward order, so equal-depth ties keep the
        // first draw exactly as the colour pass's strict depth test does.
        // Without MSAA it runs over the colour pass's depth with `Equal`
        // (and no depth writes) in reverse order.
        let id = create_pipeline(
            device,
            &layout,
            &shader,
            wgpu::TextureFormat::R32Uint,
            1,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_id",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout.clone(),
                depth: DepthMode::Id {
                    own_depth: sample_count > 1,
                },
            },
        );
        // Lines join the multisampled id pass's own depth. They write no id
        // (their per-draw record carries id 0), but a nearer line must hide
        // a mesh behind it from a pick just as it hides it on screen.
        let id_line = create_pipeline(
            device,
            &layout,
            &shader,
            wgpu::TextureFormat::R32Uint,
            1,
            Pipeline {
                vertex_entry: "vertex_line",
                fragment_entry: "fragment_id",
                topology: wgpu::PrimitiveTopology::LineList,
                vertices: line_layout,
                depth: DepthMode::Id {
                    own_depth: sample_count > 1,
                },
            },
        );
        // The auxiliary channels run at one sample too. Against the colour
        // pass's depth (or the id pass's one-sample depth under MSAA) an
        // `Equal` test admits exactly the surface the colour pass kept, and
        // no depth writes leave that depth untouched for the next pass.
        let normal = create_pipeline(
            device,
            &layout,
            &shader,
            NORMAL_FORMAT,
            1,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_normal",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout.clone(),
                depth: DepthMode::Probe,
            },
        );
        let uv = create_pipeline(
            device,
            &layout,
            &shader,
            UV_FORMAT,
            1,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_uv",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout.clone(),
                depth: DepthMode::Probe,
            },
        );
        let pick_depth = create_pipeline(
            device,
            &layout,
            &shader,
            PICK_DEPTH_FORMAT,
            1,
            Pipeline {
                vertex_entry: "vertex",
                fragment_entry: "fragment_depth",
                topology: wgpu::PrimitiveTopology::TriangleList,
                vertices: mesh_layout,
                depth: DepthMode::Probe,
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
        let (draw_buffer, draw_bind_group) = create_draw_binding(device, &draws_layout, 1);
        Self {
            pipelines: [flat, lambert],
            line_pipeline: line,
            id_pipeline: id,
            id_line_pipeline: id_line,
            normal_pipeline: normal,
            uv_pipeline: uv,
            pick_depth_pipeline: pick_depth,
            globals_buffer,
            globals_bind_group,
            draws_layout,
            draw_buffer,
            draw_bind_group,
            draw_capacity: 1,
            forward: Vec::new(),
            reverse: Vec::new(),
            globals_scratch: Vec::new(),
            meshes: HashMap::new(),
            frame_index: 0,
            sample_count,
            depth: None,
            id_depth: None,
            id_target: None,
            normal_target: None,
            uv_target: None,
            pick_depth_target: None,
            aux_rendered: PickChannels::NONE,
            id_rendered: false,
            line_buffer: None,
            line_capacity: 0,
            line_scratch: Vec::new(),
            prepared: Vec::new(),
            line_prepared: Vec::new(),
            id_prepared: Vec::new(),
            aux_prepared: Vec::new(),
            summary: RenderSummary::default(),
        }
    }

    /// Records `frame` into `target` (of `size`) through `encoder`.
    ///
    /// `target` is the colour attachment: the granted target's view when its
    /// sample count is one, or the multisampled attachment otherwise.
    /// `resolve_target` is the presentable single-sample view a multisampled
    /// pass resolves into; it is `None` at one sample.
    ///
    /// Meshes draw in call order, then lines, whatever order the frame made
    /// its calls in. Consecutive mesh draws that share one mesh and shading
    /// are submitted as one instanced draw call; the id pass batches the
    /// same runs in reverse order, so equal-depth ties keep the first draw
    /// exactly as the colour pass's strict depth test does. A multisampled
    /// colour pass gives the id pass its own one-sample depth and forward
    /// order instead. The depth buffers are recreated when the target size
    /// changes.
    #[allow(clippy::too_many_arguments)] // one call per frame; the handles are the frame
    pub fn render(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        resolve_target: Option<&wgpu::TextureView>,
        size: PhysicalSize,
        frame: &SceneFrame,
    ) {
        self.frame_index = self.frame_index.wrapping_add(1);
        let draws = frame.draws();
        let needed = draws.len().max(1) as u32;
        if needed > self.draw_capacity {
            self.draw_capacity = needed.next_power_of_two();
            let (buffer, bind_group) =
                create_draw_binding(device, &self.draws_layout, self.draw_capacity);
            self.draw_buffer = buffer;
            self.draw_bind_group = bind_group;
        }

        self.forward.clear();
        self.line_scratch.clear();
        let mut prepared = std::mem::take(&mut self.prepared);
        prepared.clear();
        let mut line_prepared = std::mem::take(&mut self.line_prepared);
        line_prepared.clear();
        for (slot, draw) in draws.iter().enumerate() {
            match draw {
                Draw::Mesh {
                    id,
                    mesh,
                    material,
                    model,
                } => {
                    let geometry = self.mesh_geometry(device, mesh);
                    append_per_draw(&mut self.forward, model, material.base_color, id.0 + 1);
                    if !geometry.is_empty() {
                        prepared.push(Prepared::Mesh {
                            kind: match material.shading {
                                Shading::Flat => Kind::Flat,
                                Shading::Lambert => Kind::Lambert,
                            },
                            mesh_id: mesh.id(),
                            slot: slot as u32,
                            geometry,
                        });
                    }
                }
                Draw::Lines {
                    lines,
                    color,
                    model,
                } => {
                    append_per_draw(&mut self.forward, model, *color, 0);
                    let count = lines.positions.len() / 2 * 2;
                    if count > 0 {
                        let offset = self.line_scratch.len() as u64;
                        for position in &lines.positions[..count] {
                            for component in position {
                                self.line_scratch
                                    .extend_from_slice(&component.to_le_bytes());
                            }
                        }
                        line_prepared.push(Prepared::Lines {
                            slot: slot as u32,
                            offset,
                            count: count as u32,
                        });
                    }
                }
            }
        }
        // The vocabulary's order: every mesh in call order, then every line
        // set in call order. `line_prepared` is cloned rather than drained:
        // the multisampled id pass needs the same line sets for its own
        // depth, after the colour pass used them.
        prepared.extend(line_prepared.iter().cloned());
        // The id and auxiliary passes see the meshes in reverse order, in
        // the second half of the draw buffer. A slot names its absolute
        // position in the buffer, so an instance index needs no extra
        // arithmetic. A frame that owes no pick records no pick data at all.
        let owes_pick = !frame.picks().is_empty();
        let channels = requested_channels(frame.picks());
        self.aux_rendered = PickChannels::NONE;
        self.reverse.clear();
        let mut id_prepared = std::mem::take(&mut self.id_prepared);
        id_prepared.clear();
        let mut aux_prepared = std::mem::take(&mut self.aux_prepared);
        aux_prepared.clear();
        if owes_pick {
            let mut reverse_slots = 0_u32;
            for draw in draws.iter().rev() {
                if let Draw::Mesh {
                    id,
                    mesh,
                    material,
                    model,
                } = draw
                {
                    let slot = self.draw_capacity + reverse_slots;
                    reverse_slots += 1;
                    append_per_draw(&mut self.reverse, model, material.base_color, id.0 + 1);
                    if let Some(entry) = self.meshes.get(&mesh.id())
                        && !entry.geometry.is_empty()
                    {
                        aux_prepared.push(Prepared::Mesh {
                            kind: match material.shading {
                                Shading::Flat => Kind::Flat,
                                Shading::Lambert => Kind::Lambert,
                            },
                            mesh_id: mesh.id(),
                            slot,
                            geometry: entry.geometry.clone(),
                        });
                    }
                }
            }
            if self.sample_count > 1 {
                // The id pass owns a single-sample depth, so it re-tests the
                // meshes in forward order with the strict `Less` test rather
                // than reusing the colour pass's multisampled depth. The
                // colour pass's forward records (first half of the buffer)
                // carry every mesh slot the pass needs.
                for (slot, draw) in draws.iter().enumerate() {
                    if let Draw::Mesh { mesh, material, .. } = draw
                        && let Some(entry) = self.meshes.get(&mesh.id())
                        && !entry.geometry.is_empty()
                    {
                        id_prepared.push(Prepared::Mesh {
                            kind: match material.shading {
                                Shading::Flat => Kind::Flat,
                                Shading::Lambert => Kind::Lambert,
                            },
                            mesh_id: mesh.id(),
                            slot: slot as u32,
                            geometry: entry.geometry.clone(),
                        });
                    }
                }
            } else {
                // At one sample the id pass shares the auxiliary passes'
                // reverse list: `Equal` against the colour depth admits the
                // kept surface, and drawing newest-first keeps the first
                // draw on an exact tie.
                id_prepared.extend(aux_prepared.iter().cloned());
            }
        }
        let frame_index = self.frame_index;
        self.meshes
            .retain(|_, entry| frame_index.saturating_sub(entry.last_used) <= MESH_IDLE_FRAMES);

        if !self.forward.is_empty() {
            queue.write_buffer(&self.draw_buffer, 0, &self.forward);
        }
        if !self.reverse.is_empty() {
            queue.write_buffer(
                &self.draw_buffer,
                u64::from(self.draw_capacity) * PER_DRAW_BYTES,
                &self.reverse,
            );
        }
        self.upload_lines(device, queue);

        let globals = &mut self.globals_scratch;
        globals.clear();
        write_mat4(globals, &frame.camera());
        let light = frame.light();
        write_vec4(
            globals,
            [
                light.direction[0],
                light.direction[1],
                light.direction[2],
                light.ambient,
            ],
        );
        write_vec4(globals, light.color);
        queue.write_buffer(&self.globals_buffer, 0, globals);
        self.ensure_depth(device, size);
        if owes_pick {
            if self.sample_count > 1 {
                self.ensure_id_depth(device, size);
            }
            self.ensure_id_target(device, size);
            self.ensure_aux_targets(device, size, channels);
        }

        self.summary = RenderSummary::default();
        let Some((_, depth, _)) = &self.depth else {
            self.prepared = prepared;
            self.line_prepared = line_prepared;
            self.id_prepared = id_prepared;
            self.aux_prepared = aux_prepared;
            return;
        };
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("neutral scene pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target,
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
            pass.set_bind_group(1, &self.draw_bind_group, &[]);
            let mut last_pipeline = None;
            let mut index = 0;
            while index < prepared.len() {
                match &prepared[index] {
                    Prepared::Mesh { kind, .. } => {
                        let end = run_end(&prepared, index);
                        if last_pipeline != Some(*kind) {
                            pass.set_pipeline(pipeline(
                                &self.pipelines,
                                &self.line_pipeline,
                                *kind,
                            ));
                            last_pipeline = Some(*kind);
                        }
                        let first = prepared[index].slot();
                        let instances = first..first + (end - index) as u32;
                        prepared[index].bind(&mut pass, self.line_buffer.as_ref(), instances);
                        self.summary.color_draw_calls += 1;
                        self.summary.color_instances += (end - index) as u32;
                        index = end;
                    }
                    Prepared::Lines { slot, .. } => {
                        if last_pipeline != Some(Kind::Line) {
                            pass.set_pipeline(&self.line_pipeline);
                            last_pipeline = Some(Kind::Line);
                        }
                        prepared[index].bind(
                            &mut pass,
                            self.line_buffer.as_ref(),
                            *slot..*slot + 1,
                        );
                        self.summary.color_draw_calls += 1;
                        self.summary.color_instances += 1;
                        index += 1;
                    }
                }
            }
        }

        // The id pass exists only for a frame that owes a pick. At one
        // sample it tests against the depth the colour pass just wrote
        // (`Equal`), so only the surface the colour pass kept writes an id;
        // the reversed draw order makes equal-depth ties keep the first
        // draw, exactly as the colour pass's strict `Less` does. A
        // multisampled colour pass cannot share its depth with a 1x id
        // target, so the pass owns a single-sample depth and draws forward
        // under `Less`, which keeps the same tie semantics.
        self.id_rendered = false;
        let id_depth = if self.sample_count > 1 {
            self.id_depth.as_ref().map(|(_, view, _)| view)
        } else {
            Some(depth)
        };
        if owes_pick && let (Some((_, id_view, _)), Some(id_depth)) = (&self.id_target, id_depth) {
            let own_depth = self.sample_count > 1;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("neutral scene id pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: id_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: id_depth,
                    depth_ops: Some(wgpu::Operations {
                        // Reusing the colour pass's depth keeps what it
                        // wrote; an owned depth starts cleared.
                        load: if own_depth {
                            wgpu::LoadOp::Clear(1.0)
                        } else {
                            wgpu::LoadOp::Load
                        },
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.globals_bind_group, &[]);
            pass.set_bind_group(1, &self.draw_bind_group, &[]);
            pass.set_pipeline(&self.id_pipeline);
            let mut index = 0;
            while index < id_prepared.len() {
                let end = run_end(&id_prepared, index);
                let first = id_prepared[index].slot();
                let instances = first..first + (end - index) as u32;
                id_prepared[index].bind(&mut pass, None, instances);
                self.summary.id_draw_calls += 1;
                self.summary.id_instances += (end - index) as u32;
                index = end;
            }
            if own_depth {
                // The colour pass's depth already hides a mesh behind a
                // line; this pass owns its depth, so the lines must write it
                // here too. They carry id 0, so the id target stays "nothing
                // here" wherever a line is in front.
                pass.set_pipeline(&self.id_line_pipeline);
                for prepared_line in &line_prepared {
                    let slot = prepared_line.slot();
                    prepared_line.bind(&mut pass, self.line_buffer.as_ref(), slot..slot + 1);
                    self.summary.id_draw_calls += 1;
                    self.summary.id_instances += 1;
                }
            }
            self.id_rendered = true;
        }

        // Auxiliary channels are rendered only when the frame asked for
        // them, into targets allocated on first use. `Equal` against the
        // depth the winning pass left admits exactly the surface the colour
        // pass kept; the reverse draw order keeps the first draw on a tie.
        if owes_pick && channels.any_aux() {
            let probe_depth = if self.sample_count > 1 {
                self.id_depth.as_ref().map(|(_, view, _)| view)
            } else {
                Some(depth)
            };
            if let Some(probe_depth) = probe_depth {
                if channels.depth
                    && let Some((_, view, _)) = &self.pick_depth_target
                {
                    record_aux_pass(
                        encoder,
                        &self.pick_depth_pipeline,
                        view,
                        probe_depth,
                        wgpu::Color::WHITE,
                        &self.globals_bind_group,
                        &self.draw_bind_group,
                        &aux_prepared,
                        &mut self.summary,
                    );
                    self.aux_rendered.depth = true;
                }
                if channels.normal
                    && let Some((_, view, _)) = &self.normal_target
                {
                    record_aux_pass(
                        encoder,
                        &self.normal_pipeline,
                        view,
                        probe_depth,
                        wgpu::Color::TRANSPARENT,
                        &self.globals_bind_group,
                        &self.draw_bind_group,
                        &aux_prepared,
                        &mut self.summary,
                    );
                    self.aux_rendered.normal = true;
                }
                if channels.uv
                    && let Some((_, view, _)) = &self.uv_target
                {
                    record_aux_pass(
                        encoder,
                        &self.uv_pipeline,
                        view,
                        probe_depth,
                        wgpu::Color::TRANSPARENT,
                        &self.globals_bind_group,
                        &self.draw_bind_group,
                        &aux_prepared,
                        &mut self.summary,
                    );
                    self.aux_rendered.uv = true;
                }
            }
        }
        self.prepared = prepared;
        self.line_prepared = line_prepared;
        self.id_prepared = id_prepared;
        self.aux_prepared = aux_prepared;
    }

    /// The GPU work the last [`Self::render`] recorded.
    pub fn last_summary(&self) -> RenderSummary {
        self.summary
    }

    /// The number of mesh geometries still cached for this generation.
    /// A mesh no frame has drawn for the idle window is dropped.
    pub fn cached_meshes(&self) -> usize {
        self.meshes.len()
    }

    /// The id target the last [`Self::render`] filled, for the caller's
    /// pick readbacks. `None` when that frame owed no pick.
    pub fn id_target(&self) -> Option<&wgpu::Texture> {
        if !self.id_rendered {
            return None;
        }
        self.id_target.as_ref().map(|(texture, _, _)| texture)
    }

    /// The world-space normal target the last [`Self::render`] filled, when
    /// that frame requested the `normal` channel; `None` otherwise.
    pub fn normal_target(&self) -> Option<&wgpu::Texture> {
        if !self.aux_rendered.normal {
            return None;
        }
        self.normal_target.as_ref().map(|(texture, _, _)| texture)
    }

    /// The UV target the last [`Self::render`] filled, when that frame
    /// requested the `uv` channel; `None` otherwise.
    pub fn uv_target(&self) -> Option<&wgpu::Texture> {
        if !self.aux_rendered.uv {
            return None;
        }
        self.uv_target.as_ref().map(|(texture, _, _)| texture)
    }

    /// The clip-space depth target the last [`Self::render`] filled, when
    /// that frame requested the `depth` channel; `None` otherwise.
    pub fn pick_depth_target(&self) -> Option<&wgpu::Texture> {
        if !self.aux_rendered.depth {
            return None;
        }
        self.pick_depth_target
            .as_ref()
            .map(|(texture, _, _)| texture)
    }

    /// Looks up a mesh's derived buffers by id, uploading them once for the
    /// generation and marking the entry used this frame.
    fn mesh_geometry(&mut self, device: &wgpu::Device, mesh: &Mesh) -> Geometry {
        let id = mesh.id();
        if let Some(entry) = self.meshes.get_mut(&id) {
            entry.last_used = self.frame_index;
            return entry.geometry.clone();
        }
        let geometry = build_mesh(device, mesh);
        self.meshes.insert(
            id,
            CachedMesh {
                geometry: geometry.clone(),
                last_used: self.frame_index,
            },
        );
        geometry
    }

    /// Streams the frame's line geometry into the reused vertex buffer.
    fn upload_lines(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let needed = self.line_scratch.len() as u64;
        if needed == 0 {
            return;
        }
        if self.line_buffer.is_none() || needed > self.line_capacity {
            let capacity = needed.next_power_of_two().max(12);
            self.line_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("neutral scene lines"),
                size: capacity,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.line_capacity = capacity;
        }
        let buffer = self.line_buffer.as_ref().expect("created above");
        queue.write_buffer(buffer, 0, &self.line_scratch);
    }

    fn ensure_depth(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        if self
            .depth
            .as_ref()
            .is_some_and(|(_, _, current)| *current == size)
        {
            return;
        }
        let (texture, view) = depth_target(device, size, self.sample_count, "neutral scene depth");
        self.depth = Some((texture, view, size));
    }

    /// Creates the id pass's own single-sample depth when the colour pass is
    /// multisampled, and recreates it when the target size changes. At one
    /// sample the id pass reuses the colour depth and this is never
    /// allocated.
    fn ensure_id_depth(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        if self
            .id_depth
            .as_ref()
            .is_some_and(|(_, _, current)| *current == size)
        {
            return;
        }
        let (texture, view) = depth_target(device, size, 1, "neutral scene id depth");
        self.id_depth = Some((texture, view, size));
    }

    /// Creates the R32Uint id target on the first frame that owes a pick,
    /// and recreates it when the target size changes. It is never allocated
    /// for a frame that owes none.
    fn ensure_id_target(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        if self
            .id_target
            .as_ref()
            .is_some_and(|(_, _, current)| *current == size)
        {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("neutral scene ids"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Uint,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.id_target = Some((texture, view, size));
    }

    /// Creates the auxiliary targets a frame requested, and recreates them
    /// when the target size changes. A channel the frame did not request
    /// keeps any earlier target (reusing its allocation) but is never
    /// rendered or exposed for that frame.
    fn ensure_aux_targets(
        &mut self,
        device: &wgpu::Device,
        size: PhysicalSize,
        channels: PickChannels,
    ) {
        if channels.depth
            && !self
                .pick_depth_target
                .as_ref()
                .is_some_and(|(_, _, current)| *current == size)
        {
            self.pick_depth_target = Some(aux_target(
                device,
                size,
                PICK_DEPTH_FORMAT,
                "neutral scene pick depth",
            ));
        }
        if channels.normal
            && !self
                .normal_target
                .as_ref()
                .is_some_and(|(_, _, current)| *current == size)
        {
            self.normal_target = Some(aux_target(
                device,
                size,
                NORMAL_FORMAT,
                "neutral scene normals",
            ));
        }
        if channels.uv
            && !self
                .uv_target
                .as_ref()
                .is_some_and(|(_, _, current)| *current == size)
        {
            self.uv_target = Some(aux_target(device, size, UV_FORMAT, "neutral scene uvs"));
        }
    }
}

/// The channels a frame's picks ask the renderer to produce.
fn requested_channels(picks: &[nsh_render_scene::Pick]) -> PickChannels {
    let mut channels = PickChannels::NONE;
    for pick in picks {
        if pick.kind.is_box() {
            // A box reads ids only; auxiliary channels do not apply.
            channels.id = true;
        } else {
            channels = channels.union(pick.channels);
        }
    }
    channels
}

/// One single-sample auxiliary render target and its view.
fn aux_target(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
    label: &str,
) -> (wgpu::Texture, wgpu::TextureView, PhysicalSize) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view, size)
}

/// Records one auxiliary pass over the reverse-order mesh list.
#[allow(clippy::too_many_arguments)] // one call per requested channel
fn record_aux_pass(
    encoder: &mut wgpu::CommandEncoder,
    pipeline: &wgpu::RenderPipeline,
    target: &wgpu::TextureView,
    depth: &wgpu::TextureView,
    clear: wgpu::Color,
    globals: &wgpu::BindGroup,
    draws: &wgpu::BindGroup,
    prepared: &[Prepared],
    summary: &mut RenderSummary,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("neutral scene pick channel pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(clear),
                store: wgpu::StoreOp::Store,
            },
            depth_slice: None,
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: depth,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_bind_group(0, globals, &[]);
    pass.set_bind_group(1, draws, &[]);
    pass.set_pipeline(pipeline);
    let mut index = 0;
    while index < prepared.len() {
        let end = run_end(prepared, index);
        let first = prepared[index].slot();
        let instances = first..first + (end - index) as u32;
        prepared[index].bind(&mut pass, None, instances);
        summary.pick_draw_calls += 1;
        summary.pick_instances += (end - index) as u32;
        index = end;
    }
}

/// The end of the run of consecutive mesh draws that may share one
/// instanced draw call: same mesh, same shading, and consecutive draw slots
/// so `first_instance` selects exactly those per-draw records.
fn run_end(prepared: &[Prepared], start: usize) -> usize {
    let Prepared::Mesh { kind, mesh_id, .. } = &prepared[start] else {
        return start + 1;
    };
    let mut end = start + 1;
    while end < prepared.len() {
        match &prepared[end] {
            Prepared::Mesh {
                kind: next_kind,
                mesh_id: next_mesh,
                slot: next_slot,
                ..
            } if next_kind == kind
                && next_mesh == mesh_id
                && *next_slot == prepared[end - 1].slot() + 1 =>
            {
                end += 1;
            }
            _ => break,
        }
    }
    end
}

fn pipeline<'a>(
    pipelines: &'a [wgpu::RenderPipeline; 2],
    line_pipeline: &'a wgpu::RenderPipeline,
    kind: Kind,
) -> &'a wgpu::RenderPipeline {
    match kind {
        Kind::Flat => &pipelines[0],
        Kind::Lambert => &pipelines[1],
        Kind::Line => line_pipeline,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Flat,
    Lambert,
    Line,
}

/// One draw the backend will submit, in colour-pass order.
#[derive(Clone)]
enum Prepared {
    Mesh {
        kind: Kind,
        mesh_id: u64,
        slot: u32,
        geometry: Geometry,
    },
    Lines {
        slot: u32,
        offset: u64,
        count: u32,
    },
}

impl Prepared {
    fn slot(&self) -> u32 {
        match self {
            Self::Mesh { slot, .. } | Self::Lines { slot, .. } => *slot,
        }
    }

    /// Binds this draw's geometry and issues its instance range.
    fn bind<'a>(
        &'a self,
        pass: &mut wgpu::RenderPass<'a>,
        line_buffer: Option<&'a wgpu::Buffer>,
        instances: Range<u32>,
    ) {
        match self {
            Self::Mesh { geometry, .. } => match geometry {
                Geometry::Indexed {
                    vertex,
                    index,
                    count,
                } => {
                    pass.set_vertex_buffer(0, vertex.slice(..));
                    pass.set_index_buffer(index.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..*count, 0, instances);
                }
                Geometry::Vertices { vertex, count } => {
                    pass.set_vertex_buffer(0, vertex.slice(..));
                    pass.draw(0..*count, instances);
                }
            },
            Self::Lines { offset, count, .. } => {
                let buffer = line_buffer.expect("line geometry is uploaded before the pass");
                pass.set_vertex_buffer(0, buffer.slice(*offset..));
                pass.draw(0..*count, instances);
            }
        }
    }
}

/// The vertex buffers a mesh draw uses. Cloning is cheap: buffers are
/// handles.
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
    depth: DepthMode,
}

/// How a pipeline treats its depth buffer.
#[derive(Clone, Copy)]
enum DepthMode {
    /// The colour pass clears and writes depth with the strict test.
    Color,
    /// The id pass tests against the colour pass's depth (`Equal`, no
    /// writes) when it is single-sampled, or owns a depth it clears and
    /// writes with the strict test (`Less`) when the colour pass is
    /// multisampled.
    Id { own_depth: bool },
    /// An auxiliary pick channel: `Equal` against the colour pass's depth,
    /// or the id pass's one-sample depth under MSAA, with no depth writes.
    Probe,
}

fn create_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    sample_count: u32,
    pipeline: Pipeline<'_>,
) -> wgpu::RenderPipeline {
    let (depth_write, depth_compare) = match pipeline.depth {
        DepthMode::Color => (true, wgpu::CompareFunction::Less),
        DepthMode::Id { own_depth: true } => (true, wgpu::CompareFunction::Less),
        DepthMode::Id { own_depth: false } | DepthMode::Probe => {
            (false, wgpu::CompareFunction::Equal)
        }
    };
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
            depth_write_enabled: Some(depth_write),
            depth_compare: Some(depth_compare),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: sample_count,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

/// A render-attachment depth texture of `size` at `sample_count`.
fn depth_target(
    device: &wgpu::Device,
    size: PhysicalSize,
    sample_count: u32,
    label: &str,
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count,
        dimension: wgpu::TextureDimension::D2,
        format: DEPTH_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// The per-draw storage binding: `capacity` records for the colour pass
/// followed by `capacity` records for the id pass. `first_instance` picks a
/// slot outright, so no dynamic offset or per-pass bind group is needed.
fn create_draw_binding(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    capacity: u32,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    let size = u64::from(capacity) * PER_DRAW_BYTES * 2;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("neutral scene per-draw"),
        size,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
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
                size: NonZeroU64::new(size),
            }),
        }],
    });
    (buffer, bind_group)
}

fn build_mesh(device: &wgpu::Device, mesh: &Mesh) -> Geometry {
    let positions = mesh.positions();
    let uvs = mesh.uvs();
    let uv_at = |index: u32| uvs.get(index as usize).copied().unwrap_or([0.0, 0.0]);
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
            for (index, position) in triangle.iter().zip([p0, p1, p2]) {
                push_vertex(&mut bytes, position, normal, uv_at(*index));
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
        let mut bytes = Vec::with_capacity(positions.len() * 32);
        for (index, position) in positions.iter().enumerate() {
            let normal = mesh
                .normals()
                .get(index)
                .copied()
                .unwrap_or([0.0, 1.0, 0.0]);
            push_vertex(&mut bytes, *position, normal, uv_at(index as u32));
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

/// A placeholder buffer for an empty draw, so a cached entry that holds no
/// geometry still has a handle. wgpu buffers cannot be zero-sized.
fn empty_vertex_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("neutral scene empty"),
        size: 32,
        usage: wgpu::BufferUsages::VERTEX,
        mapped_at_creation: false,
    })
}

fn append_per_draw(bytes: &mut Vec<u8>, model: &[[f32; 4]; 4], color: [f32; 4], id: u32) {
    write_mat4(bytes, model);
    write_vec4(bytes, color);
    write_id(bytes, id);
}

fn push_vertex(bytes: &mut Vec<u8>, position: [f32; 3], normal: [f32; 3], uv: [f32; 2]) {
    for component in position.into_iter().chain(normal) {
        bytes.extend_from_slice(&component.to_le_bytes());
    }
    for component in uv {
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

/// Writes the `vec4u` tail of `PerDraw`: the id in x, padding in yzw.
fn write_id(bytes: &mut Vec<u8>, id: u32) {
    bytes.extend_from_slice(&id.to_le_bytes());
    bytes.extend_from_slice(&[0; 12]);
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
