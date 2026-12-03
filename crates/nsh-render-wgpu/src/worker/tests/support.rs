//! Shared test support.

// The helpers below serve several test modules, and some are only used by
// the stress tests that a given platform configuration compiles in.
#![allow(dead_code)]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_render_core::{
    EventSink, FrameOutlet, FrameSink, PhysicalSize, RenderError, RenderEvent, RenderStats,
    RenderUpdate,
};
use nsh_render_runtime::{ReadbackRequest, ReadbackResult};
use serde_json::Value as JsonValue;

use crate::{
    ResourceKey, WgpuContext, WgpuDeviceDomain, WgpuHandle, WgpuOptions, WgpuScene, WgpuTarget,
};

/// Waits for `condition`, panicking with `what` after five seconds.
pub(super) fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(condition(), "timed out waiting for {what}");
}

/// [`wait_for`] with an explicit deadline, for the storm tests whose
/// recovery loops may legitimately take longer than five seconds on a
/// loaded machine.
pub(super) fn wait_for_at_most(what: &str, limit: Duration, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(condition(), "timed out waiting for {what}");
}

/// The shader every viewport shares through the domain's revisioned cache.
const SHARED_SHADER: &str = r#"
@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corners = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    return vec4<f32>(corners[index], 0.0, 1.0);
}

@fragment
fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(0.2, 0.4, 0.6, 1.0);
}
"#;

/// The shared entry's declared byte size, so a test can tell one shared
/// entry (one viewport's worth) from four duplicated ones.
pub(super) const SHARED_BYTES: u64 = 4096;

/// Everything one test viewport's scene records. Each viewport owns its own
/// state, so the multi-viewport tests can prove the controls stay
/// independent.
#[derive(Default)]
pub(super) struct SceneState {
    pub(super) updates: AtomicUsize,
    pub(super) setups: AtomicUsize,
    pub(super) teardowns: AtomicUsize,
    pub(super) resets: AtomicUsize,
    pub(super) renders: AtomicUsize,
    pub(super) readbacks: AtomicUsize,
    pub(super) dropped: AtomicBool,
    pub(super) last_readback_generation: AtomicU64,
    pub(super) cache_entries: AtomicUsize,
    pub(super) cache_bytes: AtomicU64,
}

/// The creations of the one domain-wide resource every viewport asks for.
/// A correct cache creates it once per device generation, however many
/// viewports contend for it.
#[derive(Default)]
pub(super) struct SharedCacheCounter {
    pub(super) creations: AtomicUsize,
}

impl SharedCacheCounter {
    pub(super) fn creations(&self) -> usize {
        self.creations.load(Ordering::SeqCst)
    }
}

/// The scene every stress test spawns.
///
/// `setup` asks the domain's revisioned cache for one shared shader (the
/// creation counter proves sharing), then creates the small texture a
/// per-frame readback copies from. `render` clears the target and records
/// one 1×1 readback, the same texel-copy path a pick uses, so resizing and
/// device loss run against a frame that actually owes one. `reset`,
/// `teardown` and `Drop` are counted for the lifecycle assertions.
pub(super) struct RigScene {
    state: Arc<SceneState>,
    shared: Arc<SharedCacheCounter>,
    shared_key: ResourceKey,
    readback_texture: Option<wgpu::Texture>,
    next_request: u64,
}

impl RigScene {
    fn new(state: Arc<SceneState>, shared: Arc<SharedCacheCounter>) -> Self {
        Self {
            state,
            shared,
            shared_key: ResourceKey::new("worker-test-shared-shader", 0),
            readback_texture: None,
            next_request: 1,
        }
    }
}

impl WgpuScene for RigScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        self.state.setups.fetch_add(1, Ordering::SeqCst);
        let shared = self.shared.clone();
        // One shader per device generation, built by whichever viewport
        // wins the claim; the others wait for it and share the Arc.
        let _shader =
            cx.shared_resource_revisioned(self.shared_key.clone(), SHARED_BYTES, || {
                shared.creations.fetch_add(1, Ordering::SeqCst);
                cx.create_shader_checked("worker test shared shader", SHARED_SHADER)
            })?;
        self.readback_texture = Some(cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("worker test readback"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        }));
        Ok(())
    }

    fn update(&mut self, _cx: &WgpuContext, _update: RenderUpdate) -> Result<(), RenderError> {
        self.state.updates.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        self.state.renders.fetch_add(1, Ordering::SeqCst);
        // The shared cache's live occupancy, sampled on the render thread
        // after every generation's setup: a test reads it to prove the
        // cache stays bounded and only ever holds this generation's entry.
        let cache = cx.cache_stats();
        self.state
            .cache_entries
            .store(cache.entries, Ordering::SeqCst);
        self.state.cache_bytes.store(cache.bytes, Ordering::SeqCst);
        {
            let _pass = target
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("worker test pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target.view,
                        resolve_target: target.resolve_target,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.05,
                                g: 0.06,
                                b: 0.08,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
        }
        if let Some(texture) = &self.readback_texture {
            let request = self.next_request;
            self.next_request += 1;
            target.readback(
                texture,
                ReadbackRequest {
                    request,
                    origin: [0, 0],
                    size: PhysicalSize::new(1, 1),
                },
            );
        }
        Ok(())
    }

    fn readback(&mut self, _cx: &WgpuContext, result: ReadbackResult) {
        self.state.readbacks.fetch_add(1, Ordering::SeqCst);
        self.state
            .last_readback_generation
            .store(result.generation, Ordering::SeqCst);
    }

    fn reset(&mut self, _cx: &WgpuContext) {
        self.state.resets.fetch_add(1, Ordering::SeqCst);
    }

    fn teardown(&mut self) {
        self.state.teardowns.fetch_add(1, Ordering::SeqCst);
        self.readback_texture = None;
    }
}

impl Drop for RigScene {
    fn drop(&mut self) {
        self.state.dropped.store(true, Ordering::SeqCst);
    }
}

/// Everything a test viewport emitted, split by kind.
#[derive(Default)]
pub(super) struct Observed {
    pub(super) frames: Mutex<Vec<(u64, u64)>>,
    pub(super) stats: Mutex<Vec<RenderStats>>,
    pub(super) errors: Mutex<Vec<RenderError>>,
    pub(super) business: Mutex<Vec<(String, JsonValue)>>,
}

impl Observed {
    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// One spawned viewport and everything its test observes.
pub(super) struct Rig {
    pub(super) domain: WgpuDeviceDomain,
    pub(super) handle: WgpuHandle,
    pub(super) observed: Arc<Observed>,
    pub(super) state: Arc<SceneState>,
    pub(super) shared: Arc<SharedCacheCounter>,
}

impl Rig {
    pub(super) fn frames(&self) -> Vec<(u64, u64)> {
        Observed::lock(&self.observed.frames).clone()
    }

    pub(super) fn frame_count(&self) -> usize {
        Observed::lock(&self.observed.frames).len()
    }

    /// Whether a frame of `generation` or a newer one has been delivered.
    pub(super) fn has_frame_at_least(&self, generation: u64) -> bool {
        Observed::lock(&self.observed.frames)
            .iter()
            .any(|&(_, delivered)| delivered >= generation)
    }

    /// The latest stats snapshot, if the worker emitted one.
    pub(super) fn stats(&self) -> Option<RenderStats> {
        Observed::lock(&self.observed.stats).last().copied()
    }

    pub(super) fn errors(&self) -> Vec<RenderError> {
        Observed::lock(&self.observed.errors).clone()
    }

    pub(super) fn business(&self) -> Vec<(String, JsonValue)> {
        Observed::lock(&self.observed.business).clone()
    }

    pub(super) fn recovered(&self) -> Vec<JsonValue> {
        self.business()
            .into_iter()
            .filter(|(name, _)| name == "deviceRecovered")
            .map(|(_, data)| data)
            .collect()
    }

    pub(super) fn has_error(&self, code: &str) -> bool {
        self.errors().iter().any(|error| error.code == code)
    }

    /// The worker's completed loop turns: a test waits on it to know a
    /// queued message was taken before sending the next one.
    pub(super) fn progress(&self) -> u64 {
        self.handle.progress()
    }

    pub(super) fn wait_frames(&self, count: usize) {
        wait_for(&format!("{count} frames"), || self.frame_count() >= count);
    }

    pub(super) fn wait_generation(&self, generation: u64) {
        wait_for(&format!("a frame of generation {generation}"), || {
            self.has_frame_at_least(generation)
        });
    }

    pub(super) fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || {
            self.state.dropped.load(Ordering::SeqCst)
        });
    }
}

/// Spawns one viewport on an existing domain.
pub(super) fn spawn_on(domain: &WgpuDeviceDomain, shared: Arc<SharedCacheCounter>) -> Rig {
    let observed = Arc::new(Observed::default());
    let state = Arc::new(SceneState::default());
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |frame| {
            Observed::lock(&observed.frames).push((frame.serial(), frame.generation()));
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| match event {
            RenderEvent::Error(error) => Observed::lock(&observed.errors).push(error),
            RenderEvent::Business { name, data } => {
                Observed::lock(&observed.business).push((name.to_string(), data));
            }
            RenderEvent::Stats(stats) => Observed::lock(&observed.stats).push(stats),
            _ => {}
        })
    };
    let scene = RigScene::new(state.clone(), shared.clone());
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    Rig {
        domain: domain.clone(),
        handle,
        observed,
        state,
        shared,
    }
}

/// A domain configured the way every stress test wants it: a software
/// adapter is acceptable, and the caller supplies the rest.
pub(super) fn software_domain(options: WgpuOptions) -> WgpuDeviceDomain {
    WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        ..options
    })
}

/// Spawns one viewport on its own domain.
pub(super) fn spawn(options: WgpuOptions) -> Rig {
    let domain = software_domain(options);
    let shared = Arc::new(SharedCacheCounter::default());
    spawn_on(&domain, shared)
}
