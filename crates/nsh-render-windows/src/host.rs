//! The NSH native-component host: delayed source attach, props and the
//! Direct2D/DirectComposition presenter wiring.

use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_platform_windows::{
    ComponentContext, NativeComponent, Placement, Wheel,
    windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
};
use nsh_render_component::{
    CaptureRequest, HostProp, PointerAdapter, PreSpawnMessage, PreSpawnQueue, forward_event,
    gated_frame_sink, keymap,
};
use nsh_render_core::{
    AlphaMode, AttachedView, ColorSpace, EventSink, Frame, FrameClock, FrameDelivery, FrameFormat,
    FrameOutlet, Modifiers, PhysicalSize, PresentMode, RenderError, RenderEvent, RenderInput,
    RenderStats, RenderUpdate, Renderer, Targets, TexturePool, ViewBinding,
    protocol::{CaptureCommand, capture_ready_json, codes, commands, events},
};
use serde_json::{Value as JsonValue, json};

#[cfg(feature = "readback-frames")]
use crate::capture::capture_frame;
use crate::clock::{DomainClockDriver, clock_for, release_clock};
use crate::composed::{ComposedPresenter, device_loss, device_removed};
#[cfg(feature = "readback-frames")]
use crate::presenter::CachedBitmap;
#[cfg(feature = "readback-frames")]
use crate::presenter::readback::frame_bitmap;
use crate::presenter::shared::{host_devices, make_snapshot, open_shared_pool};
use crate::presenter::{HostTargetSnapshot, PresenterState, draw_bitmap};
use crate::targets::{
    CpuGenerationPool, GenerationBacking, WindowsGenerationPool, WindowsTargetPool,
};
use nsh_platform_windows::windows::Win32::Graphics::DirectComposition::{
    IDCompositionDesktopDevice, IDCompositionVisual2,
};

/// The internal Windows native-component prop carrying the window's
/// points-to-pixels scale factor.
///
/// Upstream `nsh-platform-windows::Placement` intentionally carries physical
/// pixel bounds without a `scale` field (`longbridge/nsh#7852`). TSX apps using
/// `ts/render-component.ts` supply this prop automatically from
/// `currentWindow().state()?.scaleFactor ?? pixelRatio()`; pure Rust apps on
/// Windows may pass the same prop from `current_window().state()` falling back
/// to `pixel_ratio()`. When absent, the composed presenter falls back to its
/// `EnumWindows` DPI lookup.
pub const DISPLAY_SCALE_PROP: &str = "displayScale";

/// The closure that attaches the source's view, carrying the host's target
/// pool when the window's device could offer one.
type AttachFn = Box<dyn FnOnce(Option<Arc<dyn Targets>>) -> AttachedView>;

pub(crate) struct WindowsHost<S: Renderer> {
    /// Set false before the source's view shuts down: no frame callback may
    /// invalidate the window after that.
    alive: Arc<AtomicBool>,
    /// The newest delivery the source's callback accepted, taken by the
    /// next `draw`. Holding the delivery holds the frame's release lease;
    /// replacing or consuming it is the release the source waits on.
    latest: Arc<Mutex<Option<FrameDelivery>>>,
    /// Deliveries replaced by a newer one before any paint took them: the
    /// newest frame wins rather than the window queueing to catch up. The
    /// sink runs on the source's thread, so this is an atomic it can report
    /// without touching the presenter's state.
    superseded: Arc<AtomicU64>,
    /// `draw`'s side: the trait hands out `&self` there, so the cached
    /// bitmap, the resize bookkeeping and the capture request live in a
    /// cell, touched from the window's thread only.
    state: RefCell<PresenterState>,
    /// The source's clock (one thread per driven source, shared by its
    /// viewports) and the id `Drop` releases it by. A pushing source owns
    /// its loop and has no clock here.
    clock: Option<Arc<DomainClockDriver>>,
    source_id: u64,
    /// The mouse the window's views forwarded, as the scene hears it.
    pointer: RefCell<PointerAdapter>,
    /// Whether the window composes the viewport instead of drawing it into
    /// its own surface. `NSH_RENDER_NO_COMPOSE` keeps the drawn path.
    compose: bool,
    /// The viewport's content when it is composed, made by the first
    /// placement: the visuals the window stacks and the surface they show.
    composed: RefCell<Option<ComposedPresenter>>,
    /// The host-owned shared-texture slots a stage 2 source renders into,
    /// made by the first paint once the window's device is live. Torn down
    /// with the host so a late acquire hands out nothing.
    targets: RefCell<Option<WindowsTargetPool>>,
    /// The renderer this viewport belongs to, kept so the first
    /// `draw` can pin it to the host's adapter before any device exists.
    source: Arc<S>,
    /// The viewport's render scale: the physical extent is
    /// `logical × display_scale × render_scale` and the scene sees the
    /// effective product.
    render_scale: Cell<f32>,
    /// The window's points-to-pixels display scale supplied by the
    /// [`DISPLAY_SCALE_PROP`] prop (`currentWindow().state()?.scaleFactor ??
    /// pixelRatio()`), or `None` when not supplied (in which case the composed
    /// presenter falls back to [`crate::composed::window_scale`]).
    display_scale: Cell<Option<f32>>,
    /// The viewport's visibility as last reported to its attached source.
    /// A view starts visible (the source's default), and the composed
    /// presenter is visible while placed: a `placed(None)` — the window
    /// minimizing or hiding, which clears its composition placements —
    /// forwards one `set_visible(false)` to the source.
    reported_visible: Cell<bool>,
    /// The granted alpha mode, for the Direct2D bitmaps the presenter makes.
    alpha: AlphaMode,
    /// Whether the granted target is HDR (an extended-linear-sRGB
    /// half-float swap chain and shared texture).
    hdr: bool,
    /// Whether this host emits [`RenderEvent::Stats`] for stage 2 frames.
    ///
    /// A worker-backed source reports its own once per presented frame (the
    /// wgpu backend), while a CPU source depends on the presenter; the
    /// source's declaration decides, exactly as the macOS presenter does.
    reports_stats: bool,
    /// Everything needed to attach the source's view, taken by the first
    /// `draw`: the host adapter's LUID is only knowable from a live device
    /// context, so the view — and with it the source's device — starts on
    /// the first paint, not at registration.
    attach: RefCell<Option<AttachFn>>,
    /// The attached view, once the first `draw` made it.
    attached: RefCell<Option<AttachedView>>,
    /// Capture requests waiting for the next frame the window takes. The
    /// answer is one `captureReady` (or `error`) per request.
    captures: RefCell<Vec<CaptureCommand>>,
    /// Source-bound messages received before the view existed, replayed
    /// in order right after the attach.
    pending: RefCell<PreSpawnQueue>,
    /// Set once the pending queue overflow was reported.
    pending_overflow_warned: bool,
    /// The host's event sink, used to report a pre-attach overflow with the
    /// same protocol events as the source.
    events: EventSink,
    /// The window this viewport belongs to: a driven source's clock ticks
    /// on paints, so the composed path keeps one in flight while it shows.
    context: ComponentContext,
}

/// What one `consume` turn saw of the window's device.
pub(crate) enum ConsumeOutcome {
    /// The device is usable (or no device-loss signal was seen).
    Healthy,
    /// A stage saw a device-loss HRESULT: the caller rebuilds its device.
    DeviceLost(RenderError),
}

/// What one shared frame reached the window's own snapshot as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prepared {
    /// Copied into the snapshot: it may be drawn and captured.
    Shown,
    /// The producer's fence had not been reached: the frame was released
    /// unread and nothing may be captured from it.
    FencePending,
    /// No device, pool, snapshot or slot could take the frame.
    Unavailable,
}

impl<S: Renderer> WindowsHost<S> {
    pub(crate) fn new(context: ComponentContext, source: Arc<S>) -> Self {
        let capabilities = source.capabilities();
        let alive = Arc::new(AtomicBool::new(true));
        let latest: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
        let superseded = Arc::new(AtomicU64::new(0));
        let frame_sink = gated_frame_sink(alive.clone(), {
            let context = context.clone();
            let latest = latest.clone();
            let superseded = superseded.clone();
            move |delivery: FrameDelivery| {
                let previous = latest
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .replace(delivery);
                if previous.is_some() {
                    // The window had not painted that frame yet: the newest
                    // wins, and the one it replaced is counted as skipped.
                    superseded.fetch_add(1, Ordering::Relaxed);
                }
                drop(previous);
                context.redraw();
            }
        });
        let event_sink = forward_event({
            let context = context.clone();
            move |name, data| context.emit(name, data)
        });
        let events = event_sink.clone();
        let attach = {
            let source = source.clone();
            // The size and scale the attach binds are placeholders: the
            // first `consume` reports the window's real ones, as it does
            // for every later change. The host's target pool, when the
            // window's device can offer one, is passed in by `ensure_worker`.
            move |targets: Option<Arc<dyn Targets>>| {
                source.attach(ViewBinding {
                    // The outlet's credits are the depth of the pool the
                    // backend builds, so a pushing source's backpressure
                    // matches it.
                    outlet: FrameOutlet::with_credits(frame_sink, source.outlet_credits()),
                    events: event_sink,
                    size: PhysicalSize::new(1, 1),
                    scale: 1.0,
                    targets,
                })
            }
        };
        // One clock per driven source: every viewport of a source must feed
        // the workers the same time base, or the rate window and the tick
        // interval of one viewport would see another's epochs. The thread
        // stops with the last viewport of the source and is never joined,
        // so dropping a viewport never blocks the window. A pushing source
        // owns its loop and is never ticked.
        let source_id = source.id();
        let clock = match source.clock() {
            FrameClock::Driven => Some(clock_for(&source)),
            _ => None,
        };
        // `NSH_RENDER_CAPTURE` writes one presented frame as a PNG: with no
        // desktop session it is the only way to verify a real run.
        // `NSH_RENDER_CAPTURE_AFTER=<serial>` delays the capture past the
        // first frames (default 8), so a run can capture a settled or a
        // recovered viewport instead of the startup one.
        let capture = CaptureRequest::from_env();
        let pending_capacity = source.update_capacity();
        // Only a source that does not report its own per-frame statistics
        // depends on the presenter; a worker-backed source does (wgpu).
        let reports_stats = !source.reports_frame_stats();
        Self {
            alive,
            latest,
            superseded,
            clock,
            source_id,
            pointer: RefCell::new(PointerAdapter::new()),
            compose: std::env::var_os("NSH_RENDER_NO_COMPOSE").is_none(),
            composed: RefCell::new(None),
            targets: RefCell::new(None),
            state: RefCell::new(PresenterState {
                capture,
                ..PresenterState::default()
            }),
            source,
            render_scale: Cell::new(nsh_render_component::control::DEFAULT_RENDER_SCALE),
            display_scale: Cell::new(None),
            reported_visible: Cell::new(true),
            alpha: capabilities.alpha,
            hdr: capabilities.color_space == ColorSpace::Hdr,
            reports_stats,
            attach: RefCell::new(Some(Box::new(attach))),
            attached: RefCell::new(None),
            captures: RefCell::new(Vec::new()),
            pending: RefCell::new(PreSpawnQueue::new(pending_capacity)),
            pending_overflow_warned: false,
            events,
            context,
        }
    }

    /// Reports one event through the host's sink: the composed presenter's
    /// device-loss recovery reports its errors here, with the same protocol
    /// events a source's worker uses.
    pub(crate) fn report(&self, event: RenderEvent) {
        (self.events)(event);
    }

    /// Asks the window for one paint. The composed presenter's recovery uses
    /// it so a pushing or paused source (which may never paint on its own)
    /// still gets its next rebuild attempt.
    pub(crate) fn request_redraw(&self) {
        self.context.redraw();
    }

    /// Asks the window for one paint after `delay`. The wait runs on its own
    /// short-lived thread: the window thread is never blocked, and the
    /// recovery backoff still expires.
    pub(crate) fn redraw_after(&self, delay: Duration) {
        let context = self.context.clone();
        let _ = std::thread::spawn(move || {
            std::thread::sleep(delay);
            context.redraw();
        });
    }

    /// The viewport's render scale: the multiplier the composed presenter
    /// applies to its placement size.
    pub(crate) fn render_scale(&self) -> f32 {
        self.render_scale.get()
    }

    /// The window's display scale from [`DISPLAY_SCALE_PROP`], when supplied.
    pub(crate) fn display_scale(&self) -> Option<f32> {
        self.display_scale.get()
    }

    /// Whether the granted target is HDR.
    pub(crate) fn hdr(&self) -> bool {
        self.hdr
    }

    /// Attaches the source's view on the first `draw`: the host adapter's
    /// LUID is only knowable from the live device context, and the source
    /// must be pinned to it before the view creates a device. A pin that
    /// disagrees with an earlier viewport's keeps the device where it is;
    /// this viewport's frames then take the readback path (a shared texture
    /// cannot cross adapters).
    ///
    /// The host-owned target pool is built here, before the attach, so the
    /// source's [`ViewBinding::targets`] is live from the first device it
    /// creates and its `adapter_luid()` already names the host's adapter.
    pub(crate) fn ensure_worker(&self, dc: &ID2D1DeviceContext, size: PhysicalSize) {
        if self.attached.borrow().is_some() {
            return;
        }
        let Some(attach) = self.attach.borrow_mut().take() else {
            return;
        };
        let devices = host_devices(dc);
        let mut targets: Option<Arc<dyn Targets>> = None;
        match devices.as_ref() {
            Some(host) => {
                let pinned = self.source.pin_adapter(host.luid);
                if pinned != host.luid {
                    log::warn!(
                        "nsh-render-windows: the host adapter {:?} differs from the source's \
                         pinned adapter {pinned:?}; this viewport presents through CPU readback",
                        host.luid
                    );
                }
                if let Some(pool) = self.build_targets(host, size) {
                    targets = Some(Arc::new(pool.clone()));
                    *self.targets.borrow_mut() = Some(pool);
                }
            }
            None => log::warn!(
                "nsh-render-windows: cannot read the host adapter's LUID; shared-texture \
                 presentation stays disabled for this viewport"
            ),
        }
        let attached = attach(targets);
        let (pending, dropped) = {
            let mut queue = self.pending.borrow_mut();
            let messages = queue.drain();
            (messages, queue.dropped())
        };
        for message in pending {
            deliver_message(&attached, message);
        }
        if dropped > 0 {
            // The window never painted while the queue filled: report the
            // episode once, with the same event the source's latch uses.
            (self.events)(RenderEvent::Business {
                name: events::OVERLOAD_RECOVERED.into(),
                data: json!({ "dropped": dropped }),
            });
        }
        // A view attached after the host learned the window was hidden
        // starts hidden; the common visible case needs no notification
        // because a fresh source view is visible by default.
        sync_visibility(&self.reported_visible, &attached);
        *self.attached.borrow_mut() = Some(attached);
    }

    /// Builds the host-owned target pool for `host` at `size`, or `None`
    /// when the allocation fails (the source then keeps its own
    /// presentation memory).
    ///
    /// A CPU source gets host-owned pixel buffers and a GPU source shared
    /// textures; [`WindowsTargetPool::new`] picks the backing from the
    /// source's preferred presentation mode.
    fn build_targets(
        &self,
        host: &crate::presenter::HostDevices,
        size: PhysicalSize,
    ) -> Option<WindowsTargetPool> {
        let redraw: Arc<dyn Fn() + Send + Sync> = {
            let context = self.context.clone();
            Arc::new(move || context.redraw())
        };
        WindowsTargetPool::new(
            self.source.target_hint(),
            self.source.capabilities(),
            size,
            host,
            self.alive.clone(),
            redraw,
        )
    }

    /// Delivers a source-bound message, or queues it for the attach replay
    /// when the first `draw` has not attached the view yet.
    fn deliver(&mut self, message: PreSpawnMessage) {
        // A capture is the host's to answer, not the view's: hold it until
        // the next frame arrives, independently of the attach.
        if let PreSpawnMessage::Capture(command) = message {
            self.captures.borrow_mut().push(command);
            return;
        }
        match self.attached.get_mut() {
            Some(attached) => deliver_message(attached, message),
            None => {
                if !self.pending.borrow_mut().push(message) && !self.pending_overflow_warned {
                    self.pending_overflow_warned = true;
                    let capacity = self.source.update_capacity();
                    log::warn!(
                        "nsh-render-windows: the window never painted and {capacity} messages \
                         are queued; dropping further ones until the first draw"
                    );
                    (self.events)(RenderEvent::Error(RenderError::new(
                        codes::QUOTA_EXCEEDED,
                        format!(
                            "the pre-spawn render queue is full ({capacity}); further messages \
                             are dropped until the first draw"
                        ),
                    )));
                }
            }
        }
    }

    /// Keeps `state.host` on the window's current D3D11 device set. NSH
    /// recreates its devices after a device loss, and a pool opened on the old
    /// one cannot be drawn through the new one: a replacement asks the worker
    /// for a fresh pool and drops the readback bitmap that device made.
    fn track_host(&self, dc: &ID2D1DeviceContext, state: &mut PresenterState) {
        let Some(fresh) = host_devices(dc) else {
            if !state.host_warned {
                state.host_warned = true;
                log::warn!(
                    "nsh-render-windows: cannot reach the window's D3D11 device; a shared \
                     texture cannot be presented here"
                );
            }
            if let Some(open) = state.shared.take() {
                open.pool.reject(true);
            }
            state.host_target = None;
            state.host = None;
            return;
        };
        // The adapter can remove a device while operations against it still
        // succeed. The remove reason is the ground truth, and the composed
        // presenter takes it after this turn to rebuild its own device.
        if let Some(cause) = device_removed(&fresh) {
            state.device_lost = Some(cause);
        }
        let replaced = state
            .host
            .as_ref()
            .is_some_and(|old| old.identity != fresh.identity);
        if replaced {
            if let Some(open) = state.shared.take() {
                open.pool.reject(true);
            }
            state.bitmap = None;
            state.host_target = None;
            log::warn!(
                "nsh-render-windows: the window's D3D11 device was replaced; re-handshaking the \
                 shared texture pool"
            );
        }
        state.host = Some(fresh);
    }

    /// Adopts one arriving shared frame: opens its pool when new, copies the
    /// frame into the window's own snapshot and releases the worker's slot in
    /// the same submission.
    ///
    /// The copy is what makes the release early. The shared texture is read by
    /// that copy alone, so the worker may render into it again from its next
    /// tick; holding the slot until a newer frame replaced it cost about three
    /// vsyncs of turnaround, which the default three slots could not cover —
    /// the viewport rendered 53 frames a second instead of 60. Opening every
    /// slot the pool carries is what lets a deeper pool actually help here.
    ///
    /// Returns whether the frame reached the window's snapshot: only
    /// [`Prepared::Shown`] may be drawn or captured. A frame whose producer
    /// fence was not reached is released unread and counted as a skip; every
    /// other outcome is a frame the presenter never had a device for, which
    /// the existing handshake already reports and retries.
    #[allow(clippy::too_many_arguments)]
    fn prepare_shared(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut PresenterState,
        pool: &Arc<dyn TexturePool>,
        slot: usize,
        value: u64,
        size: PhysicalSize,
        scale: f32,
    ) -> Prepared {
        let Some(host) = state.host.as_ref() else {
            // No device to open, copy or draw on: the pool cannot be consumed
            // here, so the worker should rebuild one once the device is back.
            pool.reject(true);
            return Prepared::Unavailable;
        };
        if state
            .shared
            .as_ref()
            .is_none_or(|open| !Arc::ptr_eq(&open.pool, pool))
        {
            // Adoption is the one stage that is not per frame: a pool is
            // opened when it first arrives and when a device replacement
            // re-handshakes it, so its average belongs to those opens.
            let adopt_at = Instant::now();
            state.shared = open_shared_pool(host, pool);
            state.stages.adopt.record(adopt_at.elapsed());
        }
        let Some(open) = state.shared.as_mut() else {
            return Prepared::Unavailable;
        };
        if !Arc::ptr_eq(&open.pool, pool) {
            // A pool the window already refused: its late frames are dropped.
            return Prepared::Unavailable;
        }
        let current = open
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.size == size && snapshot.scale == scale);
        if !current {
            open.snapshot = make_snapshot(host, dc, size, scale, pool.format(), self.alpha);
            if open.snapshot.is_none() {
                // Without a snapshot the frame cannot be shown at all: a fresh
                // pool ends in CPU readback if the window still cannot make
                // one.
                pool.reject(true);
                return Prepared::Unavailable;
            }
        }
        let Some(snapshot) = &open.snapshot else {
            return Prepared::Unavailable;
        };
        let Some(source) = open.textures.get(slot) else {
            return Prepared::Unavailable;
        };
        // The copy must see the worker's writes. The producer signals the
        // frame's fence after submitting them, so a delivered frame is
        // normally complete already; asking first means the presenter never
        // queues an unsatisfied GPU wait behind the worker's queue. An
        // incomplete frame is dropped unread (newest wins) and its slot is
        // released at once, so the source never waits on this window.
        let wait_at = Instant::now();
        // SAFETY: a query on the live shared fence.
        if unsafe { open.produced.GetCompletedValue() } < value {
            if let Err(error) = unsafe { host.ctx4.Signal(&open.consumed, value) } {
                if let Some(cause) = device_loss(&error) {
                    state.device_lost = Some(cause);
                }
                log::warn!("nsh-render-windows: cannot release a skipped frame: {error}");
            }
            state.stages.wait.record(wait_at.elapsed());
            return Prepared::FencePending;
        }
        // A satisfied wait is a GPU-side no-op; keeping it states the same
        // ordering the copy relies on without ever blocking.
        if let Err(error) = unsafe { host.ctx4.Wait(&open.produced, value) } {
            if let Some(cause) = device_loss(&error) {
                state.device_lost = Some(cause);
            }
            log::warn!("nsh-render-windows: cannot wait for a shared frame: {error}");
            pool.reject(true);
            return Prepared::Unavailable;
        }
        // SAFETY: two live RGBA8 textures of the frame's size on the window's
        // device; the shared one is only read here. The copy reports failures
        // on the device's remove reason, which the identity check picks up.
        unsafe { host.imm.CopyResource(&snapshot.texture, source) };
        // The signal follows the copy in the same submission, so the worker
        // cannot render into the slot before this window stopped reading it.
        if let Err(error) = unsafe { host.ctx4.Signal(&open.consumed, value) } {
            if let Some(cause) = device_loss(&error) {
                state.device_lost = Some(cause);
            }
            log::warn!("nsh-render-windows: cannot release a shared frame: {error}");
        }
        state.stages.wait.record(wait_at.elapsed());
        Prepared::Shown
    }

    /// Adopts one stage 2 host-owned frame into the window's snapshot.
    ///
    /// A shared-texture frame is waited on through its produced fence and
    /// copied on the GPU; a CPU frame is uploaded with one synchronous
    /// `UpdateSubresource`. Both release the slot so the source can render
    /// its next frame.
    ///
    /// Returns whether the frame reached the snapshot; only
    /// [`Prepared::Shown`] may be drawn or captured. A stale device or an
    /// unavailable pool releases the slot without presenting it.
    fn prepare_target(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut PresenterState,
        pending: &crate::targets::PendingSubmission,
        scale: f32,
    ) -> Prepared {
        match &pending.pool {
            GenerationBacking::Shared(pool) => {
                self.prepare_shared_target(dc, state, pool, pending.slot, pending.value, scale)
            }
            GenerationBacking::Cpu(pool) => {
                self.prepare_cpu_target(dc, state, pool, pending.slot, scale)
            }
        }
    }

    /// Adopts one stage 2 shared-texture frame: waits for its produced fence
    /// on the GPU, copies the shared texture into the window's snapshot and
    /// releases the slot, all in the same submission.
    fn prepare_shared_target(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut PresenterState,
        pool: &Arc<WindowsGenerationPool>,
        slot: usize,
        value: u64,
        scale: f32,
    ) -> Prepared {
        let Some(host) = state.host.as_ref() else {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        };
        // A frame of a device the window no longer draws on cannot be copied
        // here; release its slot and let the worker's next generation take
        // over.
        if pool.device_identity() != host.identity as usize {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        }
        let size = pool.size();
        let format = pool.format();
        let current = state.host_target.as_ref().is_some_and(|target| {
            target.snapshot.size == size
                && target.snapshot.scale == scale
                && target.format == format
        });
        if !current {
            state.host_target = make_snapshot(host, dc, size, scale, format, self.alpha)
                .map(|snapshot| HostTargetSnapshot { snapshot, format });
            if state.host_target.is_none() {
                pool.release_slot(slot);
                return Prepared::Unavailable;
            }
        }
        let Some(target) = state.host_target.as_ref() else {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        };
        let Some(source) = pool.texture(slot) else {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        };
        let wait_at = Instant::now();
        // The wait is queued on the window's queue: it blocks the GPU, never
        // the window thread, until the source's frame writes are submitted.
        if let Err(error) = pool.wait_produced(&host.ctx4, value) {
            if let Some(cause) = device_loss(&error) {
                state.device_lost = Some(cause);
            }
            log::warn!("nsh-render-windows: cannot wait for a host target frame: {error}");
            pool.release_slot(slot);
            return Prepared::Unavailable;
        }
        // SAFETY: two live textures of the same extent and format on the
        // window's device; the shared one is only read here.
        unsafe { host.imm.CopyResource(&target.snapshot.texture, source) };
        // The consumed signal follows the copy in the same submission, so
        // the source cannot render into the slot before the window stopped
        // reading it. Recording the value lets the slot come back as soon as
        // the GPU passes the signal, without a CPU wait.
        if let Err(error) = pool.signal_consumed(&host.ctx4, value) {
            if let Some(cause) = device_loss(&error) {
                state.device_lost = Some(cause);
            }
            log::warn!("nsh-render-windows: cannot release a host target frame: {error}");
        }
        pool.mark_consumed(slot, value);
        state.stages.wait.record(wait_at.elapsed());
        Prepared::Shown
    }

    /// Adopts one stage 2 CPU frame: uploads the slot's pre-written RGBA8
    /// rows into the window's snapshot with one synchronous
    /// `UpdateSubresource`, then frees the slot before returning.
    ///
    /// The upload is the whole hand-off — not a `CopyResource` from another
    /// texture — so the snapshot is filled exactly as the D3D11 shared path
    /// fills it, and the existing draw, capture and skip accounting apply
    /// unchanged.
    fn prepare_cpu_target(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut PresenterState,
        pool: &Arc<CpuGenerationPool>,
        slot: usize,
        scale: f32,
    ) -> Prepared {
        let Some(host) = state.host.as_ref() else {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        };
        // A frame of a device the window no longer draws on cannot be
        // uploaded here; release its slot and let the source's next
        // generation take over.
        if pool.device_identity() != host.identity as usize {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        }
        let size = pool.size();
        let format = pool.format();
        let current = state.host_target.as_ref().is_some_and(|target| {
            target.snapshot.size == size
                && target.snapshot.scale == scale
                && target.format == format
        });
        if !current {
            state.host_target = make_snapshot(host, dc, size, scale, format, self.alpha)
                .map(|snapshot| HostTargetSnapshot { snapshot, format });
            if state.host_target.is_none() {
                pool.release_slot(slot);
                return Prepared::Unavailable;
            }
        }
        let Some(target) = state.host_target.as_ref() else {
            pool.release_slot(slot);
            return Prepared::Unavailable;
        };
        // The upload borrows the slot's pixels only for the synchronous
        // copy; `with_slot_pixels` frees the slot before it returns, so the
        // source can render its next frame immediately.
        let uploaded = pool.with_slot_pixels(slot, |pixels, row_pitch| {
            // SAFETY: `pixels` is the slot's pre-allocated buffer of
            // `row_pitch * height` bytes — `CpuGenerationPool::build`
            // validated that product and allocates exactly it — and
            // `target.snapshot.texture` is a live `Rgba8` texture of the
            // same `size` on the window's device. `UpdateSubresource`
            // copies the rows synchronously into the driver's resource and
            // returns before the borrow ends, so no read outlives `pixels`.
            unsafe {
                host.imm.UpdateSubresource(
                    &target.snapshot.texture,
                    0,
                    None,
                    pixels.as_ptr().cast(),
                    row_pitch,
                    0,
                );
            }
        });
        if uploaded {
            Prepared::Shown
        } else {
            Prepared::Unavailable
        }
    }

    /// Answers every pending capture from the stage 2 frame the window just
    /// took; the snapshot holds the exact pixels the window shows.
    fn take_target_captures(&self, state: &mut PresenterState, serial: u64) {
        let Some(target) = state.host_target.as_ref() else {
            return;
        };
        let Some(host) = state.host.as_ref() else {
            return;
        };
        let captured = || {
            crate::capture::capture_texture(
                host,
                &target.snapshot.texture,
                target.snapshot.size,
                target.format,
                self.alpha,
            )
        };
        // The one-shot environment dump takes the first frame it matches.
        if let Some(capture) = state.capture.take_if(|capture| capture.wants(serial)) {
            match captured() {
                Ok(png) => match std::fs::write(capture.path(), &png) {
                    Ok(()) => log::info!(
                        "nsh-render-windows: wrote the frame capture to {}",
                        capture.path().display()
                    ),
                    Err(error) => {
                        log::warn!("cannot write {}: {error}", capture.path().display())
                    }
                },
                Err(error) => log::warn!("{error}"),
            }
        }
        let commands: Vec<CaptureCommand> = self.captures.borrow_mut().drain(..).collect();
        for command in commands {
            match captured() {
                Ok(png) => self.emit_capture(
                    command,
                    target.snapshot.size.width,
                    target.snapshot.size.height,
                    &png,
                ),
                Err(error) => self.report(RenderEvent::Error(error)),
            }
        }
    }

    /// Reports the statistics of one stage 2 frame the window took.
    ///
    /// A shared-texture frame reaches the screen zero-copy; a CPU frame is
    /// uploaded from its host-owned pixels, so it reports [`PresentMode::Upload`]
    /// and the uploaded byte count exactly as a stage 1 CPU source's shared
    /// frame does. Only a source that does not report its own statistics
    /// reaches here, so a worker-backed source never double-reports.
    fn emit_target_stats(
        &self,
        state: &PresenterState,
        pending: &crate::targets::PendingSubmission,
    ) {
        let (size, format, cpu) = match &pending.pool {
            GenerationBacking::Shared(pool) => (pool.size(), pool.format(), false),
            GenerationBacking::Cpu(pool) => (pool.size(), pool.format(), true),
        };
        let mut stats =
            target_frame_stats(size, format, cpu, pending.serial, pending.source_generation);
        stats.present_skipped = state.present_skipped + self.superseded.load(Ordering::Relaxed);
        stats.present_skipped_not_ready = state.present_skipped_not_ready;
        stats.present_skipped_compositor = state.present_skipped_compositor;
        stats.render_scale = self.render_scale.get();
        (self.events)(RenderEvent::Stats(stats));
    }

    /// Takes the newest delivered frame as `state`'s content at `physical`
    /// pixels and `scale`: the readback bitmap, or the source's shared frame
    /// copied into the window's own snapshot, which releases the slot.
    ///
    /// `compositor_blocked` says the window cannot present another frame
    /// this turn (its swap chain has no frame-latency token). The frame is
    /// still taken and its slot released — the source must never wait on a
    /// slow compositor — but it is counted as skipped rather than shown.
    pub(crate) fn consume(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut PresenterState,
        physical: PhysicalSize,
        scale: f32,
        compositor_blocked: bool,
    ) -> ConsumeOutcome {
        let resized = (physical, scale.to_bits());
        self.track_host(dc, state);
        // The stage 2 pool follows the window's device and extent. A rebuilt
        // generation bumps its number here, before the source is resized, so
        // the next acquire reports the new extent; a device replacement is
        // detected by the identity comparison inside.
        if let (Some(host), Some(targets)) = (state.host.as_ref(), self.targets.borrow().as_ref()) {
            targets.resize_or_rebuild(host, physical);
        }
        if state.resized != Some(resized) {
            if let Some(attached) = self.attached.borrow().as_ref() {
                attached.view.set_scale_factor(scale);
                attached.view.resize(physical);
            }
            state.resized = Some(resized);
        }
        // A stage 2 frame the worker submitted is this paint's content. A
        // stage 1 delivery that also arrived (a source that ignored the
        // pool) is released rather than drawn, so no credit is held.
        let pending = self
            .targets
            .borrow()
            .as_ref()
            .and_then(WindowsTargetPool::take_pending);
        if let Some(pending) = pending {
            drop(self.latest.lock().unwrap_or_else(|e| e.into_inner()).take());
            let prepared = self.prepare_target(dc, state, &pending, scale);
            if prepared == Prepared::Shown {
                if compositor_blocked {
                    // The slot's copy and its consumed signal are already
                    // queued; the frame is simply not shown this turn.
                    state.present_skipped += 1;
                    state.present_skipped_compositor += 1;
                } else {
                    self.take_target_captures(state, pending.serial);
                }
            } else {
                state.present_skipped += 1;
            }
            if self.reports_stats {
                self.emit_target_stats(state, &pending);
            }
            return consume_outcome(state);
        }
        // The newest delivered frame becomes what the next frame shows. A
        // device restart changes the generation: the old generation's content
        // is dropped first, so a failed hand-over never shows it. The
        // delivery is dropped at the end of this call: that drop is the
        // release a renderer's backpressure waits on.
        let delivery = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(delivery) = delivery else {
            return consume_outcome(state);
        };
        // A stage 1 frame is now the window's content: a stage 2 snapshot
        // from an earlier path must not stay in front of it.
        state.host_target = None;
        // Whether the frame is ready to be drawn and captured. Only a shared
        // frame that reached the window's snapshot may be captured: the
        // previous frame's snapshot is not this frame's pixels.
        let mut not_ready = false;
        let mut prepared = false;
        match &delivery.frame {
            #[cfg(feature = "readback-frames")]
            Frame::Readback(frame) => {
                if state
                    .bitmap
                    .as_ref()
                    .is_some_and(|cached| cached.generation != delivery.generation())
                {
                    state.bitmap = None;
                }
                // A readback frame means the worker presents through the CPU: a
                // pool opened earlier is dead (the worker rebuilt it) and must
                // not be redrawn.
                state.shared = None;
                if let Some(bitmap) = frame_bitmap(dc, frame, scale, self.alpha) {
                    state.bitmap = Some(CachedBitmap {
                        bitmap,
                        generation: delivery.generation(),
                    });
                }
                // The pixels are in the frame itself, so a capture can
                // encode them even when the cached bitmap could not be made.
                prepared = true;
                let capture = state
                    .capture
                    .take_if(|capture| capture.wants(delivery.serial()));
                if let Some(capture) = capture {
                    capture_frame(capture.path(), frame);
                }
            }
            Frame::Shared(shared) => {
                // The previous generation's readback bitmap is stale once a
                // shared frame arrives.
                state.bitmap = None;
                // A capture reads the window's own snapshot through a
                // one-shot staging copy, so a shared frame is captured like
                // any other: nothing needs a readback pool.
                match self.prepare_shared(
                    dc,
                    state,
                    &shared.pool,
                    shared.slot,
                    shared.value,
                    shared.size,
                    scale,
                ) {
                    Prepared::Shown => prepared = true,
                    // The producer had not finished: the slot was released
                    // unread, which is this turn's skip.
                    Prepared::FencePending => not_ready = true,
                    Prepared::Unavailable => {}
                }
            }
            _ => {}
        }
        // This frame was taken (its slot is released) but cannot be shown.
        // One reason per frame, with the frame's own fence taking precedence:
        // it says the pixels were not safe to read, which is the more
        // specific fact when the compositor was also behind.
        if not_ready {
            state.present_skipped += 1;
            state.present_skipped_not_ready += 1;
        } else if compositor_blocked {
            state.present_skipped += 1;
            state.present_skipped_compositor += 1;
        }
        // A capture is one-shot: it takes the newest frame's pixels while
        // the window holds them (the snapshot copy for a shared frame, the
        // readback pixels in a test build) and answers with `captureReady`.
        // A frame that did not reach the snapshot leaves the request queued:
        // the next frame answers it, never a stale mismatched one.
        if prepared && !not_ready {
            // The `NSH_RENDER_CAPTURE` dump of a shared frame reads the
            // window's own snapshot through a one-shot staging copy: it is
            // the exact pixels the window shows and needs no readback pool.
            if let Frame::Shared(shared) = &delivery.frame
                && let Some(capture) = state
                    .capture
                    .take_if(|capture| capture.wants(delivery.serial()))
            {
                let captured = match state.host.as_ref().zip(
                    state
                        .shared
                        .as_ref()
                        .and_then(|open| open.snapshot.as_ref()),
                ) {
                    Some((host, snapshot)) => crate::capture::capture_texture(
                        host,
                        &snapshot.texture,
                        snapshot.size,
                        shared.pool.format(),
                        self.alpha,
                    ),
                    None => Err(RenderError::invalid(
                        "capture: the window has no frame snapshot yet",
                    )),
                };
                match captured {
                    Ok(png) => match std::fs::write(capture.path(), &png) {
                        Ok(()) => log::info!(
                            "nsh-render-windows: wrote the frame capture to {}",
                            capture.path().display()
                        ),
                        Err(error) => {
                            log::warn!("cannot write {}: {error}", capture.path().display())
                        }
                    },
                    Err(error) => log::warn!("{error}"),
                }
            }
            self.take_captures(state, &delivery.frame);
        }
        // The presenter is the ground truth of how this frame reached the
        // screen: a CPU source's shared frame is the framework's upload, a
        // GPU source's is the shared texture, and a readback build's is the
        // CPU copy.
        // A shared HDR texture is two bytes per channel; a readback frame is
        // always RGBA8.
        let bytes_per_texel = match &delivery.frame {
            Frame::Shared(shared) => shared.pool.format().bytes_per_texel(),
            _ => 4,
        };
        let mut stats = frame_stats(
            &delivery.frame,
            delivery.serial(),
            delivery.generation(),
            delivery.frame.size(),
            bytes_per_texel,
        );
        // What this window dropped rather than waited for: the present-side
        // policies below, plus the deliveries a newer frame replaced before
        // any paint took them (counted on the source's thread).
        let superseded = self.superseded.load(Ordering::Relaxed);
        stats.present_skipped = state.present_skipped + superseded;
        stats.present_skipped_not_ready = state.present_skipped_not_ready;
        stats.present_skipped_compositor = state.present_skipped_compositor;
        stats.render_scale = self.render_scale.get();
        (self.events)(RenderEvent::Stats(stats));
        consume_outcome(state)
    }

    /// Answers every pending capture from the frame the window just took.
    ///
    /// A shared frame is captured from the window's own snapshot texture
    /// through a one-shot staging copy; a test build's readback frame is
    /// encoded straight from its pixels. Each request gets exactly one
    /// `captureReady` (written to `path`, or carried as base64 PNG bytes) or
    /// one `error`.
    fn take_captures(&self, state: &PresenterState, frame: &Frame) {
        let commands: Vec<CaptureCommand> = self.captures.borrow_mut().drain(..).collect();
        for command in commands {
            let captured = match frame {
                Frame::Shared(shared) => {
                    let Some((host, snapshot)) = state.host.as_ref().zip(
                        state
                            .shared
                            .as_ref()
                            .and_then(|open| open.snapshot.as_ref()),
                    ) else {
                        self.report(RenderEvent::Error(RenderError::invalid(
                            "capture: the window has no frame snapshot yet",
                        )));
                        continue;
                    };
                    crate::capture::capture_texture(
                        host,
                        &snapshot.texture,
                        snapshot.size,
                        shared.pool.format(),
                        self.alpha,
                    )
                }
                #[cfg(feature = "readback-frames")]
                Frame::Readback(readback) => crate::capture::encode_png(
                    readback.size.width,
                    readback.size.height,
                    &readback.pixels,
                ),
                _ => Err(RenderError::unavailable(
                    "capture: this frame has no pixels to capture",
                )),
            };
            match captured {
                Ok(png) => {
                    let size = frame.size();
                    self.emit_capture(command, size.width, size.height, &png);
                }
                Err(error) => self.report(RenderEvent::Error(error)),
            }
        }
    }

    /// Writes a capture to `path` when one was asked for, else carries its
    /// PNG bytes, and emits the one `captureReady` answer.
    fn emit_capture(&self, command: CaptureCommand, width: u32, height: u32, png: &[u8]) {
        let (path, payload) = match &command.path {
            Some(path) => match std::fs::write(path, png) {
                Ok(()) => (Some(path.as_str()), None),
                Err(error) => {
                    self.report(RenderEvent::Error(RenderError::invalid(format!(
                        "capture: cannot write {path}: {error}"
                    ))));
                    return;
                }
            },
            None => (None, Some(png)),
        };
        (self.events)(RenderEvent::Business {
            name: events::CAPTURE_READY.into(),
            data: capture_ready_json(command.request_id, width, height, path, payload),
        });
    }

    /// Draws the content `state` holds across `size` points: the readback
    /// bitmap, a stage 2 host-owned frame's snapshot, or the shared snapshot
    /// behind the frame on screen.
    pub(crate) fn paint(&self, dc: &ID2D1DeviceContext, state: &PresenterState, size: (f32, f32)) {
        if let Some(cached) = &state.bitmap {
            draw_bitmap(dc, &cached.bitmap, size);
            return;
        }
        if let Some(target) = &state.host_target {
            draw_bitmap(dc, &target.snapshot.bitmap, size);
            return;
        }
        if let Some(snapshot) = state
            .shared
            .as_ref()
            .and_then(|open| open.snapshot.as_ref())
        {
            draw_bitmap(dc, &snapshot.bitmap, size);
        }
    }
}

/// Parses a [`DISPLAY_SCALE_PROP`] value: a finite positive scale factor, or
/// `None` when absent, null, or invalid.
fn parse_display_scale(value: Option<&JsonValue>) -> Option<f32> {
    value
        .and_then(JsonValue::as_f64)
        .filter(|scale| scale.is_finite() && *scale > 0.0)
        .map(|scale| scale as f32)
}

/// Updates `slot` from a [`DISPLAY_SCALE_PROP`] prop value and returns whether
/// the stored display scale changed.
fn update_display_scale(slot: &Cell<Option<f32>>, value: Option<&JsonValue>) -> bool {
    let next = parse_display_scale(value);
    slot.replace(next) != next
}

/// Records `visible` for the viewport and forwards only a transition to the
/// attached view. A fresh source view starts visible, so the first
/// `placed(Some(..))` is not a redundant show, and a hidden window that
/// stays hidden is not told again on every paint.
fn report_visibility(reported: &Cell<bool>, attached: Option<&AttachedView>, visible: bool) {
    if reported.replace(visible) == visible {
        return;
    }
    if let Some(attached) = attached {
        attached.view.set_visible(visible);
    }
}

/// Brings a freshly attached view in line with visibility the host already
/// knows: views start visible, so only an earlier hide is sent.
fn sync_visibility(reported: &Cell<bool>, attached: &AttachedView) {
    if !reported.get() {
        attached.view.set_visible(false);
    }
}

/// Delivers one source-bound message to an attached view: control
/// messages go to the view's control channel, business updates to the
/// view's update channel when the source has one.
fn deliver_message(attached: &AttachedView, message: PreSpawnMessage) {
    match message {
        PreSpawnMessage::Update(update) => {
            if let Some(updates) = &attached.updates {
                updates(update);
            }
        }
        PreSpawnMessage::Continuous(continuous) => attached.view.set_continuous(continuous),
        PreSpawnMessage::FrameRate(rate) => attached.view.set_frame_rate(rate),
        PreSpawnMessage::RenderScale(scale) => attached
            .view
            .set_render_scale(nsh_render_component::control::render_scale(scale)),
        PreSpawnMessage::Reset => attached.view.reset(),
        PreSpawnMessage::Recover => attached.view.recover(),
        // A pre-attach capture is taken by the first presented frame; the
        // host's queue holds it, not the view.
        PreSpawnMessage::Capture(_) => {}
    }
}

impl<S: Renderer> Drop for WindowsHost<S> {
    fn drop(&mut self) {
        // No frame callback may invalidate the window after this.
        self.alive.store(false, Ordering::Release);
        if let Some(clock) = &self.clock {
            release_clock(self.source_id, clock);
        }
        // No later acquire hands out a slot, and a target submitted while
        // the host tears down is released instead of presented.
        if let Some(targets) = self.targets.get_mut().take() {
            targets.shutdown();
        }
        // A view that was never attached (the window never painted) has
        // nothing to shut down.
        if let Some(attached) = self.attached.get_mut().take() {
            attached.view.shutdown();
        }
    }
}

impl<S: Renderer> NativeComponent for WindowsHost<S> {
    fn composed(&self) -> bool {
        self.compose
    }

    fn visual(&mut self, device: &IDCompositionDesktopDevice) -> Option<IDCompositionVisual2> {
        let capture = self.state.borrow().capture.clone();
        let composed = ComposedPresenter::new(device, capture, self.hdr())?;
        let visual = composed.outer.clone();
        *self.composed.borrow_mut() = Some(composed);
        Some(visual)
    }

    fn placed(&mut self, at: Option<Placement>) {
        let visible = at.is_some();
        // Only a placed viewport is on screen: an unplaced (hidden or
        // minimized) composed viewport stops keeping the clock alive.
        if visible && let Some(clock) = &self.clock {
            *clock.last_draw.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        // Forward only transitions: repeated `Some`/`None` placements are
        // idempotent, and hiding the window tells the source to pause.
        report_visibility(
            &self.reported_visible,
            self.attached.borrow().as_ref(),
            visible,
        );
        let mut slot = self.composed.borrow_mut();
        let Some(composed) = slot.as_mut() else {
            return;
        };
        match at {
            Some(at) => composed.present(self, &at),
            None => composed.hide(),
        }
        // A composed viewport is consumed by its placements, and the window
        // only places it when it paints. A driven source ticked on paints
        // would starve the moment the application stops animating — a still
        // viewport would show one frame and then freeze. Keep one paint in
        // flight while the viewport is on screen, the way the display link
        // does on macOS.
        if visible && self.clock.is_some() {
            self.context.redraw();
        }
    }

    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        // A window routed to the drawn path is on screen and paintable:
        // restore visibility even if an earlier `placed(None)` hid it.
        report_visibility(
            &self.reported_visible,
            self.attached.borrow().as_ref(),
            true,
        );
        // The window is painting: the source's clock keeps ticking for
        // [`IDLE`].
        if let Some(clock) = &self.clock {
            *clock.last_draw.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        // The context's DPI names the window's scale: 96 DPI is scale 1.
        let mut dpi_x = 0.0;
        let mut dpi_y = 0.0;
        // SAFETY: a COM call on the live context through valid out pointers.
        unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
        let display_scale = match dpi_x / 96.0 {
            scale if scale.is_finite() && scale > 0.0 => scale,
            _ => 1.0,
        };
        let render_scale = self.render_scale.get();
        let physical = nsh_render_component::control::physical_size(
            f64::from(size.0),
            f64::from(size.1),
            f64::from(display_scale),
            render_scale,
        );
        let scale =
            nsh_render_component::control::effective_scale(f64::from(display_scale), render_scale);
        self.ensure_worker(dc, physical);
        let mut state = self.state.borrow_mut();
        // The drawn path paints into the window's own surface, whose swap
        // chain is already latency-gated by the platform: this frame is only
        // skipped when the source's own frame was not ready.
        self.consume(dc, &mut state, physical, scale, false);
        self.paint(dc, &state, size);
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name == DISPLAY_SCALE_PROP {
            if update_display_scale(&self.display_scale, value) {
                // Per `nsh-platform-windows::NativeComponent::placed`, the
                // scale prop does not arrive atomically with `placed`, so ask
                // the window for a redraw whenever it changes.
                self.context.redraw();
            }
            return;
        }
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => self.deliver(PreSpawnMessage::Continuous(!paused)),
            HostProp::FrameRate(rate) => self.deliver(PreSpawnMessage::FrameRate(rate)),
            HostProp::RenderScale(scale) => {
                self.render_scale
                    .set(nsh_render_component::control::render_scale(scale));
                self.deliver(PreSpawnMessage::RenderScale(scale));
                // The next paint derives the new physical extent; ask the
                // window for one even if it is otherwise idle.
                self.context.redraw();
            }
            HostProp::Unknown => {}
        }
        self.deliver(PreSpawnMessage::Update(RenderUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        }));
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        // The protocol's own commands are the host's to interpret; a
        // capture waits for the next frame, a reset/recover reaches the
        // view's control channel.
        match name {
            commands::RESET => {
                self.deliver(PreSpawnMessage::Reset);
                return;
            }
            commands::RECOVER => {
                // An explicit recovery grants a fresh rebuild budget, so a
                // viewport whose previous episode exhausted it can try
                // again, and the window paints so the retry runs.
                if let Some(composed) = self.composed.borrow_mut().as_mut() {
                    composed.recover();
                }
                self.deliver(PreSpawnMessage::Recover);
                self.context.redraw();
                return;
            }
            commands::CAPTURE => {
                match CaptureCommand::parse(args) {
                    Ok(command) => {
                        self.captures.borrow_mut().push(command);
                        // A ready or paused viewport may not paint on its
                        // own: ask for the frame the capture waits on. The
                        // redraw wakes the window; requesting a frame marks
                        // an on-demand source dirty so it produces one.
                        if let Some(attached) = self.attached.borrow().as_ref() {
                            attached.view.request_frame();
                        }
                        self.context.redraw();
                    }
                    Err(error) => self.report(RenderEvent::Error(error)),
                }
                return;
            }
            _ => {}
        }
        // The host's mouse events reach the view tree, not a native
        // component (`ComponentItem::hit` leaves them to the view), so the
        // TSX side forwards them back as one `pointer` command per event
        // and this converts them into the update channel's input protocol.
        if name == "pointer" {
            let inputs = self.pointer.borrow_mut().updates(args);
            for input in inputs {
                self.deliver(PreSpawnMessage::Update(RenderUpdate::Input(input)));
            }
            return;
        }
        // Keyboard, text, focus and pinch travel as commands from the TSX
        // side too; the shared keymap turns them into the contract's input.
        if keymap::handles(name) {
            if let Some(input) = keymap::update(name, args) {
                self.deliver(PreSpawnMessage::Update(RenderUpdate::Input(input)));
            }
            return;
        }
        self.deliver(PreSpawnMessage::Update(RenderUpdate::Command {
            name: name.into(),
            args: args.clone(),
        }));
    }

    fn set_animated_number(&mut self, name: &str, value: f64) {
        self.deliver(PreSpawnMessage::Update(RenderUpdate::AnimatedNumber {
            name: name.into(),
            value,
        }));
    }

    fn set_animated_color(&mut self, name: &str, value: u32) {
        self.deliver(PreSpawnMessage::Update(RenderUpdate::AnimatedColor {
            name: name.into(),
            value,
        }));
    }

    fn wheel(&mut self, event: &Wheel) -> bool {
        self.deliver(PreSpawnMessage::Update(RenderUpdate::Input(
            RenderInput::Scroll {
                position: [event.x, event.y],
                delta: [event.dx, event.dy],
                precise: event.precise,
                modifiers: Modifiers {
                    shift: event.shift,
                    control: event.ctrl,
                    alt: event.alt,
                    // The wheel event carries no meta bit.
                    meta: false,
                },
            },
        )));
        true
    }
}

/// Takes the device-loss cause one consume turn saw, leaving the state
/// healthy for the next turn.
fn consume_outcome(state: &mut PresenterState) -> ConsumeOutcome {
    match state.device_lost.take() {
        Some(cause) => ConsumeOutcome::DeviceLost(cause),
        None => ConsumeOutcome::Healthy,
    }
}

/// The statistics one presented stage 2 frame reports, from the backing
/// that carried it.
///
/// A shared-texture frame reaches the screen zero-copy; a CPU frame is
/// uploaded from its host-owned pixels, so it reports [`PresentMode::Upload`]
/// and the uploaded byte count, matching a stage 1 CPU source's shared
/// frame.
pub(crate) fn target_frame_stats(
    size: PhysicalSize,
    format: FrameFormat,
    cpu: bool,
    serial: u64,
    generation: u64,
) -> RenderStats {
    let target_bytes = u64::from(size.width)
        .saturating_mul(u64::from(size.height))
        .saturating_mul(u64::from(format.bytes_per_texel()));
    RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes,
        present_mode: if cpu {
            PresentMode::Upload
        } else {
            PresentMode::SharedTexture
        },
        // A CPU frame is copied from host memory into the snapshot; a shared
        // texture is drawn in place, so its byte count is zero.
        readback_bytes: if cpu { target_bytes } else { 0 },
        ..RenderStats::default()
    }
}

/// The statistics one presented frame reports: the ground truth of the
/// presentation path, which a capability cannot express.
pub(crate) fn frame_stats(
    frame: &Frame,
    serial: u64,
    generation: u64,
    size: PhysicalSize,
    bytes_per_texel: u32,
) -> RenderStats {
    let mut stats = RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes: u64::from(size.width)
            * u64::from(size.height)
            * u64::from(bytes_per_texel.max(1)),
        ..RenderStats::default()
    };
    match frame {
        Frame::Shared(frame) => {
            if frame.uploaded {
                stats.present_mode = PresentMode::Upload;
                stats.readback_bytes = stats.target_bytes;
            } else {
                stats.present_mode = PresentMode::SharedTexture;
                stats.readback_bytes = 0;
            }
        }
        #[cfg(feature = "readback-frames")]
        Frame::Readback(frame) => {
            stats.present_mode = PresentMode::Readback;
            stats.readback_bytes = frame.pixels.len() as u64;
        }
        _ => {}
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_render_core::{AdapterLuid, SourceView};

    /// A source view that records every `set_visible` notification.
    struct RecordingView {
        visibility: Mutex<Vec<bool>>,
    }

    impl RecordingView {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                visibility: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<bool> {
            self.visibility
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    impl SourceView for RecordingView {
        fn set_visible(&self, visible: bool) {
            self.visibility
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(visible);
        }

        fn resize(&self, _size: PhysicalSize) {}

        fn shutdown(&self) {}
    }

    #[test]
    fn placed_visibility_transitions_notify_the_attached_view_once() {
        let reported = Cell::new(true);
        let view = RecordingView::new();
        let attached = AttachedView::new(view.clone());
        // A fresh view starts visible: repeated placed(Some) calls are
        // idempotent and never send a redundant show.
        report_visibility(&reported, Some(&attached), true);
        report_visibility(&reported, Some(&attached), true);
        assert!(view.calls().is_empty());
        // A hide notifies once; repeated placed(None) calls stay silent.
        report_visibility(&reported, Some(&attached), false);
        report_visibility(&reported, Some(&attached), false);
        assert_eq!(view.calls(), vec![false]);
        // Showing again notifies once, and a repeated Some stays silent.
        report_visibility(&reported, Some(&attached), true);
        report_visibility(&reported, Some(&attached), true);
        assert_eq!(view.calls(), vec![false, true]);
    }

    #[test]
    fn a_view_attached_after_a_hide_starts_hidden_without_a_redundant_show() {
        let reported = Cell::new(true);
        // A hide before attach updates the host's state without touching a
        // view that does not exist yet.
        report_visibility(&reported, None, false);
        let view = RecordingView::new();
        let attached = AttachedView::new(view.clone());
        sync_visibility(&reported, &attached);
        assert_eq!(view.calls(), vec![false]);

        // The common visible attach stays silent: the view starts visible.
        let reported = Cell::new(true);
        let view = RecordingView::new();
        let attached = AttachedView::new(view.clone());
        sync_visibility(&reported, &attached);
        assert!(view.calls().is_empty());
    }

    #[test]
    fn display_scale_prop_validates_and_deduplicates_transitions() {
        let slot = Cell::new(None);
        // Invalid, zero, negative, and null values keep the fallback (`None`).
        for value in [
            None,
            Some(serde_json::json!(null)),
            Some(serde_json::json!(0.0)),
            Some(serde_json::json!(-1.5)),
            Some(serde_json::json!("1.5")),
        ] {
            assert!(!update_display_scale(&slot, value.as_ref()));
            assert_eq!(slot.get(), None);
        }

        // First valid scale updates the slot and requests a redraw.
        assert!(update_display_scale(&slot, Some(&serde_json::json!(1.5))));
        assert_eq!(slot.get(), Some(1.5));
        // Repeating the same scale is a no-op.
        assert!(!update_display_scale(&slot, Some(&serde_json::json!(1.5))));
        assert_eq!(slot.get(), Some(1.5));
        // Moving to a monitor with a different DPI updates and requests redraw.
        assert!(update_display_scale(&slot, Some(&serde_json::json!(2.0))));
        assert_eq!(slot.get(), Some(2.0));
        // Clearing the prop falls back to `None` once.
        assert!(update_display_scale(&slot, None));
        assert_eq!(slot.get(), None);
        assert!(!update_display_scale(&slot, None));
    }

    struct Pool;

    impl TexturePool for Pool {
        fn adapter_luid(&self) -> AdapterLuid {
            AdapterLuid::default()
        }
        fn size(&self) -> PhysicalSize {
            PhysicalSize::new(4, 2)
        }
        fn take_handles(&self) -> Option<nsh_render_core::SharedHandles> {
            None
        }
        fn mark_accepted(&self) {}
        fn reject(&self, _retry: bool) {}
    }

    fn shared_frame(size: PhysicalSize, uploaded: bool) -> Frame {
        Frame::Shared(nsh_render_core::SharedFrame {
            pool: Arc::new(Pool),
            uploaded,
            slot: 0,
            value: 1,
            size,
        })
    }

    #[test]
    fn a_gpu_shared_frame_reports_shared_texture_and_no_readback() {
        let size = PhysicalSize::new(4, 2);
        let stats = frame_stats(&shared_frame(size, false), 5, 2, size, 4);
        assert_eq!(stats.present_mode, PresentMode::SharedTexture);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.target_bytes, 4 * 2 * 4);
    }

    #[test]
    fn a_cpu_source_shared_frame_reports_the_frameworks_upload() {
        let size = PhysicalSize::new(4, 2);
        let stats = frame_stats(&shared_frame(size, true), 1, 0, size, 4);
        assert_eq!(stats.present_mode, PresentMode::Upload);
        assert_eq!(stats.readback_bytes, 4 * 2 * 4);
    }

    #[test]
    fn a_stage_two_cpu_target_reports_the_direct_upload() {
        let size = PhysicalSize::new(4, 2);
        let stats = target_frame_stats(size, FrameFormat::Rgba8, true, 7, 3);
        assert_eq!(stats.present_mode, PresentMode::Upload);
        assert_eq!(stats.readback_bytes, 4 * 2 * 4);
        assert_eq!(stats.target_bytes, 4 * 2 * 4);
        assert_eq!(stats.displayed, 7);
        assert_eq!(stats.generation, 3);
        assert_eq!(stats.target, size);
    }

    #[test]
    fn a_stage_two_shared_target_reports_the_shared_texture() {
        let size = PhysicalSize::new(4, 2);
        let stats = target_frame_stats(size, FrameFormat::Rgba16Float, false, 9, 5);
        assert_eq!(stats.present_mode, PresentMode::SharedTexture);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.target_bytes, 4 * 2 * 8);
    }
}
