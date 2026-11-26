//! The backend-neutral scene vocabulary on the wgpu render worker.
//!
//! [`NeutralScene`] adapts any [`nsh_render_core::scene::Scene`] to
//! [`WgpuScene`]: it owns the application's scene, asks it for one draw list
//! per frame and records that list through
//! [`nsh_render_scene_wgpu::SceneRenderer`]. The renderer owns the
//! pipelines, the depth buffer, the per-draw uniform slot and the mesh
//! upload cache, and is rebuilt for every device generation.
//!
//! The draw vocabulary describes what to draw, never what happened. A scene
//! that also answers clicks or camera motion implements [`SceneEvents`];
//! this adapter drains that queue after every update and frame and forwards
//! each event through the worker's sink, so an application keeps its
//! business events without the vocabulary knowing about them.

use std::sync::Arc;

use nsh_render_core::{
    RenderError,
    scene::{self, Frame as SceneFrame},
};
use nsh_render_scene_wgpu::SceneRenderer;
use serde_json::Value as JsonValue;

use crate::{WgpuContext, WgpuDeviceDomain, WgpuRuntime, WgpuScene, WgpuTarget};

/// A neutral scene that produces application events while it is driven.
///
/// The draw vocabulary has no event channel: it says what to draw, not that
/// a click selected an object or that the camera moved. A scene implements
/// this trait next to [`nsh_render_core::scene::Scene`] and queues its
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

/// A [`nsh_render_core::scene::Scene`] rendered by the wgpu backend.
///
/// Wrap an application scene and hand it to a runtime:
///
/// ```ignore
/// let runtime = WgpuRuntime::<NeutralScene<MyScene>>::neutral(domain);
/// let handle = runtime.spawn(NeutralScene::new(MyScene::new()), frames, events);
/// ```
pub struct NeutralScene<S> {
    scene: S,
    renderer: Option<SceneRenderer>,
}

impl<S> NeutralScene<S> {
    /// Wraps an application scene.
    pub fn new(scene: S) -> Self {
        Self {
            scene,
            renderer: None,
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
        update: nsh_render_core::SceneUpdate,
    ) -> Result<(), RenderError> {
        self.scene.update(update)?;
        self.drain_events(cx);
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| RenderError::invalid("the neutral scene rendered before setup"))?;
        let view = scene::View::new(target.size, cx.scale_factor());
        let mut frame = SceneFrame::new();
        self.scene.frame(&view, &mut frame)?;
        renderer.render(
            &cx.device,
            &cx.queue,
            &mut *target.encoder,
            target.view,
            target.size,
            &frame,
        );
        self.drain_events(cx);
        Ok(())
    }

    fn teardown(&mut self) {
        self.renderer = None;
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
