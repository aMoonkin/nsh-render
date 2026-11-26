use std::{sync::Arc, time::Instant};

use nsh_render_core::{ReadbackResult, RenderError, SceneUpdate};
use nsh_render_wgpu::{WgpuContext, WgpuScene, WgpuTarget};

use crate::scene::{self, Scene, SharedDccResources};

/// The `NSH_RENDER_PICK_AT` diagnostic's environment variable.
const PICK_AT_ENV: &str = "NSH_RENDER_PICK_AT";

/// The native host: drives the shared [`Scene`] on the native wgpu render
/// worker, where both viewports of a domain share its pipeline and mesh
/// buffers. The host owns what depends on the worker's lifecycle — the
/// frame clock, readback requests and the diagnostic probe — while the
/// scene owns the camera, input semantics and rendering.
pub struct NativeHost {
    scene: Scene,
    clock: FrameClock,
    pick_at: PickAtProbe,
}

impl Default for NativeHost {
    fn default() -> Self {
        Self {
            scene: Scene::new(),
            clock: FrameClock::default(),
            pick_at: PickAtProbe::from_env(),
        }
    }
}

/// Frame-to-frame time for scene animation. The first frame is 0; a gap is
/// clamped to 100 ms so a hidden, stalled or recovered viewport cannot jump
/// the turntable.
#[derive(Default)]
struct FrameClock {
    last: Option<Instant>,
}

impl FrameClock {
    fn delta(&mut self, now: Instant) -> f32 {
        self.last.replace(now).map_or(0.0, |previous| {
            now.duration_since(previous).as_secs_f32().min(0.1)
        })
    }
}

/// The `NSH_RENDER_PICK_AT=x,y` diagnostic: a normalized (0..1) position,
/// read once from the environment and picked on the first recorded frame
/// for unattended verification of the picking path. It is a client of the
/// scene's picking protocol: the adapter turns it into a readback request
/// and logs the resulting id; the scene never knows about it.
struct PickAtProbe {
    /// The position waiting for its first frame.
    at: Option<[f32; 2]>,
    /// The request id of the probe's outstanding readback.
    request: Option<u64>,
}

impl PickAtProbe {
    fn from_env() -> Self {
        Self {
            at: pick_at_from_env(),
            request: None,
        }
    }

    /// Requests the probe's pick from `scene` into this frame, if it has
    /// not fired yet.
    fn request(&mut self, scene: &mut Scene, target: &mut WgpuTarget<'_>) {
        let Some([nx, ny]) = self.at.take() else {
            return;
        };
        let origin = [
            (nx * target.size.width.saturating_sub(1) as f32).round() as u32,
            (ny * target.size.height.saturating_sub(1) as f32).round() as u32,
        ];
        let request = scene.request_pick(origin);
        self.request = Some(request.request);
        if let Some(texture) = scene.id_texture() {
            target.readback(texture, request);
        }
    }

    /// Logs the probe's result once it arrives.
    fn resolve(&mut self, result: &ReadbackResult) {
        if self.request != Some(result.request) {
            return;
        }
        self.request = None;
        let id = result
            .bytes
            .first_chunk::<4>()
            .map_or(0, |bytes| u32::from_le_bytes(*bytes));
        log::info!(
            "{PICK_AT_ENV} picked id {id} at {:?} (request {}, generation {}, serial {})",
            result.origin,
            result.request,
            result.generation,
            result.serial,
        );
    }
}

/// The `NSH_RENDER_PICK_AT=x,y` value: two normalized coordinates.
fn pick_at_from_env() -> Option<[f32; 2]> {
    let value = std::env::var_os(PICK_AT_ENV)?;
    let text = value.to_str()?;
    let Some((x, y)) = text.split_once(',') else {
        log::warn!("ignoring {PICK_AT_ENV}={text:?}: expected `x,y`");
        return None;
    };
    match (x.trim().parse::<f32>(), y.trim().parse::<f32>()) {
        (Ok(x), Ok(y)) if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) => Some([x, y]),
        _ => {
            log::warn!("ignoring {PICK_AT_ENV}={text:?}: expected two numbers in 0..1");
            None
        }
    }
}

impl WgpuScene for NativeHost {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        let shared: Arc<SharedDccResources> = cx
            .shared_resource(scene::SHARED_RESOURCE_KEY, || {
                scene::shared_resources(&cx.device, cx.target_format())
            })?;
        self.scene.attach(&cx.device, shared);
        self.scene.set_picking(true);
        // `deviceReady` is the worker's: it fires once per viewport with
        // `{domainId, backend, adapter, generation}` and needs no scene
        // duplicate here.
        Ok(())
    }

    fn update(&mut self, cx: &WgpuContext, update: SceneUpdate) -> Result<(), RenderError> {
        self.scene
            .apply(&update, &mut |name, data| cx.emit(name, data));
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        let dt = self.clock.delta(target.now);
        self.scene.advance(dt);
        self.scene.record(
            &cx.device,
            &cx.queue,
            target.view,
            target.size,
            target.encoder,
        )?;
        // The click's pick is recorded into this frame, right after the id
        // pass, so the read texel is exactly what this frame contains.
        if let Some(request) = self.scene.take_pick(cx.scale_factor(), target.size)
            && let Some(texture) = self.scene.id_texture()
        {
            target.readback(texture, request);
        }
        self.pick_at.request(&mut self.scene, target);
        Ok(())
    }

    fn readback(&mut self, cx: &WgpuContext, result: ReadbackResult) {
        self.pick_at.resolve(&result);
        self.scene
            .resolve_pick(&result, cx.generation, &mut |name, data| {
                cx.emit(name, data);
            });
    }

    fn teardown(&mut self) {
        self.scene.detach();
    }
}

#[cfg(test)]
mod tests;
