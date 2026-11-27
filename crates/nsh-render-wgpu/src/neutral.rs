//! The backend-neutral scene vocabulary on the wgpu render worker.
//!
//! [`NeutralScene`] adapts any [`nsh_render_scene::Scene`] to
//! [`WgpuScene`]: it owns the application's scene, asks it for one draw list
//! per frame and records that list through
//! [`nsh_render_scene_wgpu::SceneRenderer`]. The renderer owns the
//! pipelines, the depth buffer, the per-draw uniform slot, the on-demand id
//! target and the mesh upload cache, and is rebuilt for every device
//! generation.
//!
//! The draw vocabulary describes what to draw, never what happened. A scene
//! that also answers clicks or camera motion implements [`SceneEvents`];
//! this adapter drains that queue after every update and frame and forwards
//! each event through the worker's sink, so an application keeps its
//! business events without the vocabulary knowing about them.
//!
//! # Picking
//!
//! A frame may record picks ([`nsh_render_scene::Frame::pick`]). The
//! renderer draws the id pass only for such a frame, and this adapter reads
//! one texel per pick through the worker's existing texel-readback service
//! ([`WgpuTarget::readback`]). The service is owned by the device
//! generation, so an answer of a superseded generation is never delivered;
//! a result is additionally checked against the current context generation
//! before it is handed to [`nsh_render_scene::Scene::picked`].

use std::sync::Arc;

use nsh_render_core::{PhysicalSize, RenderError};
use nsh_render_runtime::{ReadbackRequest, ReadbackResult};
use nsh_render_scene as scene;
use nsh_render_scene::{DrawId, Frame as SceneFrame, PickResult};
use nsh_render_scene_wgpu::SceneRenderer;
use serde_json::Value as JsonValue;

use crate::{WgpuContext, WgpuDeviceDomain, WgpuRuntime, WgpuScene, WgpuTarget};

/// A neutral scene that produces application events while it is driven.
///
/// The draw vocabulary has no event channel: it says what to draw, not that
/// a click selected an object or that the camera moved. A scene implements
/// this trait next to [`nsh_render_scene::Scene`] and queues its
/// events; [`NeutralScene`] drains the queue after each update and frame
/// and hands every event to the worker's event sink.
///
/// The default implementation produces no events, so a purely drawn scene
/// only needs `impl SceneEvents for MyScene {}`.
pub trait SceneEvents {
    /// Drains the events produced since the previous call, in order.
    fn take_events(&mut self) -> Vec<(Arc<str>, JsonValue)> {
        Vec::new()
    }
}

/// One pick whose 1x1 id readback is in flight: the internal token the
/// readback service echoes, the caller's request id, the logical position
/// the caller asked about, and the generation of the frame that owed it.
struct PendingPick {
    token: u64,
    request_id: u64,
    position: [f32; 2],
    generation: u64,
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
    /// Picks recorded by a frame whose id texel has not come back yet.
    pending_picks: Vec<PendingPick>,
    /// The next internal readback token (the caller's request id may repeat).
    next_pick_token: u64,
}

impl<S> NeutralScene<S> {
    /// Wraps an application scene.
    pub fn new(scene: S) -> Self {
        Self {
            scene,
            renderer: None,
            pending_picks: Vec::new(),
            next_pick_token: 0,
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

impl<S: scene::Scene + SceneEvents + Send> WgpuScene for NeutralScene<S> {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        self.renderer = Some(SceneRenderer::new(&cx.device, cx.target_format()));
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
        let mut frame = SceneFrame::new();
        self.scene.frame(&view, &mut frame)?;

        // Answered on this thread: positions outside the view, and a frame
        // whose id pass the renderer could not produce, owe nothing but
        // `None`.
        let mut immediate = Vec::new();
        // The picks whose 1x1 texel copy is recorded into this frame.
        let mut issued = Vec::new();
        {
            let renderer = self
                .renderer
                .as_mut()
                .ok_or_else(|| RenderError::invalid("the neutral scene rendered before setup"))?;
            renderer.render(
                &cx.device,
                &cx.queue,
                &mut *target.encoder,
                target.view,
                target.size,
                &frame,
            );
            let pickable = frame.picks();
            if !pickable.is_empty() {
                match renderer.id_target() {
                    Some(texture) => {
                        for pick in pickable {
                            let Some(origin) = pick_origin(target.size, view.scale, pick.position)
                            else {
                                immediate.push(PickResult {
                                    request_id: pick.request_id,
                                    position: pick.position,
                                    draw: None,
                                });
                                continue;
                            };
                            let token = self.next_pick_token;
                            self.next_pick_token += 1;
                            target.readback(
                                texture,
                                ReadbackRequest {
                                    request: token,
                                    origin,
                                    size: PhysicalSize::new(1, 1),
                                },
                            );
                            issued.push(PendingPick {
                                token,
                                request_id: pick.request_id,
                                position: pick.position,
                                generation: cx.generation,
                            });
                        }
                    }
                    // No id target means no id pass ran; the answer is
                    // `None`, never a hang.
                    None => immediate.extend(pickable.iter().map(|pick| PickResult {
                        request_id: pick.request_id,
                        position: pick.position,
                        draw: None,
                    })),
                }
            }
        }
        self.pending_picks.extend(issued);
        for result in immediate {
            self.scene.picked(result);
        }
        self.drain_events(cx);
        Ok(())
    }

    fn readback(&mut self, cx: &WgpuContext, result: ReadbackResult) {
        let Some(index) = self
            .pending_picks
            .iter()
            .position(|pending| pending.token == result.request)
        else {
            return;
        };
        let pending = self.pending_picks.remove(index);
        // The service is dropped with its generation, so this is a second
        // guard rather than the rule: a result of a superseded generation
        // is dropped, not delivered.
        if pending.generation != cx.generation || result.generation != cx.generation {
            return;
        }
        let draw = pick_draw(&result);
        self.scene.picked(PickResult {
            request_id: pending.request_id,
            position: pending.position,
            draw,
        });
        self.drain_events(cx);
    }

    fn teardown(&mut self) {
        self.renderer = None;
        // The generation changed: its answers are dropped, not delivered.
        self.pending_picks.clear();
    }
}

impl<S: scene::Scene + SceneEvents + Send> NeutralScene<S> {
    /// Forwards every event the scene produced since the previous call.
    fn drain_events(&mut self, cx: &WgpuContext) {
        for (name, data) in self.scene.take_events() {
            cx.emit(name, data);
        }
    }
}

impl<S: scene::Scene + SceneEvents + Send> WgpuRuntime<NeutralScene<S>> {
    /// A wgpu runtime whose scene is the backend-neutral vocabulary.
    pub fn neutral(domain: WgpuDeviceDomain) -> Self {
        Self::new(domain)
    }
}

/// The texel a logical position asks about, or `None` when it falls outside
/// the view. The scale factor is the one the view reported, so the same
/// conversion covers the id target, which shares the target's extent.
fn pick_origin(size: PhysicalSize, scale: f32, position: [f32; 2]) -> Option<[u32; 2]> {
    if size.is_empty() {
        return None;
    }
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let x = (position[0] * scale).floor();
    let y = (position[1] * scale).floor();
    if !(x >= 0.0 && y >= 0.0 && x < size.width as f32 && y < size.height as f32) {
        return None;
    }
    Some([x as u32, y as u32])
}

/// The draw id encoded in a 1x1 R32Uint readback: 0 is "nothing here", and
/// a draw id of 0 is stored as 1.
fn pick_draw(result: &ReadbackResult) -> Option<DrawId> {
    if result.size != PhysicalSize::new(1, 1) || result.bytes.len() < 4 {
        return None;
    }
    let raw = u32::from_le_bytes([
        result.bytes[0],
        result.bytes[1],
        result.bytes[2],
        result.bytes[3],
    ]);
    match raw {
        0 => None,
        id => Some(DrawId(id - 1)),
    }
}
