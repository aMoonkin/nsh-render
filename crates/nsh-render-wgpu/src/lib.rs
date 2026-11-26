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
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Instant,
};

use crossbeam_channel::{Sender, TrySendError};
use nsh_render_core::{
    PhysicalSize, ReadbackRequest, ReadbackResult, RenderError, RenderFrame, RenderStats,
    SceneUpdate, protocol::codes,
};
use serde_json::Value as JsonValue;

use control::ViewportControl;

mod capabilities;
mod clock;
mod control;
mod device;
mod event;
mod present;
mod texel_readback;

pub use capabilities::{AlphaMode, ColorSpace, TargetCapabilities, TargetPreference};
pub use device::{AdapterLuid, RecoveryOptions, WgpuContext, WgpuDeviceDomain, WgpuOptions};
#[cfg(target_vendor = "apple")]
pub use objc2_io_surface::IOSurfaceRef;
#[cfg(target_os = "windows")]
pub use present::shared_texture::{SharedHandles, SharedTexturePool};
use texel_readback::TexelReadbackService;
pub use wgpu;

/// The number of target slots in every presenter's pool: enough frames in
/// flight to cover a display side that holds the last one shown.
pub const TARGET_SLOTS: usize = 3;

/// A retained IOSurface that can be handed to the main queue for display.
///
/// IOSurface is a thread-safe Core Foundation object. This wrapper moves only
/// retained references; it never maps or mutates the surface's pixel storage.
#[cfg(target_vendor = "apple")]
#[derive(Clone)]
pub struct SharedIOSurface(objc2_core_foundation::CFRetained<IOSurfaceRef>);

#[cfg(target_vendor = "apple")]
impl AsRef<IOSurfaceRef> for SharedIOSurface {
    fn as_ref(&self) -> &IOSurfaceRef {
        &self.0
    }
}

// SAFETY: IOSurface supports cross-thread retain/release and Core Animation
// accepts the same retained object on the main thread. Pixel access remains
// synchronized by the render-worker slot state and `IOSurfaceIsInUse`.
#[cfg(target_vendor = "apple")]
unsafe impl Send for SharedIOSurface {}
// SAFETY: shared references permit only borrowing the immutable CF reference.
#[cfg(target_vendor = "apple")]
unsafe impl Sync for SharedIOSurface {}

/// A completed frame, either CPU pixels or an Apple shared surface.
pub enum WgpuFrame {
    /// A complete frame copied out of the GPU.
    Readback(RenderFrame),
    /// A Metal-rendered IOSurface, retained until presentation returns.
    #[cfg(target_vendor = "apple")]
    Surface {
        /// The surface to set as the view layer's contents.
        surface: SharedIOSurface,
        /// The frame's physical size.
        size: PhysicalSize,
        /// The frame serial.
        serial: u64,
        /// The device generation.
        generation: u64,
    },
    /// A D3D12 texture the host's D3D11/Direct2D device opens through its NT
    /// handle: the frame reaches the screen with no CPU copy.
    #[cfg(target_os = "windows")]
    Shared {
        /// The pool the texture belongs to: the presenter opens it once and
        /// reports back through its handshake.
        pool: Arc<SharedTexturePool>,
        /// Which of the pool's textures holds this frame.
        slot: usize,
        /// The `produced` fence value a presenter waits on before drawing it.
        value: u64,
        /// The frame's physical size.
        size: PhysicalSize,
        /// The frame serial.
        serial: u64,
        /// The device generation.
        generation: u64,
    },
}

impl WgpuFrame {
    /// The frame serial regardless of its presentation representation.
    pub fn serial(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.serial,
            #[cfg(target_vendor = "apple")]
            Self::Surface { serial, .. } => *serial,
            #[cfg(target_os = "windows")]
            Self::Shared { serial, .. } => *serial,
        }
    }

    /// The device generation that produced the frame.
    pub fn generation(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.generation,
            #[cfg(target_vendor = "apple")]
            Self::Surface { generation, .. } => *generation,
            #[cfg(target_os = "windows")]
            Self::Shared { generation, .. } => *generation,
        }
    }
}

/// A message emitted by a scene or the render host.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RenderEvent {
    /// An application-defined event.
    Business {
        /// The event name.
        name: Arc<str>,
        /// Its data payload.
        data: JsonValue,
    },
    /// A host or scene error.
    Error(RenderError),
    /// Counters, presenter facts and the last completed diagnostic
    /// second's timings, after a submitted or displayed frame.
    Stats(RenderStats),
}

/// A thread-safe destination for completed frames.
pub type FrameSink = Arc<dyn Fn(WgpuFrame) + Send + Sync + 'static>;
/// A thread-safe destination for render events.
pub type EventSink = Arc<dyn Fn(RenderEvent) + Send + Sync + 'static>;

/// A host-owned final color target and its one submission encoder.
pub struct WgpuTarget<'a> {
    /// The final color texture view. It must not be retained by the scene.
    pub view: &'a wgpu::TextureView,
    /// The encoder to which all passes for this frame are recorded.
    pub encoder: &'a mut wgpu::CommandEncoder,
    /// The target's physical size.
    pub size: PhysicalSize,
    /// The target format.
    pub format: wgpu::TextureFormat,
    /// This frame's serial.
    pub serial: u64,
    /// The render clock's timestamp.
    pub now: Instant,
    /// The worker's readback service, injected by the worker.
    readback: &'a mut TexelReadbackService,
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
}

/// Application business logic rendered by the default wgpu host.
pub trait WgpuScene: Send + 'static {
    /// Creates pipelines and persistent GPU resources on the render worker.
    /// Called again after every device restart, on the fresh context.
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError>;

    /// Applies ordered business updates before the next frame.
    fn update(&mut self, _cx: &WgpuContext, _update: SceneUpdate) -> Result<(), RenderError> {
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
    overloaded: AtomicBool,
    dropped: AtomicU64,
    /// Successful deliveries since the last drop: the recovery threshold.
    deliveries: AtomicU64,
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
        self.deliveries.store(0, Ordering::Relaxed);
        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        self.overloaded.store(true, Ordering::Relaxed);
        dropped
    }

    /// Records one successful delivery: after [`RECOVERY_DELIVERIES`] in a
    /// row it ends the episode and returns the drop total; otherwise
    /// nothing happened. The common case is one relaxed load, not a write.
    fn note_delivery(&self) -> Option<u64> {
        if !self.overloaded.load(Ordering::Relaxed) {
            return None;
        }
        if self.deliveries.fetch_add(1, Ordering::Relaxed) + 1 < RECOVERY_DELIVERIES {
            return None;
        }
        self.overloaded.store(false, Ordering::Relaxed);
        self.deliveries.store(0, Ordering::Relaxed);
        Some(self.dropped.swap(0, Ordering::Relaxed))
    }

    /// Forgets the current episode without reporting it (a reset resends
    /// everything anyway).
    fn clear(&self) {
        self.overloaded.store(false, Ordering::Relaxed);
        self.deliveries.store(0, Ordering::Relaxed);
        self.dropped.store(0, Ordering::Relaxed);
    }
}

/// A running scene. The control setters write shared state and return at
/// once; `update` is a bounded, non-blocking channel send; only `reset`
/// waits for room, so it can be neither lost nor reordered.
#[derive(Clone)]
pub struct WgpuHandle {
    tx: Sender<WorkerMessage>,
    event_sink: EventSink,
    /// The viewport state shared with the worker and the clock.
    control: Arc<ViewportControl>,
    /// Set before the wake: the worker's shutdown truth, never a message
    /// that a full channel could drop.
    shutdown: Arc<AtomicBool>,
    /// The worker's subscription to the domain's clock.
    clock: (WgpuDeviceDomain, u64),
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
    pub fn update(&self, update: SceneUpdate) {
        self.send(WorkerMessage::Update(update));
    }

    /// Changes the physical target size.
    pub fn resize(&self, size: PhysicalSize) {
        self.control.set_size(size);
    }

    /// Enables or disables continuous rendering.
    pub fn set_continuous(&self, continuous: bool) {
        self.control.set_continuous(continuous);
    }

    /// Reports whether the viewport is visible. While it is not, the
    /// domain sends the worker no ticks: a hidden, minimized, occluded,
    /// off-screen or zero-sized viewport does not tick, render or wake.
    /// When it shows again the first tick renders.
    pub fn set_visible(&self, visible: bool) {
        self.control.set_visible(visible);
        // The clock gates its subscribers on the same shared state; tell it
        // to re-derive the aggregate cap (an invisible viewport no longer
        // votes).
        self.clock.0.control_changed();
    }

    /// Sets the viewport's frame-rate cap in frames per second (`None`:
    /// the domain-level `WgpuOptions::frame_rate` fallback). The domain
    /// asks the platform's clock for the highest rate among its visible
    /// viewports, and the worker skips a tick that arrives sooner than its
    /// own cap.
    pub fn set_frame_rate(&self, frame_rate: Option<u32>) {
        self.control.set_frame_rate(frame_rate);
        self.clock.0.control_changed();
    }

    /// Sets the viewport's scale factor: how many physical texels one
    /// logical input point covers. The scene reads it as
    /// [`WgpuContext::scale_factor`] when it converts logical pointer
    /// positions to physical texel coordinates.
    pub fn set_scale_factor(&self, scale_factor: f32) {
        self.control.set_scale_factor(scale_factor);
    }

    /// Requests worker shutdown without joining it on the caller's thread.
    /// The flag is the truth; the wake only shortens the wait, so a full
    /// update channel cannot lose the shutdown.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.tx.try_send(WorkerMessage::Wake);
    }

    /// Resets the scene's CPU-side state: pending updates are dropped, any
    /// overload episode is forgotten and the scene's [`WgpuScene::reset`]
    /// runs so it can forget derived state — the application resends its
    /// props next. GPU resources are not rebuilt (rebuilding them is
    /// `teardown`/`setup`'s job, on device recovery); rendering continues.
    ///
    /// The reset is sent with a blocking send, so it can neither be lost to
    /// a full channel nor overtake the updates sent before it; the call
    /// waits for the worker to make room.
    pub fn reset(&self) {
        let _ = self.tx.send(WorkerMessage::Reset);
    }

    fn send(&self, message: WorkerMessage) {
        match self.tx.try_send(message) {
            Ok(()) => {
                if let Some(dropped) = self.overload.note_delivery() {
                    emit_overload_recovered(&self.event_sink, dropped);
                }
            }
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
}

/// Ends an overload episode: the burst's drops, counted across the handle's
/// channel and the worker's update queue, are reported once.
fn emit_overload_recovered(event_sink: &EventSink, dropped: u64) {
    event::emit(event_sink, &event::OverloadRecovered { dropped });
}

pub(crate) fn spawn<S: WgpuScene>(
    domain: WgpuDeviceDomain,
    scene: S,
    frame_sink: FrameSink,
    event_sink: EventSink,
) -> WgpuHandle {
    let (tx, rx) = crossbeam_channel::bounded(domain.options().update_capacity.max(1));
    let control = Arc::new(ViewportControl::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let clock = (
        domain.clone(),
        domain.clock_subscribe(tx.clone(), control.clone()),
    );
    let worker_events = event_sink.clone();
    let overload = Arc::new(OverloadLatch::default());
    let worker_overload = overload.clone();
    let progress = Arc::new(AtomicU64::new(0));
    let worker_progress = progress.clone();
    let worker_control = control.clone();
    let worker_shutdown = shutdown.clone();
    let id = NEXT_WORKER_ID.fetch_add(1, Ordering::Relaxed);
    thread::Builder::new()
        .name(format!("nsh-render-wgpu-{}", domain.id()))
        .spawn(move || {
            let mut worker = Worker::new(
                id,
                scene,
                domain,
                rx,
                frame_sink,
                worker_events,
                WorkerShared {
                    overload: worker_overload,
                    control: worker_control,
                    shutdown: worker_shutdown,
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
