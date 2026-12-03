//! The backend-neutral scene vocabulary on the wgpu render worker.
//!
//! [`NeutralScene`] adapts any [`nsh_render_scene::Scene`] to
//! [`WgpuScene`]: it owns the application's scene, asks it for one draw list
//! per frame and records that list through
//! [`nsh_render_scene_wgpu::SceneRenderer`]. The renderer owns the
//! pipelines, the depth buffer, the per-draw storage records, the on-demand
//! id target, the on-demand auxiliary depth/normal/UV targets and the
//! id-keyed mesh upload cache, and is rebuilt for every device generation.
//!
//! The draw vocabulary describes what to draw, never what happened. A scene
//! that also answers clicks or camera motion queues its business events for
//! [`nsh_render_scene::Scene::take_events`]; this adapter drains that queue
//! after every update and frame and forwards each event through the worker's
//! sink, so an application keeps its business events without the vocabulary
//! knowing about them.
//!
//! # Picking
//!
//! A frame may record point, hover or box picks
//! ([`nsh_render_scene::Frame::pick`]). The renderer draws the id pass only
//! for such a frame and an auxiliary pass only for a channel the picks ask
//! for. This adapter reads the requested texels through the worker's
//! existing texel-readback service ([`WgpuTarget::readback`]) — one 1×1
//! copy per channel for a point pick, one rectangle for a box — and
//! accumulates them into a single answer per pick. The service is owned by
//! the device generation, so an answer of a superseded generation is never
//! delivered; a result is additionally checked against the current context
//! generation before it is handed to
//! [`nsh_render_scene::Scene::picked`].

use nsh_render_core::{PhysicalSize, RenderError};
use nsh_render_runtime::{ReadbackRequest, ReadbackResult};
use nsh_render_scene as scene;
use nsh_render_scene::{
    DrawId, Frame as SceneFrame, Pick, PickId, PickKind, PickResult, rect_for_pick_box,
    texel_for_pick,
};
use nsh_render_scene_wgpu::SceneRenderer;

use crate::{WgpuContext, WgpuDeviceDomain, WgpuRuntime, WgpuScene, WgpuTarget};

/// One texel channel a pick is reading back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Channel {
    /// A point pick's 1×1 id texel.
    Id,
    /// A box pick's id rectangle.
    Box,
    /// A point pick's clip-space depth.
    Depth,
    /// A point pick's world-space normal.
    Normal,
    /// A point pick's texture coordinates.
    Uv,
}

/// One copy in flight: which pick and channel it answers.
struct PendingReadback {
    token: u64,
    pick: PickId,
    channel: Channel,
    generation: u64,
}

/// One pick whose copies have not all come back: the request (for the
/// echoed fields), the values accumulated so far, and how many copies remain.
struct PendingPick {
    pick: Pick,
    generation: u64,
    outstanding: u32,
    /// What the id channel found; also gates the auxiliary values.
    surface: Option<DrawId>,
    /// A box's selected draws.
    draws: Vec<DrawId>,
    depth: Option<f32>,
    normal: Option<[f32; 3]>,
    uv: Option<[f32; 2]>,
}

/// A [`nsh_render_scene::Scene`] rendered by the wgpu backend.
///
/// Wrap an application scene and hand it to a runtime:
///
/// ```ignore
/// let runtime = WgpuRuntime::<NeutralScene<MyScene>>::neutral(domain);
/// let handle = runtime.spawn(NeutralScene::new(MyScene::new()), outlet, events);
/// ```
pub struct NeutralScene<S> {
    scene: S,
    renderer: Option<SceneRenderer>,
    /// The one draw list this view reuses, so describing a frame does not
    /// allocate its lists anew every tick.
    frame: SceneFrame,
    /// Picks whose readbacks have not all come back yet.
    pending_picks: Vec<PendingPick>,
    /// The individual copies in flight.
    pending_readbacks: Vec<PendingReadback>,
    /// The per-view counter each frame's pick ids are seeded from.
    next_pick_id: u64,
    /// The token the next readback request uses. It only has to be unique
    /// among this view's in-flight copies.
    next_readback_token: u64,
}

impl<S> NeutralScene<S> {
    /// Wraps an application scene.
    pub fn new(scene: S) -> Self {
        Self {
            scene,
            renderer: None,
            frame: SceneFrame::new(),
            pending_picks: Vec::new(),
            pending_readbacks: Vec::new(),
            next_pick_id: 0,
            next_readback_token: 1,
        }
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
        self.renderer = Some(SceneRenderer::new(
            &cx.device,
            cx.target_format(),
            cx.sample_count(),
        ));
        Ok(())
    }

    fn update(
        &mut self,
        cx: &WgpuContext,
        update: nsh_render_core::RenderUpdate,
    ) -> Result<(), RenderError> {
        self.scene.update(update)?;
        self.drain_events(cx);
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        let view = scene::View::new(target.size, cx.scale_factor());
        // Reuse one draw list across frames; it arrives as empty as a
        // freshly constructed frame.
        let mut frame = std::mem::take(&mut self.frame);
        frame.clear_for_reuse();
        // The frame assigns the pick ids, from this view's own counter.
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            self.frame = frame;
            return Err(error);
        }
        self.next_pick_id += frame.picks().len() as u64;

        // Answered on this thread: positions outside the view, picks with no
        // channels, and a frame whose id pass the renderer could not
        // produce, owe nothing but an empty answer.
        let mut immediate: Vec<PickResult> = Vec::new();
        let mut issued: Vec<PendingPick> = Vec::new();
        let mut readbacks: Vec<PendingReadback> = Vec::new();
        let mut next_token = self.next_readback_token;
        if self.renderer.is_none() {
            self.frame = frame;
            return Err(RenderError::invalid(
                "the neutral scene rendered before setup",
            ));
        }
        {
            let renderer = self.renderer.as_mut().expect("checked above");
            renderer.render(
                &cx.device,
                &cx.queue,
                &mut *target.encoder,
                target.view,
                target.resolve_target,
                target.size,
                &frame,
            );
            let picks = frame.picks();
            if !picks.is_empty() {
                let id_target = renderer.id_target();
                let depth_target = renderer.pick_depth_target();
                let normal_target = renderer.normal_target();
                let uv_target = renderer.uv_target();
                for pick in picks {
                    let mut token = || {
                        let token = next_token;
                        next_token += 1;
                        token
                    };
                    if let PickKind::Box { min, max } = pick.kind {
                        let Some(rect) = rect_for_pick_box(target.size, view.scale, min, max)
                        else {
                            immediate.push(PickResult::for_pick(pick));
                            continue;
                        };
                        let Some(id_target) = id_target else {
                            immediate.push(PickResult::for_pick(pick));
                            continue;
                        };
                        let request = token();
                        target.readback(
                            id_target,
                            ReadbackRequest {
                                request,
                                origin: rect.origin,
                                size: rect.size,
                            },
                        );
                        readbacks.push(PendingReadback {
                            token: request,
                            pick: pick.id,
                            channel: Channel::Box,
                            generation: cx.generation,
                        });
                        issued.push(PendingPick {
                            pick: *pick,
                            generation: cx.generation,
                            outstanding: 1,
                            surface: None,
                            draws: Vec::new(),
                            depth: None,
                            normal: None,
                            uv: None,
                        });
                        continue;
                    }

                    let Some(origin) = texel_for_pick(target.size, view.scale, pick.position)
                    else {
                        immediate.push(PickResult::for_pick(pick));
                        continue;
                    };
                    if !pick.channels.any() {
                        immediate.push(PickResult::for_pick(pick));
                        continue;
                    }
                    // The id texel is always read: it both answers the id
                    // channel and tells the auxiliary channels whether a
                    // surface is there at all.
                    let Some(id_target) = id_target else {
                        immediate.push(PickResult::for_pick(pick));
                        continue;
                    };
                    let mut pending = PendingPick {
                        pick: *pick,
                        generation: cx.generation,
                        outstanding: 0,
                        surface: None,
                        draws: Vec::new(),
                        depth: None,
                        normal: None,
                        uv: None,
                    };
                    let mut issue = |channel: Channel, texture: &wgpu::Texture| {
                        let request = token();
                        target.readback(
                            texture,
                            ReadbackRequest {
                                request,
                                origin,
                                size: PhysicalSize::new(1, 1),
                            },
                        );
                        readbacks.push(PendingReadback {
                            token: request,
                            pick: pick.id,
                            channel,
                            generation: cx.generation,
                        });
                        pending.outstanding += 1;
                    };
                    issue(Channel::Id, id_target);
                    if pick.channels.depth
                        && let Some(texture) = depth_target
                    {
                        issue(Channel::Depth, texture);
                    }
                    if pick.channels.normal
                        && let Some(texture) = normal_target
                    {
                        issue(Channel::Normal, texture);
                    }
                    if pick.channels.uv
                        && let Some(texture) = uv_target
                    {
                        issue(Channel::Uv, texture);
                    }
                    issued.push(pending);
                }
            }
        }
        self.next_readback_token = next_token;
        self.frame = frame;
        self.pending_readbacks.extend(readbacks);
        self.pending_picks.extend(issued);
        for result in immediate {
            self.scene.picked(result);
        }
        self.drain_events(cx);
        Ok(())
    }

    fn readback(&mut self, cx: &WgpuContext, result: ReadbackResult) {
        let Some(index) = self
            .pending_readbacks
            .iter()
            .position(|pending| pending.token == result.request)
        else {
            return;
        };
        let readback = self.pending_readbacks.remove(index);
        // The service is dropped with its generation, so this is a second
        // guard rather than the rule: a result of a superseded generation
        // is dropped, not delivered.
        if readback.generation != cx.generation || result.generation != cx.generation {
            return;
        }
        let Some(index) = self
            .pending_picks
            .iter()
            .position(|pending| pending.pick.id == readback.pick)
        else {
            return;
        };
        if self.pending_picks[index].generation != cx.generation {
            return;
        }
        {
            let pending = &mut self.pending_picks[index];
            match readback.channel {
                Channel::Id => pending.surface = decode_draw(&result),
                Channel::Box => pending.draws = decode_draws(&result),
                Channel::Depth => pending.depth = decode_f32(&result),
                Channel::Normal => pending.normal = decode_normal(&result),
                Channel::Uv => pending.uv = decode_uv(&result),
            }
            pending.outstanding = pending.outstanding.saturating_sub(1);
        }
        if self.pending_picks[index].outstanding > 0 {
            return;
        }
        let pending = self.pending_picks.remove(index);
        let mut answer = PickResult::for_pick(&pending.pick);
        if pending.pick.kind.is_box() {
            answer.draws = pending.draws;
        } else {
            if pending.pick.channels.id {
                answer.draw = pending.surface;
            }
            if pending.surface.is_some() {
                answer.depth = pending.depth;
                answer.normal = pending.normal;
                answer.uv = pending.uv;
            }
        }
        self.scene.picked(answer);
        self.drain_events(cx);
    }

    fn teardown(&mut self) {
        self.renderer = None;
        // The generation changed: its answers are dropped, not delivered.
        self.pending_picks.clear();
        self.pending_readbacks.clear();
    }
}

impl<S: scene::Scene + Send> NeutralScene<S> {
    /// Forwards every event the scene produced since the previous call.
    fn drain_events(&mut self, cx: &WgpuContext) {
        for (name, data) in self.scene.take_events() {
            cx.emit(name, data);
        }
    }
}

impl<S: scene::Scene + Send> WgpuRuntime<NeutralScene<S>> {
    /// A wgpu runtime whose scene is the backend-neutral vocabulary.
    pub fn neutral(domain: WgpuDeviceDomain) -> Self {
        Self::new(domain)
    }
}

/// The draw id encoded in a 1×1 R32Uint readback: 0 is "nothing here", and
/// a draw id of 0 is stored as 1.
fn decode_draw(result: &ReadbackResult) -> Option<DrawId> {
    if result.size != PhysicalSize::new(1, 1) {
        return None;
    }
    let raw = decode_u32(result, 0)?;
    match raw {
        0 => None,
        id => Some(DrawId(id - 1)),
    }
}

/// A box's id rectangle: non-zero ids, deduplicated and sorted ascending.
fn decode_draws(result: &ReadbackResult) -> Vec<DrawId> {
    let width = result.size.width as usize;
    let height = result.size.height as usize;
    let texels = width.saturating_mul(height);
    if texels == 0 || result.bytes.len() < texels * 4 {
        return Vec::new();
    }
    let mut ids: Vec<u32> = result
        .bytes
        .as_chunks::<4>()
        .0
        .iter()
        .take(texels)
        .map(|bytes| u32::from_le_bytes(*bytes))
        .filter(|id| *id != 0)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter().map(|id| DrawId(id - 1)).collect()
}

fn decode_u32(result: &ReadbackResult, texel: usize) -> Option<u32> {
    let start = texel * 4;
    let bytes = result.bytes.get(start..start + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn decode_f32(result: &ReadbackResult) -> Option<f32> {
    let bytes = result.bytes.get(0..4)?;
    Some(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn decode_normal(result: &ReadbackResult) -> Option<[f32; 3]> {
    let bytes = result.bytes.get(0..4)?;
    // Rgba8Unorm: the shader encoded a unit vector as `n * 0.5 + 0.5`.
    let normal = [
        f32::from(bytes[0]) / 255.0 * 2.0 - 1.0,
        f32::from(bytes[1]) / 255.0 * 2.0 - 1.0,
        f32::from(bytes[2]) / 255.0 * 2.0 - 1.0,
    ];
    Some(normalize(normal))
}

fn decode_uv(result: &ReadbackResult) -> Option<[f32; 2]> {
    let bytes = result.bytes.get(0..8)?;
    Some([
        f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
    ])
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if length > 0.0 {
        [v[0] / length, v[1] / length, v[2] / length]
    } else {
        [0.0; 3]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readback(origin: [u32; 2], size: PhysicalSize, bytes: Vec<u8>) -> ReadbackResult {
        ReadbackResult {
            request: 1,
            generation: 1,
            serial: 1,
            origin,
            size,
            bytes_per_texel: 4,
            bytes,
        }
    }

    #[test]
    fn a_point_id_decodes_zero_as_none_and_one_as_draw_zero() {
        let none = readback(
            [0, 0],
            PhysicalSize::new(1, 1),
            0_u32.to_le_bytes().to_vec(),
        );
        assert_eq!(decode_draw(&none), None);
        let first = readback(
            [0, 0],
            PhysicalSize::new(1, 1),
            1_u32.to_le_bytes().to_vec(),
        );
        assert_eq!(decode_draw(&first), Some(DrawId(0)));
        let third = readback(
            [0, 0],
            PhysicalSize::new(1, 1),
            3_u32.to_le_bytes().to_vec(),
        );
        assert_eq!(decode_draw(&third), Some(DrawId(2)));
    }

    #[test]
    fn a_box_deduplicates_and_sorts_its_nonzero_ids() {
        let mut bytes = Vec::new();
        for id in [0_u32, 3, 1, 3, 2, 0] {
            bytes.extend_from_slice(&id.to_le_bytes());
        }
        let result = readback([0, 0], PhysicalSize::new(3, 2), bytes);
        assert_eq!(decode_draws(&result), [DrawId(0), DrawId(1), DrawId(2)]);
    }

    #[test]
    fn auxiliary_texels_decode_to_their_values() {
        let depth = readback(
            [0, 0],
            PhysicalSize::new(1, 1),
            0.25_f32.to_le_bytes().to_vec(),
        );
        assert_eq!(decode_f32(&depth), Some(0.25));
        let normal = readback([0, 0], PhysicalSize::new(1, 1), vec![128, 128, 255, 255]);
        let normal = decode_normal(&normal).expect("a normal");
        assert!((normal[0]).abs() < 0.01 && (normal[1]).abs() < 0.01);
        assert!((normal[2] - 1.0).abs() < 0.01);
        let mut uv = 0.5_f32.to_le_bytes().to_vec();
        uv.extend_from_slice(&0.75_f32.to_le_bytes());
        let uv = readback([0, 0], PhysicalSize::new(1, 1), uv);
        assert_eq!(decode_uv(&uv), Some([0.5, 0.75]));
    }
}
