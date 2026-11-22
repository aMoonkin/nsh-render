use std::{sync::Arc, time::Instant};

use nsh_render::{ReadbackResult, RenderError, SceneUpdate};
use nsh_render_wgpu::{WgpuContext, WgpuScene, WgpuTarget};
use serde_json::json;

use crate::scene::{self, DccSceneCore, SharedDccResources};

/// The macOS scene: drives the shared DCC core on the render worker, where
/// both viewports share the domain's pipeline and mesh buffers.
pub struct DccScene {
    core: DccSceneCore,
    last_frame: Option<Instant>,
    /// The normalized pick position from `NSH_RENDER_PICK_AT`, requested on
    /// the first recorded frame and then consumed.
    pick_at: Option<(f32, f32)>,
    /// The diagnostic pick's request id, logged on arrival.
    pick_at_request: Option<u64>,
}

impl Default for DccScene {
    fn default() -> Self {
        Self {
            core: DccSceneCore::new(),
            last_frame: None,
            pick_at: pick_at_from_env(),
            pick_at_request: None,
        }
    }
}

/// The `NSH_RENDER_PICK_AT=x,y` diagnostic: a normalized (0..1) position
/// picked once on the first recorded frame, for unattended verification of
/// the picking path. Read here only, never by the framework.
fn pick_at_from_env() -> Option<(f32, f32)> {
    let value = std::env::var_os("NSH_RENDER_PICK_AT")?;
    let text = value.to_str()?;
    let Some((x, y)) = text.split_once(',') else {
        log::warn!("ignoring NSH_RENDER_PICK_AT={text:?}: expected `x,y`");
        return None;
    };
    match (x.trim().parse::<f32>(), y.trim().parse::<f32>()) {
        (Ok(x), Ok(y)) if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) => Some((x, y)),
        _ => {
            log::warn!("ignoring NSH_RENDER_PICK_AT={text:?}: expected two numbers in 0..1");
            None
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
        self.core.set_picking(true);
        cx.emit(
            "deviceReady",
            json!({
                "domainId": cx.domain_id(),
                "backend": format!("{:?}", cx.adapter.backend),
                "adapter": cx.adapter.name,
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
        )?;
        // The click's pick is recorded into this frame, right after the id
        // pass, so the read texel is exactly what this frame contains.
        if let Some(request) = self.core.take_pick(cx.scale_factor(), target.size)
            && let Some(texture) = self.core.id_texture()
        {
            target.readback(texture, request);
        }
        if let Some((nx, ny)) = self.pick_at.take() {
            let origin = [
                (nx * target.size.width.saturating_sub(1) as f32).round() as u32,
                (ny * target.size.height.saturating_sub(1) as f32).round() as u32,
            ];
            let request = self.core.request_pick(origin);
            self.pick_at_request = Some(request.request);
            if let Some(texture) = self.core.id_texture() {
                target.readback(texture, request);
            }
        }
        Ok(())
    }

    fn readback(&mut self, cx: &WgpuContext, result: ReadbackResult) {
        if self.pick_at_request == Some(result.request) {
            let id = result
                .bytes
                .first_chunk::<4>()
                .map_or(0, |bytes| u32::from_le_bytes(*bytes));
            log::info!(
                "NSH_RENDER_PICK_AT picked id {id} at {:?} (request {}, generation {}, serial {})",
                result.origin,
                result.request,
                result.generation,
                result.serial,
            );
            self.pick_at_request = None;
        }
        self.core
            .resolve_pick(&result, cx.generation, &mut |name, data| {
                cx.emit(name, data);
            });
    }

    fn teardown(&mut self) {
        self.core.detach();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use nsh_render::{
        PhysicalSize, PointerButton, PointerInput, PointerPhase, RenderInput, SceneUpdate,
    };
    use nsh_render_wgpu::{
        EventSink, FrameSink, RenderEvent, WgpuDeviceDomain, WgpuHandle, WgpuOptions,
    };
    use serde_json::{Value as JsonValue, json};

    use super::DccScene;

    /// One headless viewport over the demo scene: the same worker a view
    /// drives on screen, on a device domain with no window, so the id pass,
    /// the texel readback and the resulting event are exercised without a
    /// presentation target.
    struct Rig {
        domain: WgpuDeviceDomain,
        events: Arc<Mutex<Vec<(String, JsonValue)>>>,
        handle: WgpuHandle,
    }

    impl Rig {
        fn spawn() -> Self {
            let domain = WgpuDeviceDomain::new(WgpuOptions {
                allow_software_adapter: true,
                ..Default::default()
            });
            let events = Arc::new(Mutex::new(Vec::new()));
            let frame_sink: FrameSink = Arc::new(|_| {});
            let event_sink: EventSink = {
                let events = events.clone();
                Arc::new(move |event| {
                    if let RenderEvent::Business { name, data } = event {
                        events
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .push((name.to_string(), data));
                    }
                })
            };
            let handle = domain.spawn(DccScene::default(), frame_sink, event_sink);
            handle.resize(PhysicalSize::new(320, 240));
            Self {
                domain,
                events,
                handle,
            }
        }

        /// The latest `selectionChanged` ids, if one arrived.
        fn selection(&self) -> Option<JsonValue> {
            self.events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .rev()
                .find(|(name, _)| name == "selectionChanged")
                .map(|(_, data)| data["ids"].clone())
        }

        /// The latest `cameraChange`, if one arrived.
        fn camera(&self) -> Option<JsonValue> {
            self.events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .rev()
                .find(|(name, _)| name == "cameraChange")
                .map(|(_, data)| data.clone())
        }

        /// Sends one input and ticks the worker until `expect` holds for
        /// the events it causes (the update marks the worker dirty, so
        /// the frames follow without `set_continuous`).
        fn until(&self, updates: &[SceneUpdate], expect: impl Fn(&Rig) -> bool, what: &str) {
            for update in updates {
                self.handle.update(update.clone());
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut now = 0.0_f64;
            while Instant::now() < deadline {
                now += 1.0 / 60.0;
                self.domain.tick(now, 1.0 / 60.0);
                thread::sleep(Duration::from_millis(8));
                if expect(self) {
                    return;
                }
            }
            panic!("no {what} within 5 s");
        }

        /// Clicks at a logical position and waits for its
        /// `selectionChanged`.
        fn click(&self, position: [f32; 2]) -> JsonValue {
            let mut down = PointerInput::new(PointerPhase::Down, position);
            down.button = Some(PointerButton::Left);
            down.buttons.insert(PointerButton::Left);
            let mut up = PointerInput::new(PointerPhase::Up, position);
            up.button = Some(PointerButton::Left);
            self.until(
                &[
                    SceneUpdate::Input(RenderInput::Pointer(down)),
                    SceneUpdate::Input(RenderInput::Pointer(up)),
                ],
                |rig| rig.selection().is_some(),
                &format!("selectionChanged for a click at {position:?}"),
            );
            self.selection().unwrap()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.handle.shutdown();
        }
    }

    #[test]
    fn clicking_the_cube_selects_it_through_the_id_pass() {
        let rig = Rig::spawn();
        let ids = rig.click([160.0, 120.0]);
        assert_eq!(
            ids,
            JsonValue::from(vec!["cube"]),
            "the viewport centre is the cube"
        );
    }

    #[test]
    fn clicking_empty_space_clears_the_selection() {
        let rig = Rig::spawn();
        let ids = rig.click([4.0, 4.0]);
        assert_eq!(
            ids,
            JsonValue::from(Vec::<String>::new()),
            "the corner is background"
        );
    }

    #[test]
    fn middle_drag_pans_the_camera() {
        let rig = Rig::spawn();
        let mut down = PointerInput::new(PointerPhase::Down, [160.0, 120.0]);
        down.button = Some(PointerButton::Middle);
        down.buttons.insert(PointerButton::Middle);
        let mut drag = PointerInput::new(PointerPhase::Move, [200.0, 120.0]);
        drag.delta = [40.0, 0.0];
        drag.buttons.insert(PointerButton::Middle);
        rig.until(
            &[
                SceneUpdate::Input(RenderInput::Pointer(down)),
                SceneUpdate::Input(RenderInput::Pointer(drag)),
            ],
            |rig| rig.camera().is_some(),
            "cameraChange for a middle drag",
        );
        let target = rig.camera().unwrap()["target"].clone();
        assert_ne!(
            target,
            json!([0.0, 0.25, 0.0]),
            "a middle drag must move the camera target off its default"
        );
    }
}
