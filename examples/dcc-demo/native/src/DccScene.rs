use std::{sync::Arc, time::Instant};

use nsh_render::{RenderError, SceneUpdate};
use nsh_render_wgpu::{WgpuContext, WgpuScene, WgpuTarget};
use serde_json::json;

use crate::scene::{self, DccSceneCore, SharedDccResources};

/// The macOS scene: drives the shared DCC core on the render worker, where
/// both viewports share the domain's pipeline and mesh buffers.
pub struct DccScene {
    core: DccSceneCore,
    last_frame: Option<Instant>,
}

impl Default for DccScene {
    fn default() -> Self {
        Self {
            core: DccSceneCore::new(),
            last_frame: None,
        }
    }
}

impl WgpuScene for DccScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        let shared: Arc<SharedDccResources> = cx
            .shared_resource("dcc-demo/mesh-pipeline-v1", || {
                scene::shared_resources(&cx.device, cx.target_format())
            })?;
        self.core.attach(&cx.device, shared);
        cx.emit(
            "deviceReady",
            json!({
                "domainId": cx.domain_id(),
                "backend": format!("{:?}", cx.adapter.backend),
                "generation": cx.generation,
            }),
        );
        Ok(())
    }

    fn update(&mut self, cx: &WgpuContext, update: SceneUpdate) -> Result<(), RenderError> {
        self.core
            .apply(&update, &mut |name, data| cx.emit(name, data));
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        let dt = self.last_frame.replace(target.now).map_or(0.0, |previous| {
            target.now.duration_since(previous).as_secs_f32().min(0.1)
        });
        self.core.advance(dt);
        self.core.record(
            &cx.device,
            &cx.queue,
            target.view,
            target.size,
            target.encoder,
        )
    }

    fn teardown(&mut self) {
        self.core.detach();
    }
}
