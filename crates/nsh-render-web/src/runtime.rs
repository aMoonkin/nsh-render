//! The built-in renderer as a runtime: the backend-neutral scene vocabulary
//! drawn by wgpu on WebGPU, driven through the hosting contract exactly as
//! macOS and Windows drive theirs.
//!
//! There are no threads on WebAssembly: one [`WebSceneRuntime`] owns its
//! WebGPU device (its domain), spawns one worker state per view and fans
//! the driven clock's ticks out to it, and the browser's `mapAsync` promise
//! hands each finished frame's readback back to the worker. Everything runs
//! on the browser's main thread, between the presenter's `tick` calls and
//! the map callbacks. The renderer, the readback and the staging buffers
//! are the ones the old self-driving host used; only the driving moved.
//!
//! `device.lost` is unhandled, as it was in the old host: the domain keeps
//! a device generation and the worker keys its renderer to it, so recovery
//! lands as an addition (the `web device-loss recovery` follow-up), not a
//! rewrite.

use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};

use nsh_render_core::{
    DEFAULT_UPDATE_CAPACITY, EventSink, Frame, FrameOutlet, PhysicalSize, RenderError, RenderEvent,
    RenderFrame, RenderStats, RenderUpdate, SourceCapabilities, UpdateQueue, protocol::codes,
};
use nsh_render_runtime::{Runtime, ViewHandle};
use nsh_render_scene::{Frame as DrawFrame, PickResult, Scene, View};
use nsh_render_scene_wgpu::SceneRenderer;

use crate::options::WebOptions;

/// The offscreen target's format: RGBA8 bytes, exactly what `RenderFrame`
/// and the PNG encoder carry. Browsers display the PNG as sRGB, as the
/// macOS path's sRGB-tagged presentation shows its frames.
pub const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The bound on one view's pending updates, the same default the other
/// backends' workers use.
const UPDATE_CAPACITY: usize = DEFAULT_UPDATE_CAPACITY;

/// The content a web scene runtime renders: a neutral scene plus the
/// frame-to-frame delta hook WebAssembly has no clock for.
///
/// `std::time::Instant` does not exist on wasm32, so the worker passes the
/// driven clock's delta to [`Self::advance`] before asking the scene for a
/// frame; scenes on the native targets measure the delta inside
/// `Scene::frame` instead.
pub trait WebScene: Scene {
    /// Advances the scene's own animation by `dt` seconds. The default
    /// advances nothing, for a scene without animation of its own.
    fn advance(&mut self, dt: f32) {
        let _ = dt;
    }
}

/// A scene render runtime on WebGPU: one worker state per view, drawing the
/// backend-neutral scene into an offscreen RGBA8 target and reading it back.
///
/// The runtime is `Send + Sync` and clones share their domain identity and
/// their view list, so several views can be spawned from one runtime. It is
/// created asynchronously, because requesting a WebGPU device is a browser
/// promise ([`WebSceneRuntime::request`]).
pub struct WebSceneRuntime<S> {
    inner: Arc<WebDomain<S>>,
}

impl<S> Clone for WebSceneRuntime<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

// SAFETY: WebAssembly here is single-threaded: the browser runs every
// access on its one thread, so the wgpu handles the WebGPU backend marks
// `!Send` never cross a thread boundary. The contract's `Send + Sync`
// bounds guard cross-thread movement, which cannot occur on this target;
// the macOS host marks its main-thread presenter the same way.
unsafe impl<S> Send for WebSceneRuntime<S> {}
// SAFETY: as above.
unsafe impl<S> Sync for WebSceneRuntime<S> {}

impl<S> WebSceneRuntime<S> {
    /// Requests the browser's WebGPU adapter and device with the default
    /// [`WebOptions`]. Resolves with an `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`
    /// error where WebGPU is missing or only a software adapter answers.
    pub async fn request() -> Result<Self, RenderError> {
        Self::request_with(WebOptions::default()).await
    }

    /// Requests the browser's WebGPU adapter and device with `options`,
    /// which set the frame-pool depth every spawned view builds. Same
    /// availability errors as [`Self::request`].
    pub async fn request_with(options: WebOptions) -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::BROWSER_WEBGPU,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            })
            .await
            .map_err(|error| RenderError::unavailable(format!("no WebGPU adapter: {error}")))?;
        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            return Err(RenderError::unavailable(
                "only a software WebGPU adapter is available",
            ));
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("nsh-render web device"),
                ..Default::default()
            })
            .await
            .map_err(|error| {
                RenderError::unavailable(format!("cannot create a WebGPU device: {error}"))
            })?;
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            inner: Arc::new(WebDomain {
                id,
                device,
                queue,
                adapter: info,
                options,
                generation: AtomicU64::new(1),
                views: Mutex::new(Vec::new()),
                rate_listeners: Mutex::new(Vec::new()),
            }),
        })
    }

    /// The adapter's backend (`wgpu::Backend::BrowserWebGpu`).
    pub fn backend(&self) -> wgpu::Backend {
        self.inner.adapter.backend
    }

    /// The adapter's name, for diagnostics.
    pub fn adapter_name(&self) -> &str {
        &self.inner.adapter.name
    }

    /// What this runtime can deliver for a view on the web: CPU readback
    /// frames, the portable declaration.
    pub fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::readback()
    }
}

type FrameRateListener = Arc<dyn Fn() + Send + Sync>;

/// One runtime's device domain: the device every spawned view shares, its
/// generation, and the view list the clock fans out to.
struct WebDomain<S> {
    id: u64,
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter: wgpu::AdapterInfo,
    /// The construction options every spawned worker builds its frame pool
    /// from.
    options: WebOptions,
    /// The device generation (1 at creation; a rebuild bumps it, once the
    /// device-loss recovery lands).
    generation: AtomicU64,
    /// The views spawned from this runtime, weakly held: a dropped view is
    /// not kept alive by the domain's clock.
    views: Mutex<Vec<Weak<WebView<S>>>>,
    rate_listeners: Mutex<Vec<(u64, FrameRateListener)>>,
}

impl<S> WebDomain<S> {
    fn notify_rate_changed(&self) {
        let listeners = self
            .rate_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (_, listener) in listeners.iter() {
            listener();
        }
    }

    /// The highest frame-rate cap among the visible views (`None`: one is
    /// uncapped or none is visible).
    fn max_frame_rate(&self) -> Option<u32> {
        let views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let mut max = None;
        for view in views.iter().filter_map(Weak::upgrade) {
            let rate = view.shared.control.frame_rate()?;
            max = Some(max.map_or(rate, |current: u32| current.max(rate)));
        }
        max
    }

    /// Notifies the listeners when the aggregate cap moved away from
    /// `before`.
    fn rate_changed(&self, before: Option<u32>) {
        if self.max_frame_rate() != before {
            self.notify_rate_changed();
        }
    }

    /// Registers a spawned view in the domain's list, dropping dead entries.
    fn register(&self, view: &Arc<WebView<S>>) {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.retain(|view| view.strong_count() > 0);
        views.push(Arc::downgrade(view));
    }
}

/// The viewport state shared by the handle, the worker and the domain's
/// rate aggregate. Visibility, continuous mode, the frame-rate cap, the
/// size and the scale are state, not messages: the handle writes them and
/// the worker reads the same values.
struct ViewControl {
    visible: AtomicBool,
    continuous: AtomicBool,
    /// Frames per second; 0 is `None` (uncapped).
    frame_rate: AtomicU32,
    size: Mutex<PhysicalSize>,
    /// The logical-to-physical scale, as `f32` bits.
    scale_factor: AtomicU32,
}

impl ViewControl {
    fn new() -> Self {
        Self {
            visible: AtomicBool::new(true),
            continuous: AtomicBool::new(false),
            frame_rate: AtomicU32::new(0),
            size: Mutex::new(PhysicalSize::new(1, 1)),
            scale_factor: AtomicU32::new(1.0_f32.to_bits()),
        }
    }

    fn visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    fn continuous(&self) -> bool {
        self.continuous.load(Ordering::Acquire)
    }

    fn set_continuous(&self, continuous: bool) {
        self.continuous.store(continuous, Ordering::Release);
    }

    fn frame_rate(&self) -> Option<u32> {
        match self.frame_rate.load(Ordering::Acquire) {
            0 => None,
            rate => Some(rate),
        }
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        self.frame_rate.store(rate.unwrap_or(0), Ordering::Release);
    }

    fn size(&self) -> PhysicalSize {
        *self.size.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_size(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    fn scale_factor(&self) -> f32 {
        f32::from_bits(self.scale_factor.load(Ordering::Relaxed))
    }

    fn set_scale_factor(&self, scale_factor: f32) {
        self.scale_factor
            .store(scale_factor.to_bits(), Ordering::Relaxed);
    }
}

/// The per-view state without the scene: everything the handle and the
/// callbacks share. The worker state, which owns the scene, sits behind the
/// mutex beside it (`WebView`).
struct WebViewShared {
    control: ViewControl,
    /// The shutdown flag: the truth, as on the CPU backend.
    shutdown: AtomicBool,
    /// Whether a frame is owed (starts owed: the first tick renders).
    dirty: AtomicBool,
    updates: Mutex<UpdateQueue>,
    /// Updates folded by the queue since the view attached.
    coalesced: AtomicU64,
    /// Whether the current queue-full episode already reported its error.
    overloaded: AtomicBool,
    events: EventSink,
}

/// One spawned view: the shared state and the worker state beside it.
struct WebView<S> {
    shared: WebViewShared,
    worker: Mutex<WorkerState<S>>,
}

impl<S: WebScene> WebView<S> {
    /// One tick of the domain's clock: the shutdown flag gates the work;
    /// the presenter already withheld the tick from an invisible view.
    fn tick(self: &Arc<Self>, now: f64, interval: f64) {
        if self.shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        worker.tick(&self.shared, Arc::downgrade(self), now, interval);
    }
}

// SAFETY: WebAssembly here is single-threaded: the browser runs every
// access on its one thread, so the wgpu handles the WebGPU backend marks
// `!Send` never cross a thread boundary. The contract's `Send + Sync`
// bounds guard cross-thread movement, which cannot occur on this target;
// the macOS host marks its main-thread presenter the same way.
unsafe impl<S> Send for WebView<S> {}
// SAFETY: as above.
unsafe impl<S> Sync for WebView<S> {}

/// The current time in milliseconds, for the diagnostic windows (the
/// browser's `performance.now`).
fn now_ms() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |performance| performance.now())
}

/// One timing phase's samples within a diagnostic window.
#[derive(Default)]
struct Phase {
    total: f64,
    max: f64,
    count: u64,
}

impl Phase {
    fn record(&mut self, ms: f64) {
        self.total += ms;
        self.max = self.max.max(ms);
        self.count += 1;
    }

    /// The average and the worst case, in milliseconds.
    fn read(&self) -> (f64, f64) {
        let average = if self.count == 0 {
            0.0
        } else {
            self.total / self.count as f64
        };
        (average, self.max)
    }
}

/// The per-second diagnostic window behind the `*_ms` and `effective_rate`
/// statistics: samples accumulate until a window roll at a second's worth
/// of renders, so a snapshot emitted mid-window carries the previous full
/// second's numbers — the same rule the wgpu backend's pacing window
/// implements.
#[derive(Default)]
struct DiagnosticWindow {
    /// When the window opened, in `performance.now` milliseconds.
    opened_at: f64,
    renders: u64,
    update: Phase,
    encode: Phase,
    present: Phase,
    cycle: Phase,
}

impl DiagnosticWindow {
    fn open(now: f64) -> Self {
        Self {
            opened_at: now,
            ..Self::default()
        }
    }
}

/// One staging buffer: a padded readback target one frame's copy is written
/// into, mapped and copied out on the browser's `mapAsync` promise.
struct Slot {
    buffer: wgpu::Buffer,
    padded_bytes_per_row: u32,
    in_flight: bool,
}

/// The worker's state: the scene, the GPU resources and the counters. It
/// runs only from the domain's tick fan-out and the map callbacks, both on
/// the browser's main thread, so it needs no channel of its own.
struct WorkerState<S> {
    scene: S,
    outlet: FrameOutlet,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// The construction options: the frame-pool depth this worker builds
    /// and reports.
    options: WebOptions,
    /// The generation this worker renders with; the renderer is rebuilt
    /// when it moves (a device rebuild bumps the domain's generation).
    generation: u64,
    renderer: Option<SceneRenderer>,
    renderer_generation: u64,
    target: Option<(wgpu::Texture, wgpu::TextureView, PhysicalSize)>,
    slots: Vec<Slot>,
    /// Incremented when the slots are recreated: a stale map callback
    /// recognises its slot is gone and only presents its frame.
    slots_generation: u64,
    last_render_now: Option<f64>,
    /// The per-view counter each frame's pick ids are seeded from.
    next_pick_id: u64,
    stats: RenderStats,
    window: DiagnosticWindow,
}

impl<S: WebScene> WorkerState<S> {
    fn new(
        scene: S,
        outlet: FrameOutlet,
        device: wgpu::Device,
        queue: wgpu::Queue,
        generation: u64,
        options: WebOptions,
    ) -> Self {
        Self {
            scene,
            outlet,
            device,
            queue,
            options,
            generation,
            renderer: None,
            renderer_generation: 0,
            target: None,
            slots: Vec::new(),
            slots_generation: 0,
            last_render_now: None,
            next_pick_id: 0,
            stats: RenderStats {
                present_mode: nsh_render_core::PresentMode::Readback,
                generation,
                pool_slots: options.stats_slots(),
                ..RenderStats::default()
            },
            window: DiagnosticWindow::default(),
        }
    }

    /// Renders one frame for the tick at `now`, if the viewport is drawable,
    /// dirty or continuous, not held back by its frame-rate cap and has a
    /// staging slot free.
    fn tick(
        &mut self,
        shared: &WebViewShared,
        view_weak: Weak<WebView<S>>,
        now: f64,
        interval: f64,
    ) {
        self.stats.ticks += 1;
        self.stats.tick_timestamp = now;
        self.stats.tick_interval = interval;
        let update_start = now_ms();
        let mut drained_any = false;
        {
            let mut queue = shared.updates.lock().unwrap_or_else(|e| e.into_inner());
            for update in queue.drain() {
                drained_any = true;
                if let Err(error) = self.scene.update(update) {
                    (shared.events)(RenderEvent::Error(error));
                }
            }
        }
        if drained_any {
            self.window.update.record(now_ms() - update_start);
            self.drain_events(shared);
        }
        let drawable = shared.control.visible() && !shared.control.size().is_empty();
        if !drawable {
            self.stats.skipped_invisible += 1;
            if shared.dirty.load(Ordering::Acquire) {
                // A hidden or zero-sized view receives no pixels, but an
                // update may have asked the scene for a pick: ask it for one
                // frame so the pick is answered `None`, as the CPU worker
                // does, instead of waiting for a view that may never draw.
                self.service_picks(shared);
            }
            return;
        }
        if !(shared.dirty.load(Ordering::Acquire) || shared.control.continuous()) {
            return;
        }
        if let Some(rate) = shared.control.frame_rate() {
            let period = 1.0 / f64::from(rate);
            if self
                .last_render_now
                .is_some_and(|last| now + 1.0e-6 < last + period)
            {
                self.stats.skipped_capped += 1;
                return;
            }
        }
        if self.slots.iter().filter(|slot| slot.in_flight).count() >= self.options.slots() {
            // Every slot is mapped: the frame is owed and retried on the
            // next tick, so a slow display side defers frames instead of
            // dropping them.
            self.stats.skipped_busy += 1;
            return;
        }
        // Clear the flag before reading the size: a resize that lands after
        // this point sets it again and gets its own frame, while one that
        // landed before is covered by the size read below.
        shared.dirty.store(false, Ordering::Release);
        let size = shared.control.size();
        let scale = shared.control.scale_factor();
        // `Instant` does not exist on wasm32: the driven clock's delta
        // advances the scene's animation (capped like the old host's rAF
        // delta was).
        let dt = self
            .last_render_now
            .map_or(0.0, |last| ((now - last) as f32).min(0.1));
        self.scene.advance(dt);
        let view = View::new(size, scale);
        let mut frame = DrawFrame::new();
        // The frame assigns the pick ids, from this view's own counter.
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            (shared.events)(RenderEvent::Error(error));
            shared.dirty.store(true, Ordering::Release);
            return;
        }
        self.next_pick_id += frame.picks().len() as u64;
        self.drain_events(shared);
        // The web path renders no id pass: a pick is answered `None`, as a
        // backend that cannot build the id buffer reports.
        for pick in frame.picks() {
            self.scene.picked(PickResult {
                id: pick.id,
                position: pick.position,
                draw: None,
            });
        }
        self.drain_events(shared);
        self.ensure_target(size);
        if self.renderer_generation != self.generation || self.renderer.is_none() {
            self.renderer = Some(SceneRenderer::new(&self.device, TARGET_FORMAT));
            self.renderer_generation = self.generation;
        }
        let Some(slot_index) = self.slots.iter().position(|slot| !slot.in_flight) else {
            // The busy check above guarantees a free slot; a racing callback
            // cannot change that mid-tick (same thread).
            self.stats.skipped_busy += 1;
            return;
        };
        let encode_start = now_ms();
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nsh-render web frame"),
            });
        let renderer = self.renderer.as_mut().expect("created above");
        let (_, target_view, _) = self.target.as_ref().expect("created above");
        renderer.render(
            &self.device,
            &self.queue,
            &mut encoder,
            target_view,
            size,
            &frame,
        );
        let slot = &mut self.slots[slot_index];
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target.as_ref().expect("created above").0,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &slot.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(slot.padded_bytes_per_row),
                    rows_per_image: Some(size.height),
                },
            },
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([encoder.finish()]);
        let submitted_ms = now_ms();
        self.window.encode.record(submitted_ms - encode_start);
        self.stats.submitted += 1;
        self.stats.rendered += 1;
        self.window.renders += 1;
        self.stats.target = size;
        self.stats.target_bytes = u64::from(size.width) * u64::from(size.height) * 4;
        self.stats.readback_bytes = u64::from(slot.padded_bytes_per_row) * u64::from(size.height);
        self.last_render_now = Some(now);
        slot.in_flight = true;
        let buffer = slot.buffer.clone();
        let padded_bytes_per_row = slot.padded_bytes_per_row;
        let slots_generation = self.slots_generation;
        self.outlet.set_generation(self.generation);
        let mapped = buffer.clone();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let Some(view) = view_weak.upgrade() else {
                    return;
                };
                let mut worker = view.worker.lock().unwrap_or_else(|e| e.into_inner());
                worker.complete_readback(
                    &view.shared,
                    mapped,
                    slot_index,
                    slots_generation,
                    size,
                    padded_bytes_per_row,
                    submitted_ms,
                    result,
                );
            });
    }

    /// Asks the scene for one frame a non-drawable view cannot render and
    /// answers every pick it records with `None`. No pixels are delivered.
    fn service_picks(&mut self, shared: &WebViewShared) {
        shared.dirty.store(false, Ordering::Release);
        let size = shared.control.size();
        let view = View::new(size, shared.control.scale_factor());
        let mut frame = DrawFrame::new();
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            (shared.events)(RenderEvent::Error(error));
            shared.dirty.store(true, Ordering::Release);
            return;
        }
        self.next_pick_id += frame.picks().len() as u64;
        for pick in frame.picks() {
            self.scene.picked(PickResult {
                id: pick.id,
                position: pick.position,
                draw: None,
            });
        }
        self.drain_events(shared);
    }

    /// The browser's `mapAsync` promise resolved: copy the padded mapping
    /// into tight pixels, present the frame and emit the statistics. The
    /// frame keeps its slot's padded layout and size even when a resize
    /// since superseded them; the presenter's gate drops it when a newer
    /// frame already arrived.
    fn complete_readback(
        &mut self,
        shared: &WebViewShared,
        buffer: wgpu::Buffer,
        slot_index: usize,
        slots_generation: u64,
        size: PhysicalSize,
        padded_bytes_per_row: u32,
        submitted_ms: f64,
        result: Result<(), wgpu::BufferAsyncError>,
    ) {
        // Free the slot when it is still the current one; a slot recreated
        // by a resize belongs to a newer frame.
        if slots_generation == self.slots_generation
            && let Some(slot) = self.slots.get_mut(slot_index)
        {
            slot.in_flight = false;
        }
        let completed_ms = now_ms();
        self.window.cycle.record(completed_ms - submitted_ms);
        if let Err(error) = result {
            buffer.unmap();
            (shared.events)(RenderEvent::Error(RenderError::new(
                codes::DEVICE_LOST,
                format!("frame readback failed: {error}"),
            )));
            return;
        }
        let tight = (size.width * 4) as usize;
        let mut pixels = vec![0_u8; tight * size.height as usize];
        {
            let mapped = buffer.slice(..).get_mapped_range();
            for (row, target) in pixels.chunks_exact_mut(tight).enumerate() {
                let start = row * padded_bytes_per_row as usize;
                target.copy_from_slice(&mapped[start..start + tight]);
            }
        }
        buffer.unmap();
        // The present runs synchronously here: the presenter's sink encodes
        // the PNG and posts its bytes to the surface, so `present_ms`
        // includes that encode, as the statistics' documentation says.
        let present_start = now_ms();
        self.outlet
            .present(Frame::Readback(RenderFrame::new(pixels, size)));
        self.window.present.record(now_ms() - present_start);
        self.stats.displayed += 1;
        self.stats.pool_in_flight = self.slots.iter().filter(|slot| slot.in_flight).count() as u32;
        self.emit_stats(shared);
    }

    /// Emits one statistics snapshot: counters as they stand, with the
    /// per-second diagnostic window rolled when a second elapsed since it
    /// opened.
    fn emit_stats(&mut self, shared: &WebViewShared) {
        let now = now_ms();
        if now - self.window.opened_at >= 1000.0 {
            let elapsed = (now - self.window.opened_at).max(1.0);
            self.stats.effective_rate = (self.window.renders as f64 * 1000.0 / elapsed) as f32;
            (self.stats.update_ms, self.stats.update_ms_max) = self.window.update.read();
            (self.stats.encode_ms, self.stats.encode_ms_max) = self.window.encode.read();
            (self.stats.present_ms, self.stats.present_ms_max) = self.window.present.read();
            (self.stats.slot_cycle_ms, self.stats.slot_cycle_ms_max) = self.window.cycle.read();
            self.window = DiagnosticWindow::open(now);
        }
        self.stats.coalesced = shared.coalesced.load(Ordering::Acquire);
        (shared.events)(RenderEvent::Stats(self.stats));
    }

    /// Drains the scene's queued business events into the event sink, as
    /// the backends do after every update and frame.
    fn drain_events(&mut self, shared: &WebViewShared) {
        for (name, data) in self.scene.take_events() {
            (shared.events)(RenderEvent::Business { name, data });
        }
    }

    /// Recreates the color target and the staging slots when the size
    /// changed.
    fn ensure_target(&mut self, size: PhysicalSize) {
        if self.target.as_ref().is_some_and(|(_, _, old)| *old == size) {
            return;
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nsh-render web target"),
            size: wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: TARGET_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let padded_bytes_per_row =
            (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        self.slots = self.options.build_slots(|| Slot {
            buffer: self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nsh-render web readback"),
                size: u64::from(padded_bytes_per_row) * u64::from(size.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            padded_bytes_per_row,
            in_flight: false,
        });
        self.slots_generation += 1;
        self.target = Some((texture, view, size));
    }
}

impl<S: WebScene + Send> Runtime for WebSceneRuntime<S> {
    type Content = S;
    type Handle = WebHandle<S>;

    fn spawn(&self, scene: S, outlet: FrameOutlet, events: EventSink) -> WebHandle<S> {
        let generation = self.inner.generation.load(Ordering::Acquire);
        let view = Arc::new(WebView {
            shared: WebViewShared {
                control: ViewControl::new(),
                shutdown: AtomicBool::new(false),
                dirty: AtomicBool::new(true),
                updates: Mutex::new(UpdateQueue::new(UPDATE_CAPACITY)),
                coalesced: AtomicU64::new(0),
                overloaded: AtomicBool::new(false),
                events: events.clone(),
            },
            worker: Mutex::new(WorkerState::new(
                scene,
                outlet,
                self.inner.device.clone(),
                self.inner.queue.clone(),
                generation,
                self.inner.options,
            )),
        });
        self.inner.register(&view);
        WebHandle {
            view,
            domain: self.inner.clone(),
        }
    }

    fn id(&self) -> u64 {
        self.inner.id
    }

    fn tick(&self, now: f64, interval: f64) {
        let views = self.inner.views.lock().unwrap_or_else(|e| e.into_inner());
        for view in views.iter().filter_map(Weak::upgrade) {
            if view.shared.control.visible() {
                view.tick(now, interval);
            }
        }
    }

    fn update_capacity(&self) -> usize {
        UPDATE_CAPACITY
    }

    fn pool_slots(&self) -> usize {
        // The host builds the view's `FrameOutlet` credits from this, so a
        // pushing source's backpressure matches the pool it draws into.
        self.inner.options.slots()
    }

    fn max_frame_rate(&self) -> Option<u32> {
        self.inner.max_frame_rate()
    }

    fn add_frame_rate_listener(&self, listener: FrameRateListener) -> u64 {
        static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        self.inner
            .rate_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, listener));
        id
    }

    fn remove_frame_rate_listener(&self, id: u64) {
        self.inner
            .rate_listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(listener, _)| *listener != id);
    }

    fn force_device_lost(&self) -> bool {
        // Destroying the device reports itself lost through the browser's
        // `device.lost` promise; the worker-side recovery that rebuilds is
        // the `web device-loss recovery` follow-up.
        self.inner.device.destroy();
        true
    }
}

/// One view's worker handle.
pub struct WebHandle<S> {
    view: Arc<WebView<S>>,
    domain: Arc<WebDomain<S>>,
}

impl<S> Clone for WebHandle<S> {
    fn clone(&self) -> Self {
        Self {
            view: self.view.clone(),
            domain: self.domain.clone(),
        }
    }
}

// SAFETY: WebAssembly here is single-threaded: the browser runs every
// access on its one thread, so the wgpu handles the WebGPU backend marks
// `!Send` never cross a thread boundary. The contract's `Send + Sync`
// bounds guard cross-thread movement, which cannot occur on this target;
// the macOS host marks its main-thread presenter the same way.
unsafe impl<S> Send for WebHandle<S> {}
// SAFETY: as above.
unsafe impl<S> Sync for WebHandle<S> {}

impl<S: WebScene + Send> ViewHandle for WebHandle<S> {
    fn update(&self, update: RenderUpdate) {
        let shared = &self.view.shared;
        let mut queue = shared.updates.lock().unwrap_or_else(|e| e.into_inner());
        let before = queue.len();
        match queue.push(update) {
            Ok(()) => {
                if queue.len() == before {
                    // A state update folded into the one ahead of it.
                    shared.coalesced.fetch_add(1, Ordering::Relaxed);
                }
                shared.overloaded.store(false, Ordering::Relaxed);
                shared.dirty.store(true, Ordering::Release);
            }
            Err(error) => {
                drop(queue);
                if !shared.overloaded.swap(true, Ordering::Relaxed) {
                    (shared.events)(RenderEvent::Error(error));
                }
            }
        }
    }

    fn set_visible(&self, visible: bool) {
        let before = self.domain.max_frame_rate();
        self.view.shared.control.set_visible(visible);
        if visible {
            self.view.shared.dirty.store(true, Ordering::Release);
        }
        self.domain.rate_changed(before);
    }

    fn set_continuous(&self, continuous: bool) {
        self.view.shared.control.set_continuous(continuous);
        if continuous {
            self.view.shared.dirty.store(true, Ordering::Release);
        }
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        let before = self.domain.max_frame_rate();
        self.view.shared.control.set_frame_rate(rate);
        self.domain.rate_changed(before);
    }

    fn set_scale_factor(&self, scale: f32) {
        self.view.shared.control.set_scale_factor(scale);
        // The scene sees the scale through `View`, so a change needs a
        // fresh frame just like a resize does.
        self.view.shared.dirty.store(true, Ordering::Release);
    }

    fn resize(&self, size: PhysicalSize) {
        self.view.shared.control.set_size(size);
        self.view.shared.dirty.store(true, Ordering::Release);
    }

    fn shutdown(&self) {
        // The flag is the truth; the worker runs only from ticks and map
        // callbacks, so there is nothing to wake. A pending callback still
        // presents into the outlet; the presenter's sink drops it.
        self.view.shared.shutdown.store(true, Ordering::Release);
    }
}
