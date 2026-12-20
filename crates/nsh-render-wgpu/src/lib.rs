//! Asynchronous wgpu scene workers and native/readback frame delivery.
//!
//! Device creation, updates, command recording, submission and readback happen
//! off the platform UI thread. On Apple platforms a Metal device renders into
//! IOSurfaces; no pixels are read back on that path. Other devices use RGBA8
//! readback frames.
//!
//! # Frame clock
//!
//! Rendering is driven by ticks, not by a poll: the platform arms one display
//! link per visible view and calls [`WgpuDeviceDomain::tick`] on every vsync;
//! the domain de-duplicates callbacks of the same vsync and fans one
//! `WorkerMessage::Tick` out to every visible worker. A worker blocks on its
//! channel between ticks: an invisible viewport receives no ticks and costs
//! no wakeups. On-demand (the default) renders at most one frame per tick and
//! only when dirty; continuous mode renders every tick. A tick that finds
//! every target slot busy owes its frame: it is retried on the completion
//! poll's cadence (a few milliseconds) instead of waiting out the vsync, so
//! a slot freed mid-frame is picked up at once. A dirty worker whose
//! clock stalls — no tick for about 50 ms — renders anyway once, so a display
//! link that never fires cannot wedge the viewport. A pointer update marks
//! the worker dirty and the following tick draws it: input lands on screen
//! within one vsync of the tick that follows it.
//!
//! Once a second each active worker logs a `pacing` line at `info` level:
//! the counters' deltas, which slot state blocked the busy ticks, the
//! presenter mode and pool occupancy, and the average and worst-case time
//! of each phase between a tick being queued and its slot being reusable
//! (the update drain, the CPU encode, completion, collection, the
//! presentation hand-off and the display side's surface retention). The
//! emitted stats carry the same second's timings as their `*_ms` fields,
//! taken from the consumed window, so the log and the stats always
//! describe the same window. Nothing else reads the log; a run without
//! `-v` never pays for more than the counters.
//!
//! # Recovery
//!
//! A worker distinguishes four lifetimes. The scene (owned by the worker)
//! holds the CPU state and survives restarts. The device generation (bumped
//! per adapter/device creation by the domain) identifies every GPU resource;
//! the presentation generation and the target pool are rebuilt from the new
//! device on every restart. A lost device, a replaced domain device, a failed
//! frame completion or an error returned by `render` all lead to the same
//! bounded recovery: the cause is reported as an `error` event, the scene is
//! torn down, and after an exponential backoff the worker acquires the
//! domain's device (creating the next generation when its own is still
//! current) and sets the scene up again. A successful restart reports
//! `deviceReady` from `setup` and then `deviceRecovered` from the worker; a
//! restart that exhausts its attempts reports one terminal
//! `ERR_NSH_RENDER_RECOVERY_EXHAUSTED` error and stops the worker. A hidden
//! worker notices a lost or replaced device through `WorkerMessage::Wake`, which
//! the domain's device-lost callback and every new generation send.
//!
//! Empty off native targets (WebAssembly), like NSH's other platform crates.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Instant,
};

use crossbeam_channel::{Sender, TrySendError};
use nsh_render_core::{FrameFormat, PhysicalSize, RenderError, RenderUpdate, protocol::codes};
use nsh_render_runtime::{ReadbackRequest, ReadbackResult};

use control::ViewportControl;

mod capabilities;
mod clock;
mod control;
mod device;
mod event;
mod gpu_profiler;
mod neutral;
mod present;
mod runtime;
mod texel_readback;

pub use capabilities::{AlphaMode, ColorSpace, TargetCapabilities, TargetPreference};
pub use device::{
    AdapterLuid, AsyncResource, CacheStats, RecoveryOptions, ResourceId, ResourceKey, WgpuContext,
    WgpuDeviceDomain, WgpuOptions,
};
use gpu_profiler::GpuProfiler;
pub use neutral::NeutralScene;
pub use nsh_render_core::{
    EventSink, Frame, FrameOutlet, FrameSink, MAX_TARGET_SLOTS, MIN_TARGET_SLOTS, RenderEvent,
    TARGET_SLOTS,
};
#[cfg(target_os = "windows")]
pub use nsh_render_core::{SharedHandles, TexturePool};
#[cfg(target_os = "windows")]
pub use present::shared_texture::SharedTexturePool;
pub use runtime::WgpuRuntime;
use texel_readback::TexelReadbackService;
pub use wgpu;

/// A host-owned final color target and its one submission encoder.
pub struct WgpuTarget<'a> {
    /// The final color texture view. It must not be retained by the scene.
    ///
    /// When [`sample_count`](Self::sample_count) is greater than one this is
    /// the multisampled colour attachment, and
    /// [`resolve_target`](Self::resolve_target) is the presentable
    /// single-sample view the pass resolves into.
    pub view: &'a wgpu::TextureView,
    /// The presentable view a multisampled colour pass resolves into; `None`
    /// at one sample.
    pub resolve_target: Option<&'a wgpu::TextureView>,
    /// The encoder to which all passes for this frame are recorded.
    pub encoder: &'a mut wgpu::CommandEncoder,
    /// The target's physical size.
    pub size: PhysicalSize,
    /// The target format.
    pub format: wgpu::TextureFormat,
    /// The colour target's sample count (1: no MSAA).
    pub sample_count: u32,
    /// This frame's serial.
    pub serial: u64,
    /// The render clock's timestamp.
    pub now: Instant,
    /// The worker's readback service, injected by the worker.
    readback: &'a mut TexelReadbackService,
    /// The generation's GPU profiler, injected by the worker.
    profiler: &'a mut GpuProfiler,
    /// The target-pool slot this frame renders into: the profiler's ring.
    profile_slot: usize,
    /// The device generation recording this frame.
    generation: u64,
    /// Where rejected readback requests are reported.
    events: &'a EventSink,
}

impl WgpuTarget<'_> {
    /// Reads back a rectangle of `texture` with this frame's submission.
    ///
    /// The copy is recorded into this frame's encoder at once, so the
    /// delivered bytes are exactly what this frame contained; the matching
    /// [`ReadbackResult`] reaches the scene's [`WgpuScene::readback`] one to
    /// three frames later. An invalid request is reported as one error
    /// event and dropped — the call itself never fails.
    pub fn readback(&mut self, texture: &wgpu::Texture, request: ReadbackRequest) {
        self.readback.record(
            self.encoder,
            texture,
            request,
            self.generation,
            self.serial,
            self.events,
        );
    }

    /// Records one named GPU timestamp scope around `f`, when the adapter
    /// granted timestamp queries.
    ///
    /// `f` records the pass (or any other GPU work) into the encoder it is
    /// handed; the profiler brackets it with a start/end timestamp and the
    /// worker reports the span in its diagnostics. Profiling is
    /// opportunistic: without the features `f` still runs, with no
    /// timestamps and no cost beyond the call.
    pub fn timestamp_writes<R>(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut wgpu::CommandEncoder) -> R,
    ) -> R {
        self.profiler
            .named_scope(&mut *self.encoder, self.profile_slot, name, f)
    }
}

/// Application business logic rendered by the default wgpu host.
pub trait WgpuScene: Send + 'static {
    /// Creates pipelines and persistent GPU resources on the render worker.
    /// Called again after every device restart, on the fresh context.
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError>;

    /// Applies ordered business updates before the next frame.
    fn update(&mut self, _cx: &WgpuContext, _update: RenderUpdate) -> Result<(), RenderError> {
        Ok(())
    }

    /// Records compute and render passes for one complete output target.
    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError>;

    /// Delivers one completed readback result after the worker's per-turn
    /// device poll.
    ///
    /// The result's `(generation, serial)` name the frame the request was
    /// recorded in; results of a superseded generation are never delivered.
    /// Delivery marks the worker dirty, so a scene that changed state in
    /// response (a selection, a hover highlight) is drawn on the next tick.
    /// The default drops the result.
    fn readback(&mut self, _cx: &WgpuContext, _result: ReadbackResult) {}

    /// The application's state was dropped or it asked to reset: forget any
    /// derived CPU state; the application resends its props next.
    ///
    /// Called from [`WgpuHandle::reset`] after the pending updates were
    /// dropped. GPU resources are untouched — rebuilding them is
    /// `teardown`/`setup`'s job, on device recovery. The default keeps
    /// everything.
    fn reset(&mut self, _cx: &WgpuContext) {}

    /// Releases the resources of the current device generation.
    ///
    /// Called before every `setup` — including the first and every recovery
    /// retry — so it must be safe after a failed `setup` and safe to repeat.
    /// The scene object itself survives: keep its CPU state.
    fn teardown(&mut self) {}
}

/// Collapses a burst of update drops into one overload episode. Both
/// overflow points — the handle's full worker channel and the worker's
/// full update queue — are one pipeline to the application, so they share
/// one latch: the first drop reports a single error, later drops of the
/// same episode only count, and a sustained run of successful deliveries
/// after the burst ends the episode and reports its total as
/// `overloadRecovered`. It is a diagnostic counter, not a correctness
/// mechanism: every drop is counted exactly once and every episode reports
/// at most one error and one recovery.
#[derive(Default)]
struct OverloadLatch {
    /// The episode's state. One mutex makes each transition atomic: two
    /// threads crossing the recovery threshold cannot both report an
    /// episode, and every accepted update is counted exactly once.
    state: Mutex<OverloadState>,
}

#[derive(Default)]
struct OverloadState {
    overloaded: bool,
    dropped: u64,
    /// Successful deliveries since the last drop: the recovery threshold.
    deliveries: u64,
}

/// How many consecutive deliveries end an overload episode. A channel that
/// flaps at its bound — one message in, the next one out — must not report
/// a new episode per gap; only a sustained recovery reports the one event.
const RECOVERY_DELIVERIES: u64 = 32;

impl OverloadLatch {
    /// Records one dropped update and returns the drop count of the
    /// current episode: 1 marks the episode's first drop — the moment to
    /// report the one error.
    fn note_drop(&self) -> u64 {
        let mut state = lock_overload(&self.state);
        state.deliveries = 0;
        state.dropped += 1;
        state.overloaded = true;
        state.dropped
    }

    /// Records one successful delivery: after [`RECOVERY_DELIVERIES`] in a
    /// row it ends the episode and returns the drop total; otherwise
    /// nothing happened. Only one caller can cross the threshold.
    fn note_delivery(&self) -> Option<u64> {
        let mut state = lock_overload(&self.state);
        if !state.overloaded {
            return None;
        }
        state.deliveries += 1;
        if state.deliveries < RECOVERY_DELIVERIES {
            return None;
        }
        state.overloaded = false;
        state.deliveries = 0;
        let dropped = std::mem::take(&mut state.dropped);
        // A recovery with no drops in the episode has nothing to report.
        (dropped > 0).then_some(dropped)
    }

    /// Forgets the current episode without reporting it (a reset resends
    /// everything anyway).
    fn clear(&self) {
        *lock_overload(&self.state) = OverloadState::default();
    }
}

fn lock_overload(state: &Mutex<OverloadState>) -> std::sync::MutexGuard<'_, OverloadState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One handle's subscription to its domain's clock.
///
/// Shared by the handle's clones; dropping the last one (or calling
/// [`WgpuHandle::shutdown`]) unsubscribes, marks the viewport hidden and
/// re-derives the domain's aggregate cap. Without this a closed viewport
/// would keep a sender clone and a clock entry forever, and its last frame
/// rate would keep voting on `max_frame_rate()`.
struct ClockSubscription {
    domain: WgpuDeviceDomain,
    token: u64,
    control: Arc<ViewportControl>,
    unsubscribed: AtomicBool,
}

impl ClockSubscription {
    fn unsubscribe(&self) {
        if self.unsubscribed.swap(true, Ordering::AcqRel) {
            return;
        }
        // A closed viewport shows nothing and must not vote on visibility
        // or the aggregate frame-rate cap.
        self.control.set_visible(false);
        self.domain.clock_unsubscribe(self.token);
    }
}

impl Drop for ClockSubscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

/// A running scene. Every setter writes shared state and returns at once;
/// `update` is a bounded, non-blocking channel send; `reset` falls back to
/// the shared control plane when the channel has no room, so no call from a
/// UI thread can ever block on the worker.
#[derive(Clone)]
pub struct WgpuHandle {
    tx: Sender<WorkerMessage>,
    event_sink: EventSink,
    /// The viewport state shared with the worker and the clock.
    control: Arc<ViewportControl>,
    /// Set before the wake: the worker's shutdown truth, never a message
    /// that a full channel could drop.
    shutdown: Arc<AtomicBool>,
    /// The worker's subscription to the domain's clock. Shared by clones,
    /// so only the last drop unsubscribes.
    clock: Arc<ClockSubscription>,
    /// The overload episode shared with the worker.
    overload: Arc<OverloadLatch>,
    /// The worker's completed loop turns. Tests drive the clock with it
    /// instead of sleeping between ticks: a tick is taken only once the
    /// previous turn finished, so no tick is folded into an unprocessed
    /// one. One relaxed store per turn; nothing outside the tests reads
    /// it, so the field is dead code there.
    #[cfg_attr(not(test), allow(dead_code))]
    progress: Arc<AtomicU64>,
}

impl WgpuHandle {
    /// The worker's completed loop turns (a test hook: production code has
    /// no reason to poll it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn progress(&self) -> u64 {
        self.progress.load(Ordering::Acquire)
    }

    /// Queues a business update.
    ///
    /// The view is marked dirty at once, so a platform clock paused because
    /// the viewport was clean resumes even before the worker drains the
    /// update; a full channel cannot lose the demand.
    pub fn update(&self, update: RenderUpdate) {
        self.control.request_dirty();
        self.clock.domain.notify_wake();
        let epoch = self.control.reset_epoch();
        self.send(WorkerMessage::Update { update, epoch });
    }

    /// Queues a business update, reporting whether the bounded channel took
    /// it. A test hook: production callers use [`Self::update`], whose
    /// dropped updates are counted by the overload latch instead.
    #[cfg(test)]
    pub(crate) fn try_update(&self, update: RenderUpdate) -> bool {
        self.control.request_dirty();
        self.clock.domain.notify_wake();
        let epoch = self.control.reset_epoch();
        self.tx
            .try_send(WorkerMessage::Update { update, epoch })
            .is_ok()
    }

    /// Changes the physical target size. The view is marked dirty, so the
    /// next tick rebuilds and draws even when the clock had paused.
    pub fn resize(&self, size: PhysicalSize) {
        if self.control.set_size(size) {
            self.control.request_dirty();
            self.clock.domain.notify_wake();
            // A platform clock that stalled (or never existed) must still
            // wake the worker: the state is written, the wake is what makes
            // a blocked turn act on it.
            self.wake_worker();
        }
    }

    /// Enables or disables continuous rendering. Switching it on asks for
    /// one frame at once and keeps the clock ticking; switching it off lets
    /// the clock pause once the worker is clean.
    pub fn set_continuous(&self, continuous: bool) {
        self.control.set_continuous(continuous);
        if continuous {
            self.control.request_dirty();
            self.clock.domain.notify_wake();
        }
        // Switching off must also wake a worker blocked on its channel so it
        // publishes the clean state and lets the clock settle.
        self.wake_worker();
    }

    /// Reports whether the viewport is visible. While it is not, the
    /// domain sends the worker no ticks: a hidden, minimized, occluded,
    /// off-screen or zero-sized viewport does not tick, render or wake.
    /// When it shows again the first tick renders.
    pub fn set_visible(&self, visible: bool) {
        self.control.set_visible(visible);
        if visible {
            // Showing a viewport owes a frame even when the source was
            // clean while it was hidden: the clock paused with it, and this
            // is what resumes the link.
            self.control.request_dirty();
            self.clock.domain.notify_wake();
            self.wake_worker();
        }
        // The clock gates its subscribers on the same shared state; tell it
        // to re-derive the aggregate cap (an invisible viewport no longer
        // votes).
        self.clock.domain.control_changed();
    }

    /// Sets the viewport's frame-rate cap in frames per second (`None`:
    /// the domain-level `WgpuOptions::frame_rate` fallback). The domain
    /// asks the platform's clock for the highest rate among its visible
    /// viewports, and the worker skips a tick that arrives sooner than its
    /// own cap.
    pub fn set_frame_rate(&self, frame_rate: Option<u32>) {
        self.control.set_frame_rate(frame_rate);
        self.clock.domain.control_changed();
    }

    /// Sets the viewport's scale factor: how many physical texels one
    /// logical input point covers. The scene reads it as
    /// [`WgpuContext::scale_factor`] when it converts logical pointer
    /// positions to physical texel coordinates.
    pub fn set_scale_factor(&self, scale_factor: f32) {
        // A scale change moves every logical coordinate: draw once on the
        // new factor, even if the clock had paused for a clean viewport.
        // An unchanged factor (a layout pass that changed nothing) does not
        // wake a clean viewport.
        if self.control.set_scale_factor(scale_factor) {
            self.control.request_dirty();
            self.clock.domain.notify_wake();
            self.wake_worker();
        }
    }

    /// Sets the viewport's render scale alone, for statistics. The physical
    /// size and the effective scale factor already fold it in, so this does
    /// not request a frame by itself; the worker notices the change on its
    /// next turn and draws one frame so the snapshot names the new scale.
    pub fn set_render_scale(&self, render_scale: f32) {
        if self.control.set_render_scale(render_scale) {
            // The worker may be blocked with no platform clock: the wake is
            // what lets it observe the change and draw the owed frame.
            self.wake_worker();
        }
    }

    /// Requests worker shutdown without joining it on the caller's thread.
    /// The flag is the truth; the wake only shortens the wait, so a full
    /// update channel cannot lose the shutdown. The handle also leaves the
    /// domain's clock now, so a closed viewport stops voting on the
    /// aggregate cap even while its worker finishes.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.tx.try_send(WorkerMessage::Wake);
        self.clock.unsubscribe();
    }

    /// Resets the scene's CPU-side state: pending updates are dropped, any
    /// overload episode is forgotten and the scene's [`WgpuScene::reset`]
    /// runs so it can forget derived state — the application resends its
    /// props next. GPU resources are not rebuilt (rebuilding them is
    /// `teardown`/`setup`'s job, on device recovery); rendering continues.
    ///
    /// The call never blocks the UI thread: when the update channel has
    /// room, the reset enters it in order (so it can neither be lost nor
    /// overtake the updates sent before it); when the channel is full, the
    /// reset travels on the shared control plane and the worker applies it
    /// before draining the channel. Either way, a full channel cannot
    /// deadlock a caller.
    pub fn reset(&self) {
        // The scene forgets its derived state and the application resends
        // its props: a frame is owed as soon as the worker applies it. The
        // episode's drops are forgotten too — the resend repairs them.
        self.overload.clear();
        self.control.request_dirty();
        self.clock.domain.notify_wake();
        match self.tx.try_send(WorkerMessage::Reset) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                // No room: the control plane carries the reset to the next
                // worker turn, which applies it before draining the channel.
                self.control.request_reset();
                let _ = self.tx.try_send(WorkerMessage::Wake);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Asks the worker to notice a lost or replaced device and run its
    /// bounded recovery, and marks the viewport dirty so the recovered
    /// device draws at once. A healthy worker simply draws the owed frame.
    /// The call is a control signal: it never blocks or waits for the
    /// worker.
    pub fn recover(&self) {
        self.control.request_dirty();
        self.clock.domain.notify_wake();
        let _ = self.tx.try_send(WorkerMessage::Wake);
    }

    /// Asks the worker for one frame (`capture`) without resetting the
    /// scene or rebuilding the device: the viewport is marked dirty and the
    /// worker woken, so an idle on-demand viewport presents the frame a
    /// capture waits on. The call is a control signal: it never blocks or
    /// waits for the worker.
    pub fn request_frame(&self) {
        self.control.request_dirty();
        self.clock.domain.notify_wake();
        self.wake_worker();
    }

    /// Reports that the Linux host presenter could not import a DMA-BUF
    /// frame (its GSK renderer or display cannot composite the format or
    /// modifier). The worker rebuilds its target pool as CPU readback on its
    /// next turn, so the viewport keeps showing frames instead of reporting
    /// the unavailable path at the display rate. The call is a control
    /// signal: it never blocks or waits for the worker.
    pub fn dmabuf_unsupported(&self) {
        self.control.reject_dmabuf();
        self.control.request_dirty();
        self.clock.domain.notify_wake();
        self.wake_worker();
    }

    /// Reports that the Linux presenter could not import a DMA-BUF of its
    /// current format and asks the worker to switch to `alternate` before
    /// giving up on DMA-BUF. Returns `true` when the request reached the
    /// worker.
    pub fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
        #[cfg(target_os = "linux")]
        {
            if !matches!(alternate, FrameFormat::Rgba8 | FrameFormat::Bgra8) {
                return false;
            }
            self.control.request_dirty();
            let accepted = self
                .tx
                .try_send(WorkerMessage::FallbackDmaBufFormat(alternate))
                .is_ok();
            if accepted {
                self.clock.domain.notify_wake();
                self.wake_worker();
            }
            accepted
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = alternate;
            false
        }
    }

    fn send(&self, message: WorkerMessage) {
        match self.tx.try_send(message) {
            // An accepted update is counted once, where it is accepted into
            // the worker's update queue — not again when it merely enters
            // this channel.
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                if self.overload.note_drop() == 1 {
                    (self.event_sink)(RenderEvent::Error(RenderError::new(
                        codes::QUOTA_EXCEEDED,
                        "the render worker channel is full; further drops are counted, the last \
                        valid frame stays on screen, and the application should resend its state \
                        or call reset when overloadRecovered reports the total",
                    )));
                }
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Wakes the worker after a control-plane write, so a turn blocked with
    /// no platform clock still observes the change (and arms the stall
    /// valve when a frame is owed).
    fn wake_worker(&self) {
        let _ = self.tx.try_send(WorkerMessage::Wake);
    }
}

/// Ends an overload episode: the burst's drops, counted across the handle's
/// channel and the worker's update queue, are reported once.
fn emit_overload_recovered(event_sink: &EventSink, dropped: u64) {
    event::emit(event_sink, &event::OverloadRecovered { dropped });
}

/// Spawns one scene worker, optionally rendering into the host's own target
/// pool (stage 2) instead of the worker's presentation pool (stage 1).
pub(crate) fn spawn_with_targets<S: WgpuScene>(
    domain: WgpuDeviceDomain,
    scene: S,
    outlet: FrameOutlet,
    event_sink: EventSink,
    targets: Option<Arc<dyn nsh_render_core::Targets>>,
) -> WgpuHandle {
    let (tx, rx) = crossbeam_channel::bounded(domain.options().update_capacity.max(1));
    let control = Arc::new(ViewportControl::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let clock = Arc::new(ClockSubscription {
        domain: domain.clone(),
        token: domain.clock_subscribe(tx.clone(), control.clone()),
        control: control.clone(),
        unsubscribed: AtomicBool::new(false),
    });
    let worker_events = event_sink.clone();
    let overload = Arc::new(OverloadLatch::default());
    let worker_overload = overload.clone();
    let progress = Arc::new(AtomicU64::new(0));
    let worker_progress = progress.clone();
    let worker_control = control.clone();
    let worker_shutdown = shutdown.clone();
    // A completed frame or readback map wakes the worker at once instead of
    // waiting for the completion poll; a full channel only loses the wake,
    // never the completion itself.
    let worker_wake = tx.clone();
    let id = NEXT_WORKER_ID.fetch_add(1, Ordering::Relaxed);
    thread::Builder::new()
        .name(format!("nsh-render-wgpu-{}", domain.id()))
        .spawn(move || {
            let mut worker = Worker::new(
                id,
                scene,
                domain,
                rx,
                outlet,
                worker_events,
                targets,
                WorkerShared {
                    overload: worker_overload,
                    control: worker_control,
                    shutdown: worker_shutdown,
                    wake: worker_wake,
                },
            );
            worker.progress = worker_progress;
            worker.run()
        })
        .expect("create the wgpu render worker");
    WgpuHandle {
        tx,
        event_sink,
        control,
        shutdown,
        clock,
        overload,
        progress,
    }
}

/// The next worker id: several workers share a domain, so the domain id
/// alone does not say which viewport a pacing line is from.
static NEXT_WORKER_ID: AtomicU64 = AtomicU64::new(1);

mod worker;

pub(crate) use worker::message::WorkerMessage;
pub(crate) use worker::{Worker, WorkerShared};
