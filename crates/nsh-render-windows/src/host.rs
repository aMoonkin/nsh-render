//! The NSH native-component host: delayed source attach, props and the
//! Direct2D/DirectComposition presenter wiring.

use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use nsh_platform_windows::{
    ComponentContext, NativeComponent, Placement, Wheel,
    windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
};
use nsh_render_component::{
    CaptureRequest, HostProp, PointerAdapter, PreSpawnMessage, PreSpawnQueue, forward_event,
    gated_frame_sink,
};
use nsh_render_core::{
    AdapterLuid, AttachedView, EventSink, Frame, FrameClock, FrameDelivery, FrameOutlet, Modifiers,
    PhysicalSize, PresentMode, RenderError, RenderEvent, RenderInput, RenderStats, RenderUpdate,
    Renderer, TexturePool, ViewBinding,
    protocol::{codes, events},
};
use serde_json::{Value as JsonValue, json};

#[cfg(feature = "readback-frames")]
use crate::capture::capture_frame;
use crate::clock::{DomainClockDriver, clock_for, release_clock};
use crate::composed::ComposedPresenter;
#[cfg(feature = "readback-frames")]
use crate::presenter::CachedBitmap;
#[cfg(feature = "readback-frames")]
use crate::presenter::readback::frame_bitmap;
use crate::presenter::shared::{host_devices, make_snapshot, open_shared_pool};
use crate::presenter::{PresenterState, draw_bitmap};
use nsh_platform_windows::windows::Win32::Graphics::DirectComposition::{
    IDCompositionDesktopDevice, IDCompositionVisual2,
};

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
    /// The renderer this viewport belongs to, kept so the first
    /// `draw` can pin it to the host's adapter before any device exists.
    source: Arc<S>,
    /// Everything needed to attach the source's view, taken by the first
    /// `draw`: the host adapter's LUID is only knowable from a live device
    /// context, so the view — and with it the source's device — starts on
    /// the first paint, not at registration.
    attach: RefCell<Option<Box<dyn FnOnce() -> AttachedView>>>,
    /// The attached view, once the first `draw` made it.
    attached: RefCell<Option<AttachedView>>,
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

impl<S: Renderer> WindowsHost<S> {
    pub(crate) fn new(context: ComponentContext, source: Arc<S>) -> Self {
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
            // for every later change.
            move || {
                source.attach(ViewBinding {
                    // The outlet's credits are the depth of the pool the
                    // backend builds, so a pushing source's backpressure
                    // matches it.
                    outlet: FrameOutlet::with_credits(frame_sink, source.outlet_credits()),
                    events: event_sink,
                    size: PhysicalSize::new(1, 1),
                    scale: 1.0,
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
        Self {
            alive,
            latest,
            superseded,
            clock,
            source_id,
            pointer: RefCell::new(PointerAdapter::new()),
            compose: std::env::var_os("NSH_RENDER_NO_COMPOSE").is_none(),
            composed: RefCell::new(None),
            state: RefCell::new(PresenterState {
                capture,
                ..PresenterState::default()
            }),
            source,
            attach: RefCell::new(Some(Box::new(attach))),
            attached: RefCell::new(None),
            pending: RefCell::new(PreSpawnQueue::new(pending_capacity)),
            pending_overflow_warned: false,
            events,
            context,
        }
    }

    /// Attaches the source's view on the first `draw`: the host adapter's
    /// LUID is only knowable from the live device context, and the source
    /// must be pinned to it before the view creates a device. A pin that
    /// disagrees with an earlier viewport's keeps the device where it is;
    /// this viewport's frames then take the readback path (a shared texture
    /// cannot cross adapters).
    pub(crate) fn ensure_worker(&self, dc: &ID2D1DeviceContext) {
        if self.attached.borrow().is_some() {
            return;
        }
        let Some(attach) = self.attach.borrow_mut().take() else {
            return;
        };
        match host_adapter_luid(dc) {
            Some(luid) => {
                let pinned = self.source.pin_adapter(luid);
                if pinned != luid {
                    log::warn!(
                        "nsh-render-windows: the host adapter {luid:?} differs from the source's \
                         pinned adapter {pinned:?}; this viewport presents through CPU readback"
                    );
                }
            }
            None => log::warn!(
                "nsh-render-windows: cannot read the host adapter's LUID; shared-texture \
                 presentation stays disabled for this viewport"
            ),
        }
        let attached = attach();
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
        *self.attached.borrow_mut() = Some(attached);
    }

    /// Delivers a source-bound message, or queues it for the attach replay
    /// when the first `draw` has not attached the view yet.
    fn deliver(&mut self, message: PreSpawnMessage) {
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
            state.host = None;
            return;
        };
        let replaced = state
            .host
            .as_ref()
            .is_some_and(|old| old.identity != fresh.identity);
        if replaced {
            if let Some(open) = state.shared.take() {
                open.pool.reject(true);
            }
            state.bitmap = None;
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
    /// Returns whether the frame was dropped because its producer fence had
    /// not been reached; the caller counts that as a skip. Every other return
    /// is a frame the presenter never had a device for, which the existing
    /// handshake already reports and retries.
    fn prepare_shared(
        &self,
        dc: &ID2D1DeviceContext,
        state: &mut PresenterState,
        pool: &Arc<dyn TexturePool>,
        slot: usize,
        value: u64,
        size: PhysicalSize,
        scale: f32,
    ) -> bool {
        let Some(host) = state.host.as_ref() else {
            // No device to open, copy or draw on: the pool cannot be consumed
            // here, so the worker should rebuild one once the device is back.
            pool.reject(true);
            return false;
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
            return false;
        };
        if !Arc::ptr_eq(&open.pool, pool) {
            // A pool the window already refused: its late frames are dropped.
            return false;
        }
        let current = open
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.size == size && snapshot.scale == scale);
        if !current {
            open.snapshot = make_snapshot(host, dc, size, scale);
            if open.snapshot.is_none() {
                // Without a snapshot the frame cannot be shown at all: a fresh
                // pool ends in CPU readback if the window still cannot make
                // one.
                pool.reject(true);
                return false;
            }
        }
        let Some(snapshot) = &open.snapshot else {
            return false;
        };
        let Some(source) = open.textures.get(slot) else {
            return false;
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
                log::warn!("nsh-render-windows: cannot release a skipped frame: {error}");
            }
            state.stages.wait.record(wait_at.elapsed());
            return true;
        }
        // A satisfied wait is a GPU-side no-op; keeping it states the same
        // ordering the copy relies on without ever blocking.
        if let Err(error) = unsafe { host.ctx4.Wait(&open.produced, value) } {
            log::warn!("nsh-render-windows: cannot wait for a shared frame: {error}");
            pool.reject(true);
            return false;
        }
        // SAFETY: two live RGBA8 textures of the frame's size on the window's
        // device; the shared one is only read here. The copy reports failures
        // on the device's remove reason, which the identity check picks up.
        unsafe { host.imm.CopyResource(&snapshot.texture, source) };
        // The signal follows the copy in the same submission, so the worker
        // cannot render into the slot before this window stopped reading it.
        if let Err(error) = unsafe { host.ctx4.Signal(&open.consumed, value) } {
            log::warn!("nsh-render-windows: cannot release a shared frame: {error}");
        }
        state.stages.wait.record(wait_at.elapsed());
        false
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
    ) {
        let resized = (physical, scale.to_bits());
        if state.resized != Some(resized) {
            if let Some(attached) = self.attached.borrow().as_ref() {
                attached.view.set_scale_factor(scale);
                attached.view.resize(physical);
            }
            state.resized = Some(resized);
        }
        self.track_host(dc, state);
        // The newest delivered frame becomes what the next frame shows. A
        // device restart changes the generation: the old generation's content
        // is dropped first, so a failed hand-over never shows it. The
        // delivery is dropped at the end of this call: that drop is the
        // release a renderer's backpressure waits on.
        let delivery = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(delivery) = delivery else {
            return;
        };
        // Whether the frame's own fence had not been reached: it is released
        // unread and counted below, whatever the compositor was doing.
        let mut not_ready = false;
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
                if let Some(bitmap) = frame_bitmap(dc, frame, scale) {
                    state.bitmap = Some(CachedBitmap {
                        bitmap,
                        generation: delivery.generation(),
                    });
                }
                let capture = state
                    .capture
                    .take_if(|capture| capture.wants(delivery.serial()));
                if let Some(capture) = capture {
                    capture_frame(capture.path(), frame);
                }
            }
            Frame::Shared(shared) => {
                // A capture needs pixels and a shared frame has none. A
                // `readback-frames` build asks the worker for a readback pool;
                // a production build has no such pool, so a capture run cannot
                // dump this viewport.
                if state.capture.is_some() {
                    if !state.capture_shared_warned {
                        state.capture_shared_warned = true;
                        log::warn!(
                            "nsh-render-windows: a capture needs pixels, but a shared frame \
                             has none; this build presents zero-copy only"
                        );
                    }
                    #[cfg(feature = "readback-frames")]
                    shared.pool.reject(false);
                } else {
                    // The previous generation's readback bitmap is stale once a
                    // shared frame arrives.
                    state.bitmap = None;
                    not_ready = self.prepare_shared(
                        dc,
                        state,
                        &shared.pool,
                        shared.slot,
                        shared.value,
                        shared.size,
                        scale,
                    );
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
        // The presenter is the ground truth of how this frame reached the
        // screen: a CPU source's shared frame is the framework's upload, a
        // GPU source's is the shared texture, and a readback build's is the
        // CPU copy.
        let mut stats = frame_stats(
            &delivery.frame,
            delivery.serial(),
            delivery.generation(),
            delivery.frame.size(),
        );
        // What this window dropped rather than waited for: the present-side
        // policies below, plus the deliveries a newer frame replaced before
        // any paint took them (counted on the source's thread).
        let superseded = self.superseded.load(Ordering::Relaxed);
        stats.present_skipped = state.present_skipped + superseded;
        stats.present_skipped_not_ready = state.present_skipped_not_ready;
        stats.present_skipped_compositor = state.present_skipped_compositor;
        (self.events)(RenderEvent::Stats(stats));
    }

    /// Draws the content `state` holds across `size` points: the readback
    /// bitmap, or the shared snapshot behind the frame on screen.
    pub(crate) fn paint(&self, dc: &ID2D1DeviceContext, state: &PresenterState, size: (f32, f32)) {
        if let Some(cached) = &state.bitmap {
            draw_bitmap(dc, &cached.bitmap, size);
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

/// The window's scale, in pixels per point.
///
/// The host's [`Placement`] is in window pixels, so a composed viewport cannot
/// read the scale from it, and the ambient `pixel_ratio` belongs to the engine
/// thread and panics here: this process's own visible window answers instead.
/// A component is made for one window, which the host makes on this thread.
pub(crate) fn host_adapter_luid(dc: &ID2D1DeviceContext) -> Option<AdapterLuid> {
    host_devices(dc).map(|host| host.luid)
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
    }
}

impl<S: Renderer> Drop for WindowsHost<S> {
    fn drop(&mut self) {
        // No frame callback may invalidate the window after this.
        self.alive.store(false, Ordering::Release);
        if let Some(clock) = &self.clock {
            release_clock(self.source_id, clock);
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
        let composed = ComposedPresenter::new(device, capture)?;
        let visual = composed.outer.clone();
        *self.composed.borrow_mut() = Some(composed);
        Some(visual)
    }

    fn placed(&mut self, at: Option<Placement>) {
        // The window is presenting this viewport: the clock keeps ticking.
        if let Some(clock) = &self.clock {
            *clock.last_draw.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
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
        if at.is_some() && self.clock.is_some() {
            self.context.redraw();
        }
    }

    fn draw(&self, dc: &ID2D1DeviceContext, size: (f32, f32)) {
        // The window is painting: the source's clock keeps ticking for
        // [`IDLE`].
        if let Some(clock) = &self.clock {
            *clock.last_draw.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }
        self.ensure_worker(dc);
        let mut state = self.state.borrow_mut();
        // The context's DPI names the window's scale: 96 DPI is scale 1.
        let mut dpi_x = 0.0;
        let mut dpi_y = 0.0;
        // SAFETY: a COM call on the live context through valid out pointers.
        unsafe { dc.GetDpi(&mut dpi_x, &mut dpi_y) };
        let scale = match dpi_x / 96.0 {
            scale if scale.is_finite() && scale > 0.0 => scale,
            _ => 1.0,
        };
        let physical = PhysicalSize::new(
            (size.0 * scale).round().max(0.0) as u32,
            (size.1 * scale).round().max(0.0) as u32,
        );
        // The drawn path paints into the window's own surface, whose swap
        // chain is already latency-gated by the platform: this frame is only
        // skipped when the source's own frame was not ready.
        self.consume(dc, &mut state, physical, scale, false);
        self.paint(dc, &state, size);
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => self.deliver(PreSpawnMessage::Continuous(!paused)),
            HostProp::FrameRate(rate) => self.deliver(PreSpawnMessage::FrameRate(rate)),
            HostProp::Unknown => {}
        }
        self.deliver(PreSpawnMessage::Update(RenderUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        }));
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        // The host's mouse events reach the view tree, not a native
        // component (`ComponentItem::hit` leaves them to the view), so the
        // TSX side forwards them back as one `pointer` command per event
        // and this converts them into the update channel's input protocol.
        if name == "pointer" {
            let updates = self.pointer.borrow_mut().updates(args);
            for input in updates {
                self.deliver(PreSpawnMessage::Update(RenderUpdate::Input(
                    RenderInput::Pointer(input),
                )));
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

/// The statistics one presented frame reports: the ground truth of the
/// presentation path, which a capability cannot express.
pub(crate) fn frame_stats(
    frame: &Frame,
    serial: u64,
    generation: u64,
    size: PhysicalSize,
) -> RenderStats {
    let mut stats = RenderStats {
        displayed: serial,
        generation,
        target: size,
        target_bytes: u64::from(size.width) * u64::from(size.height) * 4,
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
        let stats = frame_stats(&shared_frame(size, false), 5, 2, size);
        assert_eq!(stats.present_mode, PresentMode::SharedTexture);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.target_bytes, 4 * 2 * 4);
    }

    #[test]
    fn a_cpu_source_shared_frame_reports_the_frameworks_upload() {
        let size = PhysicalSize::new(4, 2);
        let stats = frame_stats(&shared_frame(size, true), 1, 0, size);
        assert_eq!(stats.present_mode, PresentMode::Upload);
        assert_eq!(stats.readback_bytes, 4 * 2 * 4);
    }
}
