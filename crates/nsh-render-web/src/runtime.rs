//! The built-in renderer as a runtime: the backend-neutral scene vocabulary
//! drawn by wgpu on WebGPU, driven through the hosting contract exactly as
//! macOS and Windows drive theirs.
//!
//! There are no threads on WebAssembly: one [`WebSceneRuntime`] owns its
//! WebGPU device (its domain), spawns one worker state per view and fans
//! the driven clock's ticks out to it, and the browser's `mapAsync` promise
//! hands each finished frame's readback back to the worker. Everything runs
//! on the browser's main thread, between the presenter's `tick` calls and
//! the map callbacks.
//!
//! A runtime may be constructed synchronously ([`WebSceneRuntime::lazy`]):
//! the device is requested on the first attach or tick, and the views' size,
//! scale and updates are buffered until it answers. Losing the device starts
//! the same bounded recovery the native workers run: the loss is reported,
//! the device is re-requested with an exponential backoff, the new
//! generation is stamped on the outlet, every view is marked dirty and
//! `deviceRecovered` is emitted — or `ERR_NSH_RENDER_RECOVERY_EXHAUSTED`
//! when the budget is spent.

use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_render_core::{
    DEFAULT_UPDATE_CAPACITY, EventSink, Frame, FrameOutlet, JsonValue, PhysicalSize, RenderError,
    RenderEvent, RenderFrame, RenderStats, RenderUpdate, SourceCapabilities, TargetCompletion,
    TargetHandle, Targets, UpdateQueue,
    protocol::{codes, events},
};
use nsh_render_runtime::{Runtime, ViewHandle};
use nsh_render_scene::{
    DrawId, Frame as DrawFrame, Pick, PickId, PickKind, PickResult, Scene, View, rect_for_pick_box,
    texel_for_pick,
};
use nsh_render_scene_wgpu::SceneRenderer;
use serde_json::json;

use crate::canvas_surface::{CanvasSurface, arm_capture, record_capture_copy};
use crate::options::WebOptions;
use crate::recovery::{AttemptOutcome, DeviceState, readback_is_current};
use crate::targets::take_captures;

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

/// A backend-neutral scene as a web scene: the facade's `register_scene`
/// wraps any [`Scene`] in it so an application registers the same scene on
/// macOS, Windows and the web without an `#[cfg]`.
///
/// The web has no scene clock, so [`WebScene::advance`] forwards the driven
/// clock's delta to [`Scene::advance`]; a scene that measures the delta
/// itself in `Scene::frame` leaves that hook at its default no-op and is
/// driven the same way on both.
pub struct PlainWebScene<S>(S);

impl<S> PlainWebScene<S> {
    /// Wraps `scene` for the web runtime.
    pub fn new(scene: S) -> Self {
        Self(scene)
    }

    /// The wrapped scene.
    pub fn into_inner(self) -> S {
        self.0
    }
}

impl<S: Scene> Scene for PlainWebScene<S> {
    fn update(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
        self.0.update(update)
    }

    fn frame(&mut self, view: &View, frame: &mut DrawFrame) -> Result<(), RenderError> {
        self.0.frame(view, frame)
    }

    fn picked(&mut self, result: PickResult) {
        self.0.picked(result)
    }

    fn take_events(&mut self) -> Vec<(Arc<str>, JsonValue)> {
        self.0.take_events()
    }
}

impl<S: Scene> WebScene for PlainWebScene<S> {
    fn advance(&mut self, dt: f32) {
        // The scene's own hook: a scene that animates on the native
        // targets measures its delta in `Scene::frame`, or implements
        // `Scene::advance` and lets the web clock call it here.
        Scene::advance(&mut self.0, dt);
    }
}

/// One acquired device set, stored while it is the current generation.
///
/// The instance and adapter stay alongside the device: a viewport configures
/// its own `wgpu::Surface` over the host's canvas from the same instance,
/// while every viewport shares this one device and queue.
struct WebDevice {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_info: wgpu::AdapterInfo,
}

/// One runtime's device phase: the GPU handles stay behind the mutex, and
/// the pure transition rules live in [`DeviceState`].
type WebDomainState = DeviceState<WebDevice>;

/// A scene render runtime on WebGPU: one worker state per view, drawing the
/// backend-neutral scene into an offscreen RGBA8 target and reading it back.
///
/// The runtime is `Send + Sync` and clones share their domain identity and
/// their view list, so several views can be spawned from one runtime. It is
/// created synchronously by [`Self::lazy`] — the device request then runs
/// from the first attach or tick — or awaited up front by [`Self::request`].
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
    /// Creates a runtime with no device yet.
    ///
    /// The first [`Runtime::spawn`] or [`Runtime::tick`] requests the
    /// browser's WebGPU adapter and device on a spawned local future; until
    /// it answers, every view buffers its updates, size and scale and the
    /// workers present nothing. A failed first acquisition is reported once
    /// as an `error` event and leaves the runtime failed.
    pub fn lazy(options: WebOptions) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::new(WebDomain {
                id,
                options,
                next_generation: AtomicU64::new(0),
                state: Mutex::new(DeviceState::Empty),
                views: Mutex::new(Vec::new()),
                rate_listeners: Mutex::new(Vec::new()),
            }),
        }
    }

    /// The adapter's backend, as soon as a device exists
    /// (`BrowserWebGpu` before the first answer, the only backend this
    /// runtime requests).
    pub fn backend(&self) -> wgpu::Backend {
        self.inner
            .adapter()
            .map_or(wgpu::Backend::BrowserWebGpu, |info| info.backend)
    }

    /// The adapter's name, for diagnostics; `None` until a device exists.
    pub fn adapter_name(&self) -> Option<String> {
        self.inner.adapter().map(|info| info.name)
    }

    /// What this runtime can deliver for a view on the web: a host-owned
    /// WebGPU canvas when the presenter attached one, with the stage 1 CPU
    /// readback as the fallback when it did not.
    pub fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::webgpu_canvas()
    }
}

impl<S: WebScene + Send + 'static> WebSceneRuntime<S> {
    /// Spawns one view's worker, optionally attached to the host's target
    /// pool.
    fn spawn_view(
        &self,
        scene: S,
        outlet: FrameOutlet,
        events: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> WebHandle<S> {
        let view = Arc::new(WebView {
            shared: WebViewShared {
                control: ViewControl::new(),
                shutdown: AtomicBool::new(false),
                dirty: AtomicBool::new(true),
                updates: Mutex::new(UpdateQueue::new(UPDATE_CAPACITY)),
                coalesced: AtomicU64::new(0),
                overloaded: AtomicBool::new(false),
                events: events.clone(),
                targets,
            },
            worker: Mutex::new(WorkerState::new(scene, outlet, self.inner.options)),
        });
        self.inner.register(&view);
        self.inner.ensure_started();
        self.inner.greet(&view);
        WebHandle {
            view,
            domain: self.inner.clone(),
        }
    }
}

impl<S: 'static> WebSceneRuntime<S> {
    /// Requests the browser's WebGPU adapter and device with the default
    /// [`WebOptions`]. Resolves with an `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`
    /// error where WebGPU is missing or only a software adapter answers.
    pub async fn request() -> Result<Self, RenderError> {
        Self::request_with(WebOptions::default()).await
    }

    /// Requests the browser's WebGPU adapter and device with `options`,
    /// which set the frame-pool depth every spawned view builds and the
    /// recovery bounds. Same availability errors as [`Self::request`].
    pub async fn request_with(options: WebOptions) -> Result<Self, RenderError> {
        let runtime = Self::lazy(options);
        runtime.inner.acquire_first().await?;
        Ok(runtime)
    }
}

type FrameRateListener = Arc<dyn Fn() + Send + Sync>;

/// A weak handle on the domain, carried by the browser's `Send + 'static`
/// callbacks (`device.lost` and `mapAsync`).
///
/// The callback `wgpu` accepts is `Send + 'static`, but the web domain holds
/// `!Send` GPU handles and only ever runs on the browser's one thread.
struct DomainHandle<S>(Weak<WebDomain<S>>);

impl<S> Clone for DomainHandle<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

// SAFETY: WebAssembly here is single-threaded; the callback runs on that
// thread and never moves the domain between threads.
unsafe impl<S> Send for DomainHandle<S> {}
// SAFETY: as above.
unsafe impl<S> Sync for DomainHandle<S> {}

impl<S> DomainHandle<S> {
    /// The domain, if it is still alive. The method keeps the closure
    /// capturing this whole `Send` wrapper rather than its `!Send` field.
    fn upgrade(&self) -> Option<Arc<WebDomain<S>>> {
        self.0.upgrade()
    }
}

/// One runtime's device domain: the device every spawned view shares, its
/// generation, and the view list the clock fans out to.
struct WebDomain<S> {
    id: u64,
    /// The construction options every spawned worker builds its frame pool
    /// from, and the recovery policy a loss retries under.
    options: WebOptions,
    /// Allocates device generations; the first device is generation 1.
    next_generation: AtomicU64,
    state: Mutex<WebDomainState>,
    /// The views spawned from this runtime, weakly held: a dropped view is
    /// not kept alive by the domain's clock.
    views: Mutex<Vec<Weak<WebView<S>>>>,
    rate_listeners: Mutex<Vec<(u64, FrameRateListener)>>,
}

impl<S> WebDomain<S> {
    fn adapter(&self) -> Option<wgpu::AdapterInfo> {
        match &*self.lock_state() {
            DeviceState::Ready { device, .. } => Some(device.adapter_info.clone()),
            _ => None,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, WebDomainState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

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

    /// The live views, upgraded for one fan-out.
    fn live_views(&self) -> Vec<Arc<WebView<S>>> {
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    /// Marks every live view dirty: after a fresh device every viewport owes
    /// a frame even when it is neither dirty nor continuous.
    fn wake_all(&self) {
        for view in self.live_views() {
            view.shared.dirty.store(true, Ordering::Release);
        }
    }

    /// Sends one event to every live view's sink.
    fn broadcast(&self, event: RenderEvent) {
        for view in self.live_views() {
            (view.shared.events)(event.clone());
        }
    }

    /// Whether any live view draws into a host-owned canvas.
    fn presents_to_canvas(&self) -> bool {
        self.live_views()
            .iter()
            .any(|view| view.shared.targets.is_some())
    }
}

impl<S: 'static> WebDomain<S> {
    /// Requests a device when this runtime has none yet, or when its last
    /// acquisition failed terminally. The call is idempotent: a request in
    /// flight, a ready device or a running recovery is left alone.
    fn ensure_started(self: &Arc<Self>) {
        if !self.lock_state().begin_request() {
            return;
        }
        let domain = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match create_device().await {
                Ok((instance, adapter, device, queue)) => {
                    // Another path may have installed a device (or started a
                    // recovery) while this request was in flight: its device
                    // is the truth, not this late answer.
                    if !matches!(*domain.lock_state(), DeviceState::Requesting) {
                        return;
                    }
                    let backend = adapter.get_info().backend.to_str().to_owned();
                    let name = adapter.get_info().name;
                    let generation = domain.install(instance, adapter, device, queue);
                    domain.wake_all();
                    domain.broadcast(RenderEvent::Business {
                        name: events::DEVICE_READY.into(),
                        data: device_ready_json(
                            domain.id,
                            &backend,
                            &name,
                            generation,
                            domain.presents_to_canvas(),
                        ),
                    });
                }
                Err(error) => {
                    *domain.lock_state() = DeviceState::Failed(error.clone());
                    domain.broadcast(RenderEvent::Error(error));
                }
            }
        });
    }

    /// Requests and installs a first device from an awaited constructor.
    async fn acquire_first(self: &Arc<Self>) -> Result<(), RenderError> {
        {
            let state = self.lock_state();
            if matches!(*state, DeviceState::Ready { .. }) {
                return Ok(());
            }
        }
        *self.lock_state() = DeviceState::Requesting;
        match create_device().await {
            Ok((instance, adapter, device, queue)) => {
                self.install(instance, adapter, device, queue);
                Ok(())
            }
            Err(error) => {
                *self.lock_state() = DeviceState::Failed(error.clone());
                Err(error)
            }
        }
    }

    /// Installs a fresh device as the next generation and returns that
    /// generation. The lost-device callback is armed before the device is
    /// published, so a loss right after acquisition is never missed.
    fn install(
        self: &Arc<Self>,
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> u64 {
        let generation = self.next_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.install_loss_callback(&device, generation);
        let adapter_info = adapter.get_info();
        *self.lock_state() = DeviceState::Ready {
            device: WebDevice {
                instance,
                adapter,
                device,
                queue,
                adapter_info,
            },
            generation,
        };
        generation
    }

    /// Arms the browser's `device.lost` promise for `device`.
    fn install_loss_callback(self: &Arc<Self>, device: &wgpu::Device, generation: u64) {
        let weak = DomainHandle(Arc::downgrade(self));
        device.set_device_lost_callback(move |reason, message| {
            if let Some(domain) = weak.upgrade() {
                domain.on_device_lost(generation, reason, message);
            }
        });
    }

    /// The browser reported the device of `generation` lost: record the
    /// loss, report it, and start the bounded recovery.
    fn on_device_lost(
        self: &Arc<Self>,
        generation: u64,
        reason: wgpu::DeviceLostReason,
        message: String,
    ) {
        if !self.lock_state().note_loss(generation) {
            // A report from a device already replaced: the newer one is the
            // truth.
            return;
        }
        self.broadcast(RenderEvent::Error(RenderError::new(
            codes::DEVICE_LOST,
            format!(
                "the WebGPU device of generation {generation} was lost ({reason:?}): {message}"
            ),
        )));
        self.start_recovery(generation);
    }

    /// Runs the bounded recovery of `generation`: acquisition attempts with
    /// an exponential backoff, reporting `deviceRecovered` on success and
    /// `RECOVERY_EXHAUSTED` when the budget is spent.
    fn start_recovery(self: &Arc<Self>, generation: u64) {
        let domain = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let options = domain.options.recovery();
            if options.max_attempts == 0 {
                // A zero budget means no acquisition is attempted at all:
                // waiting for a backoff and asking once would contradict it.
                let recovering = domain.lock_state().is_recovering(generation);
                if recovering {
                    let terminal = RenderError::new(
                        codes::RECOVERY_EXHAUSTED,
                        "WebGPU device recovery is disabled (maxAttempts = 0)",
                    );
                    *domain.lock_state() = DeviceState::Failed(terminal.clone());
                    domain.broadcast(RenderEvent::Error(terminal));
                }
                return;
            }
            loop {
                // The 1-based attempt about to run.
                let attempt = {
                    let state = domain.lock_state();
                    match &*state {
                        DeviceState::Recovering {
                            generation: current,
                            attempts,
                        } if *current == generation => *attempts + 1,
                        _ => return,
                    }
                };
                let delay = options.backoff(attempt);
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                if !domain.lock_state().is_recovering(generation) {
                    // A newer device or a terminal failure took over while
                    // this attempt waited.
                    return;
                }
                match create_device().await {
                    Ok((instance, adapter, device, queue)) => {
                        // The episode may have ended (a newer device, or the
                        // runtime was shut down) while the request ran: a
                        // late device must not replace it.
                        if !domain.lock_state().is_recovering(generation) {
                            return;
                        }
                        let installed = domain.install(instance, adapter, device, queue);
                        domain.wake_all();
                        domain.broadcast(RenderEvent::Business {
                            name: events::DEVICE_RECOVERED.into(),
                            data: device_recovered_json(installed, attempt, codes::DEVICE_LOST),
                        });
                        return;
                    }
                    Err(error) => {
                        let outcome = domain
                            .lock_state()
                            .note_attempt(generation, options.max_attempts);
                        match outcome {
                            AttemptOutcome::Retry { .. } => continue,
                            AttemptOutcome::Exhausted { attempts } => {
                                let terminal = RenderError::new(
                                    codes::RECOVERY_EXHAUSTED,
                                    format!(
                                        "WebGPU device recovery gave up after {attempts} \
                                         attempts; last failure: {error}"
                                    ),
                                );
                                *domain.lock_state() = DeviceState::Failed(terminal.clone());
                                domain.broadcast(RenderEvent::Error(terminal));
                                return;
                            }
                            AttemptOutcome::Stale => return,
                        }
                    }
                }
            }
        });
    }
}

/// The `deviceReady` payload shared by the lazy and awaited constructors.
fn device_ready_json(
    domain_id: u64,
    backend: &str,
    adapter: &str,
    generation: u64,
    zero_copy: bool,
) -> JsonValue {
    json!({
        "domainId": domain_id,
        "backend": backend,
        "adapter": adapter,
        "generation": generation,
        // A canvas-attached viewport presents through WebGPU directly; one
        // without a host canvas presents the stage 1 readback.
        "zeroCopy": zero_copy,
    })
}

/// The `deviceRecovered` payload, with the same keys the native workers
/// emit.
fn device_recovered_json(generation: u64, attempts: u32, cause: &'static str) -> JsonValue {
    json!({
        "generation": generation,
        "attempts": attempts,
        "cause": cause,
    })
}

/// Requests one WebGPU adapter and device, rejecting a software adapter the
/// way the awaited constructor always has.
async fn create_device()
-> Result<(wgpu::Instance, wgpu::Adapter, wgpu::Device, wgpu::Queue), RenderError> {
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
    Ok((instance, adapter, device, queue))
}

/// Waits `duration` on the browser's timers, so recovery backoff never
/// blocks the main thread.
async fn sleep(duration: Duration) {
    let millis = duration.as_millis().min(i32::MAX as u128) as i32;
    let promise = js_sys::Promise::new(&mut |resolve, _reject| match web_sys::window() {
        Some(window) => {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, millis);
        }
        // No window means no timers: resolve at once rather than hang.
        None => {
            let _ = resolve.call0(&wasm_bindgen::JsValue::NULL);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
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
    /// The logical-to-physical scale, as `f32` bits (the effective factor).
    scale_factor: AtomicU32,
    /// The render scale alone, as `f32` bits, for statistics.
    render_scale: AtomicU32,
}

impl ViewControl {
    fn new() -> Self {
        Self {
            visible: AtomicBool::new(true),
            continuous: AtomicBool::new(false),
            frame_rate: AtomicU32::new(0),
            size: Mutex::new(PhysicalSize::new(1, 1)),
            scale_factor: AtomicU32::new(1.0_f32.to_bits()),
            render_scale: AtomicU32::new(1.0_f32.to_bits()),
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

    fn render_scale(&self) -> f32 {
        f32::from_bits(self.render_scale.load(Ordering::Relaxed))
    }

    fn set_render_scale(&self, render_scale: f32) {
        self.render_scale
            .store(render_scale.to_bits(), Ordering::Relaxed);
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
    /// Stage 2: the host's own target pool, when the presenter attached a
    /// canvas. Present, the worker draws straight into the host's canvas
    /// instead of rendering offscreen and reading the frame back.
    targets: Option<Arc<dyn Targets>>,
}

/// One spawned view: the shared state and the worker state beside it.
struct WebView<S> {
    shared: WebViewShared,
    worker: Mutex<WorkerState<S>>,
}

impl<S: WebScene> WebView<S> {
    /// One tick of the domain's clock: the shutdown flag gates the work;
    /// the presenter already withheld the tick from an invisible view.
    fn tick(self: &Arc<Self>, domain: &Arc<WebDomain<S>>, now: f64, interval: f64) {
        if self.shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut worker = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        worker.tick(&self.shared, domain, Arc::downgrade(self), now, interval);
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

/// One texel channel a pick reads back on the web.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickChannel {
    Id,
    Box,
    Depth,
    Normal,
    Uv,
}

/// One pick copy in flight: which pick and channel it answers, its staging
/// buffer and the layout the copy used.
struct WebPendingReadback {
    token: u64,
    pick: PickId,
    channel: PickChannel,
    generation: u64,
    buffer: wgpu::Buffer,
    size: PhysicalSize,
    padded_bytes_per_row: u32,
    bytes_per_texel: u32,
}

/// One pick whose copies have not all come back.
struct WebPendingPick {
    pick: Pick,
    generation: u64,
    outstanding: u32,
    surface: Option<DrawId>,
    draws: Vec<DrawId>,
    depth: Option<f32>,
    normal: Option<[f32; 3]>,
    uv: Option<[f32; 2]>,
}

/// The worker's state: the scene, the GPU resources and the counters. It
/// runs only from the domain's tick fan-out and the map callbacks, both on
/// the browser's main thread, so it needs no channel of its own.
struct WorkerState<S> {
    scene: S,
    outlet: FrameOutlet,
    /// The domain device this worker renders with; `None` until the domain
    /// has a device.
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    /// The domain's instance and adapter, kept for the viewport's own canvas
    /// surface (created from the same instance the device came from).
    instance: Option<wgpu::Instance>,
    adapter: Option<wgpu::Adapter>,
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
    /// recognises its slot is gone.
    slots_generation: u64,
    last_render_now: Option<f64>,
    /// The per-view counter each frame's pick ids are seeded from.
    next_pick_id: u64,
    /// Staging buffers for pick copies, pooled per device generation.
    pick_staging: Vec<wgpu::Buffer>,
    /// Picks whose copies have not all come back.
    pending_picks: Vec<WebPendingPick>,
    /// The individual pick copies in flight.
    pending_readbacks: Vec<WebPendingReadback>,
    /// The token the next pick copy uses.
    next_readback_token: u64,
    /// Stage 2: the canvas surface this worker draws into, cached per device
    /// generation and extent.
    canvas: Option<CanvasSurface>,
    /// The format the cached canvas surface was configured with; a change
    /// rebuilds the scene renderer.
    canvas_format: Option<wgpu::TextureFormat>,
    /// Whether this worker already reported the canvas's granted target.
    reported_target: bool,
    stats: RenderStats,
    window: DiagnosticWindow,
}

impl<S: WebScene> WorkerState<S> {
    fn new(scene: S, outlet: FrameOutlet, options: WebOptions) -> Self {
        Self {
            scene,
            outlet,
            device: None,
            queue: None,
            instance: None,
            adapter: None,
            options,
            generation: 0,
            renderer: None,
            renderer_generation: 0,
            target: None,
            slots: Vec::new(),
            slots_generation: 0,
            last_render_now: None,
            next_pick_id: 0,
            pick_staging: Vec::new(),
            pending_picks: Vec::new(),
            pending_readbacks: Vec::new(),
            next_readback_token: 1,
            canvas: None,
            canvas_format: None,
            reported_target: false,
            stats: RenderStats {
                present_mode: nsh_render_core::PresentMode::Readback,
                generation: 0,
                pool_slots: options.stats_slots(),
                ..RenderStats::default()
            },
            window: DiagnosticWindow::default(),
        }
    }

    /// Adopts the domain's current device when it moved since this worker's
    /// last render. `false` means no device is ready yet: the worker keeps
    /// its dirty flag and renders on a later tick.
    ///
    /// A generation change drops everything derived from the old device —
    /// the renderer, the target and the staging slots — and stamps the new
    /// generation on the outlet, so a frame from the dead device can never
    /// reach the presenter.
    fn sync_device(&mut self, domain: &WebDomain<S>) -> bool {
        let (instance, adapter, device, queue, generation) = {
            let state = domain.lock_state();
            match &*state {
                DeviceState::Ready { device, generation }
                    if *generation != self.generation || self.device.is_none() =>
                {
                    (
                        device.instance.clone(),
                        device.adapter.clone(),
                        device.device.clone(),
                        device.queue.clone(),
                        *generation,
                    )
                }
                DeviceState::Ready { .. } => return true,
                _ => return false,
            }
        };
        self.instance = Some(instance);
        self.adapter = Some(adapter);
        self.device = Some(device);
        self.queue = Some(queue);
        self.generation = generation;
        self.renderer = None;
        self.renderer_generation = 0;
        self.target = None;
        self.slots.clear();
        self.slots_generation += 1;
        // Pick staging buffers and pending answers belonged to the old
        // device: they are dropped with its generation, not reused.
        self.pick_staging.clear();
        self.pending_picks.clear();
        self.pending_readbacks.clear();
        // A surface configured on the old device is rebuilt on the new one
        // from the still-registered canvas.
        self.canvas = None;
        self.canvas_format = None;
        self.reported_target = false;
        self.outlet.set_generation(generation);
        self.stats.generation = generation;
        true
    }

    /// Renders one frame for the tick at `now`, if the viewport is drawable,
    /// dirty or continuous, not held back by its frame-rate cap and has a
    /// staging slot free.
    fn tick(
        &mut self,
        shared: &WebViewShared,
        domain: &Arc<WebDomain<S>>,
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
        // A device may not exist yet (the lazy constructor's request is in
        // flight) or may have been replaced by a recovery. Keep the dirty
        // flag set in the former case: the frame is owed to the next tick
        // that has a device.
        if !self.sync_device(domain) {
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
        // Stage 2: a host-owned canvas target. The presenter attached it
        // before the source started, so it is this view's presentation path.
        if let Some(targets) = shared.targets.clone() {
            self.render_canvas(shared, domain, view_weak, now, &targets);
            return;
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
        let (Some(device), Some(queue)) = (self.device.clone(), self.queue.clone()) else {
            // `sync_device` guaranteed both.
            return;
        };
        // `Instant` does not exist on wasm32: the driven clock's delta
        // advances the scene's animation (capped like the old host's rAF
        // delta was).
        let dt = self
            .last_render_now
            .map_or(0.0, |last| ((now - last) as f32).min(0.1));
        WebScene::advance(&mut self.scene, dt);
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
        self.ensure_target(&device, size);
        if self.renderer_generation != self.generation {
            // A device rebuild invalidates the renderer's resources.
            self.renderer = None;
            self.renderer_generation = self.generation;
        }
        let Some(slot_index) = self.slots.iter().position(|slot| !slot.in_flight) else {
            // The busy check above guarantees a free slot; a racing callback
            // cannot change that mid-tick (same thread).
            self.stats.skipped_busy += 1;
            return;
        };
        let encode_start = now_ms();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nsh-render web frame"),
        });
        {
            let Some((_, target_view, _)) = self.target.as_ref() else {
                // `ensure_target` guarantees both; returning keeps the frame
                // owed and drops the unsubmitted encoder.
                self.stats.skipped_busy += 1;
                return;
            };
            let renderer = self
                .renderer
                .get_or_insert_with(|| SceneRenderer::new(&device, TARGET_FORMAT, 1));
            renderer.render(
                &device,
                &queue,
                &mut encoder,
                target_view,
                None,
                size,
                &frame,
            );
        }
        // The id pass and every auxiliary channel the picks requested are in
        // the encoder now. Copy each requested texel into a pooled staging
        // buffer in the same submission, then map it once the frame is
        // submitted; the answer arrives on the browser's map callback.
        let (immediate, new_readbacks) =
            self.record_picks(&mut encoder, &device, &frame, size, scale);
        let padded_bytes_per_row = self.slots[slot_index].padded_bytes_per_row;
        let Some((target_texture, _, _)) = self.target.as_ref() else {
            self.stats.skipped_busy += 1;
            return;
        };
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: target_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.slots[slot_index].buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(size.height),
                },
            },
            wgpu::Extent3d {
                width: size.width,
                height: size.height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        // The copies are on the queue: a buffer may only be mapped after the
        // submission that uses it, so every pick buffer is registered here.
        self.arm_pick_readbacks(new_readbacks, &view_weak, domain);
        let submitted_ms = now_ms();
        self.window.encode.record(submitted_ms - encode_start);
        self.stats.submitted += 1;
        self.stats.rendered += 1;
        self.window.renders += 1;
        self.stats.target = size;
        let texel = u64::from(TARGET_FORMAT.block_copy_size(None).unwrap_or(4).max(1));
        self.stats.target_bytes = u64::from(size.width) * u64::from(size.height) * texel;
        self.stats.readback_bytes = u64::from(padded_bytes_per_row) * u64::from(size.height);
        self.last_render_now = Some(now);
        self.slots[slot_index].in_flight = true;
        let buffer = self.slots[slot_index].buffer.clone();
        let slots_generation = self.slots_generation;
        let device_generation = self.generation;
        if !immediate.is_empty() {
            for result in immediate {
                self.scene.picked(result);
            }
            self.drain_events(shared);
            // An answered pick may have changed what the scene draws.
            shared.dirty.store(true, Ordering::Release);
        }
        self.outlet.set_generation(self.generation);
        let mapped = buffer.clone();
        let domain = DomainHandle(Arc::downgrade(domain));
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let Some(view) = view_weak.upgrade() else {
                    return;
                };
                let Some(domain) = domain.upgrade() else {
                    return;
                };
                let mut worker = view.worker.lock().unwrap_or_else(|e| e.into_inner());
                worker.complete_readback(
                    &view.shared,
                    &domain,
                    mapped,
                    slot_index,
                    slots_generation,
                    device_generation,
                    size,
                    padded_bytes_per_row,
                    submitted_ms,
                    result,
                );
            });
    }

    /// Draws one frame straight into the host's `<canvas>` surface.
    ///
    /// The pool's granted extent is the authority: its resize landed before
    /// the source's, so the size read here is the one the canvas shows. The
    /// frame renders through the domain's shared device and queue into this
    /// viewport's own surface, presents in place, and reports
    /// `readbackBytes = 0`.
    fn render_canvas(
        &mut self,
        shared: &WebViewShared,
        domain: &Arc<WebDomain<S>>,
        view_weak: Weak<WebView<S>>,
        now: f64,
        targets: &Arc<dyn Targets>,
    ) {
        let Some(mut target) = targets.acquire() else {
            // The host is rebuilding its extent: the frame stays owed.
            self.stats.skipped_busy += 1;
            return;
        };
        let size = target.size();
        if size.is_empty() {
            drop(target);
            self.stats.skipped_invisible += 1;
            return;
        }
        let surface_id = match target.handle() {
            TargetHandle::WebCanvas { surface_id } => Some(surface_id),
            _ => None,
        };
        let Some(surface_id) = surface_id else {
            // A pool of another backing cannot carry the GPU frame; return
            // the target and leave the frame owed.
            drop(target);
            self.stats.skipped_busy += 1;
            return;
        };
        let (Some(instance), Some(adapter), Some(device), Some(queue)) = (
            self.instance.clone(),
            self.adapter.clone(),
            self.device.clone(),
            self.queue.clone(),
        ) else {
            drop(target);
            return;
        };
        shared.dirty.store(false, Ordering::Release);
        let scale = shared.control.scale_factor();
        let dt = self
            .last_render_now
            .map_or(0.0, |last| ((now - last) as f32).min(0.1));
        WebScene::advance(&mut self.scene, dt);
        let view = View::new(size, scale);
        let mut frame = DrawFrame::new();
        frame.seed_pick_ids(self.next_pick_id);
        if let Err(error) = self.scene.frame(&view, &mut frame) {
            (shared.events)(RenderEvent::Error(error));
            shared.dirty.store(true, Ordering::Release);
            drop(target);
            return;
        }
        self.next_pick_id += frame.picks().len() as u64;
        self.drain_events(shared);
        // Configure the surface once, then reconfigure it in place when the
        // extent moves; a device change dropped it in `sync_device`.
        let rebuild = self.canvas.is_none();
        if rebuild {
            match CanvasSurface::new(
                &instance,
                &adapter,
                &device,
                surface_id,
                size,
                targets.description().alpha,
            ) {
                Ok(canvas) => self.canvas = Some(canvas),
                Err(error) => {
                    (shared.events)(RenderEvent::Error(error));
                    self.stats.skipped_busy += 1;
                    shared.dirty.store(true, Ordering::Release);
                    drop(target);
                    return;
                }
            }
        } else if let Some(canvas) = self.canvas.as_mut() {
            canvas.resize(&device, size);
        }
        let Some(canvas) = self.canvas.as_ref() else {
            shared.dirty.store(true, Ordering::Release);
            drop(target);
            return;
        };
        let format = canvas.format();
        let sample_count = canvas.sample_count();
        let copy_source = canvas.copy_source();
        let alpha = canvas.alpha();
        if self.canvas_format != Some(format) {
            self.canvas_format = Some(format);
            self.renderer = None;
            self.renderer_generation = 0;
        }
        if self.renderer_generation != self.generation {
            // A device rebuild invalidates the renderer's resources.
            self.renderer = None;
            self.renderer_generation = self.generation;
        }
        let Some(frame_state) = self
            .canvas
            .as_mut()
            .and_then(|canvas| canvas.acquire(&device))
        else {
            self.stats.skipped_busy += 1;
            shared.dirty.store(true, Ordering::Release);
            drop(target);
            return;
        };
        let encode_start = now_ms();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nsh-render web canvas frame"),
        });
        {
            let renderer = self
                .renderer
                .get_or_insert_with(|| SceneRenderer::new(&device, format, sample_count));
            renderer.render(
                &device,
                &queue,
                &mut encoder,
                &frame_state.attachment,
                frame_state.resolve.as_ref(),
                size,
                &frame,
            );
        }
        let (immediate, new_readbacks) =
            self.record_picks(&mut encoder, &device, &frame, size, scale);
        // A capture copies the swap-chain texture before it is presented;
        // normal frames pay nothing.
        let capture = {
            let commands = take_captures(surface_id);
            if commands.is_empty() {
                None
            } else if !copy_source {
                (shared.events)(RenderEvent::Error(RenderError::new(
                    codes::FEATURE_UNAVAILABLE,
                    "the canvas grants no COPY_SRC usage, so a capture cannot copy its frame",
                )));
                None
            } else {
                Some(record_capture_copy(
                    &mut encoder,
                    &device,
                    &frame_state.texture.texture,
                    size,
                    format,
                    alpha,
                    commands,
                    Arc::clone(&shared.events),
                ))
            }
        };
        let submitted_ms = now_ms();
        queue.submit([encoder.finish()]);
        frame_state.texture.present();
        if let Err(error) = target.submit(TargetCompletion::ready(self.generation)) {
            (shared.events)(RenderEvent::Error(error));
        }
        self.arm_pick_readbacks(new_readbacks, &view_weak, domain);
        if let Some(capture) = capture {
            arm_capture(capture);
        }
        let presented_ms = now_ms();
        self.window.encode.record(submitted_ms - encode_start);
        self.window.present.record(presented_ms - submitted_ms);
        self.stats.submitted += 1;
        self.stats.rendered += 1;
        self.stats.displayed += 1;
        self.window.renders += 1;
        self.stats.target = size;
        self.stats.target_bytes = u64::from(size.width) * u64::from(size.height) * 4;
        self.stats.present_mode = nsh_render_core::PresentMode::WebGpuCanvas;
        self.stats.readback_bytes = 0;
        self.stats.pool_slots = 1;
        self.stats.pool_in_flight = 0;
        self.last_render_now = Some(now);
        if !immediate.is_empty() {
            for result in immediate {
                self.scene.picked(result);
            }
            self.drain_events(shared);
            // An answered pick may have changed what the scene draws.
            shared.dirty.store(true, Ordering::Release);
        }
        self.report_canvas_target(shared, format, sample_count, copy_source, &device);
        self.emit_stats(shared);
    }

    /// Reports the canvas's granted target once per surface: the actual
    /// swap-chain format, the 4× MSAA the pass renders at, and that captures
    /// may copy the texture back.
    fn report_canvas_target(
        &mut self,
        shared: &WebViewShared,
        format: wgpu::TextureFormat,
        sample_count: u32,
        copy_source: bool,
        device: &wgpu::Device,
    ) {
        if self.reported_target {
            return;
        }
        self.reported_target = true;
        let format = match format {
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => "bgra8",
            wgpu::TextureFormat::Rgba16Float => "rgba16f",
            _ => "rgba8",
        };
        (shared.events)(RenderEvent::Business {
            name: events::TARGET_CHANGED.into(),
            data: json!({
                "requested": {
                    "colorSpace": "srgb",
                    "alpha": "opaque",
                    "sampleCount": crate::canvas_surface::SAMPLE_COUNT,
                },
                "granted": {
                    "format": format,
                    "colorSpace": "srgb",
                    "alpha": "opaque",
                    "sampleCount": sample_count,
                    "maxSize": device.limits().max_texture_dimension_2d,
                    "copySource": copy_source,
                },
                "reasons": [],
            }),
        });
    }

    /// Records every pick copy `frame` owes into `encoder`, taking pooled
    /// staging buffers.
    ///
    /// Returns the picks answered immediately (no copy could be recorded) and
    /// the copies to map after the frame is submitted; the pending pick
    /// bookkeeping is extended here. The colour pass's id and auxiliary
    /// targets are the renderer's, valid after its `render` call.
    fn record_picks(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        device: &wgpu::Device,
        frame: &DrawFrame,
        size: PhysicalSize,
        scale: f32,
    ) -> (Vec<PickResult>, Vec<WebPendingReadback>) {
        let mut immediate: Vec<PickResult> = Vec::new();
        let mut new_readbacks: Vec<WebPendingReadback> = Vec::new();
        let mut issued: Vec<WebPendingPick> = Vec::new();
        if frame.picks().is_empty() {
            return (immediate, new_readbacks);
        }
        let generation = self.generation;
        let mut next_token = self.next_readback_token;
        let Some(renderer) = self.renderer.as_ref() else {
            for pick in frame.picks() {
                immediate.push(PickResult::for_pick(pick));
            }
            return (immediate, new_readbacks);
        };
        let id_target = renderer.id_target();
        let depth_target = renderer.pick_depth_target();
        let normal_target = renderer.normal_target();
        let uv_target = renderer.uv_target();
        for pick in frame.picks() {
            if let PickKind::Box { min, max } = pick.kind {
                let Some(rect) = rect_for_pick_box(size, scale, min, max) else {
                    immediate.push(PickResult::for_pick(pick));
                    continue;
                };
                let Some(id_target) = id_target else {
                    immediate.push(PickResult::for_pick(pick));
                    continue;
                };
                let token = next_token;
                next_token += 1;
                if let Some((buffer, padded_bytes_per_row)) = record_pick_copy(
                    encoder,
                    device,
                    &mut self.pick_staging,
                    id_target,
                    rect.origin,
                    rect.size,
                    4,
                ) {
                    new_readbacks.push(WebPendingReadback {
                        token,
                        pick: pick.id,
                        channel: PickChannel::Box,
                        generation,
                        buffer,
                        size: rect.size,
                        padded_bytes_per_row,
                        bytes_per_texel: 4,
                    });
                    issued.push(WebPendingPick {
                        pick: *pick,
                        generation,
                        outstanding: 1,
                        surface: None,
                        draws: Vec::new(),
                        depth: None,
                        normal: None,
                        uv: None,
                    });
                } else {
                    immediate.push(PickResult::for_pick(pick));
                }
                continue;
            }

            let Some(origin) = texel_for_pick(size, scale, pick.position) else {
                immediate.push(PickResult::for_pick(pick));
                continue;
            };
            if !pick.channels.any() {
                immediate.push(PickResult::for_pick(pick));
                continue;
            }
            let Some(id_target) = id_target else {
                immediate.push(PickResult::for_pick(pick));
                continue;
            };
            let texel = PhysicalSize::new(1, 1);
            let mut pending = WebPendingPick {
                pick: *pick,
                generation,
                outstanding: 0,
                surface: None,
                draws: Vec::new(),
                depth: None,
                normal: None,
                uv: None,
            };
            // The id texel gates the auxiliary channels and answers the id
            // channel.
            macro_rules! copy_pick {
                ($channel:expr, $texture:expr) => {{
                    let token = next_token;
                    next_token += 1;
                    let bytes_per_texel = if $channel == PickChannel::Uv { 8 } else { 4 };
                    if let Some((staging, padded_bytes_per_row)) = record_pick_copy(
                        encoder,
                        device,
                        &mut self.pick_staging,
                        $texture,
                        origin,
                        texel,
                        bytes_per_texel,
                    ) {
                        new_readbacks.push(WebPendingReadback {
                            token,
                            pick: pick.id,
                            channel: $channel,
                            generation,
                            buffer: staging,
                            size: texel,
                            padded_bytes_per_row,
                            bytes_per_texel,
                        });
                        pending.outstanding += 1;
                    }
                }};
            }
            copy_pick!(PickChannel::Id, id_target);
            if pick.channels.depth
                && let Some(texture) = depth_target
            {
                copy_pick!(PickChannel::Depth, texture);
            }
            if pick.channels.normal
                && let Some(texture) = normal_target
            {
                copy_pick!(PickChannel::Normal, texture);
            }
            if pick.channels.uv
                && let Some(texture) = uv_target
            {
                copy_pick!(PickChannel::Uv, texture);
            }
            if pending.outstanding == 0 {
                immediate.push(PickResult::for_pick(pick));
            } else {
                issued.push(pending);
            }
        }
        self.next_readback_token = next_token;
        self.pending_picks.extend(issued);
        (immediate, new_readbacks)
    }

    /// Arms the `mapAsync` callbacks of the pick copies recorded for the
    /// frame just submitted. A buffer may only be mapped after the submission
    /// that uses it, so this runs after `queue.submit`.
    fn arm_pick_readbacks(
        &mut self,
        new_readbacks: Vec<WebPendingReadback>,
        view_weak: &Weak<WebView<S>>,
        domain: &Arc<WebDomain<S>>,
    ) {
        for readback in new_readbacks {
            let token = readback.token;
            let generation = readback.generation;
            let pick_view = view_weak.clone();
            let domain = DomainHandle(Arc::downgrade(domain));
            readback
                .buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    let Some(view) = pick_view.upgrade() else {
                        return;
                    };
                    let Some(domain) = domain.upgrade() else {
                        return;
                    };
                    let mut worker = view.worker.lock().unwrap_or_else(|e| e.into_inner());
                    worker.complete_pick_readback(&view.shared, &domain, token, generation, result);
                });
            self.pending_readbacks.push(readback);
        }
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
            self.scene.picked(PickResult::for_pick(pick));
        }
        self.drain_events(shared);
    }

    /// One pick copy's `mapAsync` resolved: read it back, fold the value
    /// into its pick and deliver the answer once every requested channel has
    /// arrived.
    ///
    /// A mapping from a superseded device generation is dropped unread. The
    /// generation alone is not enough: the worker keeps its old generation
    /// until its next tick adopts the replacement, so the domain must also
    /// still report that generation ready. A copy rejected by a loss emits
    /// nothing (the loss already reported `DEVICE_LOST`) and never presents
    /// stale pixels.
    fn complete_pick_readback(
        &mut self,
        shared: &WebViewShared,
        domain: &WebDomain<S>,
        token: u64,
        generation: u64,
        result: Result<(), wgpu::BufferAsyncError>,
    ) {
        let ready = domain.lock_state().is_ready(generation);
        if !readback_is_current(self.generation, generation, ready) {
            // A map that succeeded left the buffer mapped; one that failed
            // never mapped it, so only the success path may unmap.
            if result.is_ok()
                && let Some(index) = self
                    .pending_readbacks
                    .iter()
                    .position(|pending| pending.token == token)
            {
                self.pending_readbacks.remove(index).buffer.unmap();
            }
            return;
        }
        let Some(index) = self
            .pending_readbacks
            .iter()
            .position(|pending| pending.token == token)
        else {
            return;
        };
        let readback = self.pending_readbacks.remove(index);
        if result.is_err() {
            // The copy failed against a still-current device: the buffer was
            // never mapped, so it returns to the pool as it is, and the
            // pick is settled without this channel so it never waits for an
            // answer that will not come.
            self.pick_staging.push(readback.buffer);
            self.settle_pick(shared, readback.pick);
            return;
        }
        let row_bytes = readback.size.width as usize * readback.bytes_per_texel as usize;
        let mut bytes = vec![0_u8; row_bytes * readback.size.height as usize];
        {
            let mapped = readback.buffer.slice(..).get_mapped_range();
            for (row, out) in bytes.chunks_exact_mut(row_bytes).enumerate() {
                let start = row * readback.padded_bytes_per_row as usize;
                out.copy_from_slice(&mapped[start..start + row_bytes]);
            }
        }
        readback.buffer.unmap();
        self.pick_staging.push(readback.buffer);

        let Some(index) = self
            .pending_picks
            .iter()
            .position(|pending| pending.pick.id == readback.pick)
        else {
            return;
        };
        if self.pending_picks[index].generation != self.generation {
            return;
        }
        {
            let pending = &mut self.pending_picks[index];
            match readback.channel {
                PickChannel::Id => pending.surface = decode_draw(readback.size, &bytes),
                PickChannel::Box => pending.draws = decode_draws(readback.size, &bytes),
                PickChannel::Depth => {
                    pending.depth = bytes
                        .get(0..4)
                        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                }
                PickChannel::Normal => pending.normal = decode_normal(&bytes),
                PickChannel::Uv => pending.uv = decode_uv(&bytes),
            }
        }
        self.settle_pick(shared, readback.pick);
    }

    /// Finishes one channel of `pick`: decrements its outstanding copies and
    /// delivers the answer when none are left.
    fn settle_pick(&mut self, shared: &WebViewShared, pick: PickId) {
        let Some(index) = self
            .pending_picks
            .iter()
            .position(|pending| pending.pick.id == pick)
        else {
            return;
        };
        if self.pending_picks[index].generation != self.generation {
            return;
        }
        self.pending_picks[index].outstanding =
            self.pending_picks[index].outstanding.saturating_sub(1);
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
        self.drain_events(shared);
        // An answered pick may have changed what the scene draws.
        shared.dirty.store(true, Ordering::Release);
    }

    /// The browser's `mapAsync` promise resolved: copy the padded mapping
    /// into tight pixels, present the frame and emit the statistics. The
    /// frame keeps its slot's padded layout and size even when a resize
    /// since superseded them; the presenter's gate drops it when a newer
    /// frame already arrived.
    ///
    /// A mapping from a superseded device generation is dropped unread: the
    /// texture, the buffer and the renderer behind it belonged to a device
    /// that no longer exists.
    #[allow(clippy::too_many_arguments)]
    fn complete_readback(
        &mut self,
        shared: &WebViewShared,
        domain: &WebDomain<S>,
        buffer: wgpu::Buffer,
        slot_index: usize,
        slots_generation: u64,
        device_generation: u64,
        size: PhysicalSize,
        padded_bytes_per_row: u32,
        submitted_ms: f64,
        result: Result<(), wgpu::BufferAsyncError>,
    ) {
        let ready = domain.lock_state().is_ready(device_generation);
        if !readback_is_current(self.generation, device_generation, ready) {
            // The frame's device is gone (or this worker has not adopted its
            // replacement). Nothing is presented and no second
            // `DEVICE_LOST` is emitted: the loss itself already reported
            // one. Only a successful map left the buffer mapped.
            if result.is_ok() {
                buffer.unmap();
            }
            return;
        }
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
            // The map failed against a ready device, so the buffer was never
            // mapped: unmapping it would be an error of its own.
            (shared.events)(RenderEvent::Error(RenderError::new(
                codes::DEVICE_LOST,
                format!("frame readback failed: {error}"),
            )));
            return;
        }
        let texel = TARGET_FORMAT.block_copy_size(None).unwrap_or(4) as usize;
        let tight = size.width as usize * texel;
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
        self.stats.render_scale = shared.control.render_scale();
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
    fn ensure_target(&mut self, device: &wgpu::Device, size: PhysicalSize) {
        if self.target.as_ref().is_some_and(|(_, _, old)| *old == size) {
            return;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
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
        let texel = TARGET_FORMAT.block_copy_size(None).unwrap_or(4).max(1);
        let padded_bytes_per_row =
            (size.width * texel).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        self.slots = self.options.build_slots(|| Slot {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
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

/// Records one pick texel/rectangle copy into the frame's encoder, taking a
/// pooled staging buffer of `bytes_per_texel` texels. Returns the buffer and
/// its padded row stride; `None` for an empty extent.
fn record_pick_copy(
    encoder: &mut wgpu::CommandEncoder,
    device: &wgpu::Device,
    pool: &mut Vec<wgpu::Buffer>,
    texture: &wgpu::Texture,
    origin: [u32; 2],
    size: PhysicalSize,
    bytes_per_texel: u32,
) -> Option<(wgpu::Buffer, u32)> {
    if size.is_empty() {
        return None;
    }
    let padded_bytes_per_row =
        (size.width * bytes_per_texel).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let required = u64::from(padded_bytes_per_row) * u64::from(size.height);
    let buffer = match pool.iter().position(|buffer| buffer.size() >= required) {
        Some(index) => pool.swap_remove(index),
        None => device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nsh-render web pick readback"),
            size: required,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        }),
    };
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: origin[0],
                y: origin[1],
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row),
                rows_per_image: Some(size.height),
            },
        },
        wgpu::Extent3d {
            width: size.width,
            height: size.height,
            depth_or_array_layers: 1,
        },
    );
    Some((buffer, padded_bytes_per_row))
}

/// The draw id encoded in a 1×1 R32Uint copy: 0 is "nothing here", and a
/// draw id of 0 is stored as 1.
fn decode_draw(size: PhysicalSize, bytes: &[u8]) -> Option<DrawId> {
    if size != PhysicalSize::new(1, 1) {
        return None;
    }
    let bytes = bytes.get(0..4)?;
    match u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) {
        0 => None,
        id => Some(DrawId(id - 1)),
    }
}

/// A box's id rectangle: non-zero ids, deduplicated and sorted ascending.
fn decode_draws(size: PhysicalSize, bytes: &[u8]) -> Vec<DrawId> {
    let texels = (size.width as usize).saturating_mul(size.height as usize);
    if texels == 0 || bytes.len() < texels * 4 {
        return Vec::new();
    }
    let mut ids: Vec<u32> = bytes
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

/// Rgba8Unorm normal: the shader encoded a unit vector as `n * 0.5 + 0.5`.
fn decode_normal(bytes: &[u8]) -> Option<[f32; 3]> {
    let bytes = bytes.get(0..4)?;
    let normal = [
        f32::from(bytes[0]) / 255.0 * 2.0 - 1.0,
        f32::from(bytes[1]) / 255.0 * 2.0 - 1.0,
        f32::from(bytes[2]) / 255.0 * 2.0 - 1.0,
    ];
    Some(normalize(normal))
}

/// Rg32Float: one `f32` per component.
fn decode_uv(bytes: &[u8]) -> Option<[f32; 2]> {
    let bytes = bytes.get(0..8)?;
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

impl<S: WebScene + Send + 'static> Runtime for WebSceneRuntime<S> {
    type Content = S;
    type Handle = WebHandle<S>;

    fn spawn(&self, scene: S, outlet: FrameOutlet, events: EventSink) -> WebHandle<S> {
        self.spawn_view(scene, outlet, events, None)
    }

    /// Stage 2: a source attached to the host's canvas pool renders into it
    /// instead of presenting readback frames through the outlet.
    fn spawn_with_targets(
        &self,
        scene: S,
        outlet: FrameOutlet,
        events: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> WebHandle<S> {
        self.spawn_view(scene, outlet, events, targets)
    }

    fn id(&self) -> u64 {
        self.inner.id
    }

    fn tick(&self, now: f64, interval: f64) {
        self.inner.ensure_started();
        for view in self.inner.live_views() {
            if view.shared.control.visible() {
                view.tick(&self.inner, now, interval);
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

    fn reports_frame_stats(&self) -> bool {
        // Every worker emits one authoritative snapshot per presented
        // frame; the presenter must not add a second.
        true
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
        // `device.lost` promise, which the installed callback turns into the
        // same recovery a real loss runs.
        let device = match &*self.inner.lock_state() {
            DeviceState::Ready { device, .. } => device.device.clone(),
            DeviceState::Failed(error) => {
                // The device never existed or recovery gave up: there is
                // nothing to destroy. Reading the cause keeps it in the
                // state's type for diagnostics.
                let _ = &error.message;
                return false;
            }
            _ => return false,
        };
        device.destroy();
        true
    }
}

impl<S: 'static> WebDomain<S> {
    /// Reports `deviceReady` to a view spawned after the first acquisition;
    /// a view spawned before it is covered by the completion broadcast.
    fn greet(&self, view: &Arc<WebView<S>>) {
        // Read the phase and release the domain lock before emitting: an
        // event callback may call back into the runtime.
        let greeting: Result<(u64, String, String), RenderError> = {
            let state = self.lock_state();
            match &*state {
                DeviceState::Ready { device, generation } => Ok((
                    *generation,
                    device.adapter_info.backend.to_str().to_owned(),
                    device.adapter_info.name.clone(),
                )),
                // A view spawned after the acquisition failed terminally
                // inherits that failure: without it the application would
                // wait forever for a `deviceReady` that never comes.
                DeviceState::Failed(error) => Err(error.clone()),
                _ => return,
            }
        };
        let (generation, backend, adapter) = match greeting {
            Ok(ready) => ready,
            Err(error) => {
                (view.shared.events)(RenderEvent::Error(error));
                return;
            }
        };
        (view.shared.events)(RenderEvent::Business {
            name: events::DEVICE_READY.into(),
            data: device_ready_json(
                self.id,
                &backend,
                &adapter,
                generation,
                view.shared.targets.is_some(),
            ),
        });
        view.shared.dirty.store(true, Ordering::Release);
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

    fn set_render_scale(&self, scale: f32) {
        self.view.shared.control.set_render_scale(scale);
    }

    fn resize(&self, size: PhysicalSize) {
        self.view.shared.control.set_size(size);
        self.view.shared.dirty.store(true, Ordering::Release);
    }

    fn reset(&self) {
        // The pending updates predate the reset and are stale by
        // definition; the application resends its props next. The web
        // runtime has no scene reset hook, so the workers' jobs are the
        // queue and the owed frame.
        self.view
            .shared
            .updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.view.shared.dirty.store(true, Ordering::Release);
    }

    fn recover(&self) {
        // A failed or never-started runtime gets another acquisition
        // attempt; a ready one simply draws the owed frame. Both are
        // non-blocking.
        self.domain.ensure_started();
        self.view.shared.dirty.store(true, Ordering::Release);
    }

    fn request_frame(&self) {
        // Mark the view dirty so the next tick presents, without the
        // start/rebuild work `recover` may do.
        self.view.shared.dirty.store(true, Ordering::Release);
    }

    fn shutdown(&self) {
        // The flag is the truth; the worker runs only from ticks and map
        // callbacks, so there is nothing to wake. A pending callback still
        // presents into the outlet; the presenter's sink drops it.
        self.view.shared.shutdown.store(true, Ordering::Release);
    }
}
